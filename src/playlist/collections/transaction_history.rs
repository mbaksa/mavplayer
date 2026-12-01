//! Presentation-only history. Never remove protocol evidence here.
use super::{CollectionId, CollectionPaths, storage::write_atomic};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub(crate) struct HistoryRow {
    pub key: String,
    pub label: String,
    pub status: &'static str,
    pub terminal_at: Option<SystemTime>,
}

pub(super) fn records(
    paths: &CollectionPaths,
    collection: CollectionId,
    directory: &str,
    extensions: &[&str],
) -> io::Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    let entries = match fs::read_dir(paths.collection_dir(collection).join(directory)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(result),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file()
            && path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| extensions.contains(&ext))
        {
            result.push(path);
        }
    }
    result.sort();
    Ok(result)
}

fn hidden_path(paths: &CollectionPaths, collection: CollectionId, key: &str) -> PathBuf {
    paths.collection_dir(collection).join("transfer-history-hidden").join(key)
}

pub(crate) fn visible(paths: &CollectionPaths, collection: CollectionId) -> io::Result<Vec<HistoryRow>> {
    let mut rows = super::inbox::copy_history(paths, collection)?;
    rows.extend(super::transfer::move_history(paths, collection)?);
    rows.extend(super::trash::restore_history(paths, collection)?);
    let mut result = Vec::new();
    for row in rows {
        match fs::read(hidden_path(paths, collection, &row.key)) {
            Ok(bytes) if bytes == b"hidden" => continue,
            Ok(_) => return Err(io::Error::other("Invalid history visibility record")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        result.push(row);
    }
    Ok(result)
}

pub(crate) fn dismiss(paths: &CollectionPaths, collection: CollectionId, key: Option<&str>) -> io::Result<usize> {
    let mut count = 0;
    for row in visible(paths, collection)? {
        if key.is_some_and(|key| key != row.key.as_str()) {
            continue;
        }
        write_atomic(&hidden_path(paths, collection, &row.key), b"hidden")?;
        count += 1;
    }
    Ok(count)
}

// Retention is local to this collection and never authorizes removal of receipts.
pub(crate) const RETENTION_DAYS: &[u16] = &[7, 14, 30, 60, 90, 180, 365, 0];

fn retention_path(paths: &CollectionPaths, collection: CollectionId) -> PathBuf {
    paths.collection_dir(collection).join("transaction-history-retention.json")
}

pub(crate) fn retention_days(paths: &CollectionPaths, collection: CollectionId) -> io::Result<u16> {
    match fs::read(retention_path(paths, collection)) {
        Ok(bytes) => {
            let days: u16 = serde_json::from_slice(&bytes)?;
            if !RETENTION_DAYS.contains(&days) {
                return Err(io::Error::other("Invalid transaction history retention"));
            }
            Ok(days)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(30),
        Err(err) => Err(err),
    }
}

pub(crate) fn set_retention_days(paths: &CollectionPaths, collection: CollectionId, days: u16) -> io::Result<()> {
    if !RETENTION_DAYS.contains(&days) {
        return Err(io::Error::other("Invalid transaction history retention"));
    }
    write_atomic(&retention_path(paths, collection), &serde_json::to_vec(&days)?)
}

// Unknown or future timestamps must not expire. Use the latest relevant receipt.
pub(super) fn terminal_time(paths: &[&Path]) -> Option<SystemTime> {
    let mut latest = None;
    for path in paths {
        let metadata = fs::symlink_metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let time = metadata.modified().ok()?;
        latest = Some(latest.map_or(time, |old: SystemTime| old.max(time)));
    }
    latest
}

pub(super) fn expired(time: Option<SystemTime>, now: SystemTime, days: u16) -> bool {
    days != 0
        && time
            .and_then(|time| now.duration_since(time).ok())
            .is_some_and(|age| age >= Duration::from_secs(u64::from(days) * 86_400))
}

pub(crate) fn expire_history(paths: &CollectionPaths, collection: CollectionId, now: SystemTime) -> io::Result<usize> {
    let days = retention_days(paths, collection)?;
    if days == 0 {
        return Ok(0);
    }
    let mut count = 0;
    for row in visible(paths, collection)? {
        if expired(row.terminal_at, now, days) {
            write_atomic(&hidden_path(paths, collection, &row.key), b"hidden")?;
            count += 1;
        }
    }
    count += super::replay::expire_history(paths, collection, now, days)?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_history_retention_age_policy() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(60 * 86_400);
        let boundary = now - Duration::from_secs(30 * 86_400);
        assert!(expired(Some(boundary), now, 30));
        assert!(!expired(Some(boundary + Duration::from_secs(1)), now, 30));
        assert!(!expired(Some(now + Duration::from_secs(1)), now, 30));
        assert!(!expired(None, now, 30));
        assert!(!expired(Some(boundary), now, 0));
    }
}
