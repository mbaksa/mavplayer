//! Durable, immutable copy requests. Only the collection owner imports them.
use super::storage::{
    PlaylistStore, create_dir_all_durable, rename_durable, sync_directory, sync_existing_receipt, write_atomic,
};
use super::{CollectionId, CollectionManifest, CollectionPaths, PlaylistManifest};
use std::{fs, io};

// Keep the terminal evidence durable before discarding a repeated request.
// A failed sync must leave the request available for a later retry.
fn discard_repeated_request(
    request: &std::path::Path,
    receipt: &std::path::Path,
    sync: impl FnOnce(&std::path::Path) -> io::Result<()>,
) -> io::Result<()> {
    sync(receipt)?;
    fs::remove_file(request)?;
    sync_directory(request.parent().unwrap())
}

pub(crate) fn enqueue(paths: &CollectionPaths, target: CollectionId, manifest: &PlaylistManifest) -> io::Result<()> {
    manifest.validate().map_err(io::Error::other)?;
    super::storage::render_m3u(manifest)?;
    let root = paths.collection_dir(target);
    let inbox = root.join("inbox");
    create_dir_all_durable(&inbox)?;
    sync_directory(&root)?;
    write_atomic(&inbox.join(format!("{}.json", manifest.id)), &serde_json::to_vec(manifest)?)
}

/// Terminal incoming copies only; direct copies have no equivalent request log.
pub(super) fn copy_history(
    paths: &CollectionPaths,
    collection: CollectionId,
) -> io::Result<Vec<super::transaction_history::HistoryRow>> {
    use super::transaction_history::{HistoryRow, records, terminal_time};
    let mut rows = Vec::new();
    for path in records(paths, collection, "inbox", &["done", "copy-cancelled", "items-done", "items-cancelled"])? {
        let ext = path.extension().and_then(|v| v.to_str()).unwrap();
        let Some(id) = path.file_stem().and_then(|v| v.to_str()).and_then(|v| uuid::Uuid::parse_str(v).ok()) else {
            continue;
        };
        let items = ext.starts_with("items-");
        let cancelled = ext.ends_with("cancelled");
        let request = path.with_extension(if items { "items" } else { "json" });
        if request.try_exists()?
            || path
                .with_extension(if items {
                    if cancelled { "items-done" } else { "items-cancelled" }
                } else if cancelled {
                    "done"
                } else {
                    "copy-cancelled"
                })
                .try_exists()?
        {
            continue;
        }
        let bytes = fs::read(&path)?;
        let label = if items {
            let request: ItemRequest = serde_json::from_slice(&bytes)?;
            if request.version != 1 || request.entries.is_empty() {
                continue;
            }
            format!("Copy {} items into playlist {}", request.entries.len(), request.target)
        } else {
            let manifest: PlaylistManifest = serde_json::from_slice(&bytes)?;
            if manifest.id.to_string() != id.to_string() || manifest.validate().is_err() {
                continue;
            }
            format!("Copy playlist '{}'", manifest.name)
        };
        if cancelled && path.with_extension(if items { "items-result" } else { "copy-result" }).try_exists()? {
            continue;
        }
        rows.push(HistoryRow {
            key: format!("copy-{ext}-{id}"),
            label,
            terminal_at: terminal_time(&[&path]),
            status: if cancelled { "Cancelled" } else { "Committed" },
        });
    }
    Ok(rows)
}

/// Result of a whole-playlist copy, separate from the immutable request receipt.
/// The request ID is the freshly allocated destination playlist ID.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CopyResult {
    version: u32,
    pub(crate) destination: CollectionId,
    pub(crate) manifest: PlaylistManifest,
}

impl CopyResult {
    pub(crate) fn new(destination: CollectionId, manifest: PlaylistManifest) -> Self {
        Self { version: 1, destination, manifest }
    }
}

pub(crate) fn read_copy_result(
    paths: &CollectionPaths,
    destination: CollectionId,
    id: super::PlaylistId,
) -> io::Result<CopyResult> {
    let path = paths.collection_dir(destination).join("inbox").join(format!("{id}.copy-result"));
    let result: CopyResult = serde_json::from_slice(&fs::read(path)?)?;
    if result.version != 1
        || result.destination != destination
        || result.manifest.id != id
        || result.manifest.revision == 0
    {
        return Err(io::Error::other("Invalid committed copy result"));
    }
    result.manifest.validate().map_err(io::Error::other)?;
    Ok(result)
}

