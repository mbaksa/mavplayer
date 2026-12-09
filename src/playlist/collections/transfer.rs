//! Cross-instance move protocol. Source and destination owners perform separate
//! steps under their respective exclusive collection locks. Durable receipts
//! are delivered to the source Outbox to wake its directory watcher.

use super::storage::{
    LoadedPlaylist, PlaylistStore, create_dir_all_durable, render_m3u, sync_directory, sync_existing_receipt,
    write_atomic,
};
use super::{CollectionId, CollectionPaths, PlaylistItemId, PlaylistManifest};
use crate::app_name::APP_DISPLAY_NAME;
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum MoveTarget {
    Playlist(super::PlaylistId),
    Collection,
}

/// Durable observations, not a reservation of the destination. Only the
/// destination owner can decide whether a cancellation wins against import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MoveState {
    Pending,
    CancellationRequested,
    Cancelled,
    ImportStarted,
    Received,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MoveRequest {
    version: u32,
    pub id: Uuid,
    pub source: CollectionId,
    pub destination: CollectionId,
    pub target: MoveTarget,
    pub snapshot: PlaylistManifest,
    pub selected: Vec<PlaylistItemId>,
    // Omit absent placement to preserve byte-identical legacy intent receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    placement: Option<WholeMovePlacement>,
    // Legacy append requests must retain their exact serialized representation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item_placement: Option<ItemMovePlacement>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct WholeMovePlacement {
    name: String,
    index: usize,
    expected_order: Vec<super::PlaylistId>,
}

/// Exact destination states for a history-driven item insertion. The
/// immutable intent also serves as recovery evidence across a receipt gap.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ItemMovePlacement {
    before: PlaylistManifest,
    after: PlaylistManifest,
}

/// Committed positions for an item move, separate from the protocol's
/// immutable intent receipt. Positions refer to saved manifests, not UI drafts.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ItemMoveResult {
    version: u32,
    request: Uuid,
    source: CollectionId,
    source_playlist: super::PlaylistId,
    source_revision: u64,
    destination: CollectionId,
    destination_playlist: super::PlaylistId,
    destination_revision: u64,
    entries: Vec<(usize, usize, super::PlaylistEntry)>,
}

/// Actual committed destination position and manifest for a whole-playlist move.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct WholeMoveResult {
    version: u32,
    request: Uuid,
    pub destination_index: usize,
    pub manifest: PlaylistManifest,
}

fn conflict(message: &str) -> io::Error {
    io::Error::other(message)
}

impl MoveRequest {
    pub(crate) fn new(
        source: CollectionId,
        destination: CollectionId,
        target: MoveTarget,
        snapshot: PlaylistManifest,
        selected: Vec<PlaylistItemId>,
    ) -> io::Result<Self> {
        let request = Self {
            version: 1,
            id: Uuid::new_v4(),
            source,
            destination,
            target,
            snapshot,
            selected,
            placement: None,
            item_placement: None,
        };
        request.validate()?;
        Ok(request)
    }

    pub(crate) fn destination_name(&self) -> &str {
        self.placement.as_ref().map_or(self.snapshot.name.as_str(), |placement| placement.name.as_str())
    }

    /// Match an explicit history replay placement, not an ordinary append.
    pub(crate) fn matches_history_placement(
        &self,
        name: &str,
        index: usize,
        expected_order: Option<&[super::PlaylistId]>,
    ) -> bool {
        self.placement.as_ref().is_some_and(|placement| {
            placement.name == name
                && placement.index == index
                && expected_order.is_none_or(|order| placement.expected_order.as_slice() == order)
        })
    }

    fn destination_manifest(&self) -> PlaylistManifest {
        let mut manifest = self.snapshot.clone();
        manifest.name = self.destination_name().to_owned();
        manifest
    }

    pub(crate) fn has_history_placement(&self) -> bool {
        self.placement.is_some()
    }

    pub(crate) fn destination_order_matches(&self, order: &[super::PlaylistId], started: bool) -> bool {
        let Some(placement) = &self.placement else { return true };
        if order == placement.expected_order.as_slice() {
            return true;
        }
        if started {
            let mut linked = placement.expected_order.clone();
            linked.insert(placement.index, self.snapshot.id);
            return order == linked.as_slice();
        }
        false
    }

    pub(crate) fn with_placement(
        mut self,
        name: String,
        index: usize,
        expected_order: Vec<super::PlaylistId>,
    ) -> io::Result<Self> {
        self.placement = Some(WholeMovePlacement { name, index, expected_order });
        self.validate()?;
        Ok(self)
    }

    pub(crate) fn has_item_history_placement(&self) -> bool {
        self.item_placement.is_some()
    }

    /// Construct a reverse request using the same relative-anchor planner as
    /// direct Undo. Both manifests must be saved snapshots. The receiving
    /// owner validates the proposed destination before importing.
    pub(crate) fn with_item_restore_placement(
        mut self,
        previous: &MoveRequest,
        destination: &PlaylistManifest,
    ) -> io::Result<Self> {
        if self.source != previous.destination
            || self.destination != previous.source
            || self.target != MoveTarget::Playlist(previous.snapshot.id)
            || previous.target != MoveTarget::Playlist(self.snapshot.id)
        {
            return Err(conflict("Wrong item move reversal"));
        }
        let mut after = destination.clone();
        after.entries = previous.plan_item_move_restore(destination, &self.snapshot)?;
        after.revision = destination.revision.checked_add(1).ok_or_else(|| conflict("Playlist revision overflow"))?;
        self.item_placement = Some(ItemMovePlacement { before: destination.clone(), after });
        self.validate()?;
        Ok(self)
    }

    /// Match an exact inverse of the previous history command, including the
    /// relative-anchor insertion plan. The receiving owner checks the actual
    /// saved manifest separately before authorizing any mutation.
    pub(crate) fn matches_item_history_reversal(&self, previous: &MoveRequest) -> bool {
        let Some(placement) = &self.item_placement else { return false };
        self.source == previous.destination
            && self.destination == previous.source
            && self.target == MoveTarget::Playlist(previous.snapshot.id)
            && previous.target == MoveTarget::Playlist(self.snapshot.id)
            && self.selected == previous.selected
            && self.validate().is_ok()
            && previous
                .plan_item_move_restore(&placement.before, &self.snapshot)
                .is_ok_and(|entries| entries == placement.after.entries)
    }

    pub(crate) fn matches_item_history_destination(&self, manifest: &PlaylistManifest, started: bool) -> bool {
        self.item_placement
            .as_ref()
            .is_some_and(|placement| *manifest == placement.before || (started && *manifest == placement.after))
    }

    fn validate_item_placement(&self, placement: &ItemMovePlacement) -> io::Result<()> {
        let MoveTarget::Playlist(id) = self.target else {
            return Err(conflict("Expected an item move placement"));
        };
        let before = &placement.before;
        let after = &placement.after;
        before.validate().map_err(io::Error::other)?;
        after.validate().map_err(io::Error::other)?;
        if self.placement.is_some()
            || before.id != id
            || after.id != id
            || before.revision == 0
            || before.revision.checked_add(1) != Some(after.revision)
        {
            return Err(conflict("Invalid item move placement"));
        }
        let selected: std::collections::HashSet<_> = self.selected.iter().copied().collect();
        let moved: Vec<_> = self.snapshot.entries.iter().filter(|e| selected.contains(&e.id)).collect();
        let inserted: Vec<_> = after.entries.iter().filter(|e| selected.contains(&e.id)).collect();
        let mut remaining = after.clone();
        remaining.entries.retain(|e| !selected.contains(&e.id));
        remaining.revision = before.revision;
        if before.entries.iter().any(|e| selected.contains(&e.id)) || moved != inserted || remaining != *before {
            return Err(conflict("Item move placement would alter unrelated playlist data"));
        }
        Ok(())
    }

    fn validate(&self) -> io::Result<()> {
        self.snapshot.validate().map_err(io::Error::other)?;
        render_m3u(&self.snapshot)?;
        if self.version != 1
            || self.id.is_nil()
            || self.source == self.destination
            || self.source.0.is_nil()
            || self.destination.0.is_nil()
            || self.snapshot.revision == 0
        {
            return Err(conflict("Invalid move request"));
        }
        if let Some(placement) = &self.placement {
            let unique: std::collections::HashSet<_> = placement.expected_order.iter().copied().collect();
            if self.target != MoveTarget::Collection
                || placement.index > placement.expected_order.len()
                || unique.len() != placement.expected_order.len()
                || unique.contains(&self.snapshot.id)
                || unique.iter().any(|id| id.0.is_nil())
            {
                return Err(conflict("Invalid move destination placement"));
            }
            self.destination_manifest().validate().map_err(io::Error::other)?;
        }
        if let Some(placement) = &self.item_placement {
            self.validate_item_placement(placement)?;
        }
        match self.target {
            MoveTarget::Collection if self.selected.is_empty() => Ok(()),
            MoveTarget::Playlist(id) if !id.0.is_nil() && id != self.snapshot.id && !self.selected.is_empty() => {
                let selected: std::collections::HashSet<_> = self.selected.iter().copied().collect();
                let ordered: Vec<_> =
                    self.snapshot.entries.iter().filter(|e| selected.contains(&e.id)).map(|e| e.id).collect();
                if ordered != self.selected {
                    return Err(conflict("Invalid move selection or order"));
                }
                Ok(())
            }
            _ => Err(conflict("Invalid move target or selection")),
        }
    }

    fn outbox(&self, paths: &CollectionPaths) -> PathBuf {
        paths.collection_dir(self.source).join("outbox").join(format!("{}.move", self.id))
    }

    fn inbox(&self, paths: &CollectionPaths) -> PathBuf {
        paths.collection_dir(self.destination).join("inbox").join(format!("{}.move", self.id))
    }

    /// Read the exact immutable source intent, including terminal requests.
    /// A missing intent cannot authorize destination writes or source cleanup.
    pub(crate) fn source_request(
        paths: &CollectionPaths,
        source: CollectionId,
        attempt: Uuid,
    ) -> io::Result<Option<Self>> {
        let path = paths.collection_dir(source).join("outbox").join(format!("{attempt}.move"));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // An unavailable collection is not proof of an unstaged move.
                let manifest: super::CollectionManifest =
                    serde_json::from_slice(&fs::read(paths.collection_manifest(source))?)?;
                manifest.validate().map_err(io::Error::other)?;
                if manifest.id != source {
                    return Err(conflict("Move source collection identity changed"));
                }
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let request: Self = serde_json::from_slice(&bytes)?;
        request.validate()?;
        if request.source != source
            || request.id != attempt
            || request.outbox(paths) != path
            || serde_json::to_vec(&request)? != bytes
        {
            return Err(conflict("Move intent does not match the history request"));
        }
        Ok(Some(request))
    }

    /// Called by the source owner. Persist the intent before publishing it.
    /// A retry uses the same ID; it must never replace a different request.
    pub(crate) fn stage(&self, paths: &CollectionPaths, source: &LoadedPlaylist) -> io::Result<()> {
        self.ensure_not_manually_resolving(paths)?;
        self.validate()?;
        let disk = PlaylistStore::new(paths, self.source, self.snapshot.id).load()?;
        if source.externally_edited
            || disk.externally_edited
            || source.manifest != self.snapshot
            || disk.manifest != self.snapshot
            || !disk.same_disk_version(source)
        {
            return Err(conflict("Source playlist changed before move"));
        }
        persist(paths.collection_dir(self.source), self.outbox(paths), &serde_json::to_vec(self)?)
    }

