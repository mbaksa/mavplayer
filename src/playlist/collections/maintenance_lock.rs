//! Cooperative cross-process maintenance barriers. These lock files are stable
//! identities: never rename, truncate or remove them during cache maintenance.
//! Lock order is workspace, maintenance job, pack directory, stable individual pack, then pack writer.
//! All acquisition is nonblocking; no polling or lock upgrades.

use crate::app_name::APP_DISPLAY_NAME;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

fn acquire(path: &Path, exclusive: bool, busy: impl std::fmt::Display) -> io::Result<File> {
    let file = match OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path) {
        Ok(file) => file,
        // Existing shared lock files can also be opened from a read-only
        // cache directory. Never bypass coordination if the file is absent.
        Err(err) if !exclusive && err.kind() == io::ErrorKind::PermissionDenied => File::open(path)?,
        Err(err) => return Err(err),
    };
    let result = if exclusive { file.try_lock() } else { file.try_lock_shared() };
    match result {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(io::ErrorKind::WouldBlock, busy.to_string())),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Held by every normal process, including tray and read-only windows, for
/// its whole lifetime. This covers drafts/history that never reach disk.
pub(crate) fn workspace_access(config: &Path) -> io::Result<File> {
    fs::create_dir_all(config)?;
    acquire(&config.join("cache-maintenance.lock"), false, "Cache maintenance is running for this configuration")
}

/// Offline snapshot barrier. The caller must not already hold workspace access.
/// This does not establish ownership of a cache shared with other configurations.
#[allow(dead_code)] // Used by the subsequent inventory/maintenance phase.
pub(crate) fn exclusive_workspace(config: &Path) -> io::Result<File> {
    fs::create_dir_all(config)?;
    acquire(
        &config.join("cache-maintenance.lock"),
        true,
        format_args!("Close other {APP_DISPLAY_NAME} windows and tray instances before cache maintenance"),
    )
}

/// Held while any playlist pack handle is open, including browse handles.
/// Independent of the config directory: different configurations may use the
/// same cache. Unlike locking the pack inode, this survives pack replacement.
pub(crate) fn pack_access(directory: &Path, playlist: super::PlaylistId) -> io::Result<(File, File)> {
    let global = shared_packs(directory)?;
    let individual = acquire(
        &directory.join("playlist-v2").join(format!("{playlist}.lock")),
        false,
        "This playlist cache is being compacted",
    )?;
    Ok((global, individual))
}

fn shared_packs(directory: &Path) -> io::Result<File> {
    acquire(&directory.join("playlist-v2").join("maintenance.lock"), false, "Playlist cache maintenance is running")
}

/// Online maintenance never upgrades the global lock: other playlists remain usable.
pub(crate) fn exclusive_pack(directory: &Path, playlist: super::PlaylistId) -> io::Result<(File, File)> {
    let global = shared_packs(directory)?;
    let individual = acquire(
        &directory.join("playlist-v2").join(format!("{playlist}.lock")),
        true,
        "This playlist cache is in use",
    )?;
    Ok((global, individual))
}

/// One online maintenance job per cache directory, even across configurations.
pub(crate) fn online_job(directory: &Path) -> io::Result<File> {
    acquire(
        &directory.join("playlist-v2").join("online-maintenance.lock"),
        true,
        "Playlist cache maintenance is already running",
    )
}

/// The directory must already exist. Hold through opening, rebuilding and
/// replacing packs. Do not call ordinary Pack::open while holding this guard.
#[allow(dead_code)] // Used by the subsequent reconstruction phase.
pub(crate) fn exclusive_packs(directory: &Path) -> io::Result<File> {
    acquire(&directory.join("playlist-v2").join("maintenance.lock"), true, "Playlist cache is in use")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_maintenance_workspace_barrier() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-workspace-barrier-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let first = workspace_access(&root)?;
            let second = workspace_access(&root)?;
            assert_eq!(exclusive_workspace(&root).unwrap_err().kind(), io::ErrorKind::WouldBlock);
            drop(first);
            assert_eq!(exclusive_workspace(&root).unwrap_err().kind(), io::ErrorKind::WouldBlock);
            drop(second);
            let maintenance = exclusive_workspace(&root)?;
            assert_eq!(workspace_access(&root).unwrap_err().kind(), io::ErrorKind::WouldBlock);
            drop(maintenance);
            assert!(workspace_access(&root).is_ok());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }
}