fn persist_copy_result(
    path: &std::path::Path,
    destination: CollectionId,
    manifest: &PlaylistManifest,
) -> io::Result<()> {
    let result = CopyResult::new(destination, manifest.clone());
    let bytes = serde_json::to_vec(&result)?;
    match fs::read(path) {
        Ok(previous) if previous == bytes => sync_existing_receipt(path),
        Ok(_) => Err(io::Error::other("Copy result conflicts with existing receipt")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => write_atomic(path, &bytes),
        Err(err) => Err(err),
    }
}

/// Outcome of an attempt to cancel a queued whole-playlist copy.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CopyCancellation {
    Cancelled,
    ImportStarted,
    Missing,
}

/// The caller must own the destination collection exclusively and pass its
/// current manifest. Never cancel by unlinking a request from another window.
/// A cancelled request is retained as a durable tombstone; it is not a copy
/// completion receipt. Redo must use a separate, explicitly authorized request.
#[allow(dead_code)] // Global history dispatch is added in the next step.
pub(crate) fn cancel_pending_copy(
    paths: &CollectionPaths,
    collection: &CollectionManifest,
    id: super::PlaylistId,
) -> io::Result<CopyCancellation> {
    let inbox = paths.collection_dir(collection.id).join("inbox");
    let request = inbox.join(format!("{id}.json"));
    let cancelled = request.with_extension("copy-cancelled");
    if request.with_extension("done").try_exists()?
        || request.with_extension("copy-result").try_exists()?
        || collection.playlist_order.contains(&id)
    {
        return Ok(CopyCancellation::ImportStarted);
    }
    // Recover a partial playlist write before deciding whether cancellation
    // is safe. Once storage has begun, leave completion to the normal importer.
    let store = PlaylistStore::new(paths, collection.id, id);
    if store.recover()?
        || paths.playlist_manifest(collection.id, id).try_exists()?
        || paths.playlist_m3u8(collection.id, id).try_exists()?
    {
        return Ok(CopyCancellation::ImportStarted);
    }
    let bytes = match fs::read(&request) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(if cancelled.try_exists()? { CopyCancellation::Cancelled } else { CopyCancellation::Missing });
        }
        Err(err) => return Err(err),
    };
    let manifest: PlaylistManifest = serde_json::from_slice(&bytes)?;
    manifest.validate().map_err(io::Error::other)?;
    if manifest.id != id || manifest.revision != 0 {
        return Err(io::Error::other("Invalid pending playlist copy"));
    }
    if cancelled.try_exists()? {
        if fs::read(&cancelled)? != bytes {
            return Err(io::Error::other("Copy request conflicts with cancellation receipt"));
        }
        discard_repeated_request(&request, &cancelled, sync_existing_receipt)?;
    } else {
        rename_durable(&request, &cancelled)?;
    }
    sync_directory(&inbox)?;
    Ok(CopyCancellation::Cancelled)
}