    /// Called by the source owner, including after a crash between stage and
    /// publication. The destination's normal copy importer ignores .move files.
    pub(crate) fn publish(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.ensure_not_manually_resolving(paths)?;
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        let outbox = self.outbox(paths);
        if fs::read(&outbox)? != bytes {
            return Err(conflict("Move intent changed"));
        }
        if self.has_history_placement() || self.has_item_history_placement() {
            // A retry can follow an atomic write whose final directory sync
            // failed. Do not authorize the destination before that intent is durable.
            sync_directory(outbox.parent().ok_or_else(|| conflict("Missing move outbox"))?)?;
        }
        if self.rejected(paths)? {
            return Ok(());
        }
        let root = paths.collection_dir(self.destination);
        if !paths.collection_manifest(self.destination).is_file() {
            return Err(conflict("Destination collection missing"));
        }
        let receipt = self.inbox(paths).with_extension("move-done");
        match fs::read(receipt) {
            Ok(previous) if previous == bytes => return Ok(()),
            Ok(_) => return Err(conflict("Move receipt conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        persist(root, self.inbox(paths), &bytes)
    }

    /// Validate the authoritative destination receipt, not just its existence.
    pub(crate) fn has_receipt(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.ensure_not_manually_resolving(paths)?;
        self.resolution_has_receipt(paths)
    }

    /// Evidence only: does not authorize ordinary move execution.
    pub(crate) fn resolution_has_receipt(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        match fs::read(self.inbox(paths).with_extension("move-done")) {
            Ok(receipt) if receipt == bytes => {
                if self.rejected(paths)? {
                    return Err(conflict("Move has conflicting import and rejection records"));
                }
                Ok(true)
            }
            Ok(_) => Err(conflict("Move receipt conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn source_completed(&self, paths: &CollectionPaths) -> io::Result<bool> {
        let bytes = serde_json::to_vec(self)?;
        match fs::read(self.outbox(paths).with_extension("source-done")) {
            Ok(done) if done == bytes => Ok(true),
            Ok(_) => Err(conflict("Move completion conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Wake the source owner only after its original intent and our durable
    /// receipt match. Keep the receipt on the destination for idempotent retry.
    /// A crash before publishing the wake-up leaves the Inbox request intact.
    pub(crate) fn notify_source(&self, paths: &CollectionPaths) -> io::Result<()> {
        let bytes = serde_json::to_vec(self)?;
        if !self.has_receipt(paths)? || fs::read(self.outbox(paths))? != bytes {
            return Err(conflict("Cannot confirm the original move request"));
        }
        if !paths.collection_manifest(self.source).is_file() {
            return Err(conflict("Source collection no longer exists"));
        }
        sync_existing_receipt(&self.inbox(paths).with_extension("move-done"))?;
        persist(paths.collection_dir(self.source), self.outbox(paths).with_extension("move-ack"), &bytes)?;
        let inbox = self.inbox(paths);
        let intent = inbox.with_extension("move-import");
        if self.import_started(paths)? {
            fs::remove_file(intent)?;
        }
        match fs::read(&inbox) {
            Ok(actual) if actual == bytes => fs::remove_file(&inbox)?,
            Ok(_) => return Err(conflict("Move request changed")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        sync_directory(inbox.parent().unwrap())
    }

    /// The published request must have a matching durable source intent.
    pub(crate) fn verify_source_intent(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.ensure_not_manually_resolving(paths)?;
        self.validate()?;
        if fs::read(self.outbox(paths))? != serde_json::to_vec(self)? {
            return Err(conflict("Original move request changed"));
        }
        Ok(())
    }

    /// Recover publication after a crash between staging and sending. Avoid
    /// rewriting or syncing an already published request on every check.
    pub(crate) fn ensure_published(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.verify_source_intent(paths)?;
        let bytes = serde_json::to_vec(self)?;
        match fs::read(self.inbox(paths)) {
            Ok(actual) if actual == bytes => Ok(()),
            Ok(_) => Err(conflict("Published move request changed")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => self.publish(paths),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn expected_source_after_items(&self) -> io::Result<PlaylistManifest> {
        if !matches!(self.target, MoveTarget::Playlist(_)) {
            return Err(conflict("Expected an item move"));
        }
        let mut expected = self.snapshot.clone();
        expected.entries.retain(|entry| !self.selected.contains(&entry.id));
        if expected.current.is_some_and(|id| self.selected.contains(&id)) {
            expected.current = None;
            expected.position = None;
        }
        expected.revision = expected.revision.checked_add(1).ok_or_else(|| conflict("Playlist revision overflow"))?;
        Ok(expected)
    }

    pub(crate) fn import_started(&self, paths: &CollectionPaths) -> io::Result<bool> {
        let bytes = serde_json::to_vec(self)?;
        match fs::read(self.inbox(paths).with_extension("move-import")) {
            Ok(intent) if intent == bytes => Ok(true),
            Ok(_) => Err(conflict("Move import intent conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn begin_import(&self, paths: &CollectionPaths) -> io::Result<()> {
        persist(
            paths.collection_dir(self.destination),
            self.inbox(paths).with_extension("move-import"),
            &serde_json::to_vec(self)?,
        )
    }

    pub(crate) fn destination_waits_for_previous_move(&self, paths: &CollectionPaths) -> io::Result<bool> {
        let target = match self.target {
            MoveTarget::Collection => self.snapshot.id,
            MoveTarget::Playlist(id) => id,
        };
        let incoming: Vec<_> = match self.target {
            MoveTarget::Collection => self.snapshot.entries.iter().map(|entry| entry.id).collect(),
            MoveTarget::Playlist(_) => self.selected.clone(),
        };
        pending_source_overlaps(paths, self.destination, target, &incoming)
    }

    fn marker_matches(&self, path: PathBuf) -> io::Result<bool> {
        match fs::read(path) {
            Ok(bytes) if bytes == serde_json::to_vec(self)? => Ok(true),
            Ok(_) => Err(conflict("Move cancellation record conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn cancellation_requested(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.marker_matches(self.inbox(paths).with_extension("move-cancel"))
    }

    pub(crate) fn rejected(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.marker_matches(self.inbox(paths).with_extension("move-rejected"))
    }

    fn rejection_delivered(&self, paths: &CollectionPaths) -> io::Result<bool> {
        Ok(self.marker_matches(self.outbox(paths).with_extension("move-rejected"))? && self.rejected(paths)?)
    }

    /// Inspect even terminal requests, which are omitted from pending lists.
    /// A cancellation is final only after both durable rejection records match.
    pub(crate) fn state(&self, paths: &CollectionPaths) -> io::Result<MoveState> {
        self.verify_source_intent(paths)?;
        let received = self.has_receipt(paths)?;
        if self.source_completed(paths)? {
            if !received {
                return Err(conflict("Move completion has no destination receipt"));
            }
            return Ok(MoveState::Completed);
        }
        if received {
            return Ok(MoveState::Received);
        }
        let started = self.import_started(paths)?;
        if self.rejected(paths)? {
            if started {
                return Err(conflict("Move has conflicting import and rejection records"));
            }
            return Ok(if self.rejection_delivered(paths)? {
                MoveState::Cancelled
            } else {
                MoveState::CancellationRequested
            });
        }
        if started {
            return Ok(MoveState::ImportStarted);
        }
        Ok(if self.cancellation_requested(paths)? { MoveState::CancellationRequested } else { MoveState::Pending })
    }

    // Source owner only. Publishing a cancellation is a request, not a decision.
    pub(crate) fn request_cancel(&self, paths: &CollectionPaths) -> io::Result<bool> {
        match self.state(paths)? {
            MoveState::Completed | MoveState::Received | MoveState::ImportStarted => return Ok(false),
            MoveState::Cancelled => return Ok(true),
            MoveState::Pending | MoveState::CancellationRequested => {}
        }
        if self.has_receipt(paths)? || self.import_started(paths)? {
            return Ok(false);
        }
        if self.rejected(paths)? {
            return Ok(true);
        }
        self.ensure_published(paths)?;
        persist(
            paths.collection_dir(self.destination),
            self.inbox(paths).with_extension("move-cancel"),
            &serde_json::to_vec(self)?,
        )?;
        Ok(true)
    }

    // Destination owner only. Never reject a request after its import intent
    // was recorded, even if a crash happened before any media was written.
    pub(crate) fn reject(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.verify_source_intent(paths)?;
        let bytes = serde_json::to_vec(self)?;
        if fs::read(self.inbox(paths))? != bytes {
            return Err(conflict("Move request changed"));
        }
        if self.has_receipt(paths)? || self.import_started(paths)? {
            return Ok(false);
        }
        persist(paths.collection_dir(self.destination), self.inbox(paths).with_extension("move-rejected"), &bytes)?;
        // Retry delivery on destination recovery if this second write fails.
        persist(paths.collection_dir(self.source), self.outbox(paths).with_extension("move-rejected"), &bytes)?;
        Ok(true)
    }

    /// Destination owner only, under its exclusive lock. The session must
    /// reconcile runtime drafts before exposing the committed state to the UI.
    /// A matching receipt is terminal, even if the destination later changes.
    pub(crate) fn import_destination(
        &self,
        paths: &CollectionPaths,
        collection: &mut super::CollectionManifest,
    ) -> io::Result<Option<LoadedPlaylist>> {
        self.ensure_not_manually_resolving(paths)?;
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if collection.id != self.destination {
            return Err(conflict("Wrong destination collection"));
        }
        let path = self.inbox(paths);
        match fs::read(path.with_extension("move-done")) {
            Ok(receipt) if receipt == bytes => return Ok(None),
            Ok(_) => return Err(conflict("Move receipt conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        if fs::read(&path)? != bytes {
            return Err(conflict("Move request changed"));
        }
        self.verify_source_intent(paths)?;
        if self.rejected(paths)? {
            return Ok(None);
        }
        if self.cancellation_requested(paths)? && !self.import_started(paths)? {
            self.reject(paths)?;
            return Ok(None);
        }
        if self.destination_waits_for_previous_move(paths)? {
            return Err(conflict("The destination is waiting for an earlier move to finish"));
        }
        let started = self.import_started(paths)?;
        let manifest_path = paths.collection_manifest(collection.id);
        let disk: super::CollectionManifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        disk.validate().map_err(io::Error::other)?;
        if disk != *collection {
            return Err(conflict("Destination collection changed on disk"));
        }
        if !self.destination_order_matches(&collection.playlist_order, started) {
            return Err(conflict("Move destination playlist order has changed"));
        }
        let id = match self.target {
            MoveTarget::Playlist(id) => id,
            MoveTarget::Collection => self.snapshot.id,
        };
        let store = PlaylistStore::new(paths, collection.id, id);
        store.recover()?;
        let loaded = match self.target {
            MoveTarget::Collection => {
                let mut expected = self.destination_manifest();
                // Preserve the name as well as IDs. Conflicting names require
                // explicit resolution rather than changing the immutable intent.
                for &other in &collection.playlist_order {
                    if other != id
                        && PlaylistStore::new(paths, collection.id, other)
                            .load()?
                            .manifest
                            .name
                            .eq_ignore_ascii_case(&expected.name)
                    {
                        return Err(conflict("Move destination already has a playlist with this name"));
                    }
                }
                expected.revision = 1;
                let loaded = if collection.playlist_order.contains(&id)
                    || paths.playlist_manifest(collection.id, id).try_exists()?
                    || paths.playlist_m3u8(collection.id, id).try_exists()?
                {
                    if !started {
                        return Err(conflict("The destination already contains this playlist"));
                    }
                    let loaded = store.load()?;
                    if loaded.externally_edited || loaded.manifest != expected {
                        return Err(conflict("Move conflicts with existing playlist"));
                    }
                    loaded
                } else {
                    self.begin_import(paths)?;
                    store.create(expected)?
                };
                if !collection.playlist_order.contains(&id) {
                    let mut next = collection.clone();
                    let index = self.placement.as_ref().map_or(next.playlist_order.len(), |p| p.index);
                    next.playlist_order.insert(index, id);
                    write_atomic(&manifest_path, &serde_json::to_vec_pretty(&next)?)?;
                    *collection = next;
                }
                loaded
            }
            MoveTarget::Playlist(_) => {
                if !collection.playlist_order.contains(&id) {
                    return Err(conflict("Move destination playlist missing"));
                }
                let mut loaded = store.load()?;
                if loaded.externally_edited {
                    return Err(conflict("Move destination changed on disk"));
                }
                if let Some(placement) = &self.item_placement {
                    if loaded.manifest == placement.before {
                        self.begin_import(paths)?;
                        loaded.manifest.entries = placement.after.entries.clone();
                        store.save(&mut loaded)?;
                        if loaded.manifest != placement.after {
                            return Err(conflict("Item move did not commit the expected playlist"));
                        }
                    } else if !started || loaded.manifest != placement.after {
                        return Err(conflict("Item move destination no longer matches the reserved playlist"));
                    }
                } else {
                    let entries: Vec<_> =
                        self.snapshot.entries.iter().filter(|e| self.selected.contains(&e.id)).cloned().collect();
                    let existing: std::collections::HashMap<_, _> =
                        loaded.manifest.entries.iter().map(|e| (e.id, e)).collect();
                    let present = entries.iter().filter(|e| existing.contains_key(&e.id)).count();
                    if present == 0 {
                        self.begin_import(paths)?;
                        loaded.manifest.entries.extend(entries);
                        store.save(&mut loaded)?;
                    } else if !started
                        || present != entries.len()
                        || entries.iter().any(|e| existing.get(&e.id).copied() != Some(e))
                    {
                        return Err(conflict("Move conflicts with existing entries"));
                    }
                }
                loaded
            }
        };
        self.acknowledge(paths)?;
        Ok(Some(loaded))
    }

    /// Destination owner only, after durable import. Check actual disk state,
    /// not a runtime draft. The receipt contains the complete immutable intent.
    pub(crate) fn acknowledge(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.ensure_not_manually_resolving(paths)?;
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        let request = self.inbox(paths);
        if fs::read(&request)? != bytes {
            return Err(conflict("Move request changed"));
        }
        if !self.import_started(paths)? {
            return Err(conflict("Move import has not started"));
        }
        let id = match self.target {
            MoveTarget::Playlist(id) => id,
            MoveTarget::Collection => self.snapshot.id,
        };
        let collection: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(self.destination))?)?;
        collection.validate().map_err(io::Error::other)?;
        if collection.id != self.destination || !collection.playlist_order.contains(&id) {
            return Err(conflict("Move destination not linked"));
        }
        if !self.destination_order_matches(&collection.playlist_order, true) {
            return Err(conflict("Move destination playlist order has changed"));
        }
        let disk = PlaylistStore::new(paths, self.destination, id).load()?;
        if disk.externally_edited {
            return Err(conflict("Move destination changed on disk"));
        }
        let matches = match self.target {
            MoveTarget::Collection => {
                let mut expected = self.destination_manifest();
                expected.revision = disk.manifest.revision;
                expected == disk.manifest
            }
            MoveTarget::Playlist(_) if self.item_placement.is_some() => {
                self.item_placement.as_ref().is_some_and(|p| p.after == disk.manifest)
            }
            MoveTarget::Playlist(_) => self
                .snapshot
                .entries
                .iter()
                .filter(|e| self.selected.contains(&e.id))
                .all(|e| disk.manifest.entries.iter().any(|actual| actual == e)),
        };
        if !matches {
            return Err(conflict("Move destination does not contain expected data"));
        }
        sync_directory(&paths.playlists_dir(self.destination))?;
        sync_directory(&paths.collection_dir(self.destination))?;
        if matches!(self.target, MoveTarget::Playlist(_)) {
            let entries = self
                .snapshot
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| self.selected.contains(&entry.id))
                .map(|(source_index, entry)| {
                    let destination_index = disk
                        .manifest
                        .entries
                        .iter()
                        .position(|actual| actual == entry)
                        .ok_or_else(|| conflict("Committed move is missing an entry"))?;
                    Ok((source_index, destination_index, entry.clone()))
                })
                .collect::<io::Result<Vec<_>>>()?;
            let result = ItemMoveResult {
                version: 1,
                request: self.id,
                source: self.source,
                source_playlist: self.snapshot.id,
                source_revision: self.snapshot.revision,
                destination: self.destination,
                destination_playlist: id,
                destination_revision: disk.manifest.revision,
                entries,
            };
            persist(
                paths.collection_dir(self.destination),
                request.with_extension("move-result"),
                &serde_json::to_vec(&result)?,
            )?;
        }
        if self.target == MoveTarget::Collection && self.whole_move_result(paths)?.is_none() {
            let destination_index = collection
                .playlist_order
                .iter()
                .position(|&entry| entry == id)
                .ok_or_else(|| conflict("Move destination not linked"))?;
            let result =
                WholeMoveResult { version: 1, request: self.id, destination_index, manifest: disk.manifest.clone() };
            persist(
                paths.collection_dir(self.destination),
                request.with_extension("playlist-move-result"),
                &serde_json::to_vec(&result)?,
            )?;
        }
        persist(paths.collection_dir(self.destination), request.with_extension("move-done"), &bytes)
    }

    pub(crate) fn whole_move_result(&self, paths: &CollectionPaths) -> io::Result<Option<WholeMoveResult>> {
        if self.target != MoveTarget::Collection {
            return Ok(None);
        }
        let result: WholeMoveResult = match fs::read(self.inbox(paths).with_extension("playlist-move-result")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut expected = self.destination_manifest();
        expected.revision = result.manifest.revision;
        if result.version != 1
            || result.request != self.id
            || result.manifest.revision == 0
            || result.manifest != expected
            || self.placement.as_ref().is_some_and(|p| p.index != result.destination_index)
        {
            return Err(conflict("Invalid whole-playlist move result"));
        }
        Ok(Some(result))
    }

    /// Read the immutable result only after both owners have committed the move.
    /// Never infer original positions from the current destination playlist.
    #[allow(dead_code)] // Used by item move compensation in the next step.
    pub(crate) fn completed_item_move_result(&self, paths: &CollectionPaths) -> io::Result<ItemMoveResult> {
        if self.state(paths)? != MoveState::Completed {
            return Err(conflict("The item move has not finished"));
        }
        let MoveTarget::Playlist(destination_playlist) = self.target else {
            return Err(conflict("Expected an item move"));
        };
        let result: ItemMoveResult =
            serde_json::from_slice(&fs::read(self.inbox(paths).with_extension("move-result"))?)?;
        let expected: Vec<_> =
            self.snapshot.entries.iter().enumerate().filter(|(_, entry)| self.selected.contains(&entry.id)).collect();
        if result.version != 1
            || result.request != self.id
            || result.source != self.source
            || result.source_playlist != self.snapshot.id
            || result.source_revision != self.snapshot.revision
            || result.destination != self.destination
            || result.destination_playlist != destination_playlist
            || result.destination_revision == 0
            || result.entries.len() != expected.len()
            || result.entries.iter().zip(expected).any(|((index, _, entry), (i, old))| *index != i || entry != old)
            || result.entries.windows(2).any(|pair| pair[0].1 >= pair[1].1)
        {
            return Err(conflict("Invalid item move result"));
        }
        if let Some(placement) = &self.item_placement {
            if result.destination_revision != placement.after.revision
                || result.entries.iter().any(|(_, index, entry)| placement.after.entries.get(*index) != Some(entry))
            {
                return Err(conflict("Item move result does not match the reserved insertion positions"));
            }
        }
        Ok(result)
    }

    /// Plan restoration without changing either playlist. Surviving original
    /// entries must still occur in their original relative order; new entries
    /// are preserved. Missing anchors are allowed, reordered anchors are not.
    #[allow(dead_code)] // Storage integration follows separately.
    pub(crate) fn plan_item_move_restore(
        &self,
        source_now: &PlaylistManifest,
        destination_now: &PlaylistManifest,
    ) -> io::Result<Vec<super::PlaylistEntry>> {
        self.validate()?;
        if self.target != MoveTarget::Playlist(destination_now.id) || source_now.id != self.snapshot.id {
            return Err(conflict("Wrong playlists for item move restoration"));
        }
        let selected: std::collections::HashSet<_> = self.selected.iter().copied().collect();
        if source_now.entries.iter().any(|entry| selected.contains(&entry.id)) {
            return Err(conflict("The source already contains a moved item"));
        }
        let moved: Vec<_> = self.snapshot.entries.iter().filter(|entry| selected.contains(&entry.id)).collect();
        if moved.iter().any(|entry| !destination_now.entries.iter().any(|live| live == *entry)) {
            return Err(conflict("The moved items have been modified or removed"));
        }
        let original_positions: std::collections::HashMap<_, _> =
            self.snapshot.entries.iter().enumerate().map(|(index, entry)| (entry.id, index)).collect();
        let anchors: Vec<_> = source_now.entries.iter().filter_map(|entry| original_positions.get(&entry.id)).collect();
        if anchors.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(conflict("The original playlist items have been reordered"));
        }
        let mut restored = source_now.entries.clone();
        for entry in moved {
            let original_index = original_positions[&entry.id];
            let next =
                restored.iter().position(|live| original_positions.get(&live.id).is_some_and(|&i| i > original_index));
            let previous =
                restored.iter().rposition(|live| original_positions.get(&live.id).is_some_and(|&i| i < original_index));
            let index = next.or_else(|| previous.map(|i| i + 1)).unwrap_or(restored.len());
            restored.insert(index, entry.clone());
        }
        Ok(restored)
    }

    /// Complete an item move under the source collection's exclusive ownership.
    /// Call only after checking that no live draft or playback uses the source.
    /// The playlist store's pending journal protects the two-file commit.
    /// An exact post-move revision is accepted on retry, never a newer edit.
    pub(crate) fn cleanup_source_items(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.validate()?;
        if !matches!(self.target, MoveTarget::Playlist(_)) {
            return Err(conflict("Expected an item move"));
        }
        let bytes = serde_json::to_vec(self)?;
        let outbox = self.outbox(paths);
        if fs::read(&outbox)? != bytes {
            return Err(conflict("Move intent changed"));
        }
        if !self.has_receipt(paths)? {
            return Ok(false);
        }
        sync_existing_receipt(&self.inbox(paths).with_extension("move-done"))?;
        let done = outbox.with_extension("source-done");
        match fs::read(&done) {
            Ok(previous) if previous == bytes => return Ok(true),
            Ok(_) => return Err(conflict("Move completion conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let collection: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(self.source))?)?;
        collection.validate().map_err(io::Error::other)?;
        if collection.id != self.source || !collection.playlist_order.contains(&self.snapshot.id) {
            return Err(conflict("Source playlist is no longer in the collection"));
        }
        let store = PlaylistStore::new(paths, self.source, self.snapshot.id);
        store.recover()?;
        let mut loaded = store.load()?;
        let expected = self.expected_source_after_items()?;
        if loaded.externally_edited {
            return Err(conflict("Source playlist changed on disk"));
        }
        if loaded.manifest == self.snapshot {
            loaded.manifest = expected.clone();
            store.save(&mut loaded)?;
        }
        if loaded.manifest != expected {
            return Err(conflict("Source playlist changed after the move was requested"));
        }
        sync_directory(&paths.playlists_dir(self.source))?;
        persist(paths.collection_dir(self.source), done, &bytes)?;
        Ok(true)
    }

    /// Remove collection membership only after a matching durable receipt.
    /// Delete only the exact playlist pair recorded before unlinking.
    /// A durable cleanup intent permits retry after either file is removed.
    /// Caller holds the source lock and has checked the live workspace.
    #[cfg(test)]
    pub(crate) fn cleanup_source_playlist(
        &self,
        paths: &CollectionPaths,
        collection: &mut super::CollectionManifest,
    ) -> io::Result<bool> {
        self.cleanup_source_playlist_with_replacement(paths, collection, None)
    }

    pub(crate) fn cleanup_source_playlist_with_replacement(
        &self,
        paths: &CollectionPaths,
        collection: &mut super::CollectionManifest,
        replacement: Option<super::PlaylistId>,
    ) -> io::Result<bool> {
        self.validate()?;
        if replacement.is_some_and(|id| {
            !self.has_history_placement() || id == self.snapshot.id || !collection.playlist_order.contains(&id)
        }) {
            return Err(conflict("Invalid replacement playlist for move Undo or Redo"));
        }
        if self.target != MoveTarget::Collection || collection.id != self.source {
            return Err(conflict("Wrong source collection or move target"));
        }
        let bytes = serde_json::to_vec(self)?;
        let outbox = self.outbox(paths);
        if fs::read(&outbox)? != bytes {
            return Err(conflict("Move intent changed"));
        }
        if !self.has_receipt(paths)? {
            return Ok(false);
        }
        sync_existing_receipt(&self.inbox(paths).with_extension("move-done"))?;
        let done = outbox.with_extension("source-done");
        match fs::read(&done) {
            Ok(previous) if previous == bytes => {
                let intent = outbox.with_extension("source-cleanup");
                match fs::remove_file(&intent) {
                    Ok(()) => sync_directory(intent.parent().unwrap())?,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
                return Ok(true);
            }
            Ok(_) => return Err(conflict("Move completion conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let path = paths.collection_manifest(self.source);
        let disk: super::CollectionManifest = serde_json::from_slice(&fs::read(&path)?)?;
        disk.validate().map_err(io::Error::other)?;
        if disk != *collection {
            return Err(conflict("Source collection changed on disk"));
        }
        let id = self.snapshot.id;
        let json = paths.playlist_manifest(self.source, id);
        let m3u = paths.playlist_m3u8(self.source, id);
        let intent = outbox.with_extension("source-cleanup");
        let pair: (Vec<u8>, Vec<u8>) = match fs::read(&intent) {
            Ok(data) => serde_json::from_slice(&data)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let store = PlaylistStore::new(paths, self.source, id);
                store.recover()?;
                let loaded = store.load()?;
                if loaded.externally_edited || loaded.manifest != self.snapshot {
                    return Err(conflict("Source playlist changed after the move was requested"));
                }
                if disk.playlist_order.contains(&id)
                    && (disk.playlist_order.len() <= 1 || (disk.active_playlist == Some(id) && replacement.is_none()))
                {
                    return Ok(false);
                }
                let pair = (fs::read(&json)?, fs::read(&m3u)?);
                persist(paths.collection_dir(self.source), intent.clone(), &serde_json::to_vec(&pair)?)?;
                pair
            }
            Err(err) => return Err(err),
        };
        let recorded: PlaylistManifest = serde_json::from_slice(&pair.0)?;
        if recorded != self.snapshot || json.with_extension("pending.json").try_exists()? {
            return Err(conflict("Source playlist changed after the move was requested"));
        }
        // Validate both files before changing membership or deleting either.
        for (file, expected) in [(&json, &pair.0), (&m3u, &pair.1)] {
            match fs::read(file) {
                Ok(actual) if actual == *expected => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound && !disk.playlist_order.contains(&id) => {}
                Err(err) => return Err(err),
                Ok(_) => return Err(conflict("Source playlist changed after the move was requested")),
            }
        }
        if disk.playlist_order.contains(&id) {
            if disk.playlist_order.len() <= 1 || (disk.active_playlist == Some(id) && replacement.is_none()) {
                return Ok(false);
            }
            let mut next = disk;
            next.playlist_order.retain(|entry| *entry != id);
            if next.active_playlist == Some(id) {
                next.active_playlist = replacement;
            }
            next.validate().map_err(io::Error::other)?;
            write_atomic(&path, &serde_json::to_vec_pretty(&next)?)?;
            *collection = next;
        }
        // Make the unlink durable before deleting the pair. Missing files
        // are expected only after membership has been removed.
        sync_directory(&paths.collection_dir(self.source))?;
        for (file, expected) in [(&m3u, &pair.1), (&json, &pair.0)] {
            match fs::read(file) {
                Ok(actual) if actual == *expected => fs::remove_file(file)?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
                Ok(_) => return Err(conflict("Source playlist changed after the move was requested")),
            }
        }
        sync_directory(&paths.playlists_dir(self.source))?;
        persist(paths.collection_dir(self.source), done, &bytes)?;
        fs::remove_file(&intent)?;
        sync_directory(intent.parent().unwrap())?;
        Ok(true)
    }

    /// Source-side immutable barrier. It is not a completion receipt and
    /// must remain present while the destination identity is being detached.
    fn manual_resolution_path(&self, paths: &CollectionPaths) -> PathBuf {
        self.outbox(paths).with_extension("move-resolving")
    }

    /// Source-only resolution does not certify destination detachment.
    pub(crate) fn source_retained(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.marker_matches(self.outbox(paths).with_extension("move-source-retained"))
    }

    /// Source owner only. A missing destination is not proof that it never
    /// received the playlist. Keep the original and retain a permanent barrier.
    pub(crate) fn retain_source_with_missing_destination(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        let marker = self.outbox(paths).with_extension("move-source-retained");
        if fs::read(self.outbox(paths))? != bytes {
            return Err(conflict("Original move request changed"));
        }
        if self.source_retained(paths)? {
            return sync_existing_receipt(&marker);
        }
        self.ensure_not_manually_resolving(paths)?;
        if self.target != MoveTarget::Collection || self.has_history_placement() {
            return Err(conflict("Only ordinary whole-playlist moves are supported"));
        }
        super::storage::ensure_global_transfer_idle(paths)?;
        match fs::symlink_metadata(paths.collection_dir(self.destination)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
            Ok(_) => return Err(conflict("Destination collection still exists")),
        }
        if self.source_completed(paths)? || self.outbox(paths).with_extension("source-cleanup").try_exists()? {
            return Err(conflict("Removal of the original playlist has already started"));
        }
        let source: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(self.source))?)?;
        source.validate().map_err(io::Error::other)?;
        if source.id != self.source || !source.playlist_order.contains(&self.snapshot.id) {
            return Err(conflict("Original playlist is missing"));
        }
        let json = paths.playlist_manifest(self.source, self.snapshot.id);
        if json.with_extension("pending.json").try_exists()? {
            return Err(conflict("Original playlist has an unfinished save"));
        }
        let original = PlaylistStore::new(paths, self.source, self.snapshot.id).load()?;
        if original.externally_edited {
            return Err(conflict(&format!("Original playlist was edited outside {APP_DISPLAY_NAME}")));
        }
        sync_existing_receipt(&json)?;
        sync_existing_receipt(&paths.playlist_m3u8(self.source, self.snapshot.id))?;
        sync_existing_receipt(&paths.collection_manifest(self.source))?;
        persist(paths.collection_dir(self.source), marker, &bytes)
    }

    fn destination_resolution_path(&self, paths: &CollectionPaths) -> PathBuf {
        self.inbox(paths).with_extension("move-resolving-offline")
    }

    fn destination_resolution_started(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.marker_matches(self.destination_resolution_path(paths))
    }

    /// Select the journal location using the durable protective record, never
    /// merely the availability of the other collection.
    fn resolution_record(&self, paths: &CollectionPaths, extension: &str) -> io::Result<PathBuf> {
        if self.destination_resolution_started(paths)? {
            Ok(self.inbox(paths).with_extension(extension))
        } else {
            Ok(self.outbox(paths).with_extension(extension))
        }
    }

    fn resolution_root(&self, paths: &CollectionPaths) -> io::Result<PathBuf> {
        Ok(paths.collection_dir(if self.destination_resolution_started(paths)? {
            self.destination
        } else {
            self.source
        }))
    }

    /// Destination owner only. Do not treat an inaccessible source as absent.
    /// A returned source must be exclusively acquired by a later integration
    /// path before retrying an incomplete resolution.
    pub(crate) fn keep_destination_with_missing_source(&self, paths: &CollectionPaths) -> io::Result<()> {
        self.validate()?;
        if self.target != MoveTarget::Collection || self.has_history_placement() {
            return Err(conflict("Only ordinary whole-playlist moves are supported"));
        }
        super::storage::ensure_global_transfer_idle(paths)?;
        match fs::symlink_metadata(paths.collection_dir(self.source)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
            Ok(_) => return Err(conflict("Source collection still exists")),
        }
        let receipt = self.inbox(paths).with_extension("move-done");
        if !self.marker_matches(receipt.clone())? || self.rejected(paths)? {
            return Err(conflict("Received move has no unambiguous confirmation"));
        }
        sync_existing_receipt(&receipt)?;
        let marker = self.destination_resolution_path(paths);
        if !self.destination_resolution_started(paths)? {
            let destination: super::CollectionManifest =
                serde_json::from_slice(&fs::read(paths.collection_manifest(self.destination))?)?;
            destination.validate().map_err(io::Error::other)?;
            if destination.id != self.destination || !destination.playlist_order.contains(&self.snapshot.id) {
                return Err(conflict("Received playlist is missing"));
            }
            let json = paths.playlist_manifest(self.destination, self.snapshot.id);
            if json.with_extension("pending.json").try_exists()? {
                return Err(conflict("Received playlist has an unfinished save"));
            }
            let original = PlaylistStore::new(paths, self.destination, self.snapshot.id).load()?;
            if original.externally_edited {
                return Err(conflict(&format!("Received playlist was edited outside {APP_DISPLAY_NAME}")));
            }
            sync_existing_receipt(&json)?;
            sync_existing_receipt(&paths.playlist_m3u8(self.destination, self.snapshot.id))?;
            persist(paths.collection_dir(self.destination), marker.clone(), &serde_json::to_vec(self)?)?;
        }
        sync_existing_receipt(&marker)?;
        self.commit_keep_both_destination(paths)
    }

    fn ensure_not_manually_resolving(&self, paths: &CollectionPaths) -> io::Result<()> {
        if self.destination_resolution_started(paths)? {
            return Err(conflict("Received playlist is being retained manually"));
        }
        if self.source_retained(paths)? {
            return Err(conflict("Original playlist was retained manually"));
        }
        match fs::read(self.manual_resolution_path(paths)) {
            Ok(bytes) if bytes == serde_json::to_vec(self)? => Err(conflict("Move is awaiting manual resolution")),
            Ok(_) => Err(conflict("Manual move resolution record conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Only call while holding exclusive access to both collections.
    /// Retrying an identical barrier is idempotent.
    fn begin_keep_both_resolution(&self, paths: &CollectionPaths) -> io::Result<()> {
        let path = self.manual_resolution_path(paths);
        let bytes = serde_json::to_vec(self)?;
        match fs::read(&path) {
            Ok(existing) if existing == bytes => return sync_existing_receipt(&path),
            Ok(_) => return Err(conflict("Manual move resolution record conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        self.check_keep_both_playlists(paths)?;
        if self.source_retained(paths)? {
            sync_existing_receipt(&self.outbox(paths).with_extension("move-source-retained"))?;
        }
        persist(paths.collection_dir(self.source), path, &bytes)
    }

    /// Prepare a detached destination pair under both collection locks.
    /// The original membership and files remain intact until the later commit
    /// step. The durable plan fixes the new identities across retries.
    fn prepare_keep_both_destination(&self, paths: &CollectionPaths) -> io::Result<LoadedPlaylist> {
        if self.destination_resolution_started(paths)? {
            sync_existing_receipt(&self.destination_resolution_path(paths))?;
        } else {
            self.begin_keep_both_resolution(paths)?;
        }
        let plan = self.resolution_record(paths, "move-detach-plan")?;
        let original = PlaylistStore::new(paths, self.destination, self.snapshot.id).load()?;
        if original.externally_edited {
            return Err(conflict(&format!("Received playlist was edited outside {APP_DISPLAY_NAME}")));
        }
        let (before, detached): (PlaylistManifest, PlaylistManifest) = match fs::read(&plan) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let mut detached = original.manifest.clone();
                detached.id = super::PlaylistId::new();
                detached.revision = 1;
                for entry in &mut detached.entries {
                    let old = entry.id;
                    entry.id = PlaylistItemId::new();
                    if detached.current == Some(old) {
                        detached.current = Some(entry.id);
                    }
                }
                detached.validate().map_err(io::Error::other)?;
                let pair = (original.manifest.clone(), detached);
                persist(self.resolution_root(paths)?, plan.clone(), &serde_json::to_vec(&pair)?)?;
                pair
            }
            Err(err) => return Err(err),
        };
        detached.validate().map_err(io::Error::other)?;
        let mut normalized = detached.clone();
        normalized.id = before.id;
        normalized.revision = before.revision;
        if detached.id == before.id || detached.entries.len() != before.entries.len() {
            return Err(conflict("Invalid detached playlist identities"));
        }
        for (entry, old) in normalized.entries.iter_mut().zip(&before.entries) {
            if before.entries.iter().any(|previous| previous.id == entry.id) {
                return Err(conflict("Detached playlist reuses an original item identity"));
            }
            if normalized.current == Some(entry.id) {
                normalized.current = Some(old.id);
            }
            entry.id = old.id;
        }
        if before != original.manifest || normalized != before || detached.revision != 1 {
            return Err(conflict("Received playlist or detachment plan changed"));
        }
        sync_existing_receipt(&plan)?;
        let store = PlaylistStore::new(paths, self.destination, detached.id);
        store.recover()?;
        let json = paths.playlist_manifest(self.destination, detached.id);
        let m3u = paths.playlist_m3u8(self.destination, detached.id);
        if json.try_exists()? || m3u.try_exists()? {
            let loaded = store.load()?;
            if loaded.externally_edited || loaded.manifest != detached {
                return Err(conflict("Detached playlist conflicts with existing data"));
            }
            sync_directory(&paths.playlists_dir(self.destination))?;
            return Ok(loaded);
        }
        store.create(detached)
    }

    /// A committed resolution may still need its old destination pair cleaned.
    pub(crate) fn manual_cleanup_pending(&self, paths: &CollectionPaths) -> io::Result<bool> {
        Ok(self.manually_resolved(paths)?
            && !self.marker_matches(self.resolution_record(paths, "move-detach-cleaned")?)?)
    }

    /// Manual resolution is distinct from successful source removal.
    pub(crate) fn manually_resolved(&self, paths: &CollectionPaths) -> io::Result<bool> {
        let done = self.resolution_record(paths, "move-resolved")?;
        if !self.marker_matches(done)? {
            return Ok(false);
        }
        if !self.destination_resolution_started(paths)? && !self.marker_matches(self.manual_resolution_path(paths))? {
            return Err(conflict("Manual move resolution has no protective record"));
        }
        Ok(true)
    }

    /// Both collection owners must be exclusively held, with no live drafts.
    /// Record the old destination pair before changing membership. No source
    /// playlist is removed here.
    pub(crate) fn commit_keep_both_destination(&self, paths: &CollectionPaths) -> io::Result<()> {
        if self.destination_resolution_started(paths)? {
            match fs::symlink_metadata(paths.collection_dir(self.source)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
                Ok(_) => return Err(conflict("Source collection returned during resolution")),
            }
        }
        if self.manually_resolved(paths)? {
            return self.cleanup_keep_both_destination(paths);
        }
        super::storage::ensure_global_transfer_idle(paths)?;
        if !self.resolution_has_receipt(paths)? {
            return Err(conflict("Received move has no unambiguous confirmation"));
        }
        if !self.destination_resolution_started(paths)? {
            if !self.marker_matches(self.outbox(paths))? {
                return Err(conflict("Original move request is missing"));
            }
            if self.source_completed(paths)? || self.outbox(paths).with_extension("source-cleanup").try_exists()? {
                return Err(conflict("Removal of the original playlist has already started"));
            }
        }
        let detached = self.prepare_keep_both_destination(paths)?;
        if !self.destination_resolution_started(paths)? {
            let source: super::CollectionManifest =
                serde_json::from_slice(&fs::read(paths.collection_manifest(self.source))?)?;
            source.validate().map_err(io::Error::other)?;
            if source.id != self.source
                || !source.playlist_order.contains(&self.snapshot.id)
                || self.outbox(paths).with_extension("source-cleanup").try_exists()?
                || self.source_completed(paths)?
            {
                return Err(conflict("Original playlist is no longer available for resolution"));
            }
        }
        let path = paths.collection_manifest(self.destination);
        let mut destination: super::CollectionManifest = serde_json::from_slice(&fs::read(&path)?)?;
        destination.validate().map_err(io::Error::other)?;
        if destination.id != self.destination {
            return Err(conflict("Destination collection identity changed"));
        }
        let old = self.snapshot.id;
        let new = detached.manifest.id;
        let cleanup = self.resolution_record(paths, "move-detach-cleanup")?;
        let json = paths.playlist_manifest(self.destination, old);
        let m3u = paths.playlist_m3u8(self.destination, old);
        let pair = (fs::read(&json)?, fs::read(&m3u)?);
        persist(self.resolution_root(paths)?, cleanup, &serde_json::to_vec(&pair)?)?;
        match (destination.playlist_order.contains(&old), destination.playlist_order.contains(&new)) {
            (true, false) => {
                for id in &mut destination.playlist_order {
                    if *id == old {
                        *id = new;
                    }
                }
                if destination.active_playlist == Some(old) {
                    destination.active_playlist = Some(new);
                }
                destination.validate().map_err(io::Error::other)?;
                write_atomic(&path, &serde_json::to_vec_pretty(&destination)?)?;
            }
            (false, true) => {} // Membership was already committed before interruption.
            _ => return Err(conflict("Destination playlist membership conflicts with resolution")),
        }
        sync_directory(&paths.collection_dir(self.destination))?;
        persist(
            self.resolution_root(paths)?,
            self.resolution_record(paths, "move-resolved")?,
            &serde_json::to_vec(self)?,
        )?;
        self.cleanup_keep_both_destination(paths)
    }

    /// Retryable cleanup of the exact old destination pair, never media files.
    /// Both collection owners must remain exclusively held.
    fn cleanup_keep_both_destination(&self, paths: &CollectionPaths) -> io::Result<()> {
        if !self.manually_resolved(paths)? {
            return Err(conflict("Manual move resolution is not committed"));
        }
        sync_existing_receipt(&self.resolution_record(paths, "move-resolved")?)?;
        let finished = self.resolution_record(paths, "move-detach-cleaned")?;
        if self.marker_matches(finished.clone())? {
            return sync_existing_receipt(&finished);
        }
        let cleanup = self.resolution_record(paths, "move-detach-cleanup")?;
        let pair: (Vec<u8>, Vec<u8>) = serde_json::from_slice(&fs::read(&cleanup)?)?;
        sync_existing_receipt(&cleanup)?;
        let plan = self.resolution_record(paths, "move-detach-plan")?;
        let (before, detached): (PlaylistManifest, PlaylistManifest) = serde_json::from_slice(&fs::read(&plan)?)?;
        sync_existing_receipt(&plan)?;
        before.validate().map_err(io::Error::other)?;
        detached.validate().map_err(io::Error::other)?;
        let old = self.snapshot.id;
        let destination: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(self.destination))?)?;
        destination.validate().map_err(io::Error::other)?;
        if destination.id != self.destination
            || before.id != old
            || detached.id == old
            || !destination.playlist_order.contains(&detached.id)
            || destination.playlist_order.contains(&old)
            || serde_json::from_slice::<PlaylistManifest>(&pair.0)? != before
        {
            return Err(conflict("Destination membership conflicts with manual move cleanup"));
        }
        // A missing or changed replacement must not lead to deletion of
        // the remaining original evidence.
        let replacement = PlaylistStore::new(paths, self.destination, detached.id).load()?;
        if replacement.externally_edited || replacement.manifest != detached {
            return Err(conflict("Detached destination playlist changed before cleanup"));
        }
        sync_existing_receipt(&paths.playlist_manifest(self.destination, detached.id))?;
        sync_existing_receipt(&paths.playlist_m3u8(self.destination, detached.id))?;
        let json = paths.playlist_manifest(self.destination, old);
        let m3u = paths.playlist_m3u8(self.destination, old);
        if json.with_extension("pending.json").try_exists()? {
            return Err(conflict("Old destination playlist has an unfinished save"));
        }
        // Validate both files before deleting either one.
        for (file, expected) in [(&json, &pair.0), (&m3u, &pair.1)] {
            match fs::read(file) {
                Ok(actual) if actual == *expected => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
                Ok(_) => return Err(conflict("Old destination playlist changed after resolution")),
            }
        }
        sync_directory(&paths.collection_dir(self.destination))?;
        for (file, expected) in [(&m3u, &pair.1), (&json, &pair.0)] {
            match fs::read(file) {
                Ok(actual) if actual == *expected => fs::remove_file(file)?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
                Ok(_) => return Err(conflict("Old destination playlist changed after resolution")),
            }
        }
        sync_directory(&paths.playlists_dir(self.destination))?;
        persist(self.resolution_root(paths)?, finished, &serde_json::to_vec(self)?)
    }

    /// Advisory preflight for a future explicit keep-both resolution. This
    /// does not authorize writes: the checks must be repeated under both
    /// collection owners' exclusive access before committing a resolution.
    pub(crate) fn check_keep_both_playlists(&self, paths: &CollectionPaths) -> io::Result<()> {
        if self.target != MoveTarget::Collection || self.has_history_placement() {
            return Err(conflict("Only ordinary whole-playlist moves are supported"));
        }
        super::storage::ensure_global_transfer_idle(paths)?;
        if !self.marker_matches(self.outbox(paths))?
            || !self.resolution_has_receipt(paths)?
            || self.source_completed(paths)?
        {
            return Err(conflict("The move is not awaiting source removal"));
        }
        if self.outbox(paths).with_extension("source-cleanup").try_exists()? {
            return Err(conflict("Removal of the original playlist has already started"));
        }
        for collection in [self.source, self.destination] {
            let manifest: super::CollectionManifest =
                serde_json::from_slice(&fs::read(paths.collection_manifest(collection))?)?;
            manifest.validate().map_err(io::Error::other)?;
            if manifest.id != collection || !manifest.playlist_order.contains(&self.snapshot.id) {
                return Err(conflict("One of the playlists is no longer in its collection"));
            }
            if paths.playlist_manifest(collection, self.snapshot.id).with_extension("pending.json").try_exists()? {
                return Err(conflict("A playlist has an unfinished save"));
            }
            let loaded = PlaylistStore::new(paths, collection, self.snapshot.id).load()?;
            if loaded.externally_edited {
                return Err(conflict(&format!("One of the playlists was edited outside {APP_DISPLAY_NAME}")));
            }
        }
        Ok(())
    }

    /// Source owner only. A matching receipt is necessary, but not sufficient:
    /// session integration must also check runtime state and transact deletion.
    #[cfg(test)]
    pub(crate) fn acknowledged_source_unchanged(&self, paths: &CollectionPaths) -> io::Result<bool> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if fs::read(self.outbox(paths))? != bytes {
            return Err(conflict("Move intent changed"));
        }
        match fs::read(self.inbox(paths).with_extension("move-done")) {
            Ok(receipt) if receipt == bytes => {}
            Ok(_) => return Err(conflict("Move receipt conflicts with request")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        }
        let disk = PlaylistStore::new(paths, self.source, self.snapshot.id).load()?;
        Ok(!disk.externally_edited && disk.manifest == self.snapshot)
    }
}

/// Do not accept a returning identity while its previous outgoing move is
/// still pending, even if the original pair has already been unlinked.
pub(crate) fn pending_source_overlaps(
    paths: &CollectionPaths,
    collection: CollectionId,
    playlist: super::PlaylistId,
    ids: &[PlaylistItemId],
) -> io::Result<bool> {
    let incoming: std::collections::HashSet<_> = ids.iter().copied().collect();
    Ok(requests(paths, collection, false)?.iter().any(|request| {
        request.snapshot.id == playlist
            || match request.target {
                MoveTarget::Collection => request.snapshot.entries.iter().any(|entry| incoming.contains(&entry.id)),
                MoveTarget::Playlist(_) => request.selected.iter().any(|id| incoming.contains(id)),
            }
    }))
}

/// Recently received identities may not be moved again until the previous
/// source has completed removal. This prevents a round-trip from mistaking
/// the original, still-existing playlist for a successful return import.
pub(crate) fn unfinished_import(
    paths: &CollectionPaths,
    collection: CollectionId,
    playlist: super::PlaylistId,
    selected: Option<&[PlaylistItemId]>,
) -> io::Result<bool> {
    let inbox = paths.collection_dir(collection).join("inbox");
    let entries = match fs::read_dir(inbox) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("move-done") {
            continue;
        }
        let bytes = fs::read(&path)?;
        let request: MoveRequest = serde_json::from_slice(&bytes)?;
        request.validate()?;
        if request.destination != collection
            || request.inbox(paths).with_extension("move-done") != path
            || serde_json::to_vec(&request)? != bytes
        {
            return Err(conflict("Invalid move confirmation"));
        }
        let relevant = match request.target {
            MoveTarget::Collection => request.snapshot.id == playlist,
            MoveTarget::Playlist(id) => {
                id == playlist
                    && selected.is_none_or(|selected| request.selected.iter().any(|id| selected.contains(id)))
            }
        };
        if relevant && !request.source_completed(paths)? && !request.manually_resolved(paths)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Read terminal move receipts without changing protocol state.
pub(super) fn move_history(
    paths: &CollectionPaths,
    collection: CollectionId,
) -> io::Result<Vec<super::transaction_history::HistoryRow>> {
    use super::transaction_history::{HistoryRow, records, terminal_time};
    let mut rows = Vec::new();
    for (directory, extensions) in
        [("outbox", &["source-done", "move-rejected"][..]), ("inbox", &["move-done", "move-rejected"][..])]
    {
        for path in records(paths, collection, directory, extensions)? {
            let request: MoveRequest = serde_json::from_slice(&fs::read(&path)?)?;
            request.validate()?;
            let base = if directory == "outbox" { request.outbox(paths) } else { request.inbox(paths) };
            if base.with_extension(path.extension().unwrap()) != path {
                continue;
            }
            // Manual resolution has a different terminal protocol, not a successful move.
            if request.manually_resolved(paths)? || request.source_retained(paths)? {
                continue;
            }
            let status = match request.state(paths) {
                Ok(MoveState::Completed) => "Committed",
                Ok(MoveState::Cancelled) => "Cancelled",
                Ok(_) => continue,
                Err(err) => {
                    log::warn!("Could not classify historical move {}: {err}", request.id);
                    continue;
                }
            };
            if directory == "inbox" && base.try_exists()? {
                continue;
            }
            if (status == "Cancelled") != path.extension().is_some_and(|ext| ext == "move-rejected") {
                continue;
            }
            let label = match request.target {
                MoveTarget::Collection => format!("Move playlist '{}'", request.snapshot.name),
                MoveTarget::Playlist(_) => {
                    format!("Move {} items from '{}'", request.selected.len(), request.snapshot.name)
                }
            };
            let source_terminal = request.outbox(paths).with_extension(if status == "Cancelled" {
                "move-rejected"
            } else {
                "source-done"
            });
            let destination_terminal =
                request.inbox(paths).with_extension(if status == "Cancelled" { "move-rejected" } else { "move-done" });
            let terminal_at = terminal_time(&[&source_terminal, &destination_terminal]);
            rows.push(HistoryRow {
                terminal_at,
                key: format!("move-{}", request.id),
                label: format!("{label} - {} → {}", request.source, request.destination),
                status,
            });
        }
    }
    Ok(rows)
}

/// Read immutable, correctly addressed request files. Invalid requests stay
/// on disk for diagnostics; they cannot become destructive operations.
pub(crate) fn requests(
    paths: &CollectionPaths,
    collection: CollectionId,
    inbound: bool,
) -> io::Result<Vec<MoveRequest>> {
    read_move_requests(paths, collection, inbound, false)
}

/// Include committed resolutions with unfinished cleanup for diagnostics only.
pub(crate) fn outgoing_move_status_requests(
    paths: &CollectionPaths,
    collection: CollectionId,
) -> io::Result<Vec<MoveRequest>> {
    read_move_requests(paths, collection, false, true)
}

fn read_move_requests(
    paths: &CollectionPaths,
    collection: CollectionId,
    inbound: bool,
    include_cleanup: bool,
) -> io::Result<Vec<MoveRequest>> {
    let root = paths.collection_dir(collection).join(if inbound { "inbox" } else { "outbox" });
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut result = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("move") || !entry.file_type()?.is_file() {
            continue;
        }
        // Completed source requests are immutable history. The caller still
        // verifies a matching completion before skipping any loaded request.
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let request: MoveRequest = match serde_json::from_slice(&bytes) {
            Ok(request) => request,
            Err(err) => {
                log::warn!("Invalid transfer request {}: {err}", path.display());
                continue;
            }
        };
        let expected = if inbound { request.inbox(paths) } else { request.outbox(paths) };
        if expected != path
            || (if inbound { request.destination } else { request.source }) != collection
            || request.validate().is_err()
            || serde_json::to_vec(&request)? != bytes
        {
            log::warn!("Invalid transfer request retained: {}", path.display());
            continue;
        }
        if include_cleanup && request.manual_cleanup_pending(paths)? {
            result.push(request);
            continue;
        }
        if request.manually_resolved(paths)?
            || request.rejection_delivered(paths)?
            || (!inbound && (request.source_completed(paths)? || request.source_retained(paths)?))
        {
            continue;
        }
        result.push(request);
    }
    result.sort_by_key(|request| request.id);
    Ok(result)
}

/// Include received moves whose incoming request was already removed after
/// notification. These receipts still protect destination items until the
/// source completes cleanup. This reader is for diagnostics, not execution.
pub(crate) fn incoming_move_status_requests(
    paths: &CollectionPaths,
    collection: CollectionId,
) -> io::Result<Vec<MoveRequest>> {
    let mut result = requests(paths, collection, true)?;
    let inbox = paths.collection_dir(collection).join("inbox");
    let entries = match fs::read_dir(inbox) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(result),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("move-done") {
            continue;
        }
        let bytes = fs::read(&path)?;
        let request: MoveRequest = serde_json::from_slice(&bytes)?;
        request.validate()?;
        if request.destination != collection
            || request.inbox(paths).with_extension("move-done") != path
            || serde_json::to_vec(&request)? != bytes
        {
            return Err(conflict("Invalid move confirmation"));
        }
        if !request.source_completed(paths)?
            && !request.manually_resolved(paths)?
            && !result.iter().any(|row| row.id == request.id)
        {
            result.push(request);
        }
    }
    result.sort_by_key(|request| request.id);
    Ok(result)
}

/// Strict reader for maintenance; unlike the transfer UI, never skip corrupt requests.
pub(super) fn protect_cache_request(
    paths: &CollectionPaths,
    collection: CollectionId,
    inbound: bool,
    path: &std::path::Path,
    protection: &mut crate::playlist::HistoryCacheProtection,
) -> io::Result<()> {
    let request: MoveRequest = serde_json::from_slice(&fs::read(path)?)?;
    request.validate()?;
    let mut expected = if inbound { request.inbox(paths) } else { request.outbox(paths) };
    if inbound && path.extension().is_some_and(|ext| ext == "move-import") {
        expected.set_extension("move-import");
    }
    if expected != path || collection != if inbound { request.destination } else { request.source } {
        return Err(conflict("Invalid cache protection move request path"));
    }
    if path.extension().is_some_and(|ext| ext == "move")
        && (request.source_completed(paths)?
            || request.rejection_delivered(paths)?
            || request.manually_resolved(paths)?)
    {
        return Ok(());
    }
    protection.playlists.insert(request.snapshot.id);
    if let MoveTarget::Playlist(id) = request.target {
        protection.playlists.insert(id);
    }
    Ok(())
}

// One writer per intent/receipt, enforced by the caller's collection lock.
fn persist(root: PathBuf, path: PathBuf, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| conflict("Missing transfer directory"))?;
    create_dir_all_durable(parent)?;
    sync_directory(&root)?;
    match fs::read(&path) {
        Ok(existing) if existing == bytes => sync_directory(parent),
        Ok(_) => Err(conflict("Transfer ID already exists with different contents")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => write_atomic(&path, bytes),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{CollectionManifest, PlaylistEntry};
    use super::*;
    use crate::engine::MediaSource;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn move_protocol_cancellation_preserves_source_and_replays_notification() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-cancel-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let mut source = CollectionManifest::new("Source".into());
        let mut destination = CollectionManifest::new("Destination".into());
        let playlist = PlaylistManifest::new("Videos".into());
        source.playlist_order.push(playlist.id);
        let store = PlaylistStore::new(&paths, source.id, playlist.id);
        let loaded = store.create(playlist).unwrap();
        for collection in [&source, &destination] {
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request =
            MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                .unwrap();
        request.stage(&paths, &loaded).unwrap();
        assert_eq!(request.state(&paths).unwrap(), MoveState::Pending);
        assert!(request.request_cancel(&paths).unwrap());
        assert_eq!(request.state(&paths).unwrap(), MoveState::CancellationRequested);
        assert_eq!(requests(&paths, source.id, false).unwrap().len(), 1);
        assert!(request.import_destination(&paths, &mut destination).unwrap().is_none());
        assert!(request.rejected(&paths).unwrap());
        assert_eq!(request.state(&paths).unwrap(), MoveState::Cancelled);
        assert!(!request.has_receipt(&paths).unwrap());
        assert!(requests(&paths, source.id, false).unwrap().is_empty());
        assert!(requests(&paths, destination.id, true).unwrap().is_empty());
        // Simulate interruption before delivery of the rejection to the source.
        fs::remove_file(request.outbox(&paths).with_extension("move-rejected")).unwrap();
        assert_eq!(request.state(&paths).unwrap(), MoveState::CancellationRequested);
        assert_eq!(requests(&paths, destination.id, true).unwrap().len(), 1);
        assert!(request.reject(&paths).unwrap());
        assert_eq!(request.state(&paths).unwrap(), MoveState::Cancelled);
        assert!(requests(&paths, source.id, false).unwrap().is_empty());
        assert!(request.import_destination(&paths, &mut destination).unwrap().is_none());
        assert_eq!(store.load().unwrap().manifest, loaded.manifest);
        assert!(destination.playlist_order.is_empty());
        // A started import is not cancellable, even before writing the pair.
        let next = MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
            .unwrap();
        next.stage(&paths, &loaded).unwrap();
        next.publish(&paths).unwrap();
        next.begin_import(&paths).unwrap();
        assert_eq!(next.state(&paths).unwrap(), MoveState::ImportStarted);
        assert!(!next.request_cancel(&paths).unwrap());
        assert!(!next.reject(&paths).unwrap());
        assert!(next.import_destination(&paths, &mut destination).unwrap().is_some());
        assert!(next.has_receipt(&paths).unwrap());
        assert_eq!(next.state(&paths).unwrap(), MoveState::Received);
    }

    #[test]
    fn move_protocol_manual_resolution_barrier_preserves_both_playlists() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-resolve-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let mut source = CollectionManifest::new("Source".into());
        let mut destination = CollectionManifest::new("Destination".into());
        let playlist = PlaylistManifest::new("Videos".into());
        let other = PlaylistManifest::new("Other".into());
        source.playlist_order.extend([other.id, playlist.id]);
        source.active_playlist = Some(other.id);
        PlaylistStore::new(&paths, source.id, other.id).create(other).unwrap();
        let store = PlaylistStore::new(&paths, source.id, playlist.id);
        let loaded = store.create(playlist).unwrap();
        for collection in [&source, &destination] {
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request =
            MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                .unwrap();
        request.stage(&paths, &loaded).unwrap();
        assert!(request.begin_keep_both_resolution(&paths).is_err());
        request.publish(&paths).unwrap();
        let received = request.import_destination(&paths, &mut destination).unwrap().unwrap();
        request.notify_source(&paths).unwrap();
        request.begin_keep_both_resolution(&paths).unwrap();
        request.begin_keep_both_resolution(&paths).unwrap();
        assert!(!request.source_completed(&paths).unwrap());
        assert!(request.publish(&paths).is_err());
        assert!(request.import_destination(&paths, &mut destination).is_err());
        assert!(request.request_cancel(&paths).is_err());
        assert!(request.cleanup_source_playlist(&paths, &mut source).is_err());
        assert!(unfinished_import(&paths, destination.id, loaded.manifest.id, None).unwrap());
        assert_eq!(store.load().unwrap().manifest, loaded.manifest);
        assert_eq!(
            PlaylistStore::new(&paths, destination.id, loaded.manifest.id).load().unwrap().manifest,
            received.manifest
        );
        assert!(source.playlist_order.contains(&loaded.manifest.id));
        assert!(destination.playlist_order.contains(&loaded.manifest.id));
        // A conflicting marker must also stop ordinary processing and remain intact.
        let marker = request.manual_resolution_path(&paths);
        write_atomic(&marker, b"conflicting resolution").unwrap();
        assert!(request.begin_keep_both_resolution(&paths).is_err());
        assert!(request.cleanup_source_playlist(&paths, &mut source).is_err());
        assert_eq!(fs::read(marker).unwrap(), b"conflicting resolution");
    }

    #[test]
    fn move_protocol_retain_source_when_destination_missing() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-retain-source-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let mut source = CollectionManifest::new("Source".into());
        let mut destination = CollectionManifest::new("Destination".into());
        let playlist = PlaylistManifest::new("Videos".into());
        let other = PlaylistManifest::new("Other".into());
        source.playlist_order.extend([other.id, playlist.id]);
        source.active_playlist = Some(other.id);
        PlaylistStore::new(&paths, source.id, other.id).create(other).unwrap();
        let store = PlaylistStore::new(&paths, source.id, playlist.id);
        let loaded = store.create(playlist).unwrap();
        for collection in [&source, &destination] {
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request =
            MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                .unwrap();
        request.stage(&paths, &loaded).unwrap();
        request.publish(&paths).unwrap();
        request.import_destination(&paths, &mut destination).unwrap().unwrap();
        request.notify_source(&paths).unwrap();
        assert!(request.retain_source_with_missing_destination(&paths).is_err());
        let destination_dir = paths.collection_dir(destination.id);
        let removed = temp.0.join("offline-destination");
        fs::rename(&destination_dir, &removed).unwrap();
        request.retain_source_with_missing_destination(&paths).unwrap();
        request.retain_source_with_missing_destination(&paths).unwrap();
        assert!(request.source_retained(&paths).unwrap());
        assert!(!request.manually_resolved(&paths).unwrap());
        assert!(requests(&paths, source.id, false).unwrap().is_empty());
        assert_eq!(store.load().unwrap().manifest, loaded.manifest);
        fs::rename(&removed, &destination_dir).unwrap();
        assert!(request.publish(&paths).is_err());
        assert!(request.cleanup_source_playlist(&paths, &mut source).is_err());
        assert!(unfinished_import(&paths, destination.id, loaded.manifest.id, None).unwrap());
        assert_eq!(incoming_move_status_requests(&paths, destination.id).unwrap(), vec![request.clone()]);
        assert!(request.resolution_has_receipt(&paths).unwrap());
        assert!(request.has_receipt(&paths).is_err());
        request.commit_keep_both_destination(&paths).unwrap();
        assert!(request.manually_resolved(&paths).unwrap());
        assert!(incoming_move_status_requests(&paths, destination.id).unwrap().is_empty());
        assert_eq!(store.load().unwrap().manifest, loaded.manifest);
    }

    #[test]
    fn move_protocol_keep_destination_when_source_missing() {
        for interrupted in [false, true] {
            let temp = Temp(std::env::temp_dir().join(format!("mav-retain-destination-{}", Uuid::new_v4())));
            let paths = CollectionPaths::new(&temp.0);
            let mut source = CollectionManifest::new("Source".into());
            let mut destination = CollectionManifest::new("Destination".into());
            let mut playlist = PlaylistManifest::new("Videos".into());
            let entry = PlaylistEntry::new(MediaSource::File(temp.0.join("video.mp4")));
            playlist.current = Some(entry.id);
            playlist.entries.push(entry);
            let other = PlaylistManifest::new("Other".into());
            source.playlist_order.extend([other.id, playlist.id]);
            source.active_playlist = Some(other.id);
            PlaylistStore::new(&paths, source.id, other.id).create(other).unwrap();
            let store = PlaylistStore::new(&paths, source.id, playlist.id);
            let loaded = store.create(playlist).unwrap();
            for collection in [&source, &destination] {
                write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap())
                    .unwrap();
            }
            let request =
                MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                    .unwrap();
            request.stage(&paths, &loaded).unwrap();
            request.publish(&paths).unwrap();
            request.import_destination(&paths, &mut destination).unwrap().unwrap();
            request.notify_source(&paths).unwrap();
            assert!(request.keep_destination_with_missing_source(&paths).is_err());
            let source_dir = paths.collection_dir(source.id);
            let removed = temp.0.join("offline-source");
            fs::rename(&source_dir, &removed).unwrap();
            let prepared = if interrupted {
                // Simulate interruption after preparing the replacement, but
                // before committing collection membership.
                persist(
                    paths.collection_dir(destination.id),
                    request.destination_resolution_path(&paths),
                    &serde_json::to_vec(&request).unwrap(),
                )
                .unwrap();
                let prepared = request.prepare_keep_both_destination(&paths).unwrap();
                assert!(!request.manually_resolved(&paths).unwrap());
                Some(prepared.manifest)
            } else {
                None
            };
            request.keep_destination_with_missing_source(&paths).unwrap();
            request.keep_destination_with_missing_source(&paths).unwrap();
            assert!(request.manually_resolved(&paths).unwrap());
            assert!(!source_dir.exists());
            let disk: CollectionManifest =
                serde_json::from_slice(&fs::read(paths.collection_manifest(destination.id)).unwrap()).unwrap();
            assert_eq!(disk.playlist_order.len(), 1);
            let new_id = disk.playlist_order[0];
            assert_ne!(new_id, loaded.manifest.id);
            let detached = PlaylistStore::new(&paths, destination.id, new_id).load().unwrap();
            if let Some(prepared) = prepared {
                assert_eq!(detached.manifest, prepared);
            }
            assert_ne!(detached.manifest.entries[0].id, loaded.manifest.entries[0].id);
            assert_eq!(detached.manifest.entries[0].source, loaded.manifest.entries[0].source);
            assert!(!unfinished_import(&paths, destination.id, new_id, None).unwrap());
            assert!(incoming_move_status_requests(&paths, destination.id).unwrap().is_empty());
            fs::rename(&removed, &source_dir).unwrap();
            assert!(request.publish(&paths).is_err());
            assert!(request.cleanup_source_playlist(&paths, &mut source).is_err());
            assert!(requests(&paths, source.id, false).unwrap().is_empty());
            assert_eq!(store.load().unwrap().manifest, loaded.manifest);
        }
    }

    #[test]
    fn move_protocol_keep_both_prepares_stable_detached_identity() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-detach-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let mut source = CollectionManifest::new("Source".into());
        let mut destination = CollectionManifest::new("Destination".into());
        let mut playlist = PlaylistManifest::new("Videos".into());
        let mut entry = PlaylistEntry::new(MediaSource::File(temp.0.join("video.mp4")));
        entry.custom_title = Some("My title".into());
        playlist.current = Some(entry.id);
        playlist.position = Some(12.0);
        playlist.entries.push(entry);
        source.playlist_order.push(playlist.id);
        source.active_playlist = Some(playlist.id);
        let loaded = PlaylistStore::new(&paths, source.id, playlist.id).create(playlist).unwrap();
        for collection in [&source, &destination] {
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request =
            MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                .unwrap();
        request.stage(&paths, &loaded).unwrap();
        request.publish(&paths).unwrap();
        let received = request.import_destination(&paths, &mut destination).unwrap().unwrap();
        request.notify_source(&paths).unwrap();
        let detached = request.prepare_keep_both_destination(&paths).unwrap();
        assert_ne!(detached.manifest.id, received.manifest.id);
        assert_ne!(detached.manifest.entries[0].id, received.manifest.entries[0].id);
        assert_eq!(detached.manifest.current, Some(detached.manifest.entries[0].id));
        assert_eq!(detached.manifest.position, received.manifest.position);
        assert_eq!(detached.manifest.entries[0].custom_title, received.manifest.entries[0].custom_title);
        assert_eq!(detached.manifest.entries[0].source, received.manifest.entries[0].source);
        assert_eq!(request.prepare_keep_both_destination(&paths).unwrap().manifest, detached.manifest);
        assert!(!destination.playlist_order.contains(&detached.manifest.id));
        assert_eq!(
            PlaylistStore::new(&paths, destination.id, received.manifest.id).load().unwrap().manifest,
            received.manifest
        );
        assert_eq!(PlaylistStore::new(&paths, source.id, loaded.manifest.id).load().unwrap().manifest, loaded.manifest);
        assert!(request.cleanup_source_playlist(&paths, &mut source).is_err());
        let store = PlaylistStore::new(&paths, destination.id, detached.manifest.id);
        let mut changed = store.load().unwrap();
        changed.manifest.name = "Changed".into();
        store.save(&mut changed).unwrap();
        assert!(request.prepare_keep_both_destination(&paths).is_err());
        assert_eq!(store.load().unwrap().manifest, changed.manifest);
    }

    #[test]
    fn move_protocol_keep_both_commits_membership() {
        for interrupted in [false, true] {
            let temp = Temp(std::env::temp_dir().join(format!("mav-detach-{}", Uuid::new_v4())));
            let paths = CollectionPaths::new(&temp.0);
            let mut source = CollectionManifest::new("Source".into());
            let mut destination = CollectionManifest::new("Destination".into());
            let mut playlist = PlaylistManifest::new("Videos".into());
            let mut entry = PlaylistEntry::new(MediaSource::File(temp.0.join("video.mp4")));
            entry.custom_title = Some("My title".into());
            playlist.current = Some(entry.id);
            playlist.position = Some(12.0);
            playlist.entries.push(entry);
            source.playlist_order.push(playlist.id);
            source.active_playlist = Some(playlist.id);
            let loaded = PlaylistStore::new(&paths, source.id, playlist.id).create(playlist).unwrap();
            for collection in [&source, &destination] {
                write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap())
                    .unwrap();
            }
            let request =
                MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                    .unwrap();
            request.stage(&paths, &loaded).unwrap();
            request.publish(&paths).unwrap();
            let received = request.import_destination(&paths, &mut destination).unwrap().unwrap();
            request.notify_source(&paths).unwrap();
            let detached = request.prepare_keep_both_destination(&paths).unwrap();
            if interrupted {
                let mut next = destination.clone();
                for id in &mut next.playlist_order {
                    if *id == received.manifest.id {
                        *id = detached.manifest.id;
                    }
                }
                if next.active_playlist == Some(received.manifest.id) {
                    next.active_playlist = Some(detached.manifest.id);
                }
                write_atomic(&paths.collection_manifest(destination.id), &serde_json::to_vec(&next).unwrap()).unwrap();
            }
            request.commit_keep_both_destination(&paths).unwrap();
            assert!(request.manually_resolved(&paths).unwrap());
            let old_json = paths.playlist_manifest(destination.id, received.manifest.id);
            let old_m3u = paths.playlist_m3u8(destination.id, received.manifest.id);
            assert!(!old_json.exists());
            assert!(!old_m3u.exists());
            // Reconstruct the state just after resolution and before old
            // pair cleanup. Changed data must not be deleted.
            let cleanup = request.outbox(&paths).with_extension("move-detach-cleanup");
            let pair: (Vec<u8>, Vec<u8>) = serde_json::from_slice(&fs::read(cleanup).unwrap()).unwrap();
            fs::remove_file(request.outbox(&paths).with_extension("move-detach-cleaned")).unwrap();
            fs::write(&old_json, &pair.0).unwrap();
            fs::write(&old_m3u, b"changed data").unwrap();
            assert!(request.commit_keep_both_destination(&paths).is_err());
            assert_eq!(fs::read(&old_json).unwrap(), pair.0);
            assert_eq!(fs::read(&old_m3u).unwrap(), b"changed data");
            // Simulate interruption after deleting the old M3U8.
            fs::remove_file(&old_m3u).unwrap();
            request.commit_keep_both_destination(&paths).unwrap();
            assert!(!old_json.exists());
            assert!(!old_m3u.exists());
            // A later file at the old path must not be deleted by a retry.
            fs::write(&old_json, b"unrelated data").unwrap();
            request.commit_keep_both_destination(&paths).unwrap();
            assert_eq!(fs::read(&old_json).unwrap(), b"unrelated data");
            assert!(!request.source_completed(&paths).unwrap());
            let disk: CollectionManifest =
                serde_json::from_slice(&fs::read(paths.collection_manifest(destination.id)).unwrap()).unwrap();
            assert!(disk.playlist_order.contains(&detached.manifest.id));
            assert!(!disk.playlist_order.contains(&received.manifest.id));
            assert!(requests(&paths, source.id, false).unwrap().is_empty());
            assert!(incoming_move_status_requests(&paths, destination.id).unwrap().is_empty());
            assert!(!unfinished_import(&paths, destination.id, received.manifest.id, None).unwrap());
            assert!(request.cleanup_source_playlist(&paths, &mut source).is_err());
            assert_eq!(
                PlaylistStore::new(&paths, source.id, loaded.manifest.id).load().unwrap().manifest,
                loaded.manifest
            );
            assert_eq!(
                PlaylistStore::new(&paths, destination.id, detached.manifest.id).load().unwrap().manifest,
                detached.manifest
            );
        }
    }

    #[test]
    fn move_protocol_requires_receipt_and_unchanged_source() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-move-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let mut source = CollectionManifest::new("Source".into());
        let mut destination = CollectionManifest::new("Destination".into());
        let mut playlist = PlaylistManifest::new("Videos".into());
        playlist.entries.push(PlaylistEntry::new(MediaSource::File(
            if cfg!(windows) { "C:\\videos\\a.mp4" } else { "/videos/a.mp4" }.into(),
        )));
        source.playlist_order.push(playlist.id);
        let store = PlaylistStore::new(&paths, source.id, playlist.id);
        let mut loaded = store.create(playlist).unwrap();
        for collection in [&source, &destination] {
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request =
            MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                .unwrap();
        request.stage(&paths, &loaded).unwrap();
        assert!(!request.acknowledged_source_unchanged(&paths).unwrap());
        request.publish(&paths).unwrap();
        request.publish(&paths).unwrap();
        assert!(request.acknowledge(&paths).is_err());
        // Simulate a crash after the playlist pair was committed but before linking.
        request.begin_import(&paths).unwrap();
        PlaylistStore::new(&paths, destination.id, loaded.manifest.id).create(loaded.manifest.clone()).unwrap();
        let imported = request.import_destination(&paths, &mut destination).unwrap().unwrap();
        assert_eq!(imported.manifest.entries, loaded.manifest.entries);
        assert_eq!(destination.playlist_order, vec![loaded.manifest.id]);
        assert!(request.import_destination(&paths, &mut destination).unwrap().is_none());
        request.acknowledge(&paths).unwrap();
        assert!(request.acknowledged_source_unchanged(&paths).unwrap());
        // A collection must retain at least one playlist.
        assert!(!request.cleanup_source_playlist(&paths, &mut source).unwrap());
        loaded.manifest.name = "Changed".into();
        store.save(&mut loaded).unwrap();
        assert!(!request.acknowledged_source_unchanged(&paths).unwrap());
        assert!(request.cleanup_source_playlist(&paths, &mut source).is_err());
        assert_eq!(store.load().unwrap().manifest, loaded.manifest);
        assert!(source.playlist_order.contains(&loaded.manifest.id));
    }

    #[test]
    fn move_protocol_explicit_placement_recovers() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-move-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let mut source = CollectionManifest::new("Source".into());
        let mut destination = CollectionManifest::new("Destination".into());
        let mut playlist = PlaylistManifest::new("Videos".into());
        playlist.entries.push(PlaylistEntry::new(MediaSource::File(
            if cfg!(windows) { "C:\\videos\\a.mp4" } else { "/videos/a.mp4" }.into(),
        )));
        source.playlist_order.push(playlist.id);
        let store = PlaylistStore::new(&paths, source.id, playlist.id);
        let loaded = store.create(playlist).unwrap();
        let existing = PlaylistManifest::new("Existing".into());
        let existing_id = existing.id;
        PlaylistStore::new(&paths, destination.id, existing_id).create(existing).unwrap();
        destination.playlist_order.push(existing_id);
        destination.active_playlist = Some(existing_id);
        for collection in [&source, &destination] {
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request =
            MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                .unwrap()
                .with_placement("Original name".into(), 0, vec![existing_id])
                .unwrap();
        request.stage(&paths, &loaded).unwrap();
        assert!(!request.acknowledged_source_unchanged(&paths).unwrap());
        request.publish(&paths).unwrap();
        request.publish(&paths).unwrap();
        assert!(request.acknowledge(&paths).is_err());
        // Simulate a crash after the playlist pair was committed but before linking.
        assert!(!request.destination_order_matches(&[], false));
        assert!(!request.destination_order_matches(&[loaded.manifest.id, existing_id], false));
        request.begin_import(&paths).unwrap();
        PlaylistStore::new(&paths, destination.id, loaded.manifest.id).create(request.destination_manifest()).unwrap();
        let imported = request.import_destination(&paths, &mut destination).unwrap().unwrap();
        assert_eq!(imported.manifest.entries, loaded.manifest.entries);
        assert_eq!(destination.playlist_order, vec![loaded.manifest.id, existing_id]);
        assert!(request.import_destination(&paths, &mut destination).unwrap().is_none());
        request.acknowledge(&paths).unwrap();
        let result = request.whole_move_result(&paths).unwrap().unwrap();
        assert_eq!(result.destination_index, 0);
        assert_eq!(result.manifest.name, "Original name");
        assert_eq!(destination.active_playlist, Some(existing_id));
        assert_eq!(loaded.manifest.name, "Videos");
        assert!(request.acknowledged_source_unchanged(&paths).unwrap());
    }

    #[test]
    fn move_protocol_playlist_cleanup_replays_after_unlink() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-move-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let mut source = CollectionManifest::new("Source".into());
        let mut destination = CollectionManifest::new("Destination".into());
        let mut playlist = PlaylistManifest::new("Videos".into());
        playlist.entries.push(PlaylistEntry::new(MediaSource::File(
            if cfg!(windows) { "C:\\videos\\a.mp4" } else { "/videos/a.mp4" }.into(),
        )));
        source.playlist_order.push(playlist.id);
        let store = PlaylistStore::new(&paths, source.id, playlist.id);
        let loaded = store.create(playlist).unwrap();
        for collection in [&source, &destination] {
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request =
            MoveRequest::new(source.id, destination.id, MoveTarget::Collection, loaded.manifest.clone(), vec![])
                .unwrap();
        request.stage(&paths, &loaded).unwrap();
        assert!(!request.acknowledged_source_unchanged(&paths).unwrap());
        request.publish(&paths).unwrap();
        request.publish(&paths).unwrap();
        assert!(request.acknowledge(&paths).is_err());
        // Simulate a crash after the playlist pair was committed but before linking.
        request.begin_import(&paths).unwrap();
        PlaylistStore::new(&paths, destination.id, loaded.manifest.id).create(loaded.manifest.clone()).unwrap();
        let imported = request.import_destination(&paths, &mut destination).unwrap().unwrap();
        assert_eq!(imported.manifest.entries, loaded.manifest.entries);
        assert_eq!(destination.playlist_order, vec![loaded.manifest.id]);
        assert!(request.import_destination(&paths, &mut destination).unwrap().is_none());
        request.acknowledge(&paths).unwrap();
        assert!(request.acknowledged_source_unchanged(&paths).unwrap());
        // A collection must retain at least one playlist.
        assert!(!request.cleanup_source_playlist(&paths, &mut source).unwrap());
        let other = PlaylistManifest::new("Remaining".into());
        let other_id = other.id;
        PlaylistStore::new(&paths, source.id, other_id).create(other).unwrap();
        source.playlist_order.push(other_id);
        source.active_playlist = Some(other_id);
        write_atomic(&paths.collection_manifest(source.id), &serde_json::to_vec(&source).unwrap()).unwrap();
        let json = paths.playlist_manifest(source.id, loaded.manifest.id);
        let m3u = paths.playlist_m3u8(source.id, loaded.manifest.id);
        let pair = (fs::read(&json).unwrap(), fs::read(&m3u).unwrap());
        persist(
            paths.collection_dir(source.id),
            request.outbox(&paths).with_extension("source-cleanup"),
            &serde_json::to_vec(&pair).unwrap(),
        )
        .unwrap();
        // Simulate durable unlink followed by deletion of only the M3U8.
        source.playlist_order.retain(|id| *id != loaded.manifest.id);
        write_atomic(&paths.collection_manifest(source.id), &serde_json::to_vec(&source).unwrap()).unwrap();
        fs::remove_file(&m3u).unwrap();
        // A newer JSON must not be deleted on recovery.
        fs::write(&json, b"changed").unwrap();
        assert!(request.cleanup_source_playlist(&paths, &mut source).is_err());
        assert_eq!(fs::read(&json).unwrap(), b"changed");
        fs::write(&json, &pair.0).unwrap();
        assert!(request.cleanup_source_playlist(&paths, &mut source).unwrap());
        assert!(!json.exists() && !m3u.exists());
        assert!(request.cleanup_source_playlist(&paths, &mut source).unwrap());
        assert_eq!(source.playlist_order, vec![other_id]);
        // The UUID can be used again after a return move. An old receipt
        // must never delete that new pair.
        store.create(loaded.manifest.clone()).unwrap();
        source.playlist_order.push(loaded.manifest.id);
        write_atomic(&paths.collection_manifest(source.id), &serde_json::to_vec(&source).unwrap()).unwrap();
        assert!(request.cleanup_source_playlist(&paths, &mut source).unwrap());
        assert!(json.exists() && m3u.exists());
    }

    #[test]
    fn move_protocol_item_restore_placement_recovers() {
        for mode in 0..3 {
            let temp = Temp(std::env::temp_dir().join(format!("mav-item-placement-{}", Uuid::new_v4())));
            let paths = CollectionPaths::new(&temp.0);
            let mut source = CollectionManifest::new("Source".into());
            let mut target = CollectionManifest::new("Target".into());
            let make_entry = || {
                PlaylistEntry::new(MediaSource::File(
                    if cfg!(windows) { "C:\\videos\\a.mp4" } else { "/videos/a.mp4" }.into(),
                ))
            };
            let left = make_entry();
            let moved = make_entry();
            let right = make_entry();
            let unrelated = make_entry();
            let mut original = PlaylistManifest::new("Original".into());
            original.entries = vec![left.clone(), moved.clone(), right.clone()];
            let mut other = PlaylistManifest::new("Other".into());
            other.entries = vec![unrelated.clone()];
            source.playlist_order.push(original.id);
            target.playlist_order.push(other.id);
            let source_store = PlaylistStore::new(&paths, source.id, original.id);
            let target_store = PlaylistStore::new(&paths, target.id, other.id);
            let original = source_store.create(original).unwrap();
            let other = target_store.create(other).unwrap();
            for collection in [&source, &target] {
                write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap())
                    .unwrap();
            }
            let request = MoveRequest::new(
                source.id,
                target.id,
                MoveTarget::Playlist(other.manifest.id),
                original.manifest.clone(),
                vec![moved.id],
            )
            .unwrap();
            request.stage(&paths, &original).unwrap();
            request.publish(&paths).unwrap();
            let received = request.import_destination(&paths, &mut target).unwrap().unwrap();
            request.notify_source(&paths).unwrap();
            assert!(request.cleanup_source_items(&paths).unwrap());
            let mut current = source_store.load().unwrap();
            let extra = make_entry();
            current.manifest.entries.push(extra.clone());
            source_store.save(&mut current).unwrap();
            let reverse = MoveRequest::new(
                target.id,
                source.id,
                MoveTarget::Playlist(original.manifest.id),
                received.manifest.clone(),
                vec![moved.id],
            )
            .unwrap()
            .with_item_restore_placement(&request, &current.manifest)
            .unwrap();
            let expected = vec![left.clone(), moved.clone(), right.clone(), extra.clone()];
            assert_eq!(reverse.item_placement.as_ref().unwrap().after.entries, expected);
            let mut invalid = reverse.clone();
            invalid.item_placement.as_mut().unwrap().after.entries.swap(0, 2);
            assert!(invalid.validate().is_err());
            reverse.stage(&paths, &received).unwrap();
            reverse.publish(&paths).unwrap();
            if mode == 2 {
                // A coincidentally matching insertion without a claim is not proof of execution.
                current.manifest.entries = expected;
                source_store.save(&mut current).unwrap();
                assert!(reverse.import_destination(&paths, &mut source).is_err());
                assert!(!reverse.import_started(&paths).unwrap());
                assert!(!reverse.has_receipt(&paths).unwrap());
                assert_eq!(target_store.load().unwrap().manifest, received.manifest);
                continue;
            }
            if mode == 1 {
                // Simulate interruption after the destination commit, before receipt.
                reverse.begin_import(&paths).unwrap();
                current.manifest.entries = expected.clone();
                source_store.save(&mut current).unwrap();
            }
            let restored = reverse.import_destination(&paths, &mut source).unwrap().unwrap();
            assert_eq!(restored.manifest.entries, expected);
            assert!(reverse.import_destination(&paths, &mut source).unwrap().is_none());
            reverse.notify_source(&paths).unwrap();
            assert!(reverse.cleanup_source_items(&paths).unwrap());
            assert_eq!(target_store.load().unwrap().manifest.entries, vec![unrelated]);
            let result = reverse.completed_item_move_result(&paths).unwrap();
            assert_eq!(result.entries, vec![(1, 1, moved)]);
        }
    }

    #[test]
    fn move_protocol_item_import_replays_after_commit() {
        let temp = Temp(std::env::temp_dir().join(format!("mav-move-items-{}", Uuid::new_v4())));
        let paths = CollectionPaths::new(&temp.0);
        let mut source = CollectionManifest::new("Source".into());
        let mut destination = CollectionManifest::new("Destination".into());
        let mut playlist = PlaylistManifest::new("Videos".into());
        let mut item = PlaylistEntry::new(MediaSource::File(
            if cfg!(windows) { "C:\\videos\\a.mp4" } else { "/videos/a.mp4" }.into(),
        ));
        item.custom_title = Some("Custom title".into());
        playlist.entries.push(item.clone());
        source.playlist_order.push(playlist.id);
        let source_loaded = PlaylistStore::new(&paths, source.id, playlist.id).create(playlist).unwrap();
        let target = PlaylistManifest::new("Target".into());
        destination.playlist_order.push(target.id);
        let store = PlaylistStore::new(&paths, destination.id, target.id);
        let mut target_loaded = store.create(target).unwrap();
        for collection in [&source, &destination] {
            write_atomic(&paths.collection_manifest(collection.id), &serde_json::to_vec(collection).unwrap()).unwrap();
        }
        let request = MoveRequest::new(
            source.id,
            destination.id,
            MoveTarget::Playlist(target_loaded.manifest.id),
            source_loaded.manifest.clone(),
            vec![item.id],
        )
        .unwrap();
        request.stage(&paths, &source_loaded).unwrap();
        request.publish(&paths).unwrap();
        // Identical data without an import intent is a collision, not recovery.
        target_loaded.manifest.entries.push(item.clone());
        store.save(&mut target_loaded).unwrap();
        assert!(request.import_destination(&paths, &mut destination).is_err());
        assert!(!request.has_receipt(&paths).unwrap());
        target_loaded.manifest.entries.clear();
        store.save(&mut target_loaded).unwrap();
        // Destination committed, but crashed before issuing the receipt.
        request.begin_import(&paths).unwrap();
        target_loaded.manifest.entries.push(item.clone());
        store.save(&mut target_loaded).unwrap();
        assert!(!request.acknowledged_source_unchanged(&paths).unwrap());
        let imported = request.import_destination(&paths, &mut destination).unwrap().unwrap();
        assert_eq!(imported.manifest.entries, vec![item.clone()]);
        let result_path = request.inbox(&paths).with_extension("move-result");
        let result_bytes = fs::read(&result_path).unwrap();
        let result: ItemMoveResult = serde_json::from_slice(&result_bytes).unwrap();
        assert_eq!(result.request, request.id);
        assert_eq!(result.source_playlist, source_loaded.manifest.id);
        assert_eq!(result.destination_playlist, imported.manifest.id);
        assert_eq!(result.destination_revision, imported.manifest.revision);
        assert_eq!(result.entries, vec![(0, 0, item.clone())]);
        assert_eq!(imported.manifest.revision, target_loaded.manifest.revision);
        assert!(request.import_destination(&paths, &mut destination).unwrap().is_none());
        assert_eq!(fs::read(&result_path).unwrap(), result_bytes);
        assert!(request.acknowledged_source_unchanged(&paths).unwrap());
        assert_eq!(
            PlaylistStore::new(&paths, source.id, source_loaded.manifest.id).load().unwrap().manifest,
            source_loaded.manifest
        );
        // A late cancellation must never undo a committed import.
        assert!(!request.request_cancel(&paths).unwrap());
        assert!(!request.reject(&paths).unwrap());
        // Contradictory terminal records must fail closed, not delete data.
        let rejection = request.inbox(&paths).with_extension("move-rejected");
        persist(paths.collection_dir(destination.id), rejection.clone(), &serde_json::to_vec(&request).unwrap())
            .unwrap();
        assert!(request.cleanup_source_items(&paths).is_err());
        assert_eq!(
            PlaylistStore::new(&paths, source.id, source_loaded.manifest.id).load().unwrap().manifest,
            source_loaded.manifest
        );
        fs::remove_file(rejection).unwrap();
        // A crash before notification must leave the request discoverable.
        assert_eq!(requests(&paths, destination.id, true).unwrap(), vec![request.clone()]);
        request.notify_source(&paths).unwrap();
        assert!(requests(&paths, destination.id, true).unwrap().is_empty());
        // The authoritative receipt survives a lost wake-up marker.
        fs::remove_file(request.outbox(&paths).with_extension("move-ack")).unwrap();
        request.ensure_published(&paths).unwrap();
        assert!(request.has_receipt(&paths).unwrap());
        request.notify_source(&paths).unwrap();
        assert!(request.outbox(&paths).with_extension("move-ack").is_file());
        assert!(request.cleanup_source_items(&paths).unwrap());
        let source_store = PlaylistStore::new(&paths, source.id, source_loaded.manifest.id);
        let cleaned = source_store.load().unwrap();
        assert!(cleaned.manifest.entries.is_empty());
        // Simulate interruption after the source commit, before completion.
        fs::remove_file(request.outbox(&paths).with_extension("source-done")).unwrap();
        assert!(request.cleanup_source_items(&paths).unwrap());
        assert!(request.cleanup_source_items(&paths).unwrap());
        assert_eq!(source_store.load().unwrap().manifest, cleaned.manifest);
        assert_eq!(request.completed_item_move_result(&paths).unwrap(), result);
        let mut source_now = cleaned.manifest.clone();
        let extra = PlaylistEntry::new(item.source.clone());
        source_now.entries.push(extra.clone());
        assert_eq!(request.plan_item_move_restore(&source_now, &imported.manifest).unwrap(), vec![extra, item]);
        let mut changed = imported.manifest.clone();
        changed.entries[0].custom_title = Some("Changed".into());
        assert!(request.plan_item_move_restore(&source_now, &changed).is_err());
    }
}
