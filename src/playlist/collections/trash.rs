//! Durable deletion snapshots. A snapshot alone does not prove that deletion
//! committed: callers must reconcile it with the authoritative live manifest.
//! All mutation and recovery must hold the original collection's owner lock.

use super::storage::{
    PlaylistStore, create_dir_all_durable, rename_durable, render_m3u, sync_directory, sync_existing_receipt,
    write_atomic,
};
use super::{CollectionId, CollectionPaths, PlaylistId, PlaylistItemId, PlaylistManifest};
use crate::app_name::APP_DISPLAY_NAME;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum TrashContent {
    // Keep the entire pre-delete snapshot, including order and playback state.
    Items { before: PlaylistManifest, removed: Vec<PlaylistItemId> },
    Playlist { before: PlaylistManifest, original_index: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RestoreOrigin {
    pub playlist: PlaylistId,
    pub deletion: Uuid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct TrashRecord {
    version: u32,
    pub id: Uuid,
    pub collection: CollectionId,
    pub deleted_at_unix_secs: u64,
    pub content: TrashContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_after: Option<PlaylistManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_origin: Option<RestoreOrigin>,
}

/// A playlist restore may explicitly choose a new name. The old journal
/// format is preserved by flattening the original deletion record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct PlaylistRestoreIntent {
    #[serde(flatten)]
    pub record: TrashRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<super::replay::ReplayRequest>,
}

impl PlaylistRestoreIntent {
    pub fn expected_manifest(&self) -> io::Result<PlaylistManifest> {
        let mut next = self.record.playlist().clone();
        if let Some(name) = &self.new_name {
            if name.trim().is_empty() || name.trim() != name || name == &next.name {
                return Err(io::Error::other("Invalid replacement playlist name"));
            }
            next.name = name.clone();
            next.revision =
                next.revision.checked_add(1).ok_or_else(|| io::Error::other("Playlist revision overflow"))?;
        }
        next.validate().map_err(io::Error::other)?;
        render_m3u(&next)?;
        Ok(next)
    }
}

impl TrashRecord {
    pub fn new(collection: CollectionId, content: TrashContent) -> io::Result<Self> {
        let deleted_at_unix_secs = SystemTime::now().duration_since(UNIX_EPOCH).map_err(io::Error::other)?.as_secs();
        let record = Self {
            version: VERSION,
            id: Uuid::new_v4(),
            collection,
            deleted_at_unix_secs,
            content,
            expected_after: None,
            restore_origin: None,
        };
        record.validate()?;
        Ok(record)
    }

    /// Manual saves can include unrelated draft edits; record the exact
    /// intended committed state rather than guessing it during recovery.
    pub fn with_expected_after(mut self, after: PlaylistManifest) -> io::Result<Self> {
        self.expected_after = Some(after);
        self.validate()?;
        Ok(self)
    }

    pub(crate) fn is_draft_save(&self) -> bool {
        self.expected_after.is_some()
    }

    pub fn playlist(&self) -> &PlaylistManifest {
        match &self.content {
            TrashContent::Items { before, .. } | TrashContent::Playlist { before, .. } => before,
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.version != VERSION || self.id.is_nil() || self.collection.0.is_nil() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid trash record identity or version"));
        }
        let before = self.playlist();
        before.validate().map_err(io::Error::other)?;
        render_m3u(before)?;
        if let TrashContent::Items { removed, .. } = &self.content {
            let known: HashSet<_> = before.entries.iter().map(|entry| entry.id).collect();
            let distinct: HashSet<_> = removed.iter().copied().collect();
            if removed.is_empty() || distinct.len() != removed.len() || !distinct.is_subset(&known) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid removed item IDs"));
            }
        }
        if let Some(after) = &self.expected_after {
            after.validate().map_err(io::Error::other)?;
            render_m3u(after)?;
            let TrashContent::Items { removed, .. } = &self.content else {
                return Err(io::Error::other("Unexpected draft save for playlist deletion"));
            };
            if after.id != before.id
                || before.revision.checked_add(1) != Some(after.revision)
                || after.entries.iter().any(|entry| removed.contains(&entry.id))
            {
                return Err(io::Error::other("Invalid expected trash save"));
            }
        }
        Ok(())
    }

    /// Reinsert removed entries relative to surviving original neighbours.
    /// Never overwrite newer entries or change the current playback identity.
    pub fn restore_items_into(&self, live: &PlaylistManifest) -> io::Result<PlaylistManifest> {
        let TrashContent::Items { removed, .. } = &self.content else {
            return Err(io::Error::other("This trash record is not a media item deletion"));
        };
        self.restore_selected_into(live, removed)
    }

    pub fn restore_selected_into(
        &self,
        live: &PlaylistManifest,
        selected: &[PlaylistItemId],
    ) -> io::Result<PlaylistManifest> {
        let TrashContent::Items { before, removed } = &self.content else {
            return Err(io::Error::other("This trash record is not a media item deletion"));
        };
        let ids: HashSet<_> = selected.iter().copied().collect();
        if ids.is_empty()
            || ids.len() != selected.len()
            || !selected.iter().all(|id| removed.contains(id))
            || live.entries.iter().any(|entry| ids.contains(&entry.id))
        {
            return Err(io::Error::other("Invalid selection or conflicting restored item IDs"));
        }
        let mut next = live.clone();
        for (index, entry) in before.entries.iter().enumerate() {
            if !ids.contains(&entry.id) {
                continue;
            }
            let insert_at = if live.id == before.id {
                let previous = before.entries[..index]
                    .iter()
                    .rev()
                    .find_map(|old| next.entries.iter().position(|candidate| candidate.id == old.id));
                let following = before.entries[index + 1..]
                    .iter()
                    .find_map(|old| next.entries.iter().position(|candidate| candidate.id == old.id));
                previous.map(|i| i + 1).or(following).unwrap_or(index.min(next.entries.len()))
            } else {
                next.entries.len()
            };
            next.entries.insert(insert_at, entry.clone());
        }
        next.revision = live.revision.checked_add(1).ok_or_else(|| io::Error::other("Playlist revision overflow"))?;
        next.validate().map_err(io::Error::other)?;
        render_m3u(&next)?;
        Ok(next)
    }

    fn remaining_after_restore(&self, selected: &[PlaylistItemId]) -> io::Result<Option<Self>> {
        let mut remaining = self.clone();
        let TrashContent::Items { removed, .. } = &mut remaining.content else {
            return Err(io::Error::other("Not an item deletion"));
        };
        removed.retain(|id| !selected.contains(id));
        if removed.is_empty() {
            return Ok(None);
        }
        remaining.validate()?;
        Ok(Some(remaining))
    }

    // Both prepared and committed records must protect these cache entries.
    pub fn protected_items(&self) -> Vec<(PlaylistId, PlaylistItemId)> {
        let before = self.playlist();
        match &self.content {
            TrashContent::Items { removed, .. } => removed.iter().map(|&id| (before.id, id)).collect(),
            TrashContent::Playlist { .. } => before.entries.iter().map(|entry| (before.id, entry.id)).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrashState {
    Prepared,
    Committed,
}

// Keep legacy two-element journals readable after upgrading.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum RestoreIntent {
    Selected {
        before: PlaylistManifest,
        after: PlaylistManifest,
        record: TrashRecord,
        selected: Vec<PlaylistItemId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<super::replay::ReplayRequest>,
    },
    Legacy(PlaylistManifest, PlaylistManifest),
}

/// The source journal protects the deleted entries; the destination receipt
/// records the commit boundary before the destination is made writable again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CrossRestoreIntent {
    operation: Uuid,
    record: TrashRecord,
    destination: CollectionId,
    selected: Vec<PlaylistItemId>,
    before: PlaylistManifest,
    after: PlaylistManifest,
}

impl CrossRestoreIntent {
    fn validate(&self) -> io::Result<()> {
        self.record.validate()?;
        if self.operation.is_nil()
            || self.destination == self.record.collection
            || self.destination.0.is_nil()
            || self.before.id == self.record.playlist().id
            || self.record.restore_selected_into(&self.before, &self.selected)? != self.after
        {
            return Err(io::Error::other("Invalid cross-collection restoration intent"));
        }
        Ok(())
    }

    fn receipt_path(&self, paths: &CollectionPaths) -> PathBuf {
        paths.collection_dir(self.destination).join(format!("{}.cross-restore-receipt", self.operation))
    }
}

/// Armed is written only after the pending destination receipt is durable.
/// If an armed receipt disappears, do not guess that the save was aborted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CrossRestoreSource {
    intent: CrossRestoreIntent,
    armed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum CrossRestoreState {
    Pending,
    Aborted,
    Committed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CrossRestoreReceipt {
    intent: CrossRestoreIntent,
    state: CrossRestoreState,
}

/// A whole-playlist restoration has two destination writes: the retained
/// playlist pair and collection membership. Keep this journal distinct from
/// item restoration so older item receipts remain readable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CrossPlaylistIntent {
    operation: Uuid,
    record: TrashRecord,
    destination: CollectionId,
    restored: PlaylistManifest,
}

impl CrossPlaylistIntent {
    fn validate(&self) -> io::Result<()> {
        self.record.validate()?;
        let mut expected = self.record.playlist().clone();
        expected.name = self.restored.name.clone();
        expected.revision = 1;
        if !matches!(&self.record.content, TrashContent::Playlist { .. })
            || self.operation.is_nil()
            || self.destination.0.is_nil()
            || self.destination == self.record.collection
            || self.restored != expected
            || self.restored.name.trim().is_empty()
        {
            return Err(io::Error::other("Invalid cross-collection playlist restoration"));
        }
        self.restored.validate().map_err(io::Error::other)?;
        render_m3u(&self.restored)?;
        Ok(())
    }

    fn receipt_path(&self, paths: &CollectionPaths) -> PathBuf {
        paths.collection_dir(self.destination).join(format!("{}.cross-playlist-receipt", self.operation))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CrossPlaylistSource {
    intent: CrossPlaylistIntent,
    armed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CrossPlaylistReceipt {
    intent: CrossPlaylistIntent,
    state: CrossRestoreState,
}

/// Immutable cross-instance restoration request. Unlike a move, its source
/// is a committed deletion snapshot, not an active playlist.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum QueuedRestoreTarget {
    Playlist { name: Option<String> },
    Items { playlist: PlaylistId, selected: Vec<PlaylistItemId> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct QueuedRestoreRequest {
    version: u32,
    pub operation: Uuid,
    pub record: TrashRecord,
    pub destination: CollectionId,
    pub target: QueuedRestoreTarget,
    #[serde(default, skip_serializing_if = "is_false")]
    pub history_redo: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl QueuedRestoreRequest {
    pub(crate) fn history_redo(
        operation: Uuid,
        record: TrashRecord,
        destination: CollectionId,
        target: QueuedRestoreTarget,
    ) -> io::Result<Self> {
        let request = Self { version: VERSION, operation, record, destination, target, history_redo: true };
        request.validate()?;
        Ok(request)
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        self.record.validate()?;
        if self.version != VERSION
            || self.operation.is_nil()
            || self.destination.0.is_nil()
            || self.destination == self.record.collection
        {
            return Err(io::Error::other("Invalid restoration request identity or version"));
        }
        match (&self.record.content, &self.target) {
            (TrashContent::Playlist { before, .. }, QueuedRestoreTarget::Playlist { name }) => {
                let mut restored = before.clone();
                if let Some(name) = name {
                    if name.trim() != name || name.is_empty() || name.contains(['\r', '\n', '\0']) {
                        return Err(io::Error::other("Invalid replacement playlist name"));
                    }
                    restored.name = name.clone();
                }
                restored.validate().map_err(io::Error::other)?;
                render_m3u(&restored)?;
            }
            (TrashContent::Items { before, removed }, QueuedRestoreTarget::Items { playlist, selected }) => {
                let distinct: HashSet<_> = selected.iter().copied().collect();
                if playlist.0.is_nil()
                    || *playlist == before.id
                    || distinct.is_empty()
                    || distinct.len() != selected.len()
                    || !selected.iter().all(|id| removed.contains(id))
                {
                    return Err(io::Error::other("Invalid restoration selection or destination playlist"));
                }
            }
            _ => return Err(io::Error::other("Restoration request does not match the deleted content")),
        }
        Ok(())
    }

    pub(crate) fn inbox_path(&self, paths: &CollectionPaths) -> PathBuf {
        paths.collection_dir(self.destination).join("inbox").join(format!("{}.restore-request", self.operation))
    }

    pub(crate) fn outbox_path(&self, paths: &CollectionPaths) -> PathBuf {
        paths.collection_dir(self.record.collection).join("outbox").join(format!("{}.restore-request", self.record.id))
    }

    fn cancel_path(&self, paths: &CollectionPaths) -> PathBuf {
        self.inbox_path(paths).with_extension("restore-cancel")
    }

    fn rejection_path(&self, paths: &CollectionPaths) -> PathBuf {
        self.outbox_path(paths).with_file_name(format!("{}.restore-rejected", self.operation))
    }

    fn cancellation_requested(&self, paths: &CollectionPaths) -> io::Result<bool> {
        read_request_marker(&self.cancel_path(paths), self)
    }

    /// Source owner only, with the global index lock held. Cancellation is a
    /// request; only the destination owner can decide whether it is too late.
    fn request_cancel(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.validate()?;
        if read_queued_rejection(paths, self)?.is_some()
            || read_queued_ack(paths, self)?.is_some()
            || self.inbox_path(paths).with_extension("restore-receipt").try_exists()?
        {
            return Ok(false);
        }
        let source = TrashStore::new(paths, self.record.collection);
        let stored: QueuedRestoreRequest = serde_json::from_slice(&fs::read(self.outbox_path(paths))?)?;
        if stored != *self || source.read(self.record.id, TrashState::Committed)? != self.record {
            return Err(io::Error::other("The original deletion or restoration request changed"));
        }
        // Publish the cancellation first, including for a request whose
        // initial inbox publication was interrupted. The inbox entry protects
        // the destination against removal while the index lock is held.
        let directory = paths.collection_dir(self.destination);
        create_dir_all_durable(&directory.join("inbox"))?;
        sync_directory(&directory)?;
        write_request_marker(&self.cancel_path(paths), self)?;
        self.publish(paths)?;
        Ok(true)
    }

    /// The caller holds the source owner and global index locks. A crash
    /// after writing the outbox may leave publication incomplete; retrying the
    /// same request must reuse its operation ID and never replace other data.
    fn publish(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if fs::read(self.outbox_path(paths))? != bytes {
            return Err(io::Error::other("Restoration request conflicts with its source record"));
        }
        let path = self.inbox_path(paths);
        match fs::read(&path) {
            Ok(existing) if existing == bytes => return Ok(()),
            Ok(_) => return Err(io::Error::other("Restoration request conflicts with an existing request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let directory = paths.collection_dir(self.destination);
        create_dir_all_durable(&directory.join("inbox"))?;
        sync_directory(&directory)?;
        write_atomic(&path, &bytes)
    }
}

/// Destination-owned write intent. A committed receipt is authoritative even
/// after subsequent edits or deletion of the restored playlist.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum QueuedRestoreWrite {
    Playlist { restored: PlaylistManifest },
    Items { before: PlaylistManifest, after: PlaylistManifest },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct QueuedRestoreReceipt {
    request: QueuedRestoreRequest,
    write: QueuedRestoreWrite,
    committed: bool,
}

/// Source-side outcome for a specific queued restoration. An acknowledgement
/// alone is not sufficient: the source must have finished consuming Trash.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)]
pub(crate) enum QueuedRestoreOutcome {
    Pending,
    Cancelled,
    Rejected,
    Completed { before: Option<PlaylistManifest>, after: PlaylistManifest },
}

/// The source owner must hold its collection lock while reading this state.
/// Never infer completion from the current destination playlist: it may have
/// been edited since the original receipt was committed.
#[allow(dead_code)]
pub(crate) fn queued_restore_outcome(
    paths: &CollectionPaths,
    request: &QueuedRestoreRequest,
) -> io::Result<QueuedRestoreOutcome> {
    request.validate()?;
    let ack = read_queued_ack(paths, request)?;
    let rejection = read_queued_rejection(paths, request)?;
    if ack.is_some() && rejection.is_some() {
        return Err(io::Error::other("Restoration has conflicting terminal records"));
    }
    match fs::read(request.outbox_path(paths)) {
        Ok(bytes) => {
            let active: QueuedRestoreRequest = serde_json::from_slice(&bytes)?;
            active.validate()?;
            if active.record.collection != request.record.collection || active.record.id != request.record.id {
                return Err(io::Error::other("Invalid source restoration request identity"));
            }
            if active.operation == request.operation {
                if active != *request {
                    return Err(io::Error::other("Conflicting source restoration request"));
                }
                return Ok(QueuedRestoreOutcome::Pending);
            }
            // A later operation may reuse the deletion ID. It cannot change
            // the outcome of an earlier operation with its own terminal record.
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    if let Some(receipt) = ack {
        return Ok(match receipt.write {
            QueuedRestoreWrite::Playlist { restored } => {
                QueuedRestoreOutcome::Completed { before: None, after: restored }
            }
            QueuedRestoreWrite::Items { before, after } => {
                QueuedRestoreOutcome::Completed { before: Some(before), after }
            }
        });
    }
    if let Some(rejection) = rejection {
        return Ok(if rejection.cancelled { QueuedRestoreOutcome::Cancelled } else { QueuedRestoreOutcome::Rejected });
    }
    Err(io::Error::other("The restoration request has no confirmed outcome"))
}

impl QueuedRestoreReceipt {
    fn validate(&self) -> io::Result<()> {
        self.request.validate()?;
        match (&self.request.target, &self.write) {
            (QueuedRestoreTarget::Playlist { name }, QueuedRestoreWrite::Playlist { restored }) => {
                let mut expected = self.request.record.playlist().clone();
                expected.name = name.as_ref().unwrap_or(&expected.name).clone();
                expected.revision = 1;
                if *restored != expected {
                    return Err(io::Error::other("Invalid playlist restoration receipt"));
                }
                restored.validate().map_err(io::Error::other)?;
                render_m3u(restored)?;
            }
            (QueuedRestoreTarget::Items { playlist, selected }, QueuedRestoreWrite::Items { before, after }) => {
                before.validate().map_err(io::Error::other)?;
                if before.id != *playlist || self.request.record.restore_selected_into(before, selected)? != *after {
                    return Err(io::Error::other("Invalid item restoration receipt"));
                }
            }
            _ => return Err(io::Error::other("Restoration receipt does not match its request")),
        }
        Ok(())
    }

    fn path(&self, paths: &CollectionPaths) -> PathBuf {
        self.request.inbox_path(paths).with_extension("restore-receipt")
    }

    fn verify_source(&self, paths: &CollectionPaths) -> io::Result<()> {
        let source = TrashStore::new(paths, self.request.record.collection);
        let published: QueuedRestoreRequest = serde_json::from_slice(&fs::read(self.request.outbox_path(paths))?)?;
        if published != self.request
            || source.read(self.request.record.id, TrashState::Committed)? != self.request.record
        {
            return Err(io::Error::other("The original deletion or restoration request changed"));
        }
        Ok(())
    }

    /// The owner must reconcile pending receipts before allowing further edits.
    /// A pending receipt can roll forward only from its exact before/after state.
    fn finish(
        &mut self,
        paths: &CollectionPaths,
        collection: &mut super::CollectionManifest,
    ) -> io::Result<Option<super::storage::LoadedPlaylist>> {
        self.validate()?;
        if self.request.destination != collection.id {
            return Err(io::Error::other("Restoration receipt belongs to another collection"));
        }
        if read_queued_rejection(paths, &self.request)?.is_some() {
            return Err(io::Error::other("Restoration has conflicting write and rejection records"));
        }
        if self.committed {
            return Ok(None);
        }
        self.verify_source(paths)?;
        let loaded = match &self.write {
            QueuedRestoreWrite::Playlist { restored } => {
                let store = PlaylistStore::new(paths, collection.id, restored.id);
                store.recover()?;
                let listed = collection.playlist_order.contains(&restored.id);
                let json = paths.playlist_manifest(collection.id, restored.id).try_exists()?;
                let m3u = paths.playlist_m3u8(collection.id, restored.id).try_exists()?;
                if json != m3u || (listed && !json) {
                    return Err(io::Error::other("Incomplete restored playlist files"));
                }
                // Recheck names before completing membership, not after commit.
                if !listed {
                    for &id in &collection.playlist_order {
                        let other = PlaylistStore::new(paths, collection.id, id).load()?;
                        if other.manifest.name.eq_ignore_ascii_case(&restored.name) {
                            return Err(io::Error::other("Restored playlist name now conflicts"));
                        }
                    }
                }
                let loaded = if json {
                    let loaded = store.load()?;
                    if loaded.externally_edited || loaded.manifest != *restored {
                        return Err(io::Error::other("Restored playlist changed during recovery"));
                    }
                    loaded
                } else {
                    store.create(restored.clone())?
                };
                if !listed {
                    let mut next = collection.clone();
                    next.playlist_order.push(restored.id);
                    next.validate().map_err(io::Error::other)?;
                    write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec_pretty(&next)?)?;
                    *collection = next;
                }
                loaded
            }
            QueuedRestoreWrite::Items { before, after } => {
                if !collection.playlist_order.contains(&before.id) {
                    return Err(io::Error::other("The destination playlist is unavailable"));
                }
                let store = PlaylistStore::new(paths, collection.id, before.id);
                store.recover()?;
                let mut loaded = store.load()?;
                if loaded.externally_edited {
                    return Err(io::Error::other(format!(
                        "The destination playlist changed outside {APP_DISPLAY_NAME}"
                    )));
                }
                if loaded.manifest == *before {
                    loaded.manifest = after.clone();
                    store.save(&mut loaded)?;
                }
                if loaded.manifest != *after {
                    return Err(io::Error::other("Cannot reconcile the destination playlist after restoration"));
                }
                loaded
            }
        };
        self.committed = true;
        write_atomic(&self.path(paths), &serde_json::to_vec(self)?)?;
        Ok(Some(loaded))
    }
}

/// Recover only operations for which the destination already persisted a write
/// intent. New requests are dispatched by the owner separately.
pub(crate) fn recover_queued_incoming(
    paths: &CollectionPaths,
    collection: &mut super::CollectionManifest,
) -> io::Result<()> {
    let inbox = paths.collection_dir(collection.id).join("inbox");
    let entries = match fs::read_dir(&inbox) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "restore-receipt") {
            continue;
        }
        let mut receipt: QueuedRestoreReceipt = serde_json::from_slice(&fs::read(&path)?)?;
        if receipt.path(paths) != path || receipt.request.destination != collection.id {
            return Err(io::Error::other("Invalid destination restoration receipt path"));
        }
        receipt.finish(paths, collection)?;
    }
    Ok(())
}

/// Apply one request under the destination owner lock. The caller must also
/// verify live/draft slot eligibility before invoking this storage operation.
/// None means that a durable receipt already proves completion.
pub(crate) fn process_queued_restore(
    paths: &CollectionPaths,
    collection: &mut super::CollectionManifest,
    request: &QueuedRestoreRequest,
) -> io::Result<Option<super::storage::LoadedPlaylist>> {
    request.validate()?;
    if request.destination != collection.id {
        return Err(io::Error::other("Restoration request belongs to another collection"));
    }
    let disk: super::CollectionManifest = serde_json::from_slice(&fs::read(paths.collection_manifest(collection.id))?)?;
    if disk != *collection {
        return Err(io::Error::other("Collection changed on disk; reopen it before restoring"));
    }
    let inbox = request.inbox_path(paths);
    let stored: QueuedRestoreRequest = serde_json::from_slice(&fs::read(&inbox)?)?;
    if stored != *request {
        return Err(io::Error::other("Restoration request changed on disk"));
    }
    let path = inbox.with_extension("restore-receipt");
    match fs::read(&path) {
        Ok(bytes) => {
            let mut receipt: QueuedRestoreReceipt = serde_json::from_slice(&bytes)?;
            if receipt.request != *request {
                return Err(io::Error::other("Restoration request conflicts with its receipt"));
            }
            return receipt.finish(paths, collection);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let rejected = read_queued_rejection(paths, request)?.is_some();
    let acknowledged = read_queued_ack(paths, request)?.is_some();
    if rejected && acknowledged {
        return Err(io::Error::other("Restoration has conflicting confirmation and rejection records"));
    }
    if rejected || acknowledged {
        return Ok(None);
    }
    if request.cancellation_requested(paths)? {
        reject_queued_restore(paths, request)?;
        return Ok(None);
    }
    // Serialize the membership check with index updates. Do not acquire another
    // collection owner lock while holding this short-lived global lock.
    let index_path = paths.index();
    let config =
        index_path.parent().and_then(|p| p.parent()).ok_or_else(|| io::Error::other("Missing library root"))?;
    let index_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.join("collections.lock"))?;
    index_lock.lock()?;
    let index: super::CollectionIndex = serde_json::from_slice(&fs::read(&index_path)?)?;
    index.validate().map_err(io::Error::other)?;
    if !index.collection_order.contains(&request.record.collection) || !index.collection_order.contains(&collection.id)
    {
        return Err(io::Error::other("The source or destination collection is unavailable"));
    }
    let published: QueuedRestoreRequest = serde_json::from_slice(&fs::read(request.outbox_path(paths))?)?;
    let trash = TrashStore::new(paths, request.record.collection);
    if published != *request || trash.read(request.record.id, TrashState::Committed)? != request.record {
        return Err(io::Error::other("The original deletion or restoration request changed"));
    }
    let (playlist, ids): (PlaylistId, Vec<PlaylistItemId>) = match &request.target {
        QueuedRestoreTarget::Playlist { .. } => {
            (request.record.playlist().id, request.record.playlist().entries.iter().map(|e| e.id).collect())
        }
        QueuedRestoreTarget::Items { playlist, selected } => (*playlist, selected.clone()),
    };
    if paths.index().with_file_name("playlist-move.pending.json").try_exists()?
        || super::transfer::pending_source_overlaps(paths, collection.id, playlist, &ids)?
        || super::transfer::unfinished_import(paths, collection.id, playlist, Some(&ids))?
    {
        return Err(io::Error::other("A related playlist transfer must finish before restoring"));
    }
    let whole = matches!(&request.target, QueuedRestoreTarget::Playlist { .. });
    let ids: HashSet<_> = ids.into_iter().collect();
    // Check authoritative membership across the library, not orphaned pairs.
    // This scan is performed only for an actual Restore request.
    for id in index.collection_order {
        let other: super::CollectionManifest = serde_json::from_slice(&fs::read(paths.collection_manifest(id))?)?;
        other.validate().map_err(io::Error::other)?;
        if other.id != id {
            return Err(io::Error::other("Invalid collection manifest identity"));
        }
        for &member in &other.playlist_order {
            if whole && member == playlist {
                return Err(io::Error::other("The deleted playlist already exists in the library"));
            }
            let loaded = PlaylistStore::new(paths, id, member).load()?;
            if loaded.manifest.entries.iter().any(|entry| ids.contains(&entry.id)) {
                return Err(io::Error::other("A restored item already exists in the library"));
            }
        }
    }
    let write = match &request.target {
        QueuedRestoreTarget::Playlist { name } => {
            let mut restored = request.record.playlist().clone();
            let retained = PlaylistStore::new(paths, request.record.collection, restored.id).load()?;
            if retained.externally_edited || retained.manifest != restored {
                return Err(io::Error::other("The deleted playlist changed on disk"));
            }
            if let Some(name) = name {
                restored.name = name.clone();
            }
            restored.revision = 1;
            for &id in &collection.playlist_order {
                let other = PlaylistStore::new(paths, collection.id, id).load()?;
                if other.manifest.name.eq_ignore_ascii_case(&restored.name) {
                    return Err(io::Error::other(format!(
                        "A playlist named '{}' already exists in collection '{}'",
                        restored.name, collection.name
                    )));
                }
            }
            if paths.playlist_manifest(collection.id, restored.id).try_exists()?
                || paths.playlist_m3u8(collection.id, restored.id).try_exists()?
                || paths.playlist_manifest(collection.id, restored.id).with_extension("pending.json").try_exists()?
            {
                return Err(io::Error::other("Destination playlist files already exist"));
            }
            QueuedRestoreWrite::Playlist { restored }
        }
        QueuedRestoreTarget::Items { playlist, selected } => {
            if !collection.playlist_order.contains(playlist) {
                return Err(io::Error::other("The destination playlist is unavailable"));
            }
            let loaded = PlaylistStore::new(paths, collection.id, *playlist).load()?;
            if loaded.externally_edited {
                return Err(io::Error::other(format!("The destination playlist changed outside {APP_DISPLAY_NAME}")));
            }
            let after = request.record.restore_selected_into(&loaded.manifest, selected)?;
            QueuedRestoreWrite::Items { before: loaded.manifest, after }
        }
    };
    let mut receipt = QueuedRestoreReceipt { request: request.clone(), write, committed: false };
    receipt.validate()?;
    // A cancellation published after this decision may lose the race to
    // the durable write intent. Only the destination owner can reject it.
    if request.cancellation_requested(paths)? {
        reject_queued_restore(paths, request)?;
        return Ok(None);
    }
    write_atomic(&path, &serde_json::to_vec(&receipt)?)?;
    receipt.finish(paths, collection)
}

/// Keep the terminal proof in the source outbox, keyed by operation rather
/// than deletion: a partial restore may leave the same deletion reusable.
fn queued_ack_path(paths: &CollectionPaths, request: &QueuedRestoreRequest) -> PathBuf {
    request.outbox_path(paths).with_file_name(format!("{}.restore-ack", request.operation))
}

fn queued_finished_path(paths: &CollectionPaths, request: &QueuedRestoreRequest) -> PathBuf {
    request.inbox_path(paths).with_extension("restore-finished")
}

fn read_request_marker(path: &std::path::Path, request: &QueuedRestoreRequest) -> io::Result<bool> {
    match fs::read(path) {
        Ok(bytes) => {
            let stored: QueuedRestoreRequest = serde_json::from_slice(&bytes)?;
            if stored != *request {
                return Err(io::Error::other("Conflicting restoration marker"));
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn write_request_marker(path: &std::path::Path, request: &QueuedRestoreRequest) -> io::Result<()> {
    if read_request_marker(path, request)? {
        return sync_directory(path.parent().ok_or_else(|| io::Error::other("Missing transfer directory"))?);
    }
    write_atomic(path, &serde_json::to_vec(request)?)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct QueuedRestoreRejection {
    request: QueuedRestoreRequest,
    cancelled: bool,
}

fn read_queued_rejection(
    paths: &CollectionPaths,
    request: &QueuedRestoreRequest,
) -> io::Result<Option<QueuedRestoreRejection>> {
    match fs::read(request.rejection_path(paths)) {
        Ok(bytes) => {
            let rejection: QueuedRestoreRejection = serde_json::from_slice(&bytes)?;
            rejection.request.validate()?;
            if rejection.request != *request {
                return Err(io::Error::other("Conflicting restoration rejection"));
            }
            Ok(Some(rejection))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Destination owner only. The terminal decision is stored directly in the
/// source outbox, keyed by operation. No destination data may be modified
/// after rejection, and no rejection is allowed after a write intent exists.
pub(crate) fn reject_queued_restore(paths: &CollectionPaths, request: &QueuedRestoreRequest) -> io::Result<bool> {
    request.validate()?;
    let receipt_exists = request.inbox_path(paths).with_extension("restore-receipt").try_exists()?;
    let ack_exists = read_queued_ack(paths, request)?.is_some();
    if read_queued_rejection(paths, request)?.is_some() {
        if receipt_exists || ack_exists {
            return Err(io::Error::other("Restoration has conflicting write and rejection records"));
        }
        return Ok(true);
    }
    if receipt_exists || ack_exists {
        return Ok(false);
    }
    if !read_request_marker(&request.inbox_path(paths), request)? {
        return Ok(false);
    }
    let source = TrashStore::new(paths, request.record.collection);
    if !read_request_marker(&request.outbox_path(paths), request)?
        || source.read(request.record.id, TrashState::Committed)? != request.record
    {
        return Err(io::Error::other("The original deletion or restoration request changed"));
    }
    let rejection =
        QueuedRestoreRejection { request: request.clone(), cancelled: request.cancellation_requested(paths)? };
    write_atomic(&request.rejection_path(paths), &serde_json::to_vec(&rejection)?)?;
    Ok(true)
}

fn read_queued_ack(
    paths: &CollectionPaths,
    request: &QueuedRestoreRequest,
) -> io::Result<Option<QueuedRestoreReceipt>> {
    match fs::read(queued_ack_path(paths, request)) {
        Ok(bytes) => {
            let receipt: QueuedRestoreReceipt = serde_json::from_slice(&bytes)?;
            receipt.validate()?;
            if !receipt.committed || receipt.request != *request {
                return Err(io::Error::other("Invalid source restoration confirmation"));
            }
            Ok(Some(receipt))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn publish_queued_ack(paths: &CollectionPaths, receipt: &QueuedRestoreReceipt) -> io::Result<()> {
    receipt.validate()?;
    if read_queued_rejection(paths, &receipt.request)?.is_some() {
        return Err(io::Error::other("Restoration has conflicting confirmation and rejection records"));
    }
    if !receipt.committed {
        return Err(io::Error::other("Cannot confirm an unfinished restoration"));
    }
    if let Some(existing) = read_queued_ack(paths, &receipt.request)? {
        if existing != *receipt {
            return Err(io::Error::other("Conflicting restoration confirmations"));
        }
        return sync_existing_receipt(&queued_ack_path(paths, &receipt.request));
    }
    write_atomic(&queued_ack_path(paths, &receipt.request), &serde_json::to_vec(receipt)?)
}

fn remove_queued_file(path: &std::path::Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    sync_directory(path.parent().ok_or_else(|| io::Error::other("Missing transfer directory"))?)
}

/// The destination alone removes its inbox files. The source's finished
/// marker is written only after durable Trash cleanup; the retained source
/// acknowledgement permits recovery even if the destination receipt is gone.
pub(crate) fn service_queued_confirmations(paths: &CollectionPaths, collection: CollectionId) -> io::Result<()> {
    let inbox = paths.collection_dir(collection).join("inbox");
    let entries = match fs::read_dir(&inbox) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let entries = entries.collect::<Result<Vec<_>, _>>()?;
    // Cancellation decisions require no playlist writes and can therefore be
    // processed even if the destination currently has unsaved changes.
    for entry in &entries {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "restore-cancel") {
            continue;
        }
        let request: QueuedRestoreRequest = serde_json::from_slice(&fs::read(&path)?)?;
        request.validate()?;
        if request.destination != collection || request.cancel_path(paths) != path {
            return Err(io::Error::other("Invalid restoration cancellation path"));
        }
        if !request.inbox_path(paths).try_exists()? {
            continue;
        }
        reject_queued_restore(paths, &request)?;
    }
    // First deliver durable confirmations. A failed delivery is retried by
    // the existing transfer tick, never by rewriting the restored playlist.
    for entry in &entries {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "restore-receipt") {
            continue;
        }
        let receipt: QueuedRestoreReceipt = serde_json::from_slice(&fs::read(&path)?)?;
        receipt.validate()?;
        if receipt.path(paths) != path || receipt.request.destination != collection {
            return Err(io::Error::other("Invalid destination restoration receipt path"));
        }
        if receipt.committed {
            publish_queued_ack(paths, &receipt)?;
        }
    }
    for entry in entries {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "restore-finished") {
            continue;
        }
        let request: QueuedRestoreRequest = serde_json::from_slice(&fs::read(&path)?)?;
        request.validate()?;
        if request.destination != collection || queued_finished_path(paths, &request) != path {
            return Err(io::Error::other("Invalid completed restoration path"));
        }
        let ack = read_queued_ack(paths, &request)?;
        let rejection = read_queued_rejection(paths, &request)?;
        if ack.is_some() == rejection.is_some() {
            return Err(io::Error::other("Missing or conflicting restoration outcome"));
        }
        let request_path = request.inbox_path(paths);
        let receipt_path = request_path.with_extension("restore-receipt");
        if request_path.try_exists()? {
            let stored: QueuedRestoreRequest = serde_json::from_slice(&fs::read(&request_path)?)?;
            if stored != request {
                return Err(io::Error::other("Conflicting completed restoration request"));
            }
        }
        if receipt_path.try_exists()? {
            let stored: QueuedRestoreReceipt = serde_json::from_slice(&fs::read(&receipt_path)?)?;
            if ack.as_ref() != Some(&stored) {
                return Err(io::Error::other("Conflicting completed restoration receipt"));
            }
        }
        request.cancellation_requested(paths)?;
        remove_queued_file(&request.cancel_path(paths))?;
        remove_queued_file(&request_path)?;
        remove_queued_file(&receipt_path)?;
        remove_queued_file(&path)?;
    }
    Ok(())
}

/// Return only requests which still need a destination decision. Retain the
/// original request and receipt until the source has durably acknowledged it.
fn protect_queued_cache(request: &QueuedRestoreRequest, protection: &mut crate::playlist::HistoryCacheProtection) {
    protection.playlists.insert(request.record.playlist().id);
    if let QueuedRestoreTarget::Items { playlist, .. } = &request.target {
        protection.playlists.insert(*playlist);
    }
}

pub(super) fn protect_cache_request(
    paths: &CollectionPaths,
    collection: CollectionId,
    inbound: bool,
    path: &std::path::Path,
    protection: &mut crate::playlist::HistoryCacheProtection,
) -> io::Result<()> {
    let bytes = fs::read(path)?;
    if inbound && path.extension().is_some_and(|ext| ext == "restore-receipt") {
        let receipt: QueuedRestoreReceipt = serde_json::from_slice(&bytes)?;
        receipt.validate()?;
        if receipt.path(paths) != path || receipt.request.destination != collection {
            return Err(io::Error::other("Invalid restoration receipt path"));
        }
        if !receipt.committed || !read_request_marker(&queued_finished_path(paths, &receipt.request), &receipt.request)?
        {
            protect_queued_cache(&receipt.request, protection);
        }
    } else {
        let request: QueuedRestoreRequest = serde_json::from_slice(&bytes)?;
        request.validate()?;
        let expected = if inbound { request.inbox_path(paths) } else { request.outbox_path(paths) };
        if expected != path || collection != if inbound { request.destination } else { request.record.collection } {
            return Err(io::Error::other("Invalid restoration request path"));
        }
        if !read_request_marker(&queued_finished_path(paths, &request), &request)? {
            protect_queued_cache(&request, protection);
        }
    }
    Ok(())
}

pub(super) fn protect_cross_cache_receipt(
    paths: &CollectionPaths,
    collection: CollectionId,
    path: &std::path::Path,
    protection: &mut crate::playlist::HistoryCacheProtection,
) -> io::Result<()> {
    let bytes = fs::read(path)?;
    if path.extension().is_some_and(|ext| ext == "cross-restore-receipt") {
        let receipt: CrossRestoreReceipt = serde_json::from_slice(&bytes)?;
        receipt.intent.validate()?;
        if receipt.intent.receipt_path(paths) != path || receipt.intent.destination != collection {
            return Err(io::Error::other("Invalid cross restoration receipt path"));
        }
        if receipt.state == CrossRestoreState::Pending {
            protection.playlists.insert(receipt.intent.record.playlist().id);
            protection.playlists.insert(receipt.intent.before.id);
        }
    } else {
        let receipt: CrossPlaylistReceipt = serde_json::from_slice(&bytes)?;
        receipt.intent.validate()?;
        if receipt.intent.receipt_path(paths) != path || receipt.intent.destination != collection {
            return Err(io::Error::other("Invalid cross playlist receipt path"));
        }
        if receipt.state == CrossRestoreState::Pending {
            protection.playlists.insert(receipt.intent.restored.id);
        }
    }
    Ok(())
}

pub(crate) fn pending_queued_requests(
    paths: &CollectionPaths,
    collection: CollectionId,
) -> io::Result<Vec<QueuedRestoreRequest>> {
    let inbox = paths.collection_dir(collection).join("inbox");
    let entries = match fs::read_dir(&inbox) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut pending = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "restore-request") {
            continue;
        }
        let request: QueuedRestoreRequest = match serde_json::from_slice::<QueuedRestoreRequest>(&fs::read(&path)?) {
            Ok(request)
                if request.validate().is_ok()
                    && request.destination == collection
                    && request.inbox_path(paths) == path =>
            {
                request
            }
            _ => {
                log::warn!("Invalid restoration request retained: {}", path.display());
                continue;
            }
        };
        let rejected = read_queued_rejection(paths, &request)?.is_some();
        let acknowledged = read_queued_ack(paths, &request)?.is_some();
        if rejected && acknowledged {
            return Err(io::Error::other("Restoration has conflicting confirmation and rejection records"));
        }
        match fs::read(path.with_extension("restore-receipt")) {
            Ok(bytes) => {
                if rejected {
                    return Err(io::Error::other("Restoration has conflicting write and rejection records"));
                }
                let receipt: QueuedRestoreReceipt = serde_json::from_slice(&bytes)?;
                receipt.validate()?;
                if receipt.request != request {
                    return Err(io::Error::other("Restoration request conflicts with its receipt"));
                }
                if receipt.committed {
                    continue;
                }
                // A live workspace cannot safely reconcile disk writes that
                // might not have reached its slots. Startup recovery does so.
                return Err(io::Error::other("An interrupted restoration requires reopening the collection"));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        if rejected || acknowledged || request.cancellation_requested(paths)? {
            continue;
        }
        pending.push(request);
    }
    pending.sort_by_key(|request| request.operation);
    Ok(pending)
}

pub(super) fn restore_history(
    paths: &CollectionPaths,
    collection: CollectionId,
) -> io::Result<Vec<super::transaction_history::HistoryRow>> {
    use super::transaction_history::{HistoryRow, records, terminal_time};
    let mut rows = Vec::new();
    for path in records(paths, collection, "outbox", &["restore-ack", "restore-rejected"])? {
        let bytes = fs::read(&path)?;
        let request = if path.extension().is_some_and(|ext| ext == "restore-ack") {
            let receipt: QueuedRestoreReceipt = serde_json::from_slice(&bytes)?;
            receipt.validate()?;
            if !receipt.committed || queued_ack_path(paths, &receipt.request) != path {
                continue;
            }
            receipt.request
        } else {
            let rejection: QueuedRestoreRejection = serde_json::from_slice(&bytes)?;
            if rejection.request.rejection_path(paths) != path {
                continue;
            }
            rejection.request
        };
        if request.record.collection != collection {
            continue;
        }
        let status = match queued_restore_outcome(paths, &request)? {
            QueuedRestoreOutcome::Completed { .. } => "Committed",
            QueuedRestoreOutcome::Cancelled => "Cancelled",
            QueuedRestoreOutcome::Rejected => "Rejected",
            QueuedRestoreOutcome::Pending => continue,
        };
        rows.push(HistoryRow {
            terminal_at: terminal_time(&[&path]),
            key: format!("restore-{}", request.operation),
            label: format!("Restore from '{}' to {}", request.record.playlist().name, request.destination),
            status,
        });
    }
    Ok(rows)
}

/// A read-only view of a request and its durable decision, for Recycle Bin.
/// The snapshot is advisory; the owner must still validate actions on click.
pub(crate) struct QueuedRestoreSummary {
    pub request: QueuedRestoreRequest,
    pub status: &'static str,
    pub can_cancel: bool,
}

pub(crate) fn queued_restore_summaries(
    paths: &CollectionPaths,
    collection: CollectionId,
    inbound: bool,
) -> io::Result<Vec<QueuedRestoreSummary>> {
    let directory = paths.collection_dir(collection).join(if inbound { "inbox" } else { "outbox" });
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut rows = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "restore-request") {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let request: QueuedRestoreRequest = serde_json::from_slice(&bytes)?;
        request.validate()?;
        let valid_path = if inbound {
            request.destination == collection && request.inbox_path(paths) == path
        } else {
            request.record.collection == collection && request.outbox_path(paths) == path
        };
        if !valid_path {
            return Err(io::Error::other("Invalid restoration request location"));
        }
        let rejection = read_queued_rejection(paths, &request)?;
        let ack = read_queued_ack(paths, &request)?;
        let receipt = match fs::read(request.inbox_path(paths).with_extension("restore-receipt")) {
            Ok(bytes) => {
                let receipt: QueuedRestoreReceipt = serde_json::from_slice(&bytes)?;
                receipt.validate()?;
                if receipt.request != request {
                    return Err(io::Error::other("Restoration request conflicts with its receipt"));
                }
                Some(receipt)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        if rejection.is_some() && (ack.is_some() || receipt.is_some()) {
            return Err(io::Error::other("Restoration has conflicting confirmation and rejection records"));
        }
        let (status, can_cancel) = if let Some(rejection) = rejection {
            (if rejection.cancelled { "Cancelled - awaiting cleanup" } else { "Rejected - awaiting cleanup" }, false)
        } else if ack.is_some() || receipt.as_ref().is_some_and(|receipt| receipt.committed) {
            ("Restored - awaiting confirmation cleanup", false)
        } else if receipt.is_some() {
            ("Restoration started - reopen the destination if interrupted", false)
        } else if request.cancellation_requested(paths)? {
            ("Cancellation requested - awaiting destination", false)
        } else if !inbound && !request.inbox_path(paths).try_exists()? {
            ("Waiting to deliver restoration request", true)
        } else {
            ("Waiting for destination to restore", true)
        };
        rows.push(QueuedRestoreSummary { request, status, can_cancel });
    }
    rows.sort_by_key(|row| row.request.operation);
    Ok(rows)
}

/// Do not remove a collection while it holds unpublished or incoming Restore
/// requests. Treat even malformed request files as protection references.
pub(crate) fn has_queued_restore_requests(directory: &std::path::Path) -> io::Result<bool> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    for entry in entries {
        if entry?.path().extension().is_some_and(|ext| {
            ext == "restore-request" || ext == "restore-receipt" || ext == "restore-finished" || ext == "restore-cancel"
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The global index lock must be held. A source may have persisted its
/// request without successfully publishing it to the destination inbox.
/// Scan outboxes only when deleting a collection, never in the idle tick.
pub(crate) fn has_outgoing_restore_to(
    paths: &CollectionPaths,
    index: &super::CollectionIndex,
    destination: CollectionId,
) -> io::Result<bool> {
    for &source in &index.collection_order {
        if source == destination {
            continue;
        }
        let outbox = paths.collection_dir(source).join("outbox");
        let entries = match fs::read_dir(&outbox) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "restore-request") {
                continue;
            }
            // Source acknowledgement can remove a completed request without
            // taking the index lock. No new request can be published here.
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let request: QueuedRestoreRequest = serde_json::from_slice(&bytes)?;
            request.validate()?;
            if request.record.collection != source || request.outbox_path(paths) != path {
                return Err(io::Error::other("Invalid source restoration request path"));
            }
            if request.destination == destination {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct QueuedRestoreCompletion {
    pub finished: usize,
    pub cancelled: usize,
    pub rejected: usize,
}

/// Durable inverse of a committed item restoration. Both owner locks are
/// required for publication and recovery. Restore the trash snapshot first,
/// so an interruption can never leave the selected items without a record.
#[derive(Serialize, Deserialize)]
struct RestoreCompensationIntent {
    original: TrashRecord,
    selected: Vec<PlaylistItemId>,
    destination: CollectionId,
    before: PlaylistManifest,
    after: PlaylistManifest,
    #[serde(default)]
    membership: Option<(super::CollectionManifest, super::CollectionManifest)>,
}

impl RestoreCompensationIntent {
    fn validate(&self) -> io::Result<()> {
        self.original.validate()?;
        self.before.validate().map_err(io::Error::other)?;
        self.after.validate().map_err(io::Error::other)?;
        if let Some((before, after)) = &self.membership {
            let TrashContent::Playlist { before: original, .. } = &self.original.content else {
                return Err(io::Error::other("Expected a playlist deletion"));
            };
            before.validate().map_err(io::Error::other)?;
            after.validate().map_err(io::Error::other)?;
            let expected = restore_membership_after(before, self.before.id)?;
            let mut restored = original.clone();
            restored.name = self.before.name.clone();
            restored.revision = self.before.revision;
            // Playback position is not a content edit. The original source
            // record remains unchanged; the plan pins the actual target pair.
            restored.current = self.before.current;
            restored.position = self.before.position;
            if self.destination == self.original.collection
                || before.id != self.destination
                || !before.playlist_order.contains(&self.before.id)
                || expected != *after
                || !self.selected.is_empty()
                || self.before != self.after
                || restored != self.before
            {
                return Err(io::Error::other("Invalid playlist restoration compensation"));
            }
            return Ok(());
        }
        let TrashContent::Items { before, removed } = &self.original.content else {
            return Err(io::Error::other("Expected an item deletion"));
        };
        let ids: HashSet<_> = self.selected.iter().copied().collect();
        if self.destination == self.original.collection
            || ids.is_empty()
            || ids.len() != self.selected.len()
            || !ids.iter().all(|id| removed.contains(id))
            || !ids.iter().all(|id| {
                before
                    .entries
                    .iter()
                    .find(|e| e.id == *id)
                    .is_some_and(|entry| self.before.entries.iter().any(|e| e == entry))
            })
        {
            return Err(io::Error::other("Invalid restoration compensation selection"));
        }
        let mut expected = self.before.clone();
        expected.entries.retain(|entry| !ids.contains(&entry.id));
        if expected.current.is_some_and(|id| ids.contains(&id)) {
            expected.current = None;
            expected.position = None;
        }
        expected.revision =
            expected.revision.checked_add(1).ok_or_else(|| io::Error::other("Playlist revision overflow"))?;
        if expected != self.after {
            return Err(io::Error::other("Invalid restoration compensation manifest"));
        }
        render_m3u(&self.after)?;
        Ok(())
    }

    fn path(paths: &CollectionPaths) -> PathBuf {
        paths.index().with_file_name("restore-compensation.pending.json")
    }

    fn finish(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.validate()?;
        let collection: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(self.destination))?)?;
        if let Some((before, after)) = &self.membership {
            if &collection != before && &collection != after {
                return Err(io::Error::other("The destination collection changed during restoration compensation"));
            }
            let source: super::CollectionManifest =
                serde_json::from_slice(&fs::read(paths.collection_manifest(self.original.collection))?)?;
            let original = self.original.playlist();
            let retained = PlaylistStore::new(paths, self.original.collection, original.id).load()?;
            if source.id != self.original.collection
                || source.playlist_order.contains(&original.id)
                || retained.externally_edited
                || retained.manifest != *original
            {
                return Err(io::Error::other("The original deleted playlist changed"));
            }
            if &collection == before {
                let store = PlaylistStore::new(paths, self.destination, self.before.id);
                store.recover()?;
                let live = store.load()?;
                if live.externally_edited || live.manifest != self.before {
                    return Err(io::Error::other("The restored playlist changed"));
                }
            }
            self.reinstate_trash(paths)?;
            if &collection == before {
                write_atomic(&paths.collection_manifest(self.destination), &serde_json::to_vec_pretty(after)?)?;
            }
            for path in [
                paths.playlist_manifest(self.destination, self.before.id),
                paths.playlist_m3u8(self.destination, self.before.id),
            ] {
                match fs::remove_file(&path) {
                    Ok(()) => (),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                    Err(err) => return Err(err),
                }
                sync_directory(path.parent().ok_or_else(|| io::Error::other("Missing playlist parent"))?)?;
            }
            return self.finish_journal(paths);
        }
        if collection.id != self.destination || !collection.playlist_order.contains(&self.before.id) {
            return Err(io::Error::other("The destination playlist no longer exists"));
        }
        let store = PlaylistStore::new(paths, self.destination, self.before.id);
        store.recover()?;
        let mut live = store.load()?;
        if live.externally_edited || (live.manifest != self.before && live.manifest != self.after) {
            return Err(io::Error::other("The destination playlist changed during restoration compensation"));
        }
        self.reinstate_trash(paths)?;
        if live.manifest != self.after {
            live.manifest = self.after.clone();
            store.save(&mut live)?;
            if live.manifest != self.after {
                return Err(io::Error::other("Unexpected restoration compensation revision"));
            }
        }
        self.finish_journal(paths)
    }

    fn reinstate_trash(&self, paths: &CollectionPaths) -> io::Result<()> {
        let trash = TrashStore::new(paths, self.original.collection);
        trash.ensure_no_cross_restore(self.original.id)?;
        let committed = trash.path(self.original.id, TrashState::Committed);
        if !committed.try_exists()? || trash.read(self.original.id, TrashState::Committed)? != self.original {
            trash.check_cross_restore_reinstatement(&self.original, &self.selected)?;
            create_dir_all_durable(&trash.root)?;
            sync_directory(trash.root.parent().ok_or_else(|| io::Error::other("Missing trash parent"))?)?;
            write_atomic(&committed, &serde_json::to_vec(&self.original)?)?;
        }
        Ok(())
    }

    fn finish_journal(&self, paths: &CollectionPaths) -> io::Result<()> {
        let path = Self::path(paths);
        fs::remove_file(&path)?;
        sync_directory(path.parent().ok_or_else(|| io::Error::other("Missing journal parent"))?)
    }
}

// Preserve the selected playlist unless it is being removed. In that case
// choose the next neighbour, or the preceding one at the end of the list.
fn restore_membership_after(
    before: &super::CollectionManifest,
    playlist: PlaylistId,
) -> io::Result<super::CollectionManifest> {
    let index = before
        .playlist_order
        .iter()
        .position(|id| *id == playlist)
        .ok_or_else(|| io::Error::other("The restored playlist no longer exists"))?;
    if before.playlist_order.len() <= 1 {
        return Err(io::Error::other("It is the last playlist in the destination collection"));
    }
    let mut after = before.clone();
    after.playlist_order.remove(index);
    if before.active_playlist == Some(playlist) {
        after.active_playlist = Some(after.playlist_order[index.min(after.playlist_order.len() - 1)]);
    }
    after.validate().map_err(io::Error::other)?;
    Ok(after)
}

// A change of selected playlist is navigation, not a membership edit.
fn same_restore_membership(a: &super::CollectionManifest, b: &super::CollectionManifest) -> bool {
    let mut expected = b.clone();
    expected.active_playlist = a.active_playlist;
    *a == expected
}

/// Destination-owned half of remote Restore Undo. Unlike the direct
/// compensation journal, this plan never writes to the source collection.
#[derive(Serialize, Deserialize)]
pub(crate) struct RemoteRestoreUndoPlan {
    intent: RestoreCompensationIntent,
    // Exact bytes are needed to distinguish a partially removed orphan pair
    // from a changed playlist when membership removal has already committed.
    whole_pair: Option<(Vec<u8>, Vec<u8>)>,
}

impl RemoteRestoreUndoPlan {
    pub(crate) fn prepare(
        paths: &CollectionPaths,
        request: &super::replay::ReplayRequest,
        collection: &super::CollectionManifest,
        live: &PlaylistManifest,
    ) -> io::Result<Self> {
        let result: crate::playlist::session::CrossRestoreResult = serde_json::from_slice(&request.payload)?;
        let next = result.plan_destination_removal(live)?;
        let (membership, whole_pair) = if next.is_none() {
            let after = restore_membership_after(collection, live.id)?;
            let json = fs::read(paths.playlist_manifest(collection.id, live.id))?;
            let m3u = fs::read(paths.playlist_m3u8(collection.id, live.id))?;
            (Some((collection.clone(), after)), Some((json, m3u)))
        } else {
            (None, None)
        };
        let plan = Self {
            intent: RestoreCompensationIntent {
                original: result.original,
                selected: result.selected,
                destination: collection.id,
                before: live.clone(),
                after: next.unwrap_or_else(|| live.clone()),
                membership,
            },
            whole_pair,
        };
        plan.validate_request(request)?;
        Ok(plan)
    }

    pub(crate) fn validate_request(&self, request: &super::replay::ReplayRequest) -> io::Result<()> {
        use super::replay::ReplayKind;
        self.intent.validate()?;
        let result: crate::playlist::session::CrossRestoreResult = serde_json::from_slice(&request.payload)?;
        let next = result.plan_destination_removal(&self.intent.before)?;
        if request.kind != ReplayKind::Restore
            || request.redo
            || result.original.collection != request.source
            || result.destination != request.destination
            || result.after.id != request.playlist
            || self.intent.original != result.original
            || self.intent.selected != result.selected
            || self.intent.destination != request.destination
            || next.as_ref().unwrap_or(&self.intent.before) != &self.intent.after
            || next.is_none() != self.intent.membership.is_some()
            || next.is_none() != self.whole_pair.is_some()
        {
            return Err(io::Error::other("Invalid Restore Undo destination plan"));
        }
        if let Some((json, _)) = &self.whole_pair {
            if serde_json::from_slice::<PlaylistManifest>(json)? != self.intent.before {
                return Err(io::Error::other("Invalid saved Restore Undo playlist pair"));
            }
        }
        Ok(())
    }

    pub(crate) fn membership(&self) -> Option<&(super::CollectionManifest, super::CollectionManifest)> {
        self.intent.membership.as_ref()
    }

    /// Destination owner only. The caller must reconcile its live workspace
    /// after a successful write, or reopen after an interrupted write.
    /// A matching source ready marker AND the actual restored record are
    /// required before removing any destination reference.
    pub(crate) fn finish_destination(
        &self,
        paths: &CollectionPaths,
        request: &super::replay::ReplayRequest,
    ) -> io::Result<Option<super::storage::LoadedPlaylist>> {
        self.validate_request(request)?;
        if !request.execution_started(paths)?
            || !request.restore_source_ready(paths)?
            || request.destination_outcome(paths)?.is_some()
        {
            return Err(io::Error::other("Restore Undo source preparation is unavailable"));
        }
        let original = &self.intent.original;
        let trash = TrashStore::new(paths, request.source);
        if trash.read(original.id, TrashState::Committed)? != *original {
            return Err(io::Error::other("The prepared Recycle Bin entry changed"));
        }
        let collection: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(request.destination))?)?;
        collection.validate().map_err(io::Error::other)?;
        if collection.id != request.destination {
            return Err(io::Error::other("The destination collection changed"));
        }
        let store = PlaylistStore::new(paths, request.destination, request.playlist);
        if let Some((before, after)) = &self.intent.membership {
            // The retained original pair must still be usable for a later
            // local Restore of the source Recycle Bin entry.
            let source: super::CollectionManifest =
                serde_json::from_slice(&fs::read(paths.collection_manifest(request.source))?)?;
            let retained = PlaylistStore::new(paths, request.source, original.playlist().id).load()?;
            if source.id != request.source
                || source.playlist_order.contains(&original.playlist().id)
                || retained.externally_edited
                || retained.manifest != *original.playlist()
            {
                return Err(io::Error::other("The original deleted playlist changed"));
            }
            let is_before = same_restore_membership(&collection, before);
            let is_after = same_restore_membership(&collection, after);
            if !is_before && !is_after {
                return Err(io::Error::other("The destination collection changed during Restore Undo"));
            }
            let json_path = paths.playlist_manifest(request.destination, request.playlist);
            let m3u_path = paths.playlist_m3u8(request.destination, request.playlist);
            if json_path.with_extension("pending.json").try_exists()? {
                return Err(io::Error::other("The restored playlist has a pending write"));
            }
            let (json, m3u) = self.whole_pair.as_ref().unwrap();
            // Check both files before removing either. Missing files are
            // acceptable only after exact membership removal has committed.
            for (path, expected) in [(&json_path, json), (&m3u_path, m3u)] {
                match fs::read(path) {
                    Ok(bytes) if bytes == *expected => (),
                    Err(err) if err.kind() == io::ErrorKind::NotFound && is_after => (),
                    Ok(_) => return Err(io::Error::other("The restored playlist pair changed")),
                    Err(err) => return Err(err),
                }
            }
            if is_before {
                let live = store.load()?;
                if live.externally_edited || live.manifest != self.intent.before {
                    return Err(io::Error::other("The restored playlist changed"));
                }
                // Selection may have changed since the durable plan was
                // prepared. Derive the replacement from today's membership,
                // while keeping the planned order and exact pair checks.
                let next = restore_membership_after(&collection, request.playlist)?;
                write_atomic(&paths.collection_manifest(request.destination), &serde_json::to_vec_pretty(&next)?)?;
            }
            // Also sync on the recovery path, where a rename may have
            // succeeded before its original directory sync returned.
            sync_directory(&paths.collection_dir(request.destination))?;
            for path in [&json_path, &m3u_path] {
                match fs::remove_file(path) {
                    Ok(()) => (),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                    Err(err) => return Err(err),
                }
            }
            sync_directory(&paths.playlists_dir(request.destination))?;
            return Ok(None);
        }
        // Item compensation may target an active playlist. The owning
        // Library has already checked its actual live cursor and draft.
        if !collection.playlist_order.contains(&request.playlist) {
            return Err(io::Error::other("The destination playlist no longer exists"));
        }
        // Recovery of a partially written pair is performed by collection
        // open. Never overwrite an unknown manifest or replay another edit.
        let mut live = store.load()?;
        if live.externally_edited || (live.manifest != self.intent.before && live.manifest != self.intent.after) {
            return Err(io::Error::other("The destination playlist changed during Restore Undo"));
        }
        if live.manifest != self.intent.after {
            live.manifest = self.intent.after.clone();
            store.save(&mut live)?;
            if live.manifest != self.intent.after {
                return Err(io::Error::other("Unexpected Restore Undo playlist revision"));
            }
        }
        sync_directory(&paths.playlists_dir(request.destination))?;
        Ok(Some(live))
    }
}

fn restore_compensation_lock(paths: &CollectionPaths) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.index().with_file_name("playlist-move.lock"))?;
    file.try_lock().map_err(|err| io::Error::other(format!("Playlist transfer busy: {err}")))?;
    Ok(file)
}

/// The caller must own both collections and reload both libraries after an
/// error once the journal has been published.
#[allow(dead_code)]
pub(crate) fn compensate_item_restore(
    paths: &CollectionPaths,
    original: &TrashRecord,
    selected: &[PlaylistItemId],
    destination: CollectionId,
    before: &PlaylistManifest,
    after: &PlaylistManifest,
) -> io::Result<()> {
    let _guard = restore_compensation_lock(paths)?;
    let path = RestoreCompensationIntent::path(paths);
    super::storage::ensure_global_transfer_idle(paths)?;
    let intent = RestoreCompensationIntent {
        original: original.clone(),
        selected: selected.to_vec(),
        destination,
        before: before.clone(),
        after: after.clone(),
        membership: None,
    };
    intent.validate()?;
    let trash = TrashStore::new(paths, original.collection);
    trash.check_cross_restore_reinstatement(original, selected)?;
    let live = PlaylistStore::new(paths, destination, before.id).load()?;
    if live.externally_edited || live.manifest != *before {
        return Err(io::Error::other("The destination playlist has changed"));
    }
    write_atomic(&path, &serde_json::to_vec(&intent)?)?;
    intent.finish(paths)
}

/// Both collection owner locks must be held. The original source pair remains
/// authoritative; remove the destination pair only after durable membership removal.
#[allow(dead_code)]
pub(crate) fn compensate_playlist_restore(
    paths: &CollectionPaths,
    original: &TrashRecord,
    destination: CollectionId,
    live: &PlaylistManifest,
) -> io::Result<()> {
    let _guard = restore_compensation_lock(paths)?;
    super::storage::ensure_global_transfer_idle(paths)?;
    let before: super::CollectionManifest = serde_json::from_slice(&fs::read(paths.collection_manifest(destination))?)?;
    let after = restore_membership_after(&before, live.id)?;
    let intent = RestoreCompensationIntent {
        original: original.clone(),
        selected: Vec::new(),
        destination,
        before: live.clone(),
        after: live.clone(),
        membership: Some((before, after)),
    };
    intent.validate()?;
    let trash = TrashStore::new(paths, original.collection);
    trash.check_cross_restore_reinstatement(original, &[])?;
    let retained = PlaylistStore::new(paths, original.collection, live.id).load()?;
    let source: super::CollectionManifest =
        serde_json::from_slice(&fs::read(paths.collection_manifest(original.collection))?)?;
    let target = PlaylistStore::new(paths, destination, live.id).load()?;
    if source.id != original.collection
        || source.playlist_order.contains(&live.id)
        || retained.externally_edited
        || retained.manifest != *original.playlist()
        || target.externally_edited
        || target.manifest != *live
    {
        return Err(io::Error::other("The restored or original playlist changed"));
    }
    write_atomic(&RestoreCompensationIntent::path(paths), &serde_json::to_vec(&intent)?)?;
    intent.finish(paths)
}

pub(crate) fn recover_restore_compensation(
    paths: &CollectionPaths,
    collection: CollectionId,
    read_only: bool,
) -> io::Result<()> {
    let _guard = restore_compensation_lock(paths)?;
    super::storage::ensure_global_transfer_recovery_unambiguous(paths)?;
    let path = RestoreCompensationIntent::path(paths);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let intent: RestoreCompensationIntent = serde_json::from_slice(&bytes)?;
    intent.validate()?;
    let other = if collection == intent.original.collection {
        intent.destination
    } else if collection == intent.destination {
        intent.original.collection
    } else {
        return Ok(());
    };
    if read_only {
        return Err(io::Error::other("Restoration compensation requires writable recovery"));
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.collection_dir(other).join("collection.lock"))?;
    lock.try_lock()
        .map_err(|err| io::Error::other(format!("Restoration recovery requires both collections: {err}")))?;
    intent.finish(paths)
}

pub(crate) struct TrashStore {
    paths: CollectionPaths,
    root: PathBuf,
    outbox: PathBuf,
    collection: CollectionId,
}

impl TrashStore {
    pub fn new(paths: &CollectionPaths, collection: CollectionId) -> Self {
        Self {
            paths: paths.clone(),
            root: paths.collection_dir(collection).join("trash-v1"),
            outbox: paths.collection_dir(collection).join("outbox"),
            collection,
        }
    }

    fn path(&self, id: Uuid, state: TrashState) -> PathBuf {
        let suffix = match state {
            TrashState::Prepared => "pending",
            TrashState::Committed => "json",
        };
        self.root.join(format!("{id}.{suffix}"))
    }

    /// Verify that the original deletion can be reinstated without replacing
    /// a changed remainder. This is a read-only preflight, not a reservation.
    pub(crate) fn check_cross_restore_reinstatement(
        &self,
        original: &TrashRecord,
        selected: &[PlaylistItemId],
    ) -> io::Result<()> {
        original.validate()?;
        if original.collection != self.collection {
            return Err(io::Error::other("Trash record belongs to another collection"));
        }
        self.ensure_no_cross_restore(original.id)?;
        if self.path(original.id, TrashState::Prepared).try_exists()?
            || self.restore_path(original.id).try_exists()?
            || self.playlist_restore_path(original.id).try_exists()?
        {
            return Err(io::Error::other("A deletion is still pending"));
        }
        let expected = match &original.content {
            TrashContent::Items { removed, .. } => {
                let ids: HashSet<_> = selected.iter().copied().collect();
                if ids.is_empty() || ids.len() != selected.len() || !selected.iter().all(|id| removed.contains(id)) {
                    return Err(io::Error::other("Invalid restored item selection"));
                }
                original.remaining_after_restore(selected)?
            }
            TrashContent::Playlist { .. } if selected.is_empty() => None,
            _ => return Err(io::Error::other("Invalid whole-playlist restoration")),
        };
        let current = if self.path(original.id, TrashState::Committed).try_exists()? {
            Some(self.read(original.id, TrashState::Committed)?)
        } else {
            None
        };
        if current != expected {
            return Err(io::Error::other("The original Recycle Bin entry has changed"));
        }
        Ok(())
    }

    /// Source owner only. Restore the original deletion after the destination
    /// has claimed the request, without modifying the destination playlist.
    /// A durable ready marker is published only after the record is durable.
    pub(crate) fn reinstate_remote_restore_source(&self, request: &super::replay::ReplayRequest) -> io::Result<()> {
        use super::replay::ReplayKind;
        let result: crate::playlist::session::CrossRestoreResult = serde_json::from_slice(&request.payload)?;
        if request.kind != ReplayKind::Restore
            || request.redo
            || request.source != self.collection
            || result.original.collection != self.collection
            || result.destination != request.destination
            || result.after.id != request.playlist
            || !request.execution_started(&self.paths)?
            || request.destination_outcome(&self.paths)?.is_some()
        {
            return Err(io::Error::other("Invalid Restore Undo source request"));
        }
        let plan = request
            .restore_destination_plan(&self.paths)?
            .ok_or_else(|| io::Error::other("Missing Restore Undo destination plan"))?;
        plan.validate_request(request)?;
        let original = &result.original;
        original.validate()?;
        self.ensure_no_cross_restore(original.id)?;
        if self.path(original.id, TrashState::Prepared).try_exists()?
            || self.restore_path(original.id).try_exists()?
            || self.playlist_restore_path(original.id).try_exists()?
        {
            return Err(io::Error::other("A deletion is still pending"));
        }
        if matches!(&original.content, TrashContent::Playlist { .. }) {
            let collection: super::CollectionManifest =
                serde_json::from_slice(&fs::read(self.paths.collection_manifest(self.collection))?)?;
            let retained = PlaylistStore::new(&self.paths, self.collection, original.playlist().id).load()?;
            if collection.id != self.collection
                || collection.playlist_order.contains(&original.playlist().id)
                || retained.externally_edited
                || retained.manifest != *original.playlist()
            {
                return Err(io::Error::other("The original deleted playlist changed"));
            }
        }
        let path = self.path(original.id, TrashState::Committed);
        let started = request.restore_source_started(&self.paths)?;
        let already_restored =
            started && path.try_exists()? && self.read(original.id, TrashState::Committed)? == *original;
        if !already_restored {
            if request.restore_source_ready(&self.paths)? {
                return Err(io::Error::other("The prepared Recycle Bin entry changed"));
            }
            self.check_cross_restore_reinstatement(original, &result.selected)?;
            request.mark_restore_source_started(&self.paths)?;
            create_dir_all_durable(&self.root)?;
            sync_directory(self.root.parent().ok_or_else(|| io::Error::other("Missing trash parent"))?)?;
            write_atomic(&path, &serde_json::to_vec(original)?)?;
        }
        request.mark_restore_source_ready(&self.paths)
    }

    // Write intent before modifying any live data. Retrying the identical
    // operation is safe; never overwrite a different snapshot with the same ID.
    pub fn prepare(&self, record: &TrashRecord) -> io::Result<()> {
        record.validate()?;
        if record.collection != self.collection {
            return Err(io::Error::other("Trash record belongs to another collection"));
        }
        for state in [TrashState::Committed, TrashState::Prepared] {
            if self.path(record.id, state).try_exists()? {
                if self.read(record.id, state)? == *record {
                    return Ok(());
                }
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Trash record conflicts with existing snapshot",
                ));
            }
        }
        create_dir_all_durable(&self.root)?;
        sync_directory(self.root.parent().ok_or_else(|| io::Error::other("Missing trash parent"))?)?;
        write_atomic(&self.path(record.id, TrashState::Prepared), &serde_json::to_vec(record)?)
    }

    pub fn read(&self, id: Uuid, state: TrashState) -> io::Result<TrashRecord> {
        let record: TrashRecord = serde_json::from_slice(&fs::read(self.path(id, state))?)?;
        record.validate()?;
        if record.id != id || record.collection != self.collection {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Trash record identity mismatch"));
        }
        Ok(record)
    }

    // Only call after the authoritative live deletion is durably committed.
    pub fn commit(&self, id: Uuid) -> io::Result<()> {
        let pending = self.path(id, TrashState::Prepared);
        let committed = self.path(id, TrashState::Committed);
        if committed.try_exists()? {
            let existing = self.read(id, TrashState::Committed)?;
            if pending.try_exists()? {
                if self.read(id, TrashState::Prepared)? != existing {
                    return Err(io::Error::other("Conflicting trash snapshots"));
                }
                fs::remove_file(pending)?;
            }
        } else {
            self.read(id, TrashState::Prepared)?;
            rename_durable(&pending, &committed)?;
        }
        sync_directory(&self.root)
    }

    /// Reconcile only an exact pre-delete or immediate post-delete manifest.
    /// Leave ambiguous intents intact for manual recovery and cache protection.
    pub fn recover_items(&self, manifest: &PlaylistManifest) -> io::Result<()> {
        for (state, record) in self.list()? {
            if state == TrashState::Prepared && record.playlist().id == manifest.id {
                self.recover_item_record(&record, manifest)?;
            }
        }
        Ok(())
    }

    pub fn recover_item_record(&self, record: &TrashRecord, manifest: &PlaylistManifest) -> io::Result<()> {
        let TrashContent::Items { before, removed } = &record.content else { return Ok(()) };
        if before.id != manifest.id || record.collection != self.collection {
            return Err(io::Error::other("Trash recovery identity mismatch"));
        }
        if manifest == before {
            fs::remove_file(self.path(record.id, TrashState::Prepared))?;
            sync_directory(&self.root)?;
            return Ok(());
        }
        if let Some(expected) = &record.expected_after {
            if expected == manifest {
                return self.commit(record.id);
            }
            log::warn!("Ambiguous pending draft deletion {} for playlist {}", record.id, manifest.id);
            return Ok(());
        }
        let mut expected = before.clone();
        expected.entries.retain(|entry| !removed.contains(&entry.id));
        if expected.current.is_some_and(|id| removed.contains(&id)) {
            expected.current = None;
            expected.position = None;
        }
        if let Some(revision) = before.revision.checked_add(1) {
            expected.revision = revision;
            if &expected == manifest {
                return self.commit(record.id);
            }
        }
        log::warn!("Ambiguous pending trash deletion {} for playlist {}", record.id, manifest.id);
        Ok(())
    }

    /// The collection order is authoritative; the playlist pair is retained
    /// until permanent deletion. Never finalize a mismatched snapshot.
    pub fn recover_playlist_record(
        &self,
        record: &TrashRecord,
        present: bool,
        manifest: &PlaylistManifest,
    ) -> io::Result<()> {
        let TrashContent::Playlist { before, .. } = &record.content else {
            return Err(io::Error::other("Not a playlist deletion"));
        };
        if record.collection != self.collection || before != manifest {
            log::warn!("Ambiguous pending playlist deletion {}", record.id);
            return Ok(());
        }
        if present {
            fs::remove_file(self.path(record.id, TrashState::Prepared))?;
            sync_directory(&self.root)
        } else {
            self.commit(record.id)
        }
    }

    fn cross_restore_path(&self, id: Uuid) -> PathBuf {
        self.root.join(format!("{id}.cross-restore"))
    }

    fn cross_playlist_path(&self, id: Uuid) -> PathBuf {
        self.root.join(format!("{id}.cross-playlist"))
    }

    fn queued_restore_path(&self, id: Uuid) -> PathBuf {
        self.outbox.join(format!("{id}.restore-request"))
    }

    pub(crate) fn has_queued_restore(&self, id: Uuid) -> io::Result<bool> {
        self.queued_restore_path(id).try_exists()
    }

    /// Only the source collection owner may enqueue. The global index lock
    /// prevents collection removal during publication. No destination owner
    /// lock is required: the owner will validate and apply the request later.
    pub(crate) fn enqueue_restore(
        &self,
        paths: &CollectionPaths,
        record: &TrashRecord,
        destination: CollectionId,
        target: QueuedRestoreTarget,
    ) -> io::Result<Uuid> {
        self.enqueue_restore_for(paths, record, destination, target, None)
    }

    /// A history replay uses its reserved operation identity, not an existing
    /// unrelated restore of the same deletion.
    pub(crate) fn enqueue_restore_for(
        &self,
        paths: &CollectionPaths,
        record: &TrashRecord,
        destination: CollectionId,
        target: QueuedRestoreTarget,
        attempt: Option<Uuid>,
    ) -> io::Result<Uuid> {
        self.ensure_no_replay_recovery(record.id, None)?;
        if self.read(record.id, TrashState::Committed)? != *record
            || self.path(record.id, TrashState::Prepared).try_exists()?
            || self.restore_path(record.id).try_exists()?
            || self.playlist_restore_path(record.id).try_exists()?
            || self.cross_restore_path(record.id).try_exists()?
            || self.cross_playlist_path(record.id).try_exists()?
        {
            return Err(io::Error::other("This deletion has an unfinished operation"));
        }
        let path = self.queued_restore_path(record.id);
        let request = match fs::read(&path) {
            Ok(bytes) => {
                let existing: QueuedRestoreRequest = serde_json::from_slice(&bytes)?;
                existing.validate()?;
                if existing.record != *record
                    || existing.destination != destination
                    || existing.target != target
                    || existing.history_redo != attempt.is_some()
                    || attempt.is_some_and(|id| existing.operation != id)
                {
                    return Err(io::Error::other("This deletion already has a different restoration request"));
                }
                existing
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let request = QueuedRestoreRequest {
                    version: VERSION,
                    operation: attempt.unwrap_or_else(Uuid::new_v4),
                    record: record.clone(),
                    destination,
                    target,
                    history_redo: attempt.is_some(),
                };
                request.validate()?;
                if request.outbox_path(paths) != path {
                    return Err(io::Error::other("Invalid source restoration request path"));
                }
                create_dir_all_durable(&self.outbox)?;
                sync_directory(&paths.collection_dir(self.collection))?;
                write_atomic(&path, &serde_json::to_vec(&request)?)?;
                request
            }
            Err(err) => return Err(err),
        };
        request.publish(paths)?;
        Ok(request.operation)
    }

    /// Source owner only. The caller holds the global index lock, which also
    /// protects an incompletely published destination against removal.
    pub(crate) fn cancel_queued_restore(
        &self,
        paths: &CollectionPaths,
        index: &super::CollectionIndex,
        operation: Uuid,
    ) -> io::Result<bool> {
        let entries = match fs::read_dir(&self.outbox) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "restore-request") {
                continue;
            }
            let request: QueuedRestoreRequest = serde_json::from_slice(&fs::read(&path)?)?;
            request.validate()?;
            if request.record.collection != self.collection || request.outbox_path(paths) != path {
                return Err(io::Error::other("Invalid source restoration request path"));
            }
            if request.operation != operation {
                continue;
            }
            if !index.collection_order.contains(&self.collection)
                || !index.collection_order.contains(&request.destination)
            {
                return Err(io::Error::other("The source or destination collection is unavailable"));
            }
            return request.request_cancel(paths);
        }
        Ok(false)
    }

    /// Reconcile source-owned requests. Startup may already hold the global
    /// index lock, so only the live transfer poll republishes missing inboxes.
    pub(crate) fn recover_queued_outgoing(
        &self,
        paths: &CollectionPaths,
        republish: bool,
    ) -> io::Result<QueuedRestoreCompletion> {
        self.recover_queued_outgoing_for(paths, republish, None)
    }

    /// While history is reserved, only its own request may change Trash.
    pub(crate) fn recover_queued_outgoing_for(
        &self,
        paths: &CollectionPaths,
        republish: bool,
        reserved: Option<&QueuedRestoreRequest>,
    ) -> io::Result<QueuedRestoreCompletion> {
        let entries = if let Some(request) = reserved {
            vec![request.outbox_path(paths)]
        } else {
            match fs::read_dir(&self.outbox) {
                Ok(entries) => entries.map(|entry| entry.map(|entry| entry.path())).collect::<io::Result<Vec<_>>>()?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(QueuedRestoreCompletion::default()),
                Err(err) => return Err(err),
            }
        };
        let mut completion = QueuedRestoreCompletion::default();
        for path in entries {
            if path.extension().is_none_or(|ext| ext != "restore-request") {
                continue;
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if reserved.is_some() && err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let request: QueuedRestoreRequest = serde_json::from_slice(&bytes)?;
            request.validate()?;
            if request.record.collection != self.collection
                || request.outbox_path(paths) != path
                || reserved.is_some_and(|expected| expected != &request)
            {
                return Err(io::Error::other("Invalid source restoration request identity or path"));
            }
            let rejection = read_queued_rejection(paths, &request)?;
            let ack = read_queued_ack(paths, &request)?;
            if let Some(rejection) = rejection {
                if ack.is_some() || request.inbox_path(paths).with_extension("restore-receipt").try_exists()? {
                    return Err(io::Error::other("Restoration has conflicting write and rejection records"));
                }
                // Rejection never changes Trash. Verify its snapshot before
                // releasing the protection and notifying the destination.
                sync_directory(&self.outbox)?;
                if self.read(request.record.id, TrashState::Committed)? != request.record {
                    return Err(io::Error::other("The original deletion changed during restoration rejection"));
                }
                write_request_marker(&queued_finished_path(paths, &request), &request)?;
                remove_queued_file(&path)?;
                if rejection.cancelled {
                    completion.cancelled += 1;
                } else {
                    completion.rejected += 1;
                }
                continue;
            }
            let ack = if ack.is_some() {
                ack
            } else {
                // Recover a commit whose acknowledgement delivery was interrupted.
                match fs::read(request.inbox_path(paths).with_extension("restore-receipt")) {
                    Ok(bytes) => {
                        let receipt: QueuedRestoreReceipt = serde_json::from_slice(&bytes)?;
                        receipt.validate()?;
                        if receipt.request != request {
                            return Err(io::Error::other("Conflicting restoration receipt"));
                        }
                        if receipt.committed {
                            publish_queued_ack(paths, &receipt)?;
                            Some(receipt)
                        } else {
                            None
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                    Err(err) => return Err(err),
                }
            };
            if ack.is_none() {
                if republish && !request.inbox_path(paths).try_exists()? {
                    let index_path = paths.index();
                    let config = index_path
                        .parent()
                        .and_then(|p| p.parent())
                        .ok_or_else(|| io::Error::other("Missing library root"))?;
                    let lock = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(config.join("collections.lock"))?;
                    lock.lock()?;
                    let index: super::CollectionIndex = serde_json::from_slice(&fs::read(&index_path)?)?;
                    index.validate().map_err(io::Error::other)?;
                    if !index.collection_order.contains(&self.collection)
                        || !index.collection_order.contains(&request.destination)
                    {
                        return Err(io::Error::other("The source or destination collection is unavailable"));
                    }
                    if self.read(request.record.id, TrashState::Committed)? != request.record {
                        return Err(io::Error::other("The original deletion changed before publication"));
                    }
                    request.publish(paths)?;
                }
                continue;
            }
            // The acknowledgement may have just been published by another
            // process. Sync its directory before consuming the Trash record.
            sync_directory(&self.outbox)?;
            let id = request.record.id;
            let committed = self.path(id, TrashState::Committed);
            let current = if committed.try_exists()? { Some(self.read(id, TrashState::Committed)?) } else { None };
            let remaining = match &request.target {
                QueuedRestoreTarget::Playlist { .. } => None,
                QueuedRestoreTarget::Items { selected, .. } => request.record.remaining_after_restore(selected)?,
            };
            if current.as_ref() == Some(&request.record) {
                if let Some(record) = &remaining {
                    write_atomic(&committed, &serde_json::to_vec(record)?)?;
                } else {
                    remove_queued_file(&committed)?;
                }
            } else if current != remaining {
                return Err(io::Error::other("The original deletion changed during restoration"));
            }
            // Even on an idempotent retry, ensure the Trash change is durable
            // before allowing the destination to discard its write intent.
            sync_directory(&self.root)?;
            let marker = queued_finished_path(paths, &request);
            match fs::read(&marker) {
                Ok(bytes) => {
                    let existing: QueuedRestoreRequest = serde_json::from_slice(&bytes)?;
                    if existing != request {
                        return Err(io::Error::other("Conflicting completed restoration marker"));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    write_atomic(&marker, &serde_json::to_vec(&request)?)?;
                }
                Err(err) => return Err(err),
            }
            sync_directory(marker.parent().ok_or_else(|| io::Error::other("Missing destination inbox"))?)?;
            remove_queued_file(&path)?;
            completion.finished += 1;
        }
        Ok(completion)
    }

    pub(crate) fn has_pending_cross_restore(&self) -> io::Result<bool> {
        if has_queued_restore_requests(&self.outbox)? {
            return Ok(true);
        }
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        for entry in entries {
            if matches!(
                entry?.path().extension().and_then(|ext| ext.to_str()),
                Some("cross-restore" | "cross-playlist")
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn ensure_no_replay_recovery(&self, id: Uuid, except: Option<Uuid>) -> io::Result<()> {
        if super::replay::protected_copy_deletions(&self.paths, self.collection, except)?.contains(&id) {
            return Err(io::Error::other("This Recycle Bin record is needed to recover an interrupted Undo or Redo"));
        }
        Ok(())
    }

    fn ensure_no_cross_restore(&self, id: Uuid) -> io::Result<()> {
        if self.cross_restore_path(id).try_exists()?
            || self.cross_playlist_path(id).try_exists()?
            || self.queued_restore_path(id).try_exists()?
        {
            return Err(io::Error::other("This deletion has an unfinished restoration to another collection"));
        }
        Ok(())
    }

    /// Both collection owner locks must be held by the caller. Write the
    /// source intent first, then the destination receipt, then the playlist.
    pub(crate) fn prepare_cross_restore(
        &self,
        paths: &CollectionPaths,
        record: &TrashRecord,
        destination: CollectionId,
        before: &PlaylistManifest,
        after: &PlaylistManifest,
        selected: &[PlaylistItemId],
    ) -> io::Result<()> {
        self.ensure_no_replay_recovery(record.id, None)?;
        self.ensure_no_cross_restore(record.id)?;
        if self.read(record.id, TrashState::Committed)? != *record
            || self.path(record.id, TrashState::Prepared).try_exists()?
            || self.restore_path(record.id).try_exists()?
            || self.playlist_restore_path(record.id).try_exists()?
        {
            return Err(io::Error::other("This deletion has an unfinished operation"));
        }
        let intent = CrossRestoreIntent {
            operation: Uuid::new_v4(),
            record: record.clone(),
            destination,
            selected: selected.to_vec(),
            before: before.clone(),
            after: after.clone(),
        };
        intent.validate()?;
        let receipt_path = intent.receipt_path(paths);
        if receipt_path.try_exists()? {
            return Err(io::Error::other("A destination restoration receipt already exists"));
        }
        let source_path = self.cross_restore_path(record.id);
        let mut source = CrossRestoreSource { intent: intent.clone(), armed: false };
        write_atomic(&source_path, &serde_json::to_vec(&source)?)?;
        let receipt = CrossRestoreReceipt { intent, state: CrossRestoreState::Pending };
        write_atomic(&receipt_path, &serde_json::to_vec(&receipt)?)?;
        source.armed = true;
        write_atomic(&source_path, &serde_json::to_vec(&source)?)
    }

    /// Called under the destination owner lock, before imports or other edits.
    /// A terminal receipt is durable proof, even if the playlist later changes.
    pub(crate) fn recover_cross_incoming(
        paths: &CollectionPaths,
        collection: &super::CollectionManifest,
    ) -> io::Result<()> {
        let directory = paths.collection_dir(collection.id);
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("cross-restore-receipt") {
                continue;
            }
            let mut receipt: CrossRestoreReceipt = serde_json::from_slice(&fs::read(&path)?)?;
            let intent = &receipt.intent;
            intent.validate()?;
            if intent.destination != collection.id || path != intent.receipt_path(paths) {
                return Err(io::Error::other("Invalid destination restoration receipt"));
            }
            let source = Self::new(paths, intent.record.collection);
            let source_path = source.cross_restore_path(intent.record.id);
            if receipt.state == CrossRestoreState::Pending {
                let stored: CrossRestoreSource = serde_json::from_slice(&fs::read(&source_path)?)?;
                if stored.intent != *intent || !collection.playlist_order.contains(&intent.before.id) {
                    return Err(io::Error::other(
                        "Could not reconcile an interrupted restoration from another collection",
                    ));
                }
                let store = PlaylistStore::new(paths, collection.id, intent.before.id);
                store.recover()?;
                let live = store.load()?;
                if live.externally_edited {
                    return Err(io::Error::other("The destination playlist changed during restoration"));
                }
                receipt.state = if stored.armed && live.manifest == intent.after {
                    CrossRestoreState::Committed
                } else if live.manifest == intent.before {
                    CrossRestoreState::Aborted
                } else {
                    return Err(io::Error::other("Could not reconcile the destination playlist after restoration"));
                };
                write_atomic(&path, &serde_json::to_vec(&receipt)?)?;
            }
            // Source finalization removes its journal only after updating Trash.
            // Keep the terminal proof until then; a later destination edit is safe.
            if !source_path.try_exists()? {
                fs::remove_file(&path)?;
                sync_directory(&directory)?;
            }
        }
        Ok(())
    }

    /// Called under the source owner lock. Pending destination receipts remain
    /// protected until the destination owner has reconciled its playlist.
    pub(crate) fn recover_cross_outgoing(&self, paths: &CollectionPaths) -> io::Result<()> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("cross-restore") {
                continue;
            }
            let source: CrossRestoreSource = serde_json::from_slice(&fs::read(&path)?)?;
            let intent = source.intent;
            intent.validate()?;
            let id = intent.record.id;
            if intent.record.collection != self.collection || path != self.cross_restore_path(id) {
                return Err(io::Error::other("Invalid source restoration journal"));
            }
            let state = match fs::read(intent.receipt_path(paths)) {
                Ok(bytes) => {
                    let receipt: CrossRestoreReceipt = serde_json::from_slice(&bytes)?;
                    if receipt.intent != intent {
                        return Err(io::Error::other("Destination restoration receipt conflicts with source journal"));
                    }
                    receipt.state
                }
                // No save was allowed before the source was armed. An armed
                // operation without its destination receipt is ambiguous.
                Err(err) if err.kind() == io::ErrorKind::NotFound && !source.armed => CrossRestoreState::Aborted,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(io::Error::other("The destination restoration receipt is missing"));
                }
                Err(err) => return Err(err),
            };
            if state == CrossRestoreState::Pending {
                continue;
            }
            if state == CrossRestoreState::Committed && !source.armed {
                return Err(io::Error::other("Unexpected destination restoration confirmation"));
            }
            let committed = self.path(id, TrashState::Committed);
            let current = if committed.try_exists()? { Some(self.read(id, TrashState::Committed)?) } else { None };
            let remaining = intent.record.remaining_after_restore(&intent.selected)?;
            if state == CrossRestoreState::Committed {
                if current.as_ref() == Some(&intent.record) {
                    if let Some(record) = &remaining {
                        write_atomic(&committed, &serde_json::to_vec(record)?)?;
                    } else {
                        fs::remove_file(&committed)?;
                    }
                    sync_directory(&self.root)?;
                } else if current != remaining {
                    return Err(io::Error::other("Trash record changed during restoration"));
                }
            } else if current.as_ref() != Some(&intent.record) {
                return Err(io::Error::other("Trash record changed during an interrupted restoration"));
            }
            fs::remove_file(&path)?;
            sync_directory(&self.root)?;
        }
        Ok(())
    }

    /// Prepare a whole-playlist restore under both collection owner locks.
    /// A pending receipt is made durable before the source is armed; only an
    /// armed operation is permitted to create the destination playlist pair.
    pub(crate) fn prepare_cross_playlist(
        &self,
        paths: &CollectionPaths,
        record: &TrashRecord,
        destination: CollectionId,
        restored: &PlaylistManifest,
    ) -> io::Result<()> {
        self.ensure_no_replay_recovery(record.id, None)?;
        self.ensure_no_cross_restore(record.id)?;
        if self.read(record.id, TrashState::Committed)? != *record
            || self.path(record.id, TrashState::Prepared).try_exists()?
            || self.restore_path(record.id).try_exists()?
            || self.playlist_restore_path(record.id).try_exists()?
        {
            return Err(io::Error::other("This deletion has an unfinished operation"));
        }
        let intent = CrossPlaylistIntent {
            operation: Uuid::new_v4(),
            record: record.clone(),
            destination,
            restored: restored.clone(),
        };
        intent.validate()?;
        let receipt_path = intent.receipt_path(paths);
        if receipt_path.try_exists()? {
            return Err(io::Error::other("Destination restoration receipt already exists"));
        }
        let source_path = self.cross_playlist_path(record.id);
        let mut source = CrossPlaylistSource { intent: intent.clone(), armed: false };
        write_atomic(&source_path, &serde_json::to_vec(&source)?)?;
        write_atomic(
            &receipt_path,
            &serde_json::to_vec(&CrossPlaylistReceipt { intent, state: CrossRestoreState::Pending })?,
        )?;
        source.armed = true;
        write_atomic(&source_path, &serde_json::to_vec(&source)?)
    }

    /// Destination recovery runs under its collection lock before the list of
    /// playlist slots is constructed. If the pair exists but membership has
    /// not been recorded, finish the membership write rather than losing it.
    pub(crate) fn recover_cross_playlist_incoming(
        paths: &CollectionPaths,
        collection: &mut super::CollectionManifest,
    ) -> io::Result<()> {
        let directory = paths.collection_dir(collection.id);
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("cross-playlist-receipt") {
                continue;
            }
            let mut receipt: CrossPlaylistReceipt = serde_json::from_slice(&fs::read(&path)?)?;
            let intent = &receipt.intent;
            intent.validate()?;
            if intent.destination != collection.id || path != intent.receipt_path(paths) {
                return Err(io::Error::other("Invalid destination playlist restoration receipt"));
            }
            let source = Self::new(paths, intent.record.collection);
            let source_path = source.cross_playlist_path(intent.record.id);
            if receipt.state == CrossRestoreState::Pending {
                let stored: CrossPlaylistSource = serde_json::from_slice(&fs::read(&source_path)?)?;
                if stored.intent != *intent {
                    return Err(io::Error::other("Conflicting source playlist restoration journal"));
                }
                let playlist = intent.restored.id;
                let present = collection.playlist_order.contains(&playlist);
                let store = PlaylistStore::new(paths, collection.id, playlist);
                store.recover()?;
                let json_exists = paths.playlist_manifest(collection.id, playlist).try_exists()?;
                let m3u_exists = paths.playlist_m3u8(collection.id, playlist).try_exists()?;
                if json_exists != m3u_exists {
                    return Err(io::Error::other("Incomplete restored playlist files"));
                }
                if json_exists {
                    let loaded = store.load()?;
                    if loaded.externally_edited || loaded.manifest != intent.restored || !stored.armed {
                        return Err(io::Error::other("Restored playlist changed during recovery"));
                    }
                    if !present {
                        for &other in &collection.playlist_order {
                            let candidate = PlaylistStore::new(paths, collection.id, other).load()?;
                            if candidate.manifest.name.eq_ignore_ascii_case(&intent.restored.name) {
                                return Err(io::Error::other("Restored playlist name now conflicts"));
                            }
                        }
                        collection.playlist_order.push(playlist);
                        collection.validate().map_err(io::Error::other)?;
                        write_atomic(
                            &paths.collection_manifest(collection.id),
                            &serde_json::to_vec_pretty(collection)?,
                        )?;
                    }
                    receipt.state = CrossRestoreState::Committed;
                } else if !present {
                    receipt.state = CrossRestoreState::Aborted;
                } else {
                    return Err(io::Error::other("Restored playlist is listed but its files are missing"));
                }
                write_atomic(&path, &serde_json::to_vec(&receipt)?)?;
            }
            if !source_path.try_exists()? {
                fs::remove_file(&path)?;
                sync_directory(&directory)?;
            }
        }
        Ok(())
    }

    /// A terminal receipt remains proof even if the destination playlist is
    /// edited after its restoration. Only source cleanup consumes that proof.
    pub(crate) fn recover_cross_playlist_outgoing(&self, paths: &CollectionPaths) -> io::Result<()> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("cross-playlist") {
                continue;
            }
            let source: CrossPlaylistSource = serde_json::from_slice(&fs::read(&path)?)?;
            let intent = &source.intent;
            intent.validate()?;
            if intent.record.collection != self.collection || path != self.cross_playlist_path(intent.record.id) {
                return Err(io::Error::other("Invalid source playlist restoration journal"));
            }
            let state = match fs::read(intent.receipt_path(paths)) {
                Ok(bytes) => {
                    let receipt: CrossPlaylistReceipt = serde_json::from_slice(&bytes)?;
                    if receipt.intent != *intent {
                        return Err(io::Error::other("Conflicting destination playlist receipt"));
                    }
                    receipt.state
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound && !source.armed => CrossRestoreState::Aborted,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(io::Error::other("Destination playlist restoration receipt is missing"));
                }
                Err(err) => return Err(err),
            };
            if state == CrossRestoreState::Pending {
                continue;
            }
            if state == CrossRestoreState::Committed && !source.armed {
                return Err(io::Error::other("Unarmed playlist restoration was committed"));
            }
            let committed = self.path(intent.record.id, TrashState::Committed);
            if state == CrossRestoreState::Committed {
                if committed.try_exists()? {
                    if self.read(intent.record.id, TrashState::Committed)? != intent.record {
                        return Err(io::Error::other("Deleted playlist snapshot changed during restore"));
                    }
                    fs::remove_file(&committed)?;
                    sync_directory(&self.root)?;
                }
            } else if self.read(intent.record.id, TrashState::Committed)? != intent.record {
                return Err(io::Error::other("Deleted playlist snapshot changed during aborted restore"));
            }
            fs::remove_file(&path)?;
            sync_directory(&self.root)?;
        }
        Ok(())
    }

    fn restore_path(&self, id: Uuid) -> PathBuf {
        self.root.join(format!("{id}.restore"))
    }

    pub fn prepare_restore(
        &self,
        record: &TrashRecord,
        before: &PlaylistManifest,
        after: &PlaylistManifest,
    ) -> io::Result<()> {
        let TrashContent::Items { removed, .. } = &record.content else {
            return Err(io::Error::other("Not an item deletion"));
        };
        self.prepare_selected_restore(record, before, after, removed)
    }

    pub fn prepare_selected_restore(
        &self,
        record: &TrashRecord,
        before: &PlaylistManifest,
        after: &PlaylistManifest,
        selected: &[PlaylistItemId],
    ) -> io::Result<()> {
        self.prepare_selected_restore_for_replay(record, before, after, selected, None)
    }

    pub(crate) fn prepare_selected_restore_for_replay(
        &self,
        record: &TrashRecord,
        before: &PlaylistManifest,
        after: &PlaylistManifest,
        selected: &[PlaylistItemId],
        replay: Option<&super::replay::ReplayRequest>,
    ) -> io::Result<()> {
        self.ensure_no_replay_recovery(record.id, replay.map(|request| request.attempt))?;
        self.ensure_no_cross_restore(record.id)?;
        self.validate_item_restore_replay(record, before, selected, replay)?;
        if self.read(record.id, TrashState::Committed)? != *record
            || record.restore_selected_into(before, selected)? != *after
        {
            return Err(io::Error::other("Invalid trash restoration intent"));
        }
        let path = self.restore_path(record.id);
        if path.try_exists()? {
            return Err(io::Error::other("A previous restoration needs recovery"));
        }
        let intent = RestoreIntent::Selected {
            before: before.clone(),
            after: after.clone(),
            record: record.clone(),
            selected: selected.to_vec(),
            replay: replay.cloned(),
        };
        write_atomic(&path, &serde_json::to_vec(&intent)?)
    }

    fn validate_item_restore_replay(
        &self,
        record: &TrashRecord,
        before: &PlaylistManifest,
        selected: &[PlaylistItemId],
        replay: Option<&super::replay::ReplayRequest>,
    ) -> io::Result<()> {
        let Some(request) = replay else { return Ok(()) };
        let (copy, deletion): (super::inbox::ItemCopyResult, Option<Uuid>) = serde_json::from_slice(&request.payload)?;
        let TrashContent::Items { before: deleted, removed } = &record.content else {
            return Err(io::Error::other("Invalid remote item restoration record"));
        };
        if request.kind != super::replay::ReplayKind::ItemCopy
            || !request.redo
            || request.destination != self.collection
            || copy.destination != self.collection
            || record.collection != self.collection
            || request.playlist != before.id
            || copy.playlist != before.id
            || deleted.id != before.id
            || record.is_draft_save()
            || record.restore_origin.is_some()
            || deletion != Some(record.id)
            || selected.is_empty()
            || selected.len() != removed.len()
            || selected.len() != copy.entries.len()
            || copy.entries.iter().map(|(_, entry)| entry.id).collect::<HashSet<_>>().len() != selected.len()
            || !selected.iter().all(|id| removed.contains(id))
            || !copy.entries.iter().all(|(_, entry)| selected.contains(&entry.id) && deleted.entries.contains(entry))
            || !request.execution_started(&self.paths)?
            || super::inbox::read_item_copy_result(&self.paths, self.collection, copy.playlist, copy.request)? != copy
        {
            return Err(io::Error::other("Invalid remote item restoration intent"));
        }
        Ok(())
    }

    pub fn recover_restore(&self, id: Uuid, live: &PlaylistManifest) -> io::Result<()> {
        let path = self.restore_path(id);
        let intent: RestoreIntent = serde_json::from_slice(&fs::read(&path)?)?;
        let committed = self.path(id, TrashState::Committed);
        let current = if committed.try_exists()? { Some(self.read(id, TrashState::Committed)?) } else { None };
        match intent {
            RestoreIntent::Selected { before, after, record, selected, replay } => {
                self.validate_item_restore_replay(&record, &before, &selected, replay.as_ref())?;
                record.validate()?;
                if record.id != id
                    || record.collection != self.collection
                    || record.restore_selected_into(&before, &selected)? != after
                {
                    return Err(io::Error::other("Invalid restoration snapshot"));
                }
                let remaining = record.remaining_after_restore(&selected)?;
                if *live == before && current.as_ref() == Some(&record) {
                    // The playlist save never committed.
                } else if *live == after {
                    if current.as_ref() == Some(&record) {
                        if let Some(remaining) = remaining {
                            write_atomic(&committed, &serde_json::to_vec(&remaining)?)?;
                        } else {
                            fs::remove_file(&committed)?;
                        }
                    } else if current != remaining {
                        return Err(io::Error::other("Trash record changed during restoration"));
                    }
                    sync_directory(&self.root)?;
                    if let Some(request) = &replay {
                        request.persist_outcome(
                            &self.paths,
                            super::replay::ReplayOutcome::Committed(serde_json::to_vec(&None::<Uuid>)?),
                        )?;
                    }
                } else {
                    return Err(io::Error::other("Could not reconcile an interrupted restoration"));
                }
            }
            RestoreIntent::Legacy(before, after) => {
                if let Some(record) = current {
                    if record.restore_items_into(&before)? != after {
                        return Err(io::Error::other("Invalid restoration snapshot"));
                    }
                    if *live == after {
                        fs::remove_file(&committed)?;
                        sync_directory(&self.root)?;
                    } else if *live != before {
                        return Err(io::Error::other("Could not reconcile an interrupted restoration"));
                    }
                } else if *live != after {
                    return Err(io::Error::other("Restoration record is missing"));
                }
            }
        }
        fs::remove_file(path)?;
        sync_directory(&self.root)
    }

    fn playlist_restore_path(&self, id: Uuid) -> PathBuf {
        self.root.join(format!("{id}.playlist-restore"))
    }

    pub fn prepare_playlist_restore(
        &self,
        record: &TrashRecord,
        new_name: Option<String>,
    ) -> io::Result<PlaylistRestoreIntent> {
        self.prepare_playlist_restore_for_replay(record, new_name, None)
    }

    pub(crate) fn prepare_playlist_restore_for_replay(
        &self,
        record: &TrashRecord,
        new_name: Option<String>,
        replay: Option<&super::replay::ReplayRequest>,
    ) -> io::Result<PlaylistRestoreIntent> {
        self.ensure_no_replay_recovery(record.id, replay.map(|request| request.attempt))?;
        self.ensure_no_cross_restore(record.id)?;
        if !matches!(&record.content, TrashContent::Playlist { .. })
            || self.read(record.id, TrashState::Committed)? != *record
        {
            return Err(io::Error::other("Invalid playlist restoration intent"));
        }
        let path = self.playlist_restore_path(record.id);
        if path.try_exists()? {
            return Err(io::Error::other("A previous playlist restoration needs recovery"));
        }
        let intent = PlaylistRestoreIntent { record: record.clone(), new_name, replay: replay.cloned() };
        self.validate_playlist_restore_replay(&intent)?;
        intent.expected_manifest()?;
        write_atomic(&path, &serde_json::to_vec(&intent)?)?;
        Ok(intent)
    }

    fn validate_playlist_restore_replay(&self, intent: &PlaylistRestoreIntent) -> io::Result<()> {
        let Some(request) = &intent.replay else { return Ok(()) };
        let (copy, deletion): (super::inbox::CopyResult, Option<Uuid>) = serde_json::from_slice(&request.payload)?;
        if request.kind != super::replay::ReplayKind::PlaylistCopy
            || !request.redo
            || request.destination != self.collection
            || copy.destination != self.collection
            || request.playlist != intent.record.playlist().id
            || copy.manifest.id != request.playlist
            || deletion != Some(intent.record.id)
            || intent.new_name.is_some()
            || !request.execution_started(&self.paths)?
        {
            return Err(io::Error::other("Invalid remote playlist restoration intent"));
        }
        Ok(())
    }

    pub fn pending_playlist_restores(&self) -> io::Result<Vec<PlaylistRestoreIntent>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut result = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("playlist-restore") {
                continue;
            }
            let intent: PlaylistRestoreIntent = serde_json::from_slice(&fs::read(&path)?)?;
            let record = &intent.record;
            record.validate()?;
            intent.expected_manifest()?;
            if record.collection != self.collection
                || path != self.playlist_restore_path(record.id)
                || !matches!(&record.content, TrashContent::Playlist { .. })
            {
                return Err(io::Error::other("Invalid playlist restoration record"));
            }
            result.push(intent);
        }
        Ok(result)
    }

    /// Membership in the durable collection manifest is the commit boundary.
    pub fn recover_playlist_restore(
        &self,
        intent: &PlaylistRestoreIntent,
        present: bool,
        live: &PlaylistManifest,
    ) -> io::Result<()> {
        let record = &intent.record;
        let expected = if present { intent.expected_manifest()? } else { record.playlist().clone() };
        if record.collection != self.collection
            || expected != *live
            || !matches!(&record.content, TrashContent::Playlist { .. })
        {
            return Err(io::Error::other("Could not reconcile an interrupted playlist restoration"));
        }
        let path = self.playlist_restore_path(record.id);
        let stored: PlaylistRestoreIntent = serde_json::from_slice(&fs::read(&path)?)?;
        if stored != *intent {
            return Err(io::Error::other("Playlist restoration intent changed"));
        }
        self.validate_playlist_restore_replay(intent)?;
        let committed = self.path(record.id, TrashState::Committed);
        if committed.try_exists()? {
            if self.read(record.id, TrashState::Committed)? != *record {
                return Err(io::Error::other("Playlist restoration snapshot changed"));
            }
            if present {
                fs::remove_file(&committed)?;
                sync_directory(&self.root)?;
            }
        } else if !present {
            return Err(io::Error::other("Playlist restoration record is missing"));
        }
        if present {
            if let Some(request) = &intent.replay {
                // Membership and trash cleanup are durable before the result.
                // Retain this journal until the result itself is durable.
                sync_directory(&self.paths.collection_dir(self.collection))?;
                sync_directory(&self.root)?;
                request.persist_outcome(
                    &self.paths,
                    super::replay::ReplayOutcome::Committed(serde_json::to_vec(&None::<Uuid>)?),
                )?;
            }
        }
        fs::remove_file(path)?;
        sync_directory(&self.root)
    }

    pub fn pending_restores(&self) -> io::Result<Vec<(Uuid, PlaylistId)>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut result = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("restore") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| Uuid::parse_str(stem).ok())
                .ok_or_else(|| io::Error::other("Invalid restoration filename"))?;
            let intent: RestoreIntent = serde_json::from_slice(&fs::read(path)?)?;
            let before = match intent {
                RestoreIntent::Selected { before, .. } | RestoreIntent::Legacy(before, _) => before,
            };
            result.push((id, before.id));
        }
        Ok(result)
    }

    /// Purge only a committed record with no outstanding transaction.
    /// Media, manifests and cache packs are deliberately untouched.
    pub fn purge(&self, id: Uuid) -> io::Result<()> {
        self.purge_selected(id, None).map(|_| ())
    }

    /// None means an entire deletion; a subset is valid only for media items.
    pub fn purge_selected(&self, id: Uuid, selected: Option<&[PlaylistItemId]>) -> io::Result<usize> {
        self.ensure_no_replay_recovery(id, None)?;
        self.ensure_no_cross_restore(id)?;
        let record = self.read(id, TrashState::Committed)?;
        if self.path(id, TrashState::Prepared).try_exists()?
            || self.restore_path(id).try_exists()?
            || self.playlist_restore_path(id).try_exists()?
        {
            return Err(io::Error::other("This deletion needs recovery before it can be permanently removed"));
        }
        let path = self.path(id, TrashState::Committed);
        let count = match (&record.content, selected) {
            (TrashContent::Playlist { .. }, None) => 1,
            (TrashContent::Items { removed, .. }, None) => removed.len(),
            (TrashContent::Items { removed, .. }, Some(ids)) => {
                let distinct: HashSet<_> = ids.iter().copied().collect();
                if ids.is_empty() || distinct.len() != ids.len() || !ids.iter().all(|id| removed.contains(id)) {
                    return Err(io::Error::other("The selected deleted items are no longer available"));
                }
                if let Some(remaining) = record.remaining_after_restore(ids)? {
                    write_atomic(&path, &serde_json::to_vec(&remaining)?)?;
                    return Ok(ids.len());
                }
                ids.len()
            }
            _ => return Err(io::Error::other("A deleted playlist must be removed as a whole")),
        };
        fs::remove_file(path)?;
        sync_directory(&self.root)?;
        Ok(count)
    }

    pub fn expired_ids(&self, now: u64, days: u32) -> io::Result<Vec<Uuid>> {
        if days == 0 {
            return Ok(Vec::new());
        }
        let age = u64::from(days) * 86_400;
        let protected = super::replay::protected_copy_deletions(&self.paths, self.collection, None)?;
        let mut ids = Vec::new();
        for (state, record) in self.list()? {
            if state == TrashState::Committed
                && !protected.contains(&record.id)
                && now.checked_sub(record.deleted_at_unix_secs).is_some_and(|elapsed| elapsed >= age)
                && !self.path(record.id, TrashState::Prepared).try_exists()?
                && !self.restore_path(record.id).try_exists()?
                && !self.playlist_restore_path(record.id).try_exists()?
                && !self.cross_restore_path(record.id).try_exists()?
                && !self.cross_playlist_path(record.id).try_exists()?
                && !self.queued_restore_path(record.id).try_exists()?
            {
                ids.push(record.id);
            }
        }
        Ok(ids)
    }

    // Include pending intents for recovery and cache protection. Malformed
    // records are errors, never silently ignored by a future compactor.
    pub fn list(&self) -> io::Result<Vec<(TrashState, TrashRecord)>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut records = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let state = match path.extension().and_then(|ext| ext.to_str()) {
                Some("pending") => TrashState::Prepared,
                Some("json") => TrashState::Committed,
                _ => continue,
            };
            if !entry.file_type()?.is_file() {
                return Err(io::Error::other("Invalid trash record file"));
            }
            let id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| Uuid::parse_str(stem).ok())
                .ok_or_else(|| io::Error::other("Invalid trash record filename"))?;
            records.push((state, self.read(id, state)?));
        }
        records.sort_by_key(|(_, record)| (record.deleted_at_unix_secs, record.id));
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MediaSource;
    use crate::playlist::collections::{PlaylistEntry, ThumbnailSelection};

    #[test]
    fn trash_item_compensation_recovers_write_boundaries() {
        for boundary in 0..4 {
            let root = std::env::temp_dir().join(format!("mav-restore-compensation-{}", Uuid::new_v4()));
            let paths = CollectionPaths::new(&root);
            let source = CollectionId::new();
            let mut destination = super::super::CollectionManifest::new("Destination".into());
            let mut original = PlaylistManifest::new("Deleted items".into());
            for name in ["a.mp4", "b.mp4"] {
                original.entries.push(PlaylistEntry::new(MediaSource::File(root.join(name))));
            }
            let removed: Vec<_> = original.entries.iter().map(|entry| entry.id).collect();
            let selected = vec![removed[0]];
            let record = TrashRecord::new(source, TrashContent::Items { before: original, removed }).unwrap();
            let trash = TrashStore::new(&paths, source);
            let remaining = record.remaining_after_restore(&selected).unwrap().unwrap();
            trash.prepare(&remaining).unwrap();
            trash.commit(remaining.id).unwrap();
            let mut target = PlaylistManifest::new("Target".into());
            target.entries.push(PlaylistEntry::new(MediaSource::File(root.join("keep.mp4"))));
            target.current = Some(target.entries[0].id);
            target.position = Some(3.0);
            target.entries.push(record.playlist().entries[0].clone());
            destination.playlist_order.push(target.id);
            destination.active_playlist = Some(target.id);
            let store = PlaylistStore::new(&paths, destination.id, target.id);
            let mut loaded = store.create(target).unwrap();
            write_atomic(&paths.collection_manifest(destination.id), &serde_json::to_vec(&destination).unwrap())
                .unwrap();
            let before = loaded.manifest.clone();
            let mut after = before.clone();
            after.entries.pop();
            after.revision += 1;
            let intent = RestoreCompensationIntent {
                original: record.clone(),
                selected,
                destination: destination.id,
                before,
                after: after.clone(),
                membership: None,
            };
            intent.validate().unwrap();
            let journal = RestoreCompensationIntent::path(&paths);
            write_atomic(&journal, &serde_json::to_vec(&intent).unwrap()).unwrap();
            if boundary >= 1 {
                intent.reinstate_trash(&paths).unwrap();
            }
            if boundary == 2 {
                loaded.manifest = after.clone();
                store.save(&mut loaded).unwrap();
            }
            if boundary == 3 {
                loaded.manifest.name = "Changed after preparation".into();
                store.save(&mut loaded).unwrap();
                assert!(recover_restore_compensation(&paths, source, false).is_err());
                assert!(journal.exists());
                assert_eq!(store.load().unwrap().manifest, loaded.manifest);
                assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), record);
            } else {
                assert!(recover_restore_compensation(&paths, source, true).is_err());
                assert!(journal.exists());
                recover_restore_compensation(&paths, source, false).unwrap();
                recover_restore_compensation(&paths, destination.id, false).unwrap();
                assert!(!journal.exists());
                assert_eq!(store.load().unwrap().manifest, after);
                assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), record);
                let live: super::super::CollectionManifest =
                    serde_json::from_slice(&fs::read(paths.collection_manifest(destination.id)).unwrap()).unwrap();
                assert_eq!(live, destination);
            }
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn trash_playlist_compensation_recovers_write_boundaries() {
        for boundary in 0..7 {
            let root = std::env::temp_dir().join(format!("mav-playlist-compensation-{}", Uuid::new_v4()));
            let paths = CollectionPaths::new(&root);
            let source = super::super::CollectionManifest::new("Source".into());
            let mut destination = super::super::CollectionManifest::new("Destination".into());
            let mut original = PlaylistManifest::new("Deleted playlist".into());
            let media = root.join("video.mp4");
            fs::create_dir_all(&root).unwrap();
            fs::write(&media, b"original media").unwrap();
            original.entries.push(PlaylistEntry::new(MediaSource::File(media.clone())));
            let id = original.id;
            let original = PlaylistStore::new(&paths, source.id, id).create(original).unwrap().manifest;
            write_atomic(&paths.collection_manifest(source.id), &serde_json::to_vec(&source).unwrap()).unwrap();
            let record =
                TrashRecord::new(source.id, TrashContent::Playlist { before: original.clone(), original_index: 0 })
                    .unwrap();
            let trash = TrashStore::new(&paths, source.id);
            let keep = PlaylistManifest::new("Keep".into());
            let keep_id = keep.id;
            let keep = PlaylistStore::new(&paths, destination.id, keep_id).create(keep).unwrap().manifest;
            let mut restored = original.clone();
            restored.name = "Restored playlist".into();
            let target = PlaylistStore::new(&paths, destination.id, id);
            let mut live = target.create(restored).unwrap();
            destination.playlist_order = vec![id, keep_id];
            destination.active_playlist = Some(id);
            write_atomic(&paths.collection_manifest(destination.id), &serde_json::to_vec(&destination).unwrap())
                .unwrap();
            let after = restore_membership_after(&destination, id).unwrap();
            let intent = RestoreCompensationIntent {
                original: record.clone(),
                selected: Vec::new(),
                destination: destination.id,
                before: live.manifest.clone(),
                after: live.manifest.clone(),
                membership: Some((destination.clone(), after.clone())),
            };
            intent.validate().unwrap();
            let journal = RestoreCompensationIntent::path(&paths);
            write_atomic(&journal, &serde_json::to_vec(&intent).unwrap()).unwrap();
            let json = paths.playlist_manifest(destination.id, id);
            let m3u = paths.playlist_m3u8(destination.id, id);
            if (1..=4).contains(&boundary) {
                intent.reinstate_trash(&paths).unwrap();
            }
            if (2..=4).contains(&boundary) {
                write_atomic(&paths.collection_manifest(destination.id), &serde_json::to_vec(&after).unwrap()).unwrap();
            }
            if boundary >= 3 && boundary <= 4 {
                fs::remove_file(&json).unwrap();
            }
            if boundary == 4 {
                fs::remove_file(&m3u).unwrap();
            }
            if boundary == 5 {
                live.manifest.name = "Edited after preparation".into();
                target.save(&mut live).unwrap();
            }
            if boundary == 6 {
                destination.active_playlist = Some(keep_id);
                write_atomic(&paths.collection_manifest(destination.id), &serde_json::to_vec(&destination).unwrap())
                    .unwrap();
            }
            let owner = if boundary % 2 == 0 { source.id } else { destination.id };
            assert!(recover_restore_compensation(&paths, owner, true).is_err());
            assert!(journal.exists());
            if boundary >= 5 {
                assert!(recover_restore_compensation(&paths, owner, false).is_err());
                assert!(journal.exists());
                assert_eq!(target.load().unwrap().manifest, live.manifest);
                assert!(!trash.path(record.id, TrashState::Committed).exists());
            } else {
                recover_restore_compensation(&paths, owner, false).unwrap();
                recover_restore_compensation(&paths, source.id, false).unwrap();
                recover_restore_compensation(&paths, destination.id, false).unwrap();
                assert!(!journal.exists());
                assert!(!json.exists());
                assert!(!m3u.exists());
                assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), record);
                destination = after;
                assert_eq!(destination.active_playlist, Some(keep_id));
            }
            let actual: super::super::CollectionManifest =
                serde_json::from_slice(&fs::read(paths.collection_manifest(destination.id)).unwrap()).unwrap();
            assert_eq!(actual, destination);
            assert_eq!(PlaylistStore::new(&paths, destination.id, keep_id).load().unwrap().manifest, keep);
            assert_eq!(PlaylistStore::new(&paths, source.id, id).load().unwrap().manifest, original);
            assert_eq!(fs::read(media).unwrap(), b"original media");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn trash_purge_selected_preserves_other_items_and_media() {
        let root = std::env::temp_dir().join(format!("mav-trash-purge-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let paths = CollectionPaths::new(&root);
        let collection = CollectionId::new();
        let mut original = PlaylistManifest::new("Videos".into());
        for name in ["a.mp4", "b.mp4"] {
            let path = root.join(name);
            fs::write(&path, b"media").unwrap();
            original.entries.push(PlaylistEntry::new(MediaSource::File(path)));
        }
        let a = original.entries[0].id;
        let b = original.entries[1].id;
        let record =
            TrashRecord::new(collection, TrashContent::Items { before: original.clone(), removed: vec![a, b] })
                .unwrap();
        let store = TrashStore::new(&paths, collection);
        store.prepare(&record).unwrap();
        assert!(store.purge_selected(record.id, Some(&[a])).is_err());
        store.commit(record.id).unwrap();
        assert!(store.purge_selected(record.id, Some(&[])).is_err());
        assert!(store.purge_selected(record.id, Some(&[a, a])).is_err());
        assert_eq!(store.read(record.id, TrashState::Committed).unwrap(), record);
        assert_eq!(store.purge_selected(record.id, Some(&[a])).unwrap(), 1);
        assert_eq!(store.read(record.id, TrashState::Committed).unwrap().protected_items(), vec![(original.id, b)]);
        assert!(store.purge_selected(record.id, Some(&[a])).is_err());
        assert_eq!(store.purge_selected(record.id, Some(&[b])).unwrap(), 1);
        assert!(store.list().unwrap().is_empty());
        assert_eq!(fs::read(root.join("a.mp4")).unwrap(), b"media");
        assert_eq!(fs::read(root.join("b.mp4")).unwrap(), b"media");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_item_rejection_recovers_without_changing_trash() {
        let root = std::env::temp_dir().join(format!("mav-queued-item-rejection-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        let mut original = PlaylistManifest::new("Deleted items".into());
        original.entries.push(PlaylistEntry::new(MediaSource::File(root.join("a.mp4"))));
        original.entries.push(PlaylistEntry::new(MediaSource::File(root.join("b.mp4"))));
        let removed: Vec<_> = original.entries.iter().map(|entry| entry.id).collect();
        let selected = vec![removed[0]];
        let record = TrashRecord::new(source, TrashContent::Items { before: original, removed }).unwrap();
        let trash = TrashStore::new(&paths, source);
        trash.prepare(&record).unwrap();
        trash.commit(record.id).unwrap();
        let target = PlaylistManifest::new("Target".into());
        let store = PlaylistStore::new(&paths, destination, target.id);
        let before = store.create(target).unwrap().manifest;
        trash
            .enqueue_restore(&paths, &record, destination, QueuedRestoreTarget::Items { playlist: before.id, selected })
            .unwrap();
        let request: QueuedRestoreRequest =
            serde_json::from_slice(&fs::read(trash.queued_restore_path(record.id)).unwrap()).unwrap();
        assert_eq!(queued_restore_outcome(&paths, &request).unwrap(), QueuedRestoreOutcome::Pending);
        assert!(request.request_cancel(&paths).unwrap());
        // Only a matching source request may be rejected.
        let mut other = request.clone();
        other.operation = Uuid::new_v4();
        write_atomic(&request.cancel_path(&paths), &serde_json::to_vec(&other).unwrap()).unwrap();
        assert!(reject_queued_restore(&paths, &request).is_err());
        assert!(read_queued_rejection(&paths, &request).unwrap().is_none());
        write_atomic(&request.cancel_path(&paths), &serde_json::to_vec(&request).unwrap()).unwrap();
        service_queued_confirmations(&paths, destination).unwrap();
        let rejection = read_queued_rejection(&paths, &request).unwrap().unwrap();
        assert!(rejection.cancelled);
        assert_eq!(queued_restore_outcome(&paths, &request).unwrap(), QueuedRestoreOutcome::Pending);
        assert!(trash.purge(record.id).is_err());
        assert!(trash.purge_selected(record.id, Some(&[record.playlist().entries[0].id])).is_err());
        assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), record);
        assert_eq!(store.load().unwrap().manifest, before);
        // Simulate a crash after the source published its terminal marker but
        // before it removed the active request. The destination may already
        // have cleaned up; the durable source rejection must still suffice.
        write_request_marker(&queued_finished_path(&paths, &request), &request).unwrap();
        service_queued_confirmations(&paths, destination).unwrap();
        assert!(!request.inbox_path(&paths).exists());
        assert_eq!(
            trash.recover_queued_outgoing(&paths, false).unwrap(),
            QueuedRestoreCompletion { cancelled: 1, ..Default::default() }
        );
        assert_eq!(trash.recover_queued_outgoing(&paths, true).unwrap(), QueuedRestoreCompletion::default());
        service_queued_confirmations(&paths, destination).unwrap();
        assert!(!trash.has_queued_restore(record.id).unwrap());
        assert!(!has_queued_restore_requests(&paths.collection_dir(destination).join("inbox")).unwrap());
        assert_eq!(read_queued_rejection(&paths, &request).unwrap(), Some(rejection));
        assert_eq!(queued_restore_outcome(&paths, &request).unwrap(), QueuedRestoreOutcome::Cancelled);
        assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), record);
        assert_eq!(store.load().unwrap().manifest, before);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_reserved_restore_redo_only_confirms_its_own_request() {
        let root = std::env::temp_dir().join(format!("mav-reserved-restore-redo-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        let trash = TrashStore::new(&paths, source);
        let target = PlaylistManifest::new("Target".into());
        let mut requests = Vec::new();
        for (history_redo, name) in [(true, "redo.mp4"), (false, "ordinary.mp4")] {
            let mut original = PlaylistManifest::new(name.into());
            original.entries.push(PlaylistEntry::new(MediaSource::File(root.join(name))));
            let selected = vec![original.entries[0].id];
            let record =
                TrashRecord::new(source, TrashContent::Items { before: original, removed: selected.clone() }).unwrap();
            trash.prepare(&record).unwrap();
            trash.commit(record.id).unwrap();
            let kind = QueuedRestoreTarget::Items { playlist: target.id, selected };
            let attempt = history_redo.then(Uuid::new_v4);
            let operation = trash.enqueue_restore_for(&paths, &record, destination, kind, attempt).unwrap();
            let bytes = fs::read(trash.queued_restore_path(record.id)).unwrap();
            let request: QueuedRestoreRequest = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(request.operation, operation);
            assert_eq!(request.history_redo, history_redo);
            // Legacy ordinary requests have no new field and retain their
            // original byte representation for publication retries.
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json.get("history_redo").is_some(), history_redo);
            assert_eq!(serde_json::to_vec(&request).unwrap(), bytes);
            assert!(reject_queued_restore(&paths, &request).unwrap());
            requests.push(request);
        }
        assert_eq!(
            trash.recover_queued_outgoing_for(&paths, false, Some(&requests[0])).unwrap(),
            QueuedRestoreCompletion { rejected: 1, ..Default::default() }
        );
        assert_eq!(queued_restore_outcome(&paths, &requests[0]).unwrap(), QueuedRestoreOutcome::Rejected);
        assert_eq!(queued_restore_outcome(&paths, &requests[1]).unwrap(), QueuedRestoreOutcome::Pending);
        assert!(trash.has_queued_restore(requests[1].record.id).unwrap());
        for request in &requests {
            assert_eq!(trash.read(request.record.id, TrashState::Committed).unwrap(), request.record);
        }
        assert_eq!(
            trash.recover_queued_outgoing(&paths, false).unwrap(),
            QueuedRestoreCompletion { rejected: 1, ..Default::default() }
        );
        assert_eq!(queued_restore_outcome(&paths, &requests[1]).unwrap(), QueuedRestoreOutcome::Rejected);
        service_queued_confirmations(&paths, destination).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_confirmation_recovers_partial_source_cleanup() {
        let root = std::env::temp_dir().join(format!("mav-queued-source-recovery-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let source = CollectionId::new();
        let destination = CollectionId::new();
        let mut original = PlaylistManifest::new("Deleted items".into());
        original.entries.push(PlaylistEntry::new(MediaSource::File(root.join("a.mp4"))));
        original.entries.push(PlaylistEntry::new(MediaSource::File(root.join("b.mp4"))));
        let removed: Vec<_> = original.entries.iter().map(|entry| entry.id).collect();
        let selected = vec![removed[0]];
        let record = TrashRecord::new(source, TrashContent::Items { before: original, removed }).unwrap();
        let trash = TrashStore::new(&paths, source);
        trash.prepare(&record).unwrap();
        trash.commit(record.id).unwrap();
        let target = PlaylistManifest::new("Target".into());
        let store = PlaylistStore::new(&paths, destination, target.id);
        let mut loaded = store.create(target).unwrap();
        let before = loaded.manifest.clone();
        let after = record.restore_selected_into(&before, &selected).unwrap();
        trash
            .enqueue_restore(
                &paths,
                &record,
                destination,
                QueuedRestoreTarget::Items { playlist: before.id, selected: selected.clone() },
            )
            .unwrap();
        let request: QueuedRestoreRequest =
            serde_json::from_slice(&fs::read(trash.queued_restore_path(record.id)).unwrap()).unwrap();
        let mut receipt = QueuedRestoreReceipt {
            request: request.clone(),
            write: QueuedRestoreWrite::Items { before, after: after.clone() },
            committed: false,
        };
        write_atomic(&receipt.path(&paths), &serde_json::to_vec(&receipt).unwrap()).unwrap();
        service_queued_confirmations(&paths, destination).unwrap();
        assert_eq!(trash.recover_queued_outgoing(&paths, false).unwrap(), QueuedRestoreCompletion::default());
        assert!(read_queued_ack(&paths, &request).unwrap().is_none());
        assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), record);
        loaded.manifest = after;
        store.save(&mut loaded).unwrap();
        receipt.committed = true;
        write_atomic(&receipt.path(&paths), &serde_json::to_vec(&receipt).unwrap()).unwrap();
        service_queued_confirmations(&paths, destination).unwrap();
        assert_eq!(read_queued_ack(&paths, &request).unwrap(), Some(receipt.clone()));
        assert_eq!(queued_restore_outcome(&paths, &request).unwrap(), QueuedRestoreOutcome::Pending);
        let remaining = record.remaining_after_restore(&selected).unwrap().unwrap();
        // Simulate interruption after the partial Trash update and again
        // after the destination has removed its inbox files.
        write_atomic(&trash.path(record.id, TrashState::Committed), &serde_json::to_vec(&remaining).unwrap()).unwrap();
        write_atomic(&queued_finished_path(&paths, &request), &serde_json::to_vec(&request).unwrap()).unwrap();
        service_queued_confirmations(&paths, destination).unwrap();
        assert!(!receipt.path(&paths).exists());
        assert!(!request.inbox_path(&paths).exists());
        assert!(trash.has_queued_restore(record.id).unwrap());
        assert_eq!(
            trash.recover_queued_outgoing(&paths, false).unwrap(),
            QueuedRestoreCompletion { finished: 1, ..Default::default() }
        );
        assert_eq!(trash.recover_queued_outgoing(&paths, false).unwrap(), QueuedRestoreCompletion::default());
        service_queued_confirmations(&paths, destination).unwrap();
        assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), remaining);
        assert!(!trash.has_queued_restore(record.id).unwrap());
        assert!(!has_queued_restore_requests(&paths.collection_dir(destination).join("inbox")).unwrap());
        assert!(!trash.has_pending_cross_restore().unwrap());
        assert_eq!(read_queued_ack(&paths, &request).unwrap(), Some(receipt.clone()));
        let QueuedRestoreWrite::Items { before, after } = receipt.write else { panic!("Expected item receipt") };
        let expected = QueuedRestoreOutcome::Completed { before: Some(before), after };
        assert_eq!(queued_restore_outcome(&paths, &request).unwrap(), expected);
        let TrashContent::Items { removed, .. } = &remaining.content else { panic!("Expected remaining items") };
        let next = trash
            .enqueue_restore(
                &paths,
                &remaining,
                destination,
                QueuedRestoreTarget::Items { playlist: loaded.manifest.id, selected: removed.clone() },
            )
            .unwrap();
        assert_ne!(next, request.operation);
        assert_eq!(queued_restore_outcome(&paths, &request).unwrap(), expected);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_destination_recovers_playlist_pair_before_membership() {
        let root = std::env::temp_dir().join(format!("mav-queued-playlist-recovery-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let source = CollectionId::new();
        let mut destination = super::super::CollectionManifest::new("Destination".into());
        let target = PlaylistManifest::new("Existing".into());
        destination.playlist_order.push(target.id);
        destination.active_playlist = Some(target.id);
        PlaylistStore::new(&paths, destination.id, target.id).create(target).unwrap();
        write_atomic(&paths.collection_manifest(destination.id), &serde_json::to_vec_pretty(&destination).unwrap())
            .unwrap();
        let original = PlaylistManifest::new("Deleted".into());
        let original = PlaylistStore::new(&paths, source, original.id).create(original).unwrap().manifest;
        let record =
            TrashRecord::new(source, TrashContent::Playlist { before: original.clone(), original_index: 0 }).unwrap();
        let trash = TrashStore::new(&paths, source);
        trash.prepare(&record).unwrap();
        trash.commit(record.id).unwrap();
        trash.enqueue_restore(&paths, &record, destination.id, QueuedRestoreTarget::Playlist { name: None }).unwrap();
        let request: QueuedRestoreRequest =
            serde_json::from_slice(&fs::read(trash.queued_restore_path(record.id)).unwrap()).unwrap();
        let receipt = QueuedRestoreReceipt {
            request,
            write: QueuedRestoreWrite::Playlist { restored: original.clone() },
            committed: false,
        };
        write_atomic(&receipt.path(&paths), &serde_json::to_vec(&receipt).unwrap()).unwrap();
        // Simulate a crash after the playlist pair was committed but before
        // the collection manifest and terminal receipt were written.
        PlaylistStore::new(&paths, destination.id, original.id).create(original.clone()).unwrap();
        assert!(!destination.playlist_order.contains(&original.id));
        let active = destination.active_playlist;
        recover_queued_incoming(&paths, &mut destination).unwrap();
        assert_eq!(destination.playlist_order.last(), Some(&original.id));
        assert_eq!(destination.active_playlist, active);
        let completed: QueuedRestoreReceipt = serde_json::from_slice(&fs::read(receipt.path(&paths)).unwrap()).unwrap();
        assert!(completed.committed);
        recover_queued_incoming(&paths, &mut destination).unwrap();
        assert_eq!(destination.playlist_order.len(), 2);
        assert!(trash.purge(record.id).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_destination_recovers_item_save_before_receipt() {
        let root = std::env::temp_dir().join(format!("mav-queued-items-recovery-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let source = CollectionId::new();
        let mut destination = super::super::CollectionManifest::new("Destination".into());
        let mut original = PlaylistManifest::new("Deleted items".into());
        original.entries.push(PlaylistEntry::new(MediaSource::File(root.join("a.mp4"))));
        let selected = vec![original.entries[0].id];
        let record =
            TrashRecord::new(source, TrashContent::Items { before: original, removed: selected.clone() }).unwrap();
        let trash = TrashStore::new(&paths, source);
        trash.prepare(&record).unwrap();
        trash.commit(record.id).unwrap();
        let target = PlaylistManifest::new("Target".into());
        destination.playlist_order.push(target.id);
        destination.active_playlist = Some(target.id);
        let store = PlaylistStore::new(&paths, destination.id, target.id);
        let mut loaded = store.create(target).unwrap();
        let before = loaded.manifest.clone();
        let after = record.restore_selected_into(&before, &selected).unwrap();
        trash
            .enqueue_restore(
                &paths,
                &record,
                destination.id,
                QueuedRestoreTarget::Items { playlist: before.id, selected },
            )
            .unwrap();
        let request: QueuedRestoreRequest =
            serde_json::from_slice(&fs::read(trash.queued_restore_path(record.id)).unwrap()).unwrap();
        let receipt = QueuedRestoreReceipt {
            request,
            write: QueuedRestoreWrite::Items { before, after: after.clone() },
            committed: false,
        };
        write_atomic(&receipt.path(&paths), &serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert!(!receipt.request.request_cancel(&paths).unwrap());
        assert!(!reject_queued_restore(&paths, &receipt.request).unwrap());
        // Simulate a cancellation published too late, after the write intent.
        write_request_marker(&receipt.request.cancel_path(&paths), &receipt.request).unwrap();
        service_queued_confirmations(&paths, destination.id).unwrap();
        assert!(read_queued_rejection(&paths, &receipt.request).unwrap().is_none());
        loaded.manifest = after.clone();
        store.save(&mut loaded).unwrap();
        recover_queued_incoming(&paths, &mut destination).unwrap();
        let completed: QueuedRestoreReceipt = serde_json::from_slice(&fs::read(receipt.path(&paths)).unwrap()).unwrap();
        assert!(completed.committed);
        assert_eq!(store.load().unwrap().manifest, after);
        loaded.manifest.name = "Edited later".into();
        store.save(&mut loaded).unwrap();
        recover_queued_incoming(&paths, &mut destination).unwrap();
        assert_eq!(store.load().unwrap().manifest, loaded.manifest);
        assert!(trash.purge(record.id).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_cross_collection_receipt_survives_later_destination_edits() {
        let root = std::env::temp_dir().join(format!("mav-cross-trash-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let source = CollectionId::new();
        let mut destination = super::super::CollectionManifest::new("Destination".into());
        let mut original = PlaylistManifest::new("Original".into());
        for name in ["a.mp4", "b.mp4"] {
            original.entries.push(PlaylistEntry::new(MediaSource::File(root.join(name))));
        }
        let a = original.entries[0].id;
        let b = original.entries[1].id;
        let record = TrashRecord::new(source, TrashContent::Items { before: original, removed: vec![a, b] }).unwrap();
        let trash = TrashStore::new(&paths, source);
        trash.prepare(&record).unwrap();
        trash.commit(record.id).unwrap();
        let target = PlaylistManifest::new("Target".into());
        destination.playlist_order.push(target.id);
        destination.active_playlist = Some(target.id);
        let store = PlaylistStore::new(&paths, destination.id, target.id);
        let mut loaded = store.create(target).unwrap();
        let before = loaded.manifest.clone();
        let after = record.restore_selected_into(&before, &[a]).unwrap();
        trash.prepare_cross_restore(&paths, &record, destination.id, &before, &after, &[a]).unwrap();
        // Crash before playlist save: destination aborts and source keeps Trash.
        assert!(trash.purge(record.id).is_err());
        assert!(trash.expired_ids(u64::MAX, 30).unwrap().is_empty());
        let journal: CrossRestoreSource =
            serde_json::from_slice(&fs::read(trash.cross_restore_path(record.id)).unwrap()).unwrap();
        let receipt = journal.intent.receipt_path(&paths);
        let bytes = fs::read(&receipt).unwrap();
        fs::remove_file(&receipt).unwrap();
        assert!(trash.recover_cross_outgoing(&paths).is_err());
        write_atomic(&receipt, &bytes).unwrap();
        trash.recover_cross_outgoing(&paths).unwrap();
        assert!(trash.cross_restore_path(record.id).exists());
        TrashStore::recover_cross_incoming(&paths, &destination).unwrap();
        trash.recover_cross_outgoing(&paths).unwrap();
        TrashStore::recover_cross_incoming(&paths, &destination).unwrap();
        assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), record);
        // Crash after playlist save: destination publishes durable commit proof.
        trash.prepare_cross_restore(&paths, &record, destination.id, &before, &after, &[a]).unwrap();
        loaded.manifest = after;
        store.save(&mut loaded).unwrap();
        TrashStore::recover_cross_incoming(&paths, &destination).unwrap();
        loaded.manifest.name = "Edited later".into();
        store.save(&mut loaded).unwrap();
        trash.recover_cross_outgoing(&paths).unwrap();
        assert_eq!(
            trash.read(record.id, TrashState::Committed).unwrap().protected_items(),
            vec![(record.playlist().id, b)]
        );
        TrashStore::recover_cross_incoming(&paths, &destination).unwrap();
        assert!(!trash.cross_restore_path(record.id).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_cross_playlist_restore_recovers_pair_before_membership() {
        let root = std::env::temp_dir().join(format!("mav-cross-playlist-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let source = CollectionId::new();
        let mut destination = super::super::CollectionManifest::new("Destination".into());
        let original = PlaylistManifest::new("Deleted".into());
        let record =
            TrashRecord::new(source, TrashContent::Playlist { before: original.clone(), original_index: 0 }).unwrap();
        let trash = TrashStore::new(&paths, source);
        trash.prepare(&record).unwrap();
        trash.commit(record.id).unwrap();
        let base = PlaylistManifest::new("Default".into());
        destination.playlist_order.push(base.id);
        destination.active_playlist = Some(base.id);
        PlaylistStore::new(&paths, destination.id, base.id).create(base).unwrap();
        let mut restored = original.clone();
        restored.revision = 1;
        trash.prepare_cross_playlist(&paths, &record, destination.id, &restored).unwrap();
        assert!(trash.purge(record.id).is_err());
        // Crash before pair creation -> abort, preserving Trash.
        TrashStore::recover_cross_playlist_incoming(&paths, &mut destination).unwrap();
        trash.recover_cross_playlist_outgoing(&paths).unwrap();
        assert_eq!(trash.read(record.id, TrashState::Committed).unwrap(), record);
        TrashStore::recover_cross_playlist_incoming(&paths, &mut destination).unwrap();
        // Crash after pair creation but before collection membership.
        trash.prepare_cross_playlist(&paths, &record, destination.id, &restored).unwrap();
        PlaylistStore::new(&paths, destination.id, restored.id).create(restored.clone()).unwrap();
        TrashStore::recover_cross_playlist_incoming(&paths, &mut destination).unwrap();
        assert_eq!(destination.playlist_order.last(), Some(&restored.id));
        let receipt_path = {
            let source: CrossPlaylistSource =
                serde_json::from_slice(&fs::read(trash.cross_playlist_path(record.id)).unwrap()).unwrap();
            source.intent.receipt_path(&paths)
        };
        assert!(receipt_path.exists());
        // Later edits may not invalidate the durable commit receipt.
        let store = PlaylistStore::new(&paths, destination.id, restored.id);
        let mut loaded = store.load().unwrap();
        loaded.manifest.name = "Edited later".into();
        store.save(&mut loaded).unwrap();
        trash.recover_cross_playlist_outgoing(&paths).unwrap();
        assert!(trash.list().unwrap().is_empty());
        TrashStore::recover_cross_playlist_incoming(&paths, &mut destination).unwrap();
        assert!(!receipt_path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_roundtrip_and_idempotent_commit() {
        let root = std::env::temp_dir().join(format!("mav-trash-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let collection = CollectionId::new();
        let mut before = PlaylistManifest::new("Videos".into());
        let mut item = PlaylistEntry::new(MediaSource::File(root.join("video.mp4")));
        item.custom_title = Some("My title".into());
        item.thumbnail_selection = ThumbnailSelection::frame(0, 5.0);
        let id = item.id;
        before.entries.push(item);
        let playlist = before.id;
        let record = TrashRecord::new(collection, TrashContent::Items { before, removed: vec![id] }).unwrap();
        let store = TrashStore::new(&paths, collection);
        assert!(store.list().unwrap().is_empty());
        store.prepare(&record).unwrap();
        store.prepare(&record).unwrap();
        assert_eq!(store.list().unwrap(), vec![(TrashState::Prepared, record.clone())]);
        assert_eq!(record.protected_items(), vec![(playlist, id)]);
        store.commit(record.id).unwrap();
        store.commit(record.id).unwrap();
        store.prepare(&record).unwrap();
        assert_eq!(store.list().unwrap(), vec![(TrashState::Committed, record)]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_recovers_exact_delete_boundary() {
        let root = std::env::temp_dir().join(format!("mav-trash-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let collection = CollectionId::new();
        let mut before = PlaylistManifest::new("Videos".into());
        let item = PlaylistEntry::new(MediaSource::File(root.join("video.mp4")));
        let id = item.id;
        before.entries.push(item);
        before.revision = 1;
        before.current = Some(id);
        before.position = Some(2.0);
        let record =
            TrashRecord::new(collection, TrashContent::Items { before: before.clone(), removed: vec![id] }).unwrap();
        let store = TrashStore::new(&paths, collection);
        store.prepare(&record).unwrap();
        store.recover_items(&before).unwrap();
        assert!(store.list().unwrap().is_empty());
        store.prepare(&record).unwrap();
        let mut after = before;
        after.entries.clear();
        after.current = None;
        after.position = None;
        after.revision = 2;
        store.recover_items(&after).unwrap();
        assert_eq!(store.list().unwrap(), vec![(TrashState::Committed, record)]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_playlist_restore_recovers_membership_boundary() {
        let root = std::env::temp_dir().join(format!("mavplayer-trash-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let collection = CollectionId::new();
        fs::create_dir_all(paths.collection_dir(collection)).unwrap();
        let store = TrashStore::new(&paths, collection);
        let before = PlaylistManifest::new("Deleted".into());
        let record =
            TrashRecord::new(collection, TrashContent::Playlist { before: before.clone(), original_index: 0 }).unwrap();
        store.prepare(&record).unwrap();
        store.commit(record.id).unwrap();
        let intent = store.prepare_playlist_restore(&record, None).unwrap();
        assert_eq!(store.pending_playlist_restores().unwrap(), vec![intent.clone()]);
        store.recover_playlist_restore(&intent, false, &before).unwrap();
        assert_eq!(store.read(record.id, TrashState::Committed).unwrap(), record);
        let intent = store.prepare_playlist_restore(&record, None).unwrap();
        store.recover_playlist_restore(&intent, true, &before).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(store.pending_playlist_restores().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_restore_recovers_both_transaction_boundaries() {
        let root = std::env::temp_dir().join(format!("mav-trash-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let collection = CollectionId::new();
        let mut original = PlaylistManifest::new("Videos".into());
        for name in ["a.mp4", "b.mp4", "c.mp4"] {
            original.entries.push(PlaylistEntry::new(MediaSource::File(root.join(name))));
        }
        let id = original.entries[1].id;
        let record =
            TrashRecord::new(collection, TrashContent::Items { before: original.clone(), removed: vec![id] }).unwrap();
        let store = TrashStore::new(&paths, collection);
        store.prepare(&record).unwrap();
        store.commit(record.id).unwrap();
        let mut live = original.clone();
        live.entries.remove(1);
        live.revision = 1;
        live.current = Some(live.entries[1].id);
        live.position = Some(12.0);
        let extra = PlaylistEntry::new(MediaSource::File(root.join("extra.mp4")));
        live.entries.push(extra.clone());
        let after = record.restore_items_into(&live).unwrap();
        assert_eq!(&after.entries[..3], &original.entries[..]);
        assert_eq!(after.entries[3], extra);
        assert_eq!(after.current, live.current);
        assert_eq!(after.position, live.position);
        store.prepare_restore(&record, &live, &after).unwrap();
        assert_eq!(store.pending_restores().unwrap(), vec![(record.id, original.id)]);
        store.recover_restore(record.id, &live).unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        store.prepare_restore(&record, &live, &after).unwrap();
        store.recover_restore(record.id, &after).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(store.pending_restores().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_selective_restore_keeps_remaining_and_recovers_alternate_destination() {
        let root = std::env::temp_dir().join(format!("mav-trash-{}", Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let collection = CollectionId::new();
        let mut original = PlaylistManifest::new("Videos".into());
        for name in ["a.mp4", "b.mp4"] {
            original.entries.push(PlaylistEntry::new(MediaSource::File(root.join(name))));
        }
        let a = original.entries[0].id;
        let b = original.entries[1].id;
        let record =
            TrashRecord::new(collection, TrashContent::Items { before: original.clone(), removed: vec![a, b] })
                .unwrap();
        let store = TrashStore::new(&paths, collection);
        store.prepare(&record).unwrap();
        store.commit(record.id).unwrap();
        let target = PlaylistManifest::new("Other".into());
        let after = record.restore_selected_into(&target, &[a]).unwrap();
        assert_eq!(after.entries, vec![original.entries[0].clone()]);
        assert!(record.restore_selected_into(&target, &[a, a]).is_err());
        store.prepare_selected_restore(&record, &target, &after, &[a]).unwrap();
        assert_eq!(store.pending_restores().unwrap(), vec![(record.id, target.id)]);
        store.recover_restore(record.id, &target).unwrap();
        assert_eq!(store.read(record.id, TrashState::Committed).unwrap(), record);
        store.prepare_selected_restore(&record, &target, &after, &[a]).unwrap();
        let remaining = record.remaining_after_restore(&[a]).unwrap().unwrap();
        // Simulate interruption after the Trash rewrite but before journal removal.
        write_atomic(&store.path(record.id, TrashState::Committed), &serde_json::to_vec(&remaining).unwrap()).unwrap();
        store.recover_restore(record.id, &after).unwrap();
        assert_eq!(store.read(record.id, TrashState::Committed).unwrap().protected_items(), vec![(original.id, b)]);
        assert!(store.pending_restores().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_rejects_unknown_item_and_duplicate_ids() {
        let collection = CollectionId::new();
        let mut before = PlaylistManifest::new("Videos".into());
        let item = PlaylistEntry::new(MediaSource::File(std::env::temp_dir().join("video.mp4")));
        let id = item.id;
        before.entries.push(item);
        for removed in [vec![], vec![PlaylistItemId::new()], vec![id, id]] {
            assert!(TrashRecord::new(collection, TrashContent::Items { before: before.clone(), removed }).is_err());
        }
    }
}