/// Must be called under the destination's exclusive lock, before loading slots.
/// The freshly allocated playlist ID doubles as the request's idempotency key.
pub(crate) fn import_pending(paths: &CollectionPaths, collection: &mut CollectionManifest) -> io::Result<()> {
    let inbox = paths.collection_dir(collection.id).join("inbox");
    let entries = match fs::read_dir(&inbox) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let mut requests = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|ext| ext == "json") {
            requests.push(entry.path());
        }
    }
    requests.sort();
    // Finish an interrupted import before introducing new name collisions.
    requests.sort_by_key(|path| {
        let stem = path.file_stem().unwrap_or_default();
        let mut filename = stem.to_os_string();
        filename.push(".json");
        !paths.playlists_dir(collection.id).join(filename).exists()
    });
    for path in requests {
        let mut manifest: PlaylistManifest = match serde_json::from_slice::<PlaylistManifest>(&fs::read(&path)?) {
            Ok(m)
                if m.validate().is_ok()
                    && m.revision == 0
                    && path.file_stem().is_some_and(|stem| stem == std::ffi::OsStr::new(&m.id.to_string())) =>
            {
                m
            }
            _ => {
                eprintln!("Invalid import request retained: {}", path.display());
                continue;
            }
        };
        let cancelled = path.with_extension("copy-cancelled");
        if cancelled.try_exists()? {
            if fs::read(&cancelled)? != fs::read(&path)?
                || path.with_extension("done").try_exists()?
                || path.with_extension("copy-result").try_exists()?
                || collection.playlist_order.contains(&manifest.id)
                || paths.playlist_manifest(collection.id, manifest.id).try_exists()?
                || paths.playlist_m3u8(collection.id, manifest.id).try_exists()?
            {
                return Err(io::Error::other("Copy request conflicts with cancellation receipt"));
            }
            // A replay of an already cancelled request must not create a copy.
            discard_repeated_request(&path, &cancelled, sync_existing_receipt)?;
            continue;
        }
        let receipt = path.with_extension("done");
        if receipt.try_exists()? {
            // A previously completed request must never be imported again.
            if fs::read(&receipt)? != fs::read(&path)? {
                return Err(io::Error::other("Import request conflicts with its receipt"));
            }
            discard_repeated_request(&path, &receipt, sync_existing_receipt)?;
            continue;
        }
        // The result is published only after the playlist and membership commit.
        // A missing final acknowledgment does not authorize another mutation.
        if path.with_extension("copy-result").try_exists()? {
            let result = read_copy_result(paths, collection.id, manifest.id)?;
            let resolved_name = &result.manifest.name;
            let valid_name = resolved_name == &manifest.name
                || resolved_name
                    .strip_prefix(manifest.name.as_str())
                    .and_then(|suffix| suffix.strip_prefix(' '))
                    .and_then(|suffix| suffix.parse::<u64>().ok().map(|number| (suffix, number)))
                    .is_some_and(|(suffix, number)| number >= 2 && suffix == number.to_string());
            manifest.name = resolved_name.clone();
            manifest.revision = 1;
            if !valid_name || result.manifest != manifest {
                return Err(io::Error::other("Copy result conflicts with request"));
            }
            sync_existing_receipt(&path.with_extension("copy-result"))?;
            rename_durable(&path, &receipt)?;
            sync_directory(&inbox)?;
            continue;
        }
        let store = PlaylistStore::new(paths, collection.id, manifest.id);
        store.recover()?;
        let already_linked = collection.playlist_order.contains(&manifest.id);
        let mut names = Vec::new();
        for &id in &collection.playlist_order {
            if id != manifest.id {
                names.push(PlaylistStore::new(paths, collection.id, id).load()?.manifest.name);
            }
        }
        let base = manifest.name.clone();
        if names.iter().any(|name| name.eq_ignore_ascii_case(&base)) {
            manifest.name = (2..)
                .map(|i| format!("{base} {i}"))
                .find(|candidate| !names.iter().any(|name| name.eq_ignore_ascii_case(candidate)))
                .unwrap();
        }
        if already_linked
            || paths.playlist_manifest(collection.id, manifest.id).try_exists()?
            || paths.playlist_m3u8(collection.id, manifest.id).try_exists()?
        {
            let loaded = store.load()?;
            manifest.revision = 1;
            if loaded.externally_edited || loaded.manifest != manifest {
                return Err(io::Error::other("Import request conflicts with existing playlist"));
            }
        } else {
            manifest = store.create(manifest)?.manifest;
        }
        if !already_linked {
            let mut next = collection.clone();
            next.playlist_order.push(manifest.id);
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec_pretty(&next)?)?;
            *collection = next;
        }
        // Publish the actual committed result before acknowledging the request.
        // Unlike the original request, this includes the resolved name and revision.
        persist_copy_result(&path.with_extension("copy-result"), collection.id, &manifest)?;
        // Keep a durable receipt, even if the user later deletes the playlist.
        rename_durable(&path, &receipt)?;
        sync_directory(&inbox)?;
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ItemRequest {
    version: u32,
    target: super::PlaylistId,
    entries: Vec<super::PlaylistEntry>,
}

/// A committed item copy, identified by the request filename rather than
/// the destination playlist or its mutable row indices.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ItemCopyResult {
    version: u32,
    pub(crate) request: uuid::Uuid,
    pub(crate) destination: CollectionId,
    pub(crate) playlist: super::PlaylistId,
    pub(crate) revision: u64,
    pub(crate) entries: Vec<(usize, super::PlaylistEntry)>,
}

