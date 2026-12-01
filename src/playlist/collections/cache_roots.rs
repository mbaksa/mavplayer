//! Advisory, read-only durable cache roots. No ownership locks or recovery:
//! this is not a deletion authorization or a coordinated global snapshot.

use super::trash::{TrashContent, TrashStore};
use super::{CollectionId, CollectionIndex, CollectionManifest, CollectionPaths, PlaylistId, PlaylistManifest};
use crate::playlist::HistoryCacheProtection;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    Ok(())
}

/// Include indexed and retained collections, plus disk-backed sessions.
/// A malformed or missing required manifest aborts the scan rather than
/// silently dropping its references. Unresolved transaction journals also abort the scan.
#[allow(dead_code)] // Consumed by the global maintenance inventory.
pub(crate) fn collect_persistent_roots(config: &Path, cancel: &AtomicBool) -> io::Result<HistoryCacheProtection> {
    let mut protection = HistoryCacheProtection::default();
    let paths = CollectionPaths::new(config);
    check_cancel(cancel)?;
    let indexed: HashSet<_> = match fs::read(paths.index()) {
        Ok(bytes) => {
            let index: CollectionIndex = serde_json::from_slice(&bytes)?;
            index.validate().map_err(io::Error::other)?;
            index.collection_order.into_iter().collect()
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => HashSet::new(),
        Err(err) => return Err(err),
    };
    for (root, paths, required) in [
        (config.join("collections"), paths, indexed),
        (config.join("sessions"), CollectionPaths::sessions(config), HashSet::new()),
    ] {
        check_cancel(cancel)?;
        for name in ["playlist-move.pending.json", "item-move.pending.json", "restore-compensation.pending.json"] {
            reject_journal(&paths.index().with_file_name(name))?;
        }
        let mut found = HashSet::new();
        match fs::read_dir(root) {
            Ok(entries) => {
                for entry in entries {
                    check_cancel(cancel)?;
                    let entry = entry?;
                    let Ok(id) = entry.file_name().to_string_lossy().parse::<CollectionId>() else { continue };
                    if !entry.file_type()?.is_dir() || entry.path() != paths.collection_dir(id) {
                        return Err(io::Error::other("Invalid collection directory"));
                    }
                    collect_collection(&paths, id, &mut protection, cancel)?;
                    found.insert(id);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        if !required.is_subset(&found) {
            return Err(io::Error::other("An indexed collection is missing"));
        }
    }
    check_cancel(cancel)?;
    Ok(protection)
}

fn collect_collection(
    paths: &CollectionPaths,
    id: CollectionId,
    protection: &mut HistoryCacheProtection,
    cancel: &AtomicBool,
) -> io::Result<()> {
    collect_transfer_roots(paths, id, protection, cancel)?;
    let collection: CollectionManifest = serde_json::from_slice(&fs::read(paths.collection_manifest(id))?)?;
    collection.validate().map_err(io::Error::other)?;
    if collection.id != id {
        return Err(io::Error::other("Collection ID mismatch"));
    }
    let mut found = HashSet::new();
    match fs::read_dir(paths.playlists_dir(id)) {
        Ok(entries) => {
            for entry in entries {
                check_cancel(cancel)?;
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                if let Some(stem) =
                    path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_suffix(".pending.json"))
                {
                    let playlist = PlaylistId(Uuid::parse_str(stem).map_err(io::Error::other)?);
                    let manifest: PlaylistManifest = serde_json::from_slice(&fs::read(&path)?)?;
                    manifest.validate().map_err(io::Error::other)?;
                    if manifest.id != playlist || !entry.file_type()?.is_file() {
                        return Err(io::Error::other("Invalid pending playlist manifest"));
                    }
                    protection.playlists.insert(playlist);
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else { continue };
                let Ok(uuid) = Uuid::parse_str(stem) else { continue };
                let playlist = PlaylistId(uuid);
                if !entry.file_type()?.is_file() || path != paths.playlist_manifest(id, playlist) {
                    return Err(io::Error::other("Invalid playlist manifest file"));
                }
                let manifest: PlaylistManifest = serde_json::from_slice(&fs::read(path)?)?;
                manifest.validate().map_err(io::Error::other)?;
                if manifest.id != playlist {
                    return Err(io::Error::other("Playlist ID mismatch"));
                }
                // Retained pairs outside the collection order remain roots
                // until their lifecycle is explicitly resolved.
                for item in manifest.entries {
                    check_cancel(cancel)?;
                    protection.items.insert((playlist, item.id));
                }
                found.insert(playlist);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    if collection.playlist_order.iter().any(|id| !found.contains(id)) {
        return Err(io::Error::other("A collection playlist manifest is missing"));
    }
    check_cancel(cancel)?;
    for (_, record) in TrashStore::new(paths, id).list()? {
        check_cancel(cancel)?;
        if matches!(&record.content, TrashContent::Playlist { .. }) {
            protection.playlists.insert(record.playlist().id);
        }
        protection.items.extend(record.protected_items());
    }
    Ok(())
}

// A journal whose complete recovery state has not been accounted for is a
// global maintenance barrier, not evidence that any pack is disposable.
fn reject_journal(path: &Path) -> io::Result<()> {
    if path.try_exists()? {
        return Err(io::Error::other(format!("Unresolved cache protection journal: {}", path.display())));
    }
    Ok(())
}

fn collect_transfer_roots(
    paths: &CollectionPaths,
    collection: CollectionId,
    protection: &mut HistoryCacheProtection,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let root = paths.collection_dir(collection);
    reject_journal(&root.join("move.pending.json"))?;
    // Pending replay payloads can refer to records outside the current manifests.
    // Until both owners have durable matching receipts, do not infer cache roots
    // from a potentially intermediate transaction state.
    for inbound in [false, true] {
        for request in super::replay::requests(paths, collection, inbound)? {
            check_cancel(cancel)?;
            if request.outcome(paths)?.is_none() {
                return Err(io::Error::other(format!(
                    "Unresolved cache protection history replay: {}",
                    request.attempt
                )));
            }
        }
    }
    for (directory, inbound) in [("inbox", true), ("outbox", false), ("trash-v1", false), ("", false)] {
        let entries = match fs::read_dir(root.join(directory)) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for entry in entries {
            check_cancel(cancel)?;
            let entry = entry?;
            let path = entry.path();
            let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default();
            match (directory, ext) {
                ("inbox", "json" | "items") => super::inbox::protect_cache_request(&path, protection)?,
                ("inbox" | "outbox", "move" | "move-import") => {
                    super::transfer::protect_cache_request(paths, collection, inbound, &path, protection)?;
                }
                ("inbox" | "outbox", "restore-request" | "restore-receipt") => {
                    super::trash::protect_cache_request(paths, collection, inbound, &path, protection)?;
                }
                ("outbox", "source-cleanup")
                | ("trash-v1", "restore" | "playlist-restore" | "cross-restore" | "cross-playlist") => {
                    reject_journal(&path)?;
                }
                // Destination cross-restore receipts can be retained after
                // completion. Their typed reader distinguishes pending ones.
                ("", "cross-restore-receipt" | "cross-playlist-receipt") => {
                    super::trash::protect_cross_cache_receipt(paths, collection, &path, protection)?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MediaSource;
    use crate::playlist::collections::{PlaylistEntry, trash::TrashRecord};

    #[test]
    fn persistent_cache_roots_global_journals() {
        let root = std::env::temp_dir().join(format!("mav-cache-global-journals-{}", Uuid::new_v4()));
        let cancel = AtomicBool::new(false);
        for paths in [CollectionPaths::new(&root), CollectionPaths::sessions(&root)] {
            fs::create_dir_all(paths.index().parent().unwrap()).unwrap();
            for name in ["playlist-move.pending.json", "item-move.pending.json", "restore-compensation.pending.json"] {
                let journal = paths.index().with_file_name(name);
                fs::write(&journal, b"unfinished").unwrap();
                let error = collect_persistent_roots(&root, &cancel).err().unwrap();
                assert!(error.to_string().contains(name));
                fs::remove_file(journal).unwrap();
                assert!(collect_persistent_roots(&root, &cancel).is_ok());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn persistent_cache_roots_pending_replay() {
        use super::super::replay::{ReplayKind, ReplayOutcome, ReplayRequest};

        let root = std::env::temp_dir().join(format!("mav-cache-replay-roots-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let source = CollectionManifest::new("Source".into());
        let destination = CollectionManifest::new("Destination".into());
        for collection in [&source, &destination] {
            fs::create_dir_all(paths.collection_dir(collection.id)).unwrap();
            fs::write(paths.collection_manifest(collection.id), serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request = ReplayRequest::new(
            Uuid::new_v4(),
            42,
            false,
            source.id,
            destination.id,
            PlaylistId::new(),
            ReplayKind::PlaylistCopy,
            vec![1],
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        assert!(collect_persistent_roots(&root, &cancel).is_ok());
        request.publish(&paths).unwrap();
        assert!(collect_persistent_roots(&root, &cancel).is_err());
        request.claim_execution(&paths).unwrap();
        assert!(collect_persistent_roots(&root, &cancel).is_err());
        request.persist_outcome(&paths, ReplayOutcome::Committed(vec![2])).unwrap();
        assert!(collect_persistent_roots(&root, &cancel).is_err());
        request.notify_source(&paths).unwrap();
        assert!(collect_persistent_roots(&root, &cancel).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn persistent_cache_roots_pending_transfers() {
        let root = std::env::temp_dir().join(format!("mav-cache-transfer-roots-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let collection = CollectionManifest::new("Destination".into());
        fs::create_dir_all(paths.collection_dir(collection.id)).unwrap();
        fs::write(paths.collection_manifest(collection.id), serde_json::to_vec(&collection).unwrap()).unwrap();
        let mut copy = PlaylistManifest::new("Copy".into());
        copy.entries.push(PlaylistEntry::new(MediaSource::File(root.join("offline.mp4"))));
        super::super::inbox::enqueue(&paths, collection.id, &copy).unwrap();
        let cancel = AtomicBool::new(false);
        assert!(collect_persistent_roots(&root, &cancel).unwrap().playlists.contains(&copy.id));
        let journal = paths.collection_dir(collection.id).join("move.pending.json");
        fs::write(&journal, b"unfinished").unwrap();
        assert!(collect_persistent_roots(&root, &cancel).is_err());
        fs::remove_file(journal).unwrap();
        let request = paths.collection_dir(collection.id).join("inbox").join(format!("{}.json", copy.id));
        fs::write(request, b"corrupt").unwrap();
        assert!(collect_persistent_roots(&root, &cancel).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn persistent_cache_roots_retained_and_trash() {
        let root = std::env::temp_dir().join(format!("mav-cache-roots-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut collection = CollectionManifest::new("Retained collection".into());
        let mut playlist = PlaylistManifest::new("Videos".into());
        let live = PlaylistEntry::new(MediaSource::File(root.join("offline.mp4")));
        let deleted = PlaylistEntry::new(MediaSource::File(root.join("deleted.mp4")));
        playlist.entries.push(live.clone());
        collection.playlist_order.push(playlist.id);
        fs::create_dir_all(paths.playlists_dir(collection.id)).unwrap();
        fs::write(paths.collection_manifest(collection.id), serde_json::to_vec(&collection).unwrap()).unwrap();
        fs::write(paths.playlist_manifest(collection.id, playlist.id), serde_json::to_vec(&playlist).unwrap()).unwrap();
        let mut before = playlist.clone();
        before.entries.push(deleted.clone());
        let record =
            TrashRecord::new(collection.id, TrashContent::Items { before, removed: vec![deleted.id] }).unwrap();
        let trash = TrashStore::new(&paths, collection.id);
        trash.prepare(&record).unwrap();
        let cancel = AtomicBool::new(false);
        for committed in [false, true] {
            if committed {
                trash.commit(record.id).unwrap();
            }
            let roots = collect_persistent_roots(&root, &cancel).unwrap();
            assert!(roots.items.contains(&(playlist.id, live.id)));
            assert!(roots.items.contains(&(playlist.id, deleted.id)));
            assert!(roots.playlists.is_empty());
        }
        let whole =
            TrashRecord::new(collection.id, TrashContent::Playlist { before: playlist.clone(), original_index: 0 })
                .unwrap();
        trash.prepare(&whole).unwrap();
        assert!(collect_persistent_roots(&root, &cancel).unwrap().playlists.contains(&playlist.id));
        fs::remove_file(paths.playlist_manifest(collection.id, playlist.id)).unwrap();
        assert!(collect_persistent_roots(&root, &cancel).is_err());
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(collect_persistent_roots(&root, &cancel).err().unwrap().kind(), io::ErrorKind::Interrupted);
        fs::remove_dir_all(root).unwrap();
    }
}
