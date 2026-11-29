//! Durable deletion snapshots. A snapshot alone does not prove that deletion
//! committed: callers must reconcile it with the authoritative live manifest.
//! All mutation and recovery must hold the original collection's owner lock.

use super::storage::{PlaylistStore, render_m3u, sync_directory, write_atomic};
use super::{CollectionId, CollectionPaths, PlaylistId, PlaylistItemId, PlaylistManifest};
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct TrashRecord {
    version: u32,
    pub id: Uuid,
    pub collection: CollectionId,
    pub deleted_at_unix_secs: u64,
    pub content: TrashContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_after: Option<PlaylistManifest>,
}

/// A playlist restore may explicitly choose a new name. The old journal
/// format is preserved by flattening the original deletion record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct PlaylistRestoreIntent {
    #[serde(flatten)]
    pub record: TrashRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_name: Option<String>,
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
    Selected { before: PlaylistManifest, after: PlaylistManifest, record: TrashRecord, selected: Vec<PlaylistItemId> },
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

pub(crate) struct TrashStore {
    root: PathBuf,
    collection: CollectionId,
}

impl TrashStore {
    pub fn new(paths: &CollectionPaths, collection: CollectionId) -> Self {
        Self { root: paths.collection_dir(collection).join("trash-v1"), collection }
    }

    fn path(&self, id: Uuid, state: TrashState) -> PathBuf {
        let suffix = match state {
            TrashState::Prepared => "pending",
            TrashState::Committed => "json",
        };
        self.root.join(format!("{id}.{suffix}"))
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
        fs::create_dir_all(&self.root)?;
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
            fs::rename(pending, committed)?;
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

    pub(crate) fn has_pending_cross_restore(&self) -> io::Result<bool> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        for entry in entries {
            if entry?.path().extension().and_then(|ext| ext.to_str()) == Some("cross-restore") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn ensure_no_cross_restore(&self, id: Uuid) -> io::Result<()> {
        if self.cross_restore_path(id).try_exists()? {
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
        self.ensure_no_cross_restore(record.id)?;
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
        };
        write_atomic(&path, &serde_json::to_vec(&intent)?)
    }

    pub fn recover_restore(&self, id: Uuid, live: &PlaylistManifest) -> io::Result<()> {
        let path = self.restore_path(id);
        let intent: RestoreIntent = serde_json::from_slice(&fs::read(&path)?)?;
        let committed = self.path(id, TrashState::Committed);
        let current = if committed.try_exists()? { Some(self.read(id, TrashState::Committed)?) } else { None };
        match intent {
            RestoreIntent::Selected { before, after, record, selected } => {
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
        let intent = PlaylistRestoreIntent { record: record.clone(), new_name };
        intent.expected_manifest()?;
        write_atomic(&path, &serde_json::to_vec(&intent)?)?;
        Ok(intent)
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
        self.ensure_no_cross_restore(id)?;
        self.read(id, TrashState::Committed)?;
        if self.path(id, TrashState::Prepared).try_exists()?
            || self.restore_path(id).try_exists()?
            || self.playlist_restore_path(id).try_exists()?
        {
            return Err(io::Error::other("This deletion needs recovery before it can be permanently removed"));
        }
        fs::remove_file(self.path(id, TrashState::Committed))?;
        sync_directory(&self.root)
    }

    pub fn expired_ids(&self, now: u64, days: u32) -> io::Result<Vec<Uuid>> {
        if days == 0 {
            return Ok(Vec::new());
        }
        let age = u64::from(days) * 86_400;
        let mut ids = Vec::new();
        for (state, record) in self.list()? {
            if state == TrashState::Committed
                && now.checked_sub(record.deleted_at_unix_secs).is_some_and(|elapsed| elapsed >= age)
                && !self.path(record.id, TrashState::Prepared).try_exists()?
                && !self.restore_path(record.id).try_exists()?
                && !self.playlist_restore_path(record.id).try_exists()?
                && !self.cross_restore_path(record.id).try_exists()?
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