fn persist_item_copy_result(
    path: &std::path::Path,
    request: uuid::Uuid,
    destination: CollectionId,
    manifest: &PlaylistManifest,
    entries: &[super::PlaylistEntry],
) -> io::Result<()> {
    match fs::read(path) {
        Ok(bytes) => {
            let previous: ItemCopyResult = serde_json::from_slice(&bytes)?;
            if previous.version != 1
                || previous.request != request
                || previous.destination != destination
                || previous.playlist != manifest.id
                || !previous.entries.iter().map(|(_, entry)| entry).eq(entries.iter())
            {
                return Err(io::Error::other("Item copy result conflicts with request"));
            }
            // Preserve the original observed positions on retry.
            return sync_existing_receipt(path);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let positions = entries
        .iter()
        .map(|entry| {
            manifest
                .entries
                .iter()
                .position(|actual| actual == entry)
                .map(|index| (index, entry.clone()))
                .ok_or_else(|| io::Error::other("Committed item copy is missing an entry"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let result = ItemCopyResult {
        version: 1,
        request,
        destination,
        playlist: manifest.id,
        revision: manifest.revision,
        entries: positions,
    };
    write_atomic(path, &serde_json::to_vec(&result)?)
}

pub(crate) fn enqueue_items(
    paths: &CollectionPaths,
    collection: CollectionId,
    target: super::PlaylistId,
    entries: Vec<super::PlaylistEntry>,
) -> io::Result<uuid::Uuid> {
    let mut check = PlaylistManifest::new("Inbox items".into());
    check.entries = entries.clone();
    check.validate().map_err(io::Error::other)?;
    super::storage::render_m3u(&check)?;
    let root = paths.collection_dir(collection);
    let inbox = root.join("inbox");
    create_dir_all_durable(&inbox)?;
    sync_directory(&root)?;
    let request = ItemRequest { version: 1, target, entries };
    let id = uuid::Uuid::new_v4();
    write_atomic(&inbox.join(format!("{id}.items")), &serde_json::to_vec(&request)?)?;
    Ok(id)
}

/// Only the exclusive destination owner may cancel or requeue a request.
pub(crate) fn cancel_item_copy(
    paths: &CollectionPaths,
    collection: CollectionId,
    target: super::PlaylistId,
    id: uuid::Uuid,
) -> io::Result<CopyCancellation> {
    let path = paths.collection_dir(collection).join("inbox").join(format!("{id}.items"));
    let cancelled = path.with_extension("items-cancelled");
    if path.with_extension("items-result").try_exists()? || path.with_extension("items-done").try_exists()? {
        return Ok(CopyCancellation::ImportStarted);
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(if cancelled.try_exists()? { CopyCancellation::Cancelled } else { CopyCancellation::Missing });
        }
        Err(err) => return Err(err),
    };
    let request: ItemRequest = serde_json::from_slice(&bytes)?;
    if request.version != 1 || request.target != target || request.entries.is_empty() {
        return Err(io::Error::other("Invalid item copy request"));
    }
    let store = PlaylistStore::new(paths, collection, target);
    store.recover()?;
    let loaded = store.load()?;
    if loaded.externally_edited {
        return Err(io::Error::other("Destination playlist changed on disk"));
    }
    if request.entries.iter().any(|entry| loaded.manifest.entries.iter().any(|live| live.id == entry.id)) {
        return Ok(CopyCancellation::ImportStarted);
    }
    if cancelled.try_exists()? {
        if fs::read(&cancelled)? != bytes {
            return Err(io::Error::other("Item cancellation conflicts with request"));
        }
        discard_repeated_request(&path, &cancelled, sync_existing_receipt)?;
    } else {
        rename_durable(&path, &cancelled)?;
    }
    sync_directory(path.parent().unwrap())?;
    Ok(CopyCancellation::Cancelled)
}

pub(crate) fn requeue_cancelled_items(
    paths: &CollectionPaths,
    collection: CollectionId,
    target: super::PlaylistId,
    id: uuid::Uuid,
) -> io::Result<uuid::Uuid> {
    let path = paths.collection_dir(collection).join("inbox").join(format!("{id}.items-cancelled"));
    let request: ItemRequest = serde_json::from_slice(&fs::read(path)?)?;
    if request.version != 1 || request.target != target || request.entries.is_empty() {
        return Err(io::Error::other("Invalid cancelled item copy"));
    }
    enqueue_items(paths, collection, target, request.entries)
}

pub(crate) fn read_item_copy_result(
    paths: &CollectionPaths,
    collection: CollectionId,
    target: super::PlaylistId,
    id: uuid::Uuid,
) -> io::Result<ItemCopyResult> {
    let path = paths.collection_dir(collection).join("inbox").join(format!("{id}.items-result"));
    let result: ItemCopyResult = serde_json::from_slice(&fs::read(path)?)?;
    if result.version != 1
        || result.request != id
        || result.destination != collection
        || result.playlist != target
        || result.revision == 0
        || result.entries.is_empty()
    {
        return Err(io::Error::other("Invalid item copy result"));
    }
    Ok(result)
}

/// The owner supplies eligible slots and receives the committed manifest before
/// any further request is processed. Active or unsaved slots can be deferred.
pub(crate) fn import_items(
    paths: &CollectionPaths,
    collection: &CollectionManifest,
    mut eligible: impl FnMut(&super::storage::LoadedPlaylist) -> bool,
    mut committed: impl FnMut(super::storage::LoadedPlaylist),
) -> io::Result<usize> {
    let inbox = paths.collection_dir(collection.id).join("inbox");
    let entries = match fs::read_dir(&inbox) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut requests = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|ext| ext == "items") {
            requests.push(entry.path());
        }
    }
    requests.sort();
    let mut count = 0;
    for path in requests {
        let bytes = fs::read(&path)?;
        let cancelled = path.with_extension("items-cancelled");
        if cancelled.try_exists()? {
            if fs::read(&cancelled)? != bytes
                || path.with_extension("items-result").try_exists()?
                || path.with_extension("items-done").try_exists()?
            {
                return Err(io::Error::other("Item request conflicts with cancellation"));
            }
            discard_repeated_request(&path, &cancelled, sync_existing_receipt)?;
            continue;
        }
        let receipt = path.with_extension("items-done");
        if receipt.try_exists()? {
            if fs::read(&receipt)? != bytes {
                return Err(io::Error::other("Item request conflicts with receipt"));
            }
            discard_repeated_request(&path, &receipt, sync_existing_receipt)?;
            continue;
        }
        let Ok(request) = serde_json::from_slice::<ItemRequest>(&bytes) else { continue };
        let Some(request_id) =
            path.file_stem().and_then(|stem| stem.to_str()).and_then(|stem| uuid::Uuid::parse_str(stem).ok())
        else {
            continue;
        };
        let mut check = PlaylistManifest::new("Inbox items".into());
        check.entries = request.entries.clone();
        if request.version != 1
            || request.entries.is_empty()
            || check.validate().is_err()
            || super::storage::render_m3u(&check).is_err()
        {
            continue;
        }
        if path.with_extension("items-result").try_exists()? {
            let result = read_item_copy_result(paths, collection.id, request.target, request_id)?;
            if !result.entries.iter().map(|(_, entry)| entry).eq(request.entries.iter())
                || result.entries.iter().map(|(index, _)| index).collect::<std::collections::HashSet<_>>().len()
                    != result.entries.len()
            {
                return Err(io::Error::other("Item copy result conflicts with request"));
            }
            // Do not consult or modify the current playlist, which may have
            // changed or been deleted since the original successful import.
            sync_existing_receipt(&path.with_extension("items-result"))?;
            rename_durable(&path, &receipt)?;
            sync_directory(&inbox)?;
            // A recovered request is completed even without a new playlist mutation.
            count += 1;
            continue;
        }
        if !collection.playlist_order.contains(&request.target) {
            continue;
        }
        let store = PlaylistStore::new(paths, collection.id, request.target);
        store.recover()?;
        let mut loaded = store.load()?;
        if loaded.externally_edited || !eligible(&loaded) {
            continue;
        }
        let existing: std::collections::HashMap<_, _> = loaded.manifest.entries.iter().map(|e| (e.id, e)).collect();
        let present = request.entries.iter().filter(|e| existing.contains_key(&e.id)).count();
        if present == 0 {
            loaded.manifest.entries.extend(request.entries.iter().cloned());
            store.save(&mut loaded)?;
        } else if present != request.entries.len()
            || request.entries.iter().any(|e| existing.get(&e.id).copied() != Some(e))
        {
            return Err(io::Error::other("Item import conflicts with existing entries"));
        }
        // Notify the owner of the durable change even if writing the receipt
        // fails, so a retry does not operate on a stale in-memory slot.
        let result = persist_item_copy_result(
            &path.with_extension("items-result"),
            request_id,
            collection.id,
            &loaded.manifest,
            &request.entries,
        );
        committed(loaded);
        result?;
        rename_durable(&path, &receipt)?;
        sync_directory(&inbox)?;
        count += 1;
    }
    Ok(count)
}

/// Read-only snapshot for the collection settings panel. Never recover or
/// acknowledge requests from the inspector, including in read-only instances.
pub(crate) fn describe_pending(
    paths: &CollectionPaths,
    collection: CollectionId,
    mut item_status: impl FnMut(super::PlaylistId) -> (String, String),
    ready_status: &str,
) -> io::Result<Vec<(String, String)>> {
    let inbox = paths.collection_dir(collection).join("inbox");
    let entries = match fs::read_dir(inbox) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut requests = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|ext| ext == "json" || ext == "items") {
            requests.push(entry.path());
        }
    }
    requests.sort();
    let mut result = Vec::new();
    for path in requests {
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                result.push((format!("Request {id}"), format!("Cannot read request: {err}")));
                continue;
            }
        };
        let items = path.extension().is_some_and(|ext| ext == "items");
        let receipt = path.with_extension(if items { "items-done" } else { "done" });
        let (label, mut status) = if items {
            match serde_json::from_slice::<ItemRequest>(&bytes) {
                Ok(request) => {
                    let mut check = PlaylistManifest::new("Inbox items".into());
                    check.entries = request.entries;
                    if request.version != 1
                        || check.entries.is_empty()
                        || check.validate().is_err()
                        || super::storage::render_m3u(&check).is_err()
                    {
                        (format!("Item request {id}"), "Invalid request".into())
                    } else {
                        let (name, status) = item_status(request.target);
                        (format!("Copy {} item(s) to {name}", check.entries.len()), status)
                    }
                }
                Err(_) => (format!("Item request {id}"), "Invalid request".into()),
            }
        } else {
            match serde_json::from_slice::<PlaylistManifest>(&bytes) {
                Ok(manifest)
                    if manifest.validate().is_ok() && manifest.revision == 0 && id == manifest.id.to_string() =>
                {
                    (
                        format!("Copy playlist: {} ({} items)", manifest.name, manifest.entries.len()),
                        ready_status.into(),
                    )
                }
                _ => (format!("Playlist request {id}"), "Invalid request".into()),
            }
        };
        match fs::read(&receipt) {
            Ok(previous) if previous == bytes => status = "Already imported; acknowledgment cleanup pending".into(),
            Ok(_) => status = "Request conflicts with existing receipt".into(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => status = format!("Cannot read receipt: {err}"),
        }
        result.push((label, status));
    }
    Ok(result)
}

/// Pending copy payloads are roots even before the destination is linked.
pub(super) fn protect_cache_request(
    path: &std::path::Path,
    protection: &mut crate::playlist::HistoryCacheProtection,
) -> io::Result<()> {
    let bytes = fs::read(path)?;
    if path.extension().is_some_and(|ext| ext == "items") {
        let request: ItemRequest = serde_json::from_slice(&bytes)?;
        let mut check = PlaylistManifest::new("Inbox items".into());
        check.entries = request.entries;
        check.validate().map_err(io::Error::other)?;
        if request.version != 1 || request.target.0.is_nil() || check.entries.is_empty() {
            return Err(io::Error::other("Invalid pending item copy"));
        }
        protection.playlists.insert(request.target);
    } else {
        let manifest: PlaylistManifest = serde_json::from_slice(&bytes)?;
        manifest.validate().map_err(io::Error::other)?;
        if manifest.revision != 0
            || path.file_stem().is_none_or(|stem| stem != std::ffi::OsStr::new(&manifest.id.to_string()))
        {
            return Err(io::Error::other("Invalid pending playlist copy"));
        }
        protection.playlists.insert(manifest.id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_copy_cleanup_retains_terminal_evidence() {
        let root = std::env::temp_dir().join(format!("mav-copy-cleanup-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        for (request_ext, receipt_ext) in
            [("json", "done"), ("json", "copy-cancelled"), ("items", "items-done"), ("items", "items-cancelled")]
        {
            let request = root.join(format!("request.{request_ext}"));
            let receipt = request.with_extension(receipt_ext);
            fs::write(&request, b"original request").unwrap();
            fs::write(&receipt, b"original request").unwrap();
            assert!(
                discard_repeated_request(&request, &receipt, |path| {
                    assert_eq!(path, receipt.as_path());
                    Err(io::Error::other("simulated receipt sync failure"))
                })
                .is_err()
            );
            assert_eq!(fs::read(&request).unwrap(), b"original request");
            assert_eq!(fs::read(&receipt).unwrap(), b"original request");
            discard_repeated_request(&request, &receipt, sync_existing_receipt).unwrap();
            assert!(!request.exists());
            assert_eq!(fs::read(&receipt).unwrap(), b"original request");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transaction_history_retention_preserves_copy_evidence() {
        use super::super::transaction_history::{expire_history, retention_days, set_retention_days, visible};
        use std::time::{Duration, SystemTime};
        let root = std::env::temp_dir().join(format!("mavplayer-history-expiry-{}", uuid::Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut collection = CollectionManifest::new("Destination".into());
        let committed = PlaylistManifest::new("Committed".into());
        let pending = PlaylistManifest::new("Pending".into());
        enqueue(&paths, collection.id, &committed).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        enqueue(&paths, collection.id, &pending).unwrap();
        assert_eq!(retention_days(&paths, collection.id).unwrap(), 30);
        let now = SystemTime::now();
        let later = now + Duration::from_secs(31 * 86_400);
        assert_eq!(expire_history(&paths, collection.id, now).unwrap(), 0);
        set_retention_days(&paths, collection.id, 0).unwrap();
        assert_eq!(expire_history(&paths, collection.id, later).unwrap(), 0);
        assert_eq!(visible(&paths, collection.id).unwrap().len(), 1);
        set_retention_days(&paths, collection.id, 30).unwrap();
        assert_eq!(expire_history(&paths, collection.id, later).unwrap(), 1);
        assert_eq!(expire_history(&paths, collection.id, later).unwrap(), 0);
        assert!(visible(&paths, collection.id).unwrap().is_empty());
        let inbox = paths.collection_dir(collection.id).join("inbox");
        assert!(inbox.join(format!("{}.done", committed.id)).is_file());
        assert!(inbox.join(format!("{}.copy-result", committed.id)).is_file());
        assert!(inbox.join(format!("{}.json", pending.id)).is_file());
        enqueue(&paths, collection.id, &committed).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        assert_eq!(collection.playlist_order.len(), 2);
        assert!(collection.playlist_order.contains(&committed.id));
        assert!(collection.playlist_order.contains(&pending.id));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transfer_history_dismiss_preserves_copy_evidence() {
        use super::super::transaction_history::{dismiss, visible};
        let root = std::env::temp_dir().join(format!("mavplayer-transfer-history-{}", uuid::Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut collection = CollectionManifest::new("Destination".into());
        let committed = PlaylistManifest::new("Committed".into());
        enqueue(&paths, collection.id, &committed).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        let cancelled = PlaylistManifest::new("Cancelled".into());
        enqueue(&paths, collection.id, &cancelled).unwrap();
        assert_eq!(cancel_pending_copy(&paths, &collection, cancelled.id).unwrap(), CopyCancellation::Cancelled);
        let pending = PlaylistManifest::new("Pending".into());
        enqueue(&paths, collection.id, &pending).unwrap();
        let rows = visible(&paths, collection.id).unwrap();
        assert_eq!(rows.len(), 2);
        let key = rows.iter().find(|row| row.status == "Committed").unwrap().key.clone();
        assert_eq!(dismiss(&paths, collection.id, Some(&key)).unwrap(), 1);
        assert_eq!(visible(&paths, collection.id).unwrap().len(), 1);
        assert_eq!(dismiss(&paths, collection.id, None).unwrap(), 1);
        assert!(visible(&paths, collection.id).unwrap().is_empty());
        assert_eq!(dismiss(&paths, collection.id, None).unwrap(), 0);
        let inbox = paths.collection_dir(collection.id).join("inbox");
        assert!(inbox.join(format!("{}.done", committed.id)).is_file());
        assert!(inbox.join(format!("{}.copy-result", committed.id)).is_file());
        assert!(inbox.join(format!("{}.copy-cancelled", cancelled.id)).is_file());
        assert!(inbox.join(format!("{}.json", pending.id)).is_file());
        enqueue(&paths, collection.id, &committed).unwrap();
        enqueue(&paths, collection.id, &cancelled).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        assert_eq!(collection.playlist_order.len(), 2);
        assert!(collection.playlist_order.contains(&committed.id));
        assert!(collection.playlist_order.contains(&pending.id));
        assert_eq!(visible(&paths, collection.id).unwrap().len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn queued_copy_cancellation_prevents_reimport() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-cancel-{}", uuid::Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut collection = CollectionManifest::new("Destination".into());
        let manifest = PlaylistManifest::new("Music".into());
        let id = manifest.id;
        assert_eq!(cancel_pending_copy(&paths, &collection, id).unwrap(), CopyCancellation::Missing);
        enqueue(&paths, collection.id, &manifest).unwrap();
        assert_eq!(cancel_pending_copy(&paths, &collection, id).unwrap(), CopyCancellation::Cancelled);
        assert_eq!(cancel_pending_copy(&paths, &collection, id).unwrap(), CopyCancellation::Cancelled);
        // Simulate publication of the identical request after cancellation.
        enqueue(&paths, collection.id, &manifest).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        assert!(collection.playlist_order.is_empty());
        assert!(!paths.playlist_manifest(collection.id, id).exists());
        let inbox = paths.collection_dir(collection.id).join("inbox");
        assert!(inbox.join(format!("{id}.copy-cancelled")).exists());
        // A copy already committed or acknowledged cannot be cancelled.
        let other = PlaylistManifest::new("Other".into());
        enqueue(&paths, collection.id, &other).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        assert_eq!(cancel_pending_copy(&paths, &collection, other.id).unwrap(), CopyCancellation::ImportStarted);
        assert_eq!(collection.playlist_order, vec![other.id]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_result_retry_does_not_recreate_deleted_playlist() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-retry-{}", uuid::Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut collection = CollectionManifest::new("Destination".into());
        let existing = PlaylistManifest::new("Music".into());
        enqueue(&paths, collection.id, &existing).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        let manifest = PlaylistManifest::new("Music".into());
        enqueue(&paths, collection.id, &manifest).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        let inbox = paths.collection_dir(collection.id).join("inbox");
        let request = inbox.join(format!("{}.json", manifest.id));
        let receipt = request.with_extension("done");
        let result_path = request.with_extension("copy-result");
        let original_result = fs::read(&result_path).unwrap();
        assert_eq!(read_copy_result(&paths, collection.id, manifest.id).unwrap().manifest.name, "Music 2");
        fs::rename(&receipt, &request).unwrap();
        let store = PlaylistStore::new(&paths, collection.id, manifest.id);
        let mut loaded = store.load().unwrap();
        loaded.manifest.name = "Renamed".into();
        store.save(&mut loaded).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        assert_eq!(store.load().unwrap().manifest.name, "Renamed");
        fs::rename(&receipt, &request).unwrap();
        collection.playlist_order.retain(|id| *id != manifest.id);
        write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec_pretty(&collection).unwrap())
            .unwrap();
        fs::remove_file(paths.playlist_manifest(collection.id, manifest.id)).unwrap();
        fs::remove_file(paths.playlist_m3u8(collection.id, manifest.id)).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        assert_eq!(collection.playlist_order, vec![existing.id]);
        assert!(!paths.playlist_manifest(collection.id, manifest.id).exists());
        assert!(receipt.exists());
        assert_eq!(fs::read(&result_path).unwrap(), original_result);
        // A mismatching result must retain the request and not recreate the playlist.
        fs::rename(&receipt, &request).unwrap();
        let mut invalid = read_copy_result(&paths, collection.id, manifest.id).unwrap();
        invalid.manifest.autosave = !invalid.manifest.autosave;
        write_atomic(&result_path, &serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert!(import_pending(&paths, &mut collection).is_err());
        assert!(request.exists());
        assert!(!receipt.exists());
        assert!(!paths.playlist_manifest(collection.id, manifest.id).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn item_copy_result_retry_does_not_restore_removed_entries() {
        let root = std::env::temp_dir().join(format!("mavplayer-item-copy-retry-{}", uuid::Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut collection = CollectionManifest::new("Destination".into());
        let manifest = PlaylistManifest::new("Music".into());
        enqueue(&paths, collection.id, &manifest).unwrap();
        import_pending(&paths, &mut collection).unwrap();
        let entry = super::super::PlaylistEntry::new(crate::engine::MediaSource::File(root.join("clip.mp4")));
        let id = enqueue_items(&paths, collection.id, manifest.id, vec![entry]).unwrap();
        assert_eq!(import_items(&paths, &collection, |_| true, |_| {}).unwrap(), 1);
        let request = paths.collection_dir(collection.id).join("inbox").join(format!("{id}.items"));
        let receipt = request.with_extension("items-done");
        let result_path = request.with_extension("items-result");
        let original_result = fs::read(&result_path).unwrap();
        fs::rename(&receipt, &request).unwrap();
        let store = PlaylistStore::new(&paths, collection.id, manifest.id);
        let mut loaded = store.load().unwrap();
        loaded.manifest.entries.clear();
        store.save(&mut loaded).unwrap();
        let revision = loaded.manifest.revision;
        assert_eq!(
            import_items(&paths, &collection, |_| panic!("No eligibility check"), |_| panic!("No mutation")).unwrap(),
            1
        );
        assert_eq!(
            import_items(&paths, &collection, |_| panic!("No eligibility check"), |_| panic!("No mutation")).unwrap(),
            0
        );
        let loaded = store.load().unwrap();
        assert!(loaded.manifest.entries.is_empty());
        assert_eq!(loaded.manifest.revision, revision);
        assert!(receipt.exists());
        assert_eq!(fs::read(&result_path).unwrap(), original_result);
        fs::rename(&receipt, &request).unwrap();
        let mut invalid = read_item_copy_result(&paths, collection.id, manifest.id, id).unwrap();
        invalid.entries[0].1.custom_title = Some("Conflicting title".into());
        write_atomic(&result_path, &serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert!(import_items(&paths, &collection, |_| true, |_| {}).is_err());
        assert!(request.exists());
        assert!(!receipt.exists());
        assert!(store.load().unwrap().manifest.entries.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_result_is_immutable_and_records_committed_name() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-result-{}", uuid::Uuid::new_v4()));
        let path = root.join("request.copy-result");
        let destination = CollectionId::new();
        let mut manifest = PlaylistManifest::new("Music 2".into());
        manifest.revision = 1;
        persist_copy_result(&path, destination, &manifest).unwrap();
        persist_copy_result(&path, destination, &manifest).unwrap();
        let result: CopyResult = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(result.destination, destination);
        assert_eq!(result.manifest, manifest);
        manifest.name = "Music 3".into();
        assert!(persist_copy_result(&path, destination, &manifest).is_err());
        assert_eq!(serde_json::from_slice::<CopyResult>(&fs::read(&path).unwrap()).unwrap(), result);
        fs::remove_dir_all(root).unwrap();
    }
}
