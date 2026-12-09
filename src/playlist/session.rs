//! Named playlist workspaces. The active draft is independent of the last
//! explicitly saved (or autosaved) snapshot of each workspace.

use super::collections::artwork::PlaylistArtwork;
use super::collections::import_rules::ImportOverrides;
use super::collections::storage::{
    LoadedPlaylist, PlaylistStore, move_items_transaction, move_playlist_transaction, recover_cross_item_move,
    recover_move, recover_playlist_move, sync_directory, write_atomic,
};
use super::collections::thumbnail_quality::ThumbnailOverrides;
use super::collections::{
    CollectionId, CollectionIndex, CollectionManifest, CollectionPaths, PlaylistEntry, PlaylistId, PlaylistItemId,
    PlaylistManifest, ThumbnailSelection,
};
use crate::app_name::APP_DISPLAY_NAME;
use crate::engine::MediaSource;
use crate::settings::config_dir;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct CollectionListItem {
    pub id: CollectionId,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub sources: Vec<MediaSource>,
    pub ids: Vec<PlaylistItemId>,
    pub custom_titles: BTreeMap<usize, String>,
    pub thumbnail_selections: BTreeMap<usize, ThumbnailSelection>,
    pub artwork: Option<PlaylistArtwork>,
    pub thumbnail_quality: ThumbnailOverrides,
    pub import_rules: ImportOverrides,
    pub current: Option<usize>,
    pub position: Option<f64>,
}

impl Snapshot {
    pub(crate) fn history_bytes(&self) -> usize {
        use std::mem::size_of;
        self.sources.capacity() * size_of::<MediaSource>()
            + self.sources.iter().map(super::history_source_bytes).sum::<usize>()
            + self.ids.capacity() * size_of::<PlaylistItemId>()
            // Approximate BTreeMap node overhead conservatively per entry.
            + self.custom_titles.iter().map(|(_, title)| {
                size_of::<(usize, String)>() + 64 + title.capacity()
            }).sum::<usize>()
            + self.thumbnail_selections.len() * (size_of::<(usize, ThumbnailSelection)>() + 64)
            + self.artwork.as_ref().map_or(0, |art| art.history_payload_bytes())
    }

    fn normalize(&mut self) {
        let len = self.sources.len();
        debug_assert_eq!(self.ids.len(), len);
        self.custom_titles.retain(|i, title| {
            let trimmed = title.trim();
            if *i >= len || trimmed.is_empty() {
                return false;
            }
            if trimmed.len() != title.len() {
                *title = trimmed.to_owned();
            }
            true
        });
        self.thumbnail_selections.retain(|i, _| *i < len);
        self.current = self.current.filter(|&i| i < self.sources.len());
        self.position = self.position.filter(|p| self.current.is_some() && p.is_finite() && *p >= 0.0);
    }

    fn from_manifest(manifest: &PlaylistManifest) -> Self {
        Self {
            sources: manifest.entries.iter().map(|entry| entry.source.clone()).collect(),
            ids: manifest.entries.iter().map(|entry| entry.id).collect(),
            custom_titles: manifest
                .entries
                .iter()
                .enumerate()
                .filter_map(|(i, entry)| entry.custom_title.clone().map(|title| (i, title)))
                .collect(),
            thumbnail_selections: manifest
                .entries
                .iter()
                .enumerate()
                .filter_map(|(i, entry)| entry.thumbnail_selection.map(|selection| (i, selection)))
                .collect(),
            current: manifest.current.and_then(|id| manifest.entries.iter().position(|entry| entry.id == id)),
            artwork: manifest.artwork.clone(),
            thumbnail_quality: manifest.thumbnail_quality,
            import_rules: manifest.import_rules,
            position: manifest.position,
        }
    }

    pub(crate) fn same_contents(&self, other: &Self) -> bool {
        self.ids == other.ids
            && self.sources == other.sources
            && self.custom_titles == other.custom_titles
            && self.thumbnail_selections == other.thumbnail_selections
            && self.artwork == other.artwork
            && self.thumbnail_quality == other.thumbnail_quality
            && self.import_rules == other.import_rules
    }

    fn with_playback_cursor(mut self, previous: &Self) -> Self {
        let current = previous.current.and_then(|i| previous.ids.get(i));
        self.current = current.and_then(|id| self.ids.iter().position(|candidate| candidate == id));
        self.position = self.current.and(previous.position);
        self
    }

    fn append_entries(&mut self, entries: &[PlaylistEntry]) {
        for entry in entries {
            let index = self.sources.len();
            self.sources.push(entry.source.clone());
            self.ids.push(entry.id);
            if let Some(title) = &entry.custom_title {
                self.custom_titles.insert(index, title.clone());
            }
            if let Some(selection) = entry.thumbnail_selection {
                self.thumbnail_selections.insert(index, selection);
            }
        }
    }

    fn remove_entries(&mut self, ids: &[PlaylistItemId]) {
        let removed: std::collections::HashSet<_> = ids.iter().copied().collect();
        let current = self.current.and_then(|i| self.ids.get(i)).copied();
        let mut next = Self {
            artwork: self.artwork.clone(),
            thumbnail_quality: self.thumbnail_quality,
            import_rules: self.import_rules,
            ..Self::default()
        };
        for (i, (source, id)) in self.sources.iter().zip(&self.ids).enumerate() {
            if removed.contains(id) {
                continue;
            }
            let index = next.sources.len();
            next.sources.push(source.clone());
            next.ids.push(*id);
            if let Some(title) = self.custom_titles.get(&i) {
                next.custom_titles.insert(index, title.clone());
            }
            if let Some(selection) = self.thumbnail_selections.get(&i) {
                next.thumbnail_selections.insert(index, *selection);
            }
            if current == Some(*id) {
                next.current = Some(index);
                next.position = self.position;
            }
        }
        *self = next;
    }

    fn entry_at(&self, index: usize) -> PlaylistEntry {
        PlaylistEntry {
            id: self.ids[index],
            source: self.sources[index].clone(),
            custom_title: self.custom_titles.get(&index).cloned(),
            thumbnail_selection: self.thumbnail_selections.get(&index).copied(),
        }
    }

    /// Merge only the restored entries into the working copy. Surviving draft
    /// entries keep their order and metadata, including draft-only entries.
    fn with_restored_entries(&self, saved: &Self, selected: &[PlaylistItemId]) -> io::Result<Self> {
        if self.ids.iter().any(|id| selected.contains(id)) {
            return Err(io::Error::other("A restored item already exists in the unsaved playlist"));
        }
        let current = self.current.and_then(|i| self.ids.get(i)).copied();
        let mut entries: Vec<_> = (0..self.ids.len()).map(|i| self.entry_at(i)).collect();
        for (index, id) in saved.ids.iter().enumerate() {
            if !selected.contains(id) {
                continue;
            }
            let previous =
                saved.ids[..index].iter().rev().find_map(|id| entries.iter().position(|entry| entry.id == *id));
            let following =
                saved.ids[index + 1..].iter().find_map(|id| entries.iter().position(|entry| entry.id == *id));
            let at = previous.map(|i| i + 1).or(following).unwrap_or(index.min(entries.len()));
            entries.insert(at, saved.entry_at(index));
        }
        let mut next = Self {
            artwork: self.artwork.clone(),
            thumbnail_quality: self.thumbnail_quality,
            import_rules: self.import_rules,
            ..Self::default()
        };
        next.append_entries(&entries);
        next.current = current.and_then(|id| next.ids.iter().position(|candidate| *candidate == id));
        next.position = next.current.and(self.position);
        Ok(next)
    }

    fn check_restore_removal(&self, saved: &Self, ids: &[PlaylistItemId]) -> io::Result<()> {
        for id in ids {
            let draft = self.ids.iter().position(|candidate| candidate == id);
            let stored = saved.ids.iter().position(|candidate| candidate == id);
            if !matches!((draft, stored), (Some(a), Some(b)) if self.entry_at(a) == saved.entry_at(b)) {
                return Err(io::Error::other(
                    "A restored item has unsaved changes; save or revert those changes first",
                ));
            }
        }
        Ok(())
    }

    fn needs_autosave(&self, saved: &Self) -> bool {
        self.ids != saved.ids
            || self.sources != saved.sources
            || self.custom_titles != saved.custom_titles
            || self.thumbnail_selections != saved.thumbnail_selections
            || self.artwork != saved.artwork
            || self.thumbnail_quality != saved.thumbnail_quality
            || self.import_rules != saved.import_rules
            || self.current != saved.current
            || match (self.position, saved.position) {
                (Some(a), Some(b)) => (a - b).abs() >= 5.0,
                (a, b) => a != b,
            }
    }
}

pub(crate) struct Slot {
    pub name: String,
    pub autosave: bool,
    saved: Snapshot,
    id: PlaylistId,
    stored: Option<LoadedPlaylist>,
    dirty: bool,
    draft: Option<Snapshot>,
    // Explicit user deletions only; never infer trash from arbitrary diffs.
    draft_deleted: Vec<PlaylistItemId>,
}

impl Slot {
    fn new(name: String, autosave: bool) -> Self {
        Self {
            name,
            autosave,
            saved: Snapshot::default(),
            id: PlaylistId::new(),
            stored: None,
            dirty: true,
            draft: None,
            draft_deleted: Vec::new(),
        }
    }

    fn snapshot(&self) -> &Snapshot {
        self.draft.as_ref().unwrap_or(&self.saved)
    }
}

struct CollectionStorage {
    paths: CollectionPaths,
    collection: CollectionManifest,
    watch: Option<super::collections::watch::TransferWatch>,
    retry_transfers: bool,
    _lock: File,
}

/// Explicit collection launches do not participate in the single-window IPC.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum CollectionRequest {
    #[default]
    Default,
    Temporary,
    Writable(CollectionId),
    ReadOnly(CollectionId),
    Recover(CollectionId),
}

impl CollectionRequest {
    pub fn is_explicit(self) -> bool {
        !matches!(self, Self::Default)
    }
}

#[derive(Default)]
pub(crate) struct MoveProgress {
    pub received: usize,
    pub finished: usize,
    pub active_added: Vec<PlaylistEntry>,
    pub active_removed: Vec<PlaylistItemId>,
    /// A history move may insert rows in the middle rather than append them.
    /// Reconcile the complete active workspace once, after polling all moves.
    pub active_reconciled: bool,
    pub history_changed_playlists: Vec<PlaylistId>,
    pub retry: bool,
    pub notice: Option<String>,
}

/// Committed direct move, including the actual transaction identity and both
/// membership positions. The current receipt is retained in collection history.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[allow(dead_code)]
pub(crate) struct PlaylistMoveResult {
    pub transaction: uuid::Uuid,
    pub source: CollectionId,
    pub destination: CollectionId,
    pub source_index: usize,
    pub destination_index: usize,
    pub before: PlaylistManifest,
    pub after: PlaylistManifest,
}

/// Best-effort cache work, emitted only after the destination is committed.
pub(crate) struct RestoreCacheTransfer {
    pub source: PlaylistId,
    pub destination: PlaylistId,
    pub entries: Vec<(PlaylistItemId, std::path::PathBuf)>,
}

impl RestoreCacheTransfer {
    pub(crate) fn new(
        record: &super::collections::trash::TrashRecord,
        target: &super::collections::trash::QueuedRestoreTarget,
    ) -> Option<Self> {
        use super::collections::trash::{QueuedRestoreTarget, TrashContent};
        let TrashContent::Items { before, removed } = &record.content else { return None };
        let QueuedRestoreTarget::Items { playlist, selected } = target else { return None };
        if before.id == *playlist {
            return None;
        }
        let entries: Vec<_> = before
            .entries
            .iter()
            .filter(|entry| removed.contains(&entry.id) && selected.contains(&entry.id))
            .filter_map(|entry| match &entry.source {
                MediaSource::File(path) => Some((entry.id, path.clone())),
                _ => None,
            })
            .collect();
        if entries.is_empty() {
            return None;
        }
        Some(Self { source: before.id, destination: *playlist, entries })
    }
}

#[derive(Default)]
pub(crate) struct RestoreProgress {
    pub cache_transfers: Vec<RestoreCacheTransfer>,
    pub history_changed_playlists: Vec<PlaylistId>,
    pub received: usize,
    pub finished: usize,
    pub cancelled: usize,
    pub rejected: usize,
    pub active_added: Vec<PlaylistEntry>,
    pub active_reconciled: bool,
    pub retry: bool,
    pub notice: Option<String>,
}

/// Lightweight display data; request snapshots remain on disk.
pub(crate) struct RestoreRequestRow {
    pub operation: uuid::Uuid,
    pub deletion: uuid::Uuid,
    pub inbound: bool,
    pub label: String,
    pub status: String,
    pub can_cancel: bool,
}

/// Distinguish the owner lock from unrelated WouldBlock I/O failures.
#[derive(Debug)]
struct CollectionAlreadyOpen {
    id: CollectionId,
    name: String,
}

impl std::fmt::Display for CollectionAlreadyOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Collection \"{}\" is already open in another window.", self.name)
    }
}

impl std::error::Error for CollectionAlreadyOpen {}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RestoreOutcome {
    Playlist,
    Items(usize),
    Queued(uuid::Uuid),
}

/// In-memory receipt of a committed cross-collection restoration. Capture the
/// original deletion before source cleanup consumes all or part of it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[allow(dead_code)]
pub(crate) struct CrossRestoreResult {
    pub original: super::collections::trash::TrashRecord,
    pub destination: CollectionId,
    pub before: Option<PlaylistManifest>,
    pub after: PlaylistManifest,
    pub destination_index: usize,
    pub selected: Vec<PlaylistItemId>,
}

impl CrossRestoreResult {
    /// Plan removal from the destination without modifying unrelated entries.
    /// Whole-playlist compensation requires the exact restored manifest (apart
    /// from revision); item compensation permits unrelated saved edits.
    #[allow(dead_code)]
    pub(crate) fn plan_destination_removal(&self, live: &PlaylistManifest) -> io::Result<Option<PlaylistManifest>> {
        use super::collections::trash::TrashContent;
        if live.id != self.after.id {
            return Err(io::Error::other("The restored playlist no longer exists"));
        }
        match (&self.original.content, &self.before) {
            (TrashContent::Playlist { .. }, None) if self.selected.is_empty() => {
                let mut expected = self.after.clone();
                expected.revision = live.revision;
                expected.current = live.current;
                expected.position = live.position;
                if &expected != live {
                    return Err(io::Error::other("The restored playlist has changed"));
                }
                Ok(None)
            }
            (TrashContent::Items { removed, .. }, Some(before)) if before.id == live.id => {
                let ids: std::collections::HashSet<_> = self.selected.iter().copied().collect();
                if ids.is_empty()
                    || ids.len() != self.selected.len()
                    || !ids.iter().all(|id| removed.contains(id))
                    || !ids.iter().all(|id| {
                        self.after
                            .entries
                            .iter()
                            .find(|entry| entry.id == *id)
                            .is_some_and(|expected| live.entries.iter().any(|entry| entry == expected))
                    })
                {
                    return Err(io::Error::other("The restored items have changed or been removed"));
                }
                let mut next = live.clone();
                next.entries.retain(|entry| !ids.contains(&entry.id));
                if next.current.is_some_and(|id| ids.contains(&id)) {
                    next.current = None;
                    next.position = None;
                }
                next.revision =
                    live.revision.checked_add(1).ok_or_else(|| io::Error::other("Playlist revision overflow"))?;
                next.validate().map_err(io::Error::other)?;
                Ok(Some(next))
            }
            _ => Err(io::Error::other("Invalid restoration result")),
        }
    }
}

// One collection-wide chronology for order, membership and cross-collection edits.
// Keep the membership snapshots independent of the action-specific payload.
#[derive(Clone)]
enum CollectionHistoryAction {
    // Not published by production callers until compensating copy replay is implemented.
    #[allow(dead_code)]
    RemoteCopy {
        destination: CollectionId,
        playlist: PlaylistId,
        name: String,
        receipt: Option<Vec<u8>>,
        deletion: Option<uuid::Uuid>,
    },
    RemoteItemCopy {
        destination: CollectionId,
        playlist: PlaylistId,
        request: uuid::Uuid,
        deletion: Option<uuid::Uuid>,
    },
    RemoteMove {
        receipt: Box<PlaylistMoveResult>,
    },
    RemoteItemMove {
        request: Vec<u8>,
        compensated: bool,
    },
    QueuedRestore {
        destination: CollectionId,
        playlist: PlaylistId,
        request: Vec<u8>,
    },
    RemoteRestore {
        destination: CollectionId,
        playlist: PlaylistId,
        receipt: Vec<u8>,
    },
    QueuedMove {
        name: String,
        request: Vec<u8>,
    },
    Reorder {
        id: PlaylistId,
        from: usize,
        to: usize,
    },
    Delete {
        restore: bool,
        id: PlaylistId,
        name: String,
        deletion: Option<uuid::Uuid>,
        snapshot: Box<Snapshot>,
        autosave: bool,
    },
    Create {
        id: PlaylistId,
        name: String,
        deletion: Option<uuid::Uuid>,
        duplicate: Option<Box<Snapshot>>,
        playback_origin: Option<(PlaylistId, Vec<PlaylistItemId>)>,
        autosave: bool,
    },
}

// A replay ticket identifies one attempt, not the original copy request.
// The transport must persist its own request and only report confirmed results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Wired to the transaction dispatcher in the next phase.
pub(crate) struct RemoteHistoryReplay {
    pub(crate) attempt: uuid::Uuid,
    pub(crate) sequence: u64,
    pub(crate) redo: bool,
    pub(crate) destination: CollectionId,
    pub(crate) playlist: PlaylistId,
}

pub(crate) enum RemoteHistoryCompletion {
    Committed { redo: bool },
    Rejected { redo: bool, message: String },
}

struct CollectionHistoryCommand {
    sequence: u64,
    action: CollectionHistoryAction,
    before: Vec<PlaylistId>,
    after: Vec<PlaylistId>,
}

/// In-memory history of a closed named collection, without its storage lock.
/// The snapshot is used only to reject stale history on reopening.
pub(crate) struct ParkedCollectionHistory {
    id: CollectionId,
    expected: Vec<(PlaylistId, String, bool, Snapshot)>,
    undo: std::collections::VecDeque<CollectionHistoryCommand>,
    redo: std::collections::VecDeque<CollectionHistoryCommand>,
    last_history_edit: u64,
}

impl ParkedCollectionHistory {
    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.expected.capacity() * std::mem::size_of::<(PlaylistId, String, bool, Snapshot)>()
            + self
                .expected
                .iter()
                .map(|(_, name, _, snapshot)| name.capacity() + snapshot.history_bytes())
                .sum::<usize>()
            + Library::history_command_bytes(&self.undo, &self.redo)
    }

    pub(crate) fn clear_redo(&mut self) {
        self.redo = Default::default();
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.undo.is_empty() && self.redo.is_empty()
    }
}

pub(crate) struct Library {
    collection_history_undo: std::collections::VecDeque<CollectionHistoryCommand>,
    collection_history_redo: std::collections::VecDeque<CollectionHistoryCommand>,
    pending_remote_history: Option<RemoteHistoryReplay>,
    pending_copy_publication: Option<super::collections::replay::ReplayRequest>,
    deferred_restore_undo: Option<u64>,
    last_history_edit: u64,
    last_transaction_history_cleanup: Option<std::time::Instant>,
    storage: Option<CollectionStorage>,
    read_only_quality_origin: Option<(CollectionPaths, CollectionId)>,
    collection_label: String,
    temporary: bool,
    pub keep_session: bool,
    pub active: usize,
    pub slots: Vec<Slot>,
    pub writable: bool,
    dirty: bool,
}

/// A new edit branches the history of this window, not of other windows.
/// Replay, parking and hydration do not allocate an edit sequence.
pub(crate) fn invalidate_global_redo<'a>(
    seen: &mut u64,
    active: &mut super::Playlist,
    library: &mut Library,
    parked: impl IntoIterator<Item = &'a mut super::ParkedPlaylistHistory>,
) -> bool {
    if library.has_pending_remote_history() {
        return false;
    }
    let latest = active.last_history_edit().max(library.last_history_edit());
    if latest <= *seen {
        return false;
    }
    *seen = latest;
    active.clear_redo_history();
    library.clear_collection_redo_history();
    for history in parked {
        history.clear_redo_history();
    }
    true
}

impl Library {
    fn empty(writable: bool) -> Self {
        Self {
            collection_history_undo: Default::default(),
            collection_history_redo: Default::default(),
            pending_remote_history: None,
            pending_copy_publication: None,
            deferred_restore_undo: None,
            last_history_edit: 0,
            last_transaction_history_cleanup: None,
            storage: None,
            read_only_quality_origin: None,
            collection_label: "Temporary collection (memory only)".into(),
            temporary: false,
            keep_session: false,
            active: 0,
            slots: vec![Slot::new("Default playlist".into(), false)],
            writable,
            dirty: false,
        }
    }

    pub fn load(request: CollectionRequest) -> Self {
        let config = config_dir();
        let result = match request {
            CollectionRequest::Default => Self::open(&config),
            CollectionRequest::Temporary => Self::new_session(&config),
            CollectionRequest::Recover(id) => Self::recover_session(&config, id),
            CollectionRequest::Writable(id) => Self::open_selected(&config, Some(id), false),
            CollectionRequest::ReadOnly(id) => Self::open_selected(&config, Some(id), true),
        };
        match result {
            Ok(library) => library,
            Err(err) => {
                eprintln!("Could not open collection; using a temporary collection: {err}");
                if matches!(request, CollectionRequest::Recover(_)) {
                    return Self::empty(false);
                }
                Self::new_session(&config).unwrap_or_else(|err| {
                    eprintln!("Could not create temporary session: {err}");
                    Self::empty(false)
                })
            }
        }
    }

    fn open_index(config: &Path, initialize: bool) -> io::Result<(CollectionPaths, CollectionIndex, File)> {
        let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
        fs::create_dir_all(config)?;
        let paths = CollectionPaths::new(config);
        // Never hold the global index lock while waiting for a collection owner.
        // This short critical section serializes index reads and mutations.
        let index_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(config.join("collections.lock"))?;
        index_lock.lock()?;
        if !paths.index().try_exists()? {
            if !initialize {
                return Err(io::Error::new(io::ErrorKind::NotFound, "Collection index does not exist"));
            }
            if config.join("collections-migration/collections").try_exists()?
                || config.join("collections").try_exists()?
            {
                return Err(invalid("Collection storage is not activated or is incomplete"));
            }
            // Stage the entire first-run collection before publishing it.
            let stage = config.join(format!(".collections-init-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&stage)?;
            let result = (|| -> io::Result<()> {
                let staged = CollectionPaths::new(&stage);
                let mut collection = CollectionManifest::new("Default collection".into());
                let playlist = PlaylistManifest::new("Default playlist".into());
                collection.playlist_order.push(playlist.id);
                collection.active_playlist = Some(playlist.id);
                PlaylistStore::new(&staged, collection.id, playlist.id).create(playlist)?;
                write_atomic(&staged.collection_manifest(collection.id), &serde_json::to_vec_pretty(&collection)?)?;
                let mut index = CollectionIndex::new();
                index.collection_order.push(collection.id);
                index.default_collection = Some(collection.id);
                write_atomic(&staged.index(), &serde_json::to_vec_pretty(&index)?)?;
                fs::rename(stage.join("collections"), config.join("collections"))?;
                sync_directory(config)
            })();
            let _ = fs::remove_dir_all(&stage);
            result?;
        }
        let index: CollectionIndex = serde_json::from_slice(&fs::read(paths.index())?)?;
        index.validate().map_err(invalid)?;
        Ok((paths, index, index_lock))
    }

    fn open(config: &Path) -> io::Result<Self> {
        Self::open_selected(config, None, false)
    }

    fn open_selected(config: &Path, requested: Option<CollectionId>, read_only: bool) -> io::Result<Self> {
        let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
        let (paths, index, index_lock) = Self::open_index(config, requested.is_none() && !read_only)?;
        let id = requested.or(index.default_collection).ok_or_else(|| invalid("Missing default collection"))?;
        if !index.collection_order.contains(&id) {
            return Err(invalid("Collection is not in the index"));
        }
        let lock = if read_only {
            None
        } else {
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(paths.collection_dir(id).join("collection.lock"))?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    let name = Self::read_collection(&paths, id)?.name;
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, CollectionAlreadyOpen { id, name }));
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            }
            Some(lock)
        };
        drop(index_lock);
        Self::open_storage(paths, id, lock, read_only, false)
    }

    fn open_storage(
        paths: CollectionPaths,
        id: CollectionId,
        lock: Option<File>,
        read_only: bool,
        temporary: bool,
    ) -> io::Result<Self> {
        let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
        if !temporary {
            recover_playlist_move(&paths, id, read_only)?;
            recover_cross_item_move(&paths, id, read_only)?;
            super::collections::trash::recover_restore_compensation(&paths, id, read_only)?;
        }
        recover_move(&paths, id, read_only)?;
        let manifest_path = paths.collection_manifest(id);
        let manifest_bytes = fs::read(&manifest_path)?;
        let mut collection: CollectionManifest = serde_json::from_slice(&manifest_bytes)?;
        collection.validate().map_err(invalid)?;
        if collection.id != id || collection.playlist_order.is_empty() {
            return Err(invalid("Invalid collection manifest"));
        }
        if !read_only && !temporary {
            // Recover existing playlist pairs before resolving imported names.
            for &playlist in &collection.playlist_order {
                let store = PlaylistStore::new(&paths, id, playlist);
                store.recover()?;
            }
            // Inspect trash once, and load only playlists with pending deletions.
            use super::collections::trash::{TrashState, TrashStore};
            let trash = TrashStore::new(&paths, id);
            TrashStore::recover_cross_incoming(&paths, &collection)?;
            TrashStore::recover_cross_playlist_incoming(&paths, &mut collection)?;
            super::collections::trash::recover_queued_incoming(&paths, &mut collection)?;
            trash.recover_cross_outgoing(&paths)?;
            trash.recover_cross_playlist_outgoing(&paths)?;
            trash.recover_queued_outgoing(&paths, false)?;
            for intent in trash.pending_playlist_restores()? {
                let record = &intent.record;
                let playlist = record.playlist().id;
                let store = PlaylistStore::new(&paths, id, playlist);
                store.recover()?;
                let loaded = store.load()?;
                if loaded.externally_edited {
                    return Err(io::Error::other("A playlist changed during restoration"));
                }
                // A renamed manifest is the durable intent to finish restoration.
                // If membership was not yet written, roll it forward under the owner lock.
                if !collection.playlist_order.contains(&playlist)
                    && intent.new_name.is_some()
                    && loaded.manifest == intent.expected_manifest()?
                {
                    if trash.read(record.id, TrashState::Committed)? != *record {
                        return Err(io::Error::other("The deletion record changed during restoration"));
                    }
                    let super::collections::trash::TrashContent::Playlist { original_index, .. } = &record.content
                    else {
                        return Err(io::Error::other("Invalid playlist restoration intent"));
                    };
                    for &other in &collection.playlist_order {
                        let other = PlaylistStore::new(&paths, id, other).load()?;
                        if other.manifest.name.eq_ignore_ascii_case(&loaded.manifest.name) {
                            return Err(io::Error::other("The replacement playlist name is already in use"));
                        }
                    }
                    collection.playlist_order.insert((*original_index).min(collection.playlist_order.len()), playlist);
                    collection.validate().map_err(io::Error::other)?;
                    write_atomic(&manifest_path, &serde_json::to_vec_pretty(&collection)?)?;
                }
                trash.recover_playlist_restore(
                    &intent,
                    collection.playlist_order.contains(&playlist),
                    &loaded.manifest,
                )?;
            }
            for (restore, playlist) in trash.pending_restores()? {
                if !collection.playlist_order.contains(&playlist) {
                    return Err(io::Error::other("The original playlist for an interrupted restoration is missing"));
                }
                let manifest = PlaylistStore::new(&paths, id, playlist).load()?.manifest;
                trash.recover_restore(restore, &manifest)?;
            }
            for (state, record) in trash.list()? {
                if state != TrashState::Prepared {
                    continue;
                }
                let playlist = record.playlist().id;
                let present = collection.playlist_order.contains(&playlist);
                if matches!(&record.content, super::collections::trash::TrashContent::Playlist { .. }) {
                    let store = PlaylistStore::new(&paths, id, playlist);
                    store.recover()?;
                    let manifest = store.load()?.manifest;
                    trash.recover_playlist_record(&record, present, &manifest)?;
                } else if present {
                    let manifest = PlaylistStore::new(&paths, id, playlist).load()?.manifest;
                    trash.recover_item_record(&record, &manifest)?;
                }
            }
            super::collections::inbox::import_pending(&paths, &mut collection)?;
            super::collections::inbox::import_items(&paths, &collection, |_| true, |_| {})?;
        }
        let active = collection
            .active_playlist
            .and_then(|id| collection.playlist_order.iter().position(|p| *p == id))
            .unwrap_or(0);
        let mut slots = Vec::new();
        for &id in &collection.playlist_order {
            let store = PlaylistStore::new(&paths, collection.id, id);
            if !read_only {
                store.recover()?;
            }
            let loaded = store.load()?;
            let manifest = &loaded.manifest;
            let saved = Snapshot {
                sources: manifest.entries.iter().map(|entry| entry.source.clone()).collect(),
                ids: manifest.entries.iter().map(|entry| entry.id).collect(),
                custom_titles: manifest
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, entry)| entry.custom_title.clone().map(|title| (i, title)))
                    .collect(),
                thumbnail_selections: manifest
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, entry)| entry.thumbnail_selection.map(|selection| (i, selection)))
                    .collect(),
                current: manifest.current.and_then(|id| manifest.entries.iter().position(|entry| entry.id == id)),
                artwork: manifest.artwork.clone(),
                thumbnail_quality: manifest.thumbnail_quality,
                import_rules: manifest.import_rules,
                position: manifest.position,
            };
            slots.push(Slot {
                name: manifest.name.clone(),
                autosave: !read_only && manifest.autosave,
                saved,
                id,
                dirty: loaded.externally_edited,
                stored: Some(loaded),
                draft: None,
                draft_deleted: Vec::new(),
            });
        }
        // A reader cannot recover pending transactions or acquire the writer's
        // lock. Each pair is checked by PlaylistStore::load; reject a manifest
        // change during loading rather than presenting a partially edited list.
        if read_only && fs::read(&manifest_path)? != manifest_bytes {
            return Err(io::Error::other("Collection changed while loading; retry"));
        }
        let dirty = !read_only && slots.iter().any(|slot| slot.dirty);
        let collection_label =
            if read_only { format!("Read-only: {}", collection.name) } else { collection.name.clone() };
        Ok(Self {
            collection_history_undo: Default::default(),
            collection_history_redo: Default::default(),
            pending_remote_history: None,
            pending_copy_publication: None,
            deferred_restore_undo: None,
            last_history_edit: 0,
            last_transaction_history_cleanup: None,
            read_only_quality_origin: read_only.then(|| (paths.clone(), id)),
            storage: lock.map(|lock| CollectionStorage {
                paths,
                collection,
                watch: None,
                retry_transfers: false,
                _lock: lock,
            }),
            collection_label,
            temporary,
            keep_session: false,
            active,
            slots,
            writable: !read_only,
            dirty,
        })
    }

    fn new_session(config: &Path) -> io::Result<Self> {
        let paths = CollectionPaths::sessions(config);
        let mut collection = CollectionManifest::new("Temporary collection".into());
        let id = collection.id;
        let dir = paths.collection_dir(id);
        fs::create_dir_all(dir.parent().ok_or_else(|| io::Error::other("Missing sessions directory"))?)?;
        fs::create_dir(&dir)?;
        let lock = Self::session_lock(&paths, id)?;
        let mut playlist = PlaylistManifest::new("Default playlist".into());
        playlist.autosave = false;
        collection.playlist_order.push(playlist.id);
        collection.active_playlist = Some(playlist.id);
        PlaylistStore::new(&paths, id, playlist.id).create(playlist)?;
        write_atomic(&paths.collection_manifest(id), &serde_json::to_vec_pretty(&collection)?)?;
        sync_directory(&dir)?;
        Self::open_storage(paths, id, Some(lock), false, true)
    }

    fn session_lock(paths: &CollectionPaths, id: CollectionId) -> io::Result<File> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths.collection_dir(id).join("collection.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "This session is already open in another window",
                ));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        Ok(lock)
    }

    fn recover_session(config: &Path, id: CollectionId) -> io::Result<Self> {
        let paths = CollectionPaths::sessions(config);
        let lock = Self::session_lock(&paths, id)?;
        if paths.collection_dir(id).join("closed").try_exists()? {
            return Err(io::Error::other("Session was closed normally"));
        }
        Self::open_storage(paths, id, Some(lock), false, true)
    }

    pub fn list_sessions(config: &Path) -> io::Result<String> {
        let paths = CollectionPaths::sessions(config);
        let entries = match fs::read_dir(config.join("sessions")) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
            Err(err) => return Err(err),
        };
        let mut lines = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(id) = entry.file_name().to_string_lossy().parse::<CollectionId>() else { continue };
            let Ok(_lock) = Self::session_lock(&paths, id) else { continue };
            if !entry.path().join("closed").try_exists()? && Self::read_collection(&paths, id).is_ok() {
                lines.push(id.to_string());
            }
        }
        lines.sort();
        Ok(lines.join("\n"))
    }

    pub fn temporary_for_switch() -> io::Result<Self> {
        Self::new_session(&config_dir())
    }

    pub fn recover_for_switch(id: CollectionId) -> io::Result<Self> {
        Self::recover_session(&config_dir(), id)
    }

    pub fn session_choices(config: &Path) -> io::Result<Vec<(CollectionId, String)>> {
        let paths = CollectionPaths::sessions(config);
        Ok(Self::list_sessions(config)?
            .lines()
            .filter_map(|line| {
                let id = line.parse::<CollectionId>().ok()?;
                let collection = Self::read_collection(&paths, id).ok()?;
                Some((id, format!("{} · {} playlists · {}", collection.name, collection.playlist_order.len(), id)))
            })
            .collect())
    }

    /// Keep a checkpoint on disk if requested, otherwise discard on normal exit.
    pub fn finish_temporary(&mut self) -> io::Result<()> {
        if self.temporary && self.keep_session { self.flush() } else { self.close_temporary() }
    }

    /// Publish a complete copy before retiring the original recovery session.
    /// Keep playlist/item identities and leave the session intact on failure.
    pub fn promote_session(&mut self, config: &Path, name: &str) -> io::Result<()> {
        if !self.temporary {
            return Err(io::Error::other("No temporary session to save"));
        }
        let name = name.trim();
        if name.is_empty() || name.contains(['\r', '\n', '\0']) {
            return Err(io::Error::other("Invalid collection name"));
        }
        self.flush()?;
        let old = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing session storage"))?;
        let (paths, mut index, _index_lock) = Self::open_index(config, true)?;
        for &id in &index.collection_order {
            if Self::read_collection(&paths, id)?.name.eq_ignore_ascii_case(name) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Collection name already exists"));
            }
        }
        let mut collection = old.collection.clone();
        collection.id = CollectionId::new();
        collection.name = name.to_owned();
        let id = collection.id;
        let stage = config.join(format!(".collections-promote-{id}"));
        fs::create_dir(&stage)?;
        let result = (|| -> io::Result<Self> {
            let staged = CollectionPaths::new(&stage);
            for slot in &self.slots {
                let mut manifest =
                    slot.stored.as_ref().ok_or_else(|| io::Error::other("Missing saved playlist"))?.manifest.clone();
                manifest.autosave = true;
                PlaylistStore::new(&staged, id, slot.id).create(manifest)?;
            }
            write_atomic(&staged.collection_manifest(id), &serde_json::to_vec_pretty(&collection)?)?;
            sync_directory(&staged.collection_dir(id))?;
            fs::rename(staged.collection_dir(id), paths.collection_dir(id))?;
            let lock = Self::session_lock(&paths, id)?;
            let next = Self::open_storage(CollectionPaths::new(config), id, Some(lock), false, false)?;
            sync_directory(paths.index().parent().ok_or_else(|| io::Error::other("Missing index directory"))?)?;
            index.collection_order.push(id);
            if index.default_collection.is_none() {
                index.default_collection = Some(id);
            }
            write_atomic(&paths.index(), &serde_json::to_vec_pretty(&index)?)?;
            Ok(next)
        })();
        let _ = fs::remove_dir_all(&stage);
        let next = result?;
        if let Err(err) = self.close_temporary() {
            log::warn!("Collection saved; could not retire recovery session: {err}");
        }
        *self = next;
        Ok(())
    }

    pub fn is_temporary(&self) -> bool {
        self.temporary
    }

    /// Mark a normally closed session only after its last checkpoint succeeds.
    pub fn close_temporary(&mut self) -> io::Result<()> {
        if !self.temporary {
            return Ok(());
        }
        self.flush()?;
        let Some(storage) = &self.storage else { return Ok(()) };
        let dir = storage.paths.collection_dir(storage.collection.id);
        write_atomic(&dir.join("closed"), b"closed\n")?;
        // Release the OS lock before deletion (required on Windows). The marker
        // prevents a racing recovery from opening a normally closed session.
        self.storage = None;
        self.writable = false;
        self.temporary = false;
        let discarded = dir.with_file_name(format!(".closed-{}", uuid::Uuid::new_v4()));
        fs::rename(&dir, &discarded)?;
        fs::remove_dir_all(discarded)
    }

    pub fn collection_label(&self) -> &str {
        &self.collection_label
    }

    pub(crate) fn active_playlist_id(&self) -> Option<PlaylistId> {
        self.slots.get(self.active).map(|slot| slot.id)
    }

    /// Both saved and working states are roots, even for inactive slots and
    /// memory-only temporary sessions. Do not flush or clone their contents.
    #[allow(dead_code)] // Consumed by maintenance in a subsequent phase.
    pub(crate) fn collect_workspace_cache_protection(&self, protection: &mut super::HistoryCacheProtection) {
        for slot in &self.slots {
            protection.items.extend(slot.saved.ids.iter().map(|&id| (slot.id, id)));
            if let Some(draft) = &slot.draft {
                protection.items.extend(draft.ids.iter().map(|&id| (slot.id, id)));
            }
            protection.items.extend(slot.draft_deleted.iter().map(|&id| (slot.id, id)));
        }
    }

    /// Change the order of already stored playlists without saving their drafts
    /// or switching the currently playing workspace. `to` is the final index.
    pub(crate) fn reorder_playlist(&mut self, id: PlaylistId, to: usize) -> io::Result<bool> {
        self.check_pending_history_edit()?;
        let from = self.playlist_index(id).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
        let before: Vec<_> = self.slots.iter().map(|slot| slot.id).collect();
        if !self.write_playlist_order(id, to)? {
            return Ok(false);
        }
        self.record_collection_command(CollectionHistoryAction::Reorder { id, from, to }, before);
        Ok(true)
    }

    /// Publish only after the storage operation has succeeded. Replays must
    /// move the existing command between branches instead of calling this.
    fn record_collection_command(&mut self, action: CollectionHistoryAction, before: Vec<PlaylistId>) {
        let after = self.slots.iter().map(|slot| slot.id).collect::<Vec<_>>();
        debug_assert!(
            before != after
                || matches!(
                    &action,
                    CollectionHistoryAction::RemoteCopy { .. }
                        | CollectionHistoryAction::RemoteItemCopy { .. }
                        | CollectionHistoryAction::QueuedMove { .. }
                        | CollectionHistoryAction::RemoteItemMove { .. }
                        | CollectionHistoryAction::RemoteRestore { .. }
                        | CollectionHistoryAction::QueuedRestore { .. }
                )
        );
        self.last_history_edit = super::next_history_sequence();
        self.collection_history_redo.clear();
        if self.collection_history_undo.back().is_some_and(|entry| entry.after != before) {
            self.collection_history_undo.clear();
        }
        self.collection_history_undo.push_back(CollectionHistoryCommand {
            sequence: self.last_history_edit,
            action,
            before,
            after,
        });
    }

    pub(crate) fn last_history_edit(&self) -> u64 {
        self.last_history_edit
    }

    // Membership edits without a replay command invalidate order snapshots.
    // Advance the edit sequence so the window also discards its other redo branches.
    fn record_membership_edit(&mut self) {
        self.last_history_edit = super::next_history_sequence();
        self.collection_history_undo = Default::default();
        self.collection_history_redo = Default::default();
    }

    pub(crate) fn prune_collection_history_boundary(&mut self, boundary: super::HistoryBoundary) {
        let pending = self.pending_remote_history;
        self.collection_history_undo.retain(|command| {
            pending.is_some_and(|ticket| !ticket.redo && ticket.sequence == command.sequence)
                || boundary.keeps(command.sequence, false)
        });
        self.collection_history_redo.retain(|command| {
            pending.is_some_and(|ticket| ticket.redo && ticket.sequence == command.sequence)
                || boundary.keeps(command.sequence, true)
        });
    }

    pub(crate) fn clear_collection_redo_history(&mut self) {
        if self.pending_remote_history.is_some_and(|ticket| ticket.redo) {
            return;
        }
        self.collection_history_redo = Default::default();
    }

    /// Transfer history only after the current collection has been saved.
    /// No pending request may outlive its in-memory reservation this way.
    pub(crate) fn park_collection_history(&mut self) -> Option<ParkedCollectionHistory> {
        let id = self.collection_id()?;
        if !self.writable
            || self.dirty
            || !self.can_leave()
            || self.has_pending_remote_history()
            || self.has_deferred_restore_undo()
        {
            return None;
        }
        Some(ParkedCollectionHistory {
            id,
            expected: self
                .slots
                .iter()
                .map(|slot| (slot.id, slot.name.clone(), slot.autosave, slot.saved.clone()))
                .collect(),
            undo: std::mem::take(&mut self.collection_history_undo),
            redo: std::mem::take(&mut self.collection_history_redo),
            last_history_edit: self.last_history_edit,
        })
    }

    /// Reopen normally first so pending imports, disk recovery and the writer
    /// lock remain authoritative. Never restore an obsolete collection snapshot.
    pub(crate) fn resume_collection_history(&mut self, parked: ParkedCollectionHistory) -> bool {
        if !self.writable
            || self.dirty
            || self.collection_id() != Some(parked.id)
            || !self.collection_history_undo.is_empty()
            || !self.collection_history_redo.is_empty()
            || self.slots.len() != parked.expected.len()
            || !self.slots.iter().zip(&parked.expected).all(|(slot, (id, name, autosave, snapshot))| {
                slot.id == *id && &slot.name == name && slot.autosave == *autosave && slot.saved.same_contents(snapshot)
            })
        {
            return false;
        }
        self.collection_history_undo = parked.undo;
        self.collection_history_redo = parked.redo;
        self.last_history_edit = self.last_history_edit.max(parked.last_history_edit);
        true
    }

    pub(crate) fn collection_history_bytes(&self) -> usize {
        Self::history_command_bytes(&self.collection_history_undo, &self.collection_history_redo)
    }

    fn history_command_bytes(
        undo: &std::collections::VecDeque<CollectionHistoryCommand>,
        redo: &std::collections::VecDeque<CollectionHistoryCommand>,
    ) -> usize {
        use std::mem::size_of;
        (undo.capacity() + redo.capacity()) * size_of::<CollectionHistoryCommand>()
            + undo
                .iter()
                .chain(redo.iter())
                .map(|entry| {
                    (entry.before.capacity() + entry.after.capacity()) * size_of::<PlaylistId>()
                        + match &entry.action {
                            CollectionHistoryAction::RemoteMove { receipt } => {
                                size_of::<PlaylistMoveResult>()
                                    + [&receipt.before, &receipt.after]
                                        .into_iter()
                                        .map(|manifest| {
                                            manifest.name.capacity()
                                                + manifest.entries.capacity() * size_of::<PlaylistEntry>()
                                                + manifest
                                                    .entries
                                                    .iter()
                                                    .map(|entry| {
                                                        super::history_source_bytes(&entry.source)
                                                            + entry
                                                                .custom_title
                                                                .as_ref()
                                                                .map_or(0, |title| title.capacity())
                                                    })
                                                    .sum::<usize>()
                                                + manifest.artwork.as_ref().map_or(0, |art| art.history_payload_bytes())
                                        })
                                        .sum::<usize>()
                            }
                            CollectionHistoryAction::RemoteRestore { receipt, .. } => receipt.capacity(),
                            CollectionHistoryAction::QueuedRestore { request, .. } => request.capacity(),
                            CollectionHistoryAction::RemoteItemMove { request, .. } => request.capacity(),
                            CollectionHistoryAction::QueuedMove { name, request } => {
                                name.capacity() + request.capacity()
                            }
                            CollectionHistoryAction::RemoteCopy { name, receipt, .. } => {
                                name.capacity() + receipt.as_ref().map_or(0, |bytes| bytes.capacity())
                            }
                            CollectionHistoryAction::Delete { name, snapshot, .. } => {
                                name.capacity() + std::mem::size_of::<Snapshot>() + snapshot.history_bytes()
                            }
                            CollectionHistoryAction::Create { name, duplicate, playback_origin, .. } => {
                                name.capacity()
                                    + duplicate.as_ref().map_or(0, |snapshot| {
                                        std::mem::size_of::<Snapshot>() + snapshot.history_bytes()
                                    })
                                    + playback_origin
                                        .as_ref()
                                        .map_or(0, |(_, ids)| ids.capacity() * std::mem::size_of::<PlaylistItemId>())
                            }
                            _ => 0,
                        }
                })
                .sum::<usize>()
    }

    pub(crate) fn distant_collection_history_sequence(&self, redo: bool) -> Option<u64> {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        history.front().map(|command| command.sequence)
    }

    pub(crate) fn shrink_collection_history_storage(&mut self) {
        self.collection_history_undo.shrink_to_fit();
        self.collection_history_redo.shrink_to_fit();
    }

    #[cfg(test)]
    pub(crate) fn trim_collection_history_to(&mut self, budget: usize) {
        if self.collection_history_bytes() <= budget {
            return;
        }
        self.collection_history_undo.shrink_to_fit();
        self.collection_history_redo.shrink_to_fit();
        while self.collection_history_bytes() > budget {
            if self.collection_history_redo.len() > self.collection_history_undo.len()
                || self.collection_history_undo.is_empty()
            {
                if self.collection_history_redo.is_empty() {
                    break;
                }
                self.collection_history_redo.pop_front();
                self.collection_history_redo.shrink_to_fit();
            } else {
                self.collection_history_undo.pop_front();
                self.collection_history_undo.shrink_to_fit();
            }
        }
    }

    #[allow(dead_code)] // Global UI routing.
    pub(crate) fn collection_history_sequence(&self, redo: bool) -> Option<u64> {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        Some(history.back()?.sequence)
    }

    pub(crate) fn has_collection_history(&self, redo: bool) -> bool {
        if redo { !self.collection_history_redo.is_empty() } else { !self.collection_history_undo.is_empty() }
    }

    /// The next collection action, independent of focus or availability.
    pub(crate) fn collection_history_action_label(&self, redo: bool) -> Option<String> {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back()?;
        let verb = if redo { "Redo" } else { "Undo" };
        match &entry.action {
            CollectionHistoryAction::RemoteRestore { .. } | CollectionHistoryAction::QueuedRestore { .. } => {
                Some(format!("{verb} Restore to Collection"))
            }
            CollectionHistoryAction::RemoteItemCopy { .. } => Some(format!("{verb} Copy Items")),
            CollectionHistoryAction::RemoteItemMove { .. } => Some(format!("{verb} Move Items")),
            CollectionHistoryAction::QueuedMove { name, .. } => Some(format!("{verb} Transfer Playlist \"{name}\"")),
            CollectionHistoryAction::RemoteMove { receipt } => {
                let name = if redo { &receipt.after.name } else { &receipt.before.name };
                Some(format!("{verb} Transfer Playlist \"{name}\""))
            }
            CollectionHistoryAction::RemoteCopy { name, .. } => Some(format!("{verb} Copy Playlist \"{name}\"")),
            CollectionHistoryAction::Delete { name, restore, .. } => {
                let operation = if *restore { "Restore" } else { "Delete" };
                Some(format!("{verb} {operation} Playlist \"{name}\""))
            }
            CollectionHistoryAction::Create { name, duplicate, .. } => {
                let operation = if duplicate.is_some() { "Duplicate" } else { "Create" };
                Some(format!("{verb} {operation} Playlist \"{name}\""))
            }
            CollectionHistoryAction::Reorder { id, .. } => {
                let name = self.playlist_browse_name(*id).unwrap_or("Unknown playlist");
                Some(format!("{verb} Move Playlist \"{name}\""))
            }
        }
    }

    fn record_remote_restore(&mut self, result: &CrossRestoreResult) -> io::Result<()> {
        let receipt = serde_json::to_vec(result)?;
        let before = self.slots.iter().map(|slot| slot.id).collect();
        self.record_collection_command(
            CollectionHistoryAction::RemoteRestore {
                destination: result.destination,
                playlist: result.after.id,
                receipt,
            },
            before,
        );
        Ok(())
    }

    pub(crate) fn collection_history_is_remote_restore(&self, redo: bool) -> bool {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        history.back().is_some_and(|entry| {
            matches!(
                &entry.action,
                CollectionHistoryAction::RemoteRestore { .. } | CollectionHistoryAction::QueuedRestore { .. }
            )
        })
    }

    pub(crate) fn replay_remote_restore(&mut self, redo: bool) -> io::Result<bool> {
        self.replay_remote_restore_auto_at(&config_dir(), redo)
    }

    /// Keep direct replay for closed collections. Only a typed owner conflict
    /// permits publication of a new remote request, never an arbitrary I/O error.
    fn replay_remote_restore_auto_at(&mut self, config: &Path, redo: bool) -> io::Result<bool> {
        match self.replay_remote_restore_at(config, redo) {
            Ok(()) => Ok(false),
            Err(err) => {
                let Some(busy) = err.get_ref().and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>()) else {
                    return Err(err);
                };
                let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
                let Some(CollectionHistoryAction::RemoteRestore { destination, receipt, .. }) =
                    history.back().map(|entry| &entry.action)
                else {
                    return Err(err);
                };
                if *destination != busy.id {
                    return Err(err);
                }
                let payload = receipt.clone();
                if redo {
                    let result: CrossRestoreResult = serde_json::from_slice(&payload)?;
                    return self.start_remote_restore_redo(config, &result);
                }
                let request = self.prepare_remote_restore_undo(config, payload)?;
                self.pending_copy_publication = Some(request);
                self.retry_transfers(true);
                if let Err(err) = self.retry_copy_publication() {
                    log::warn!("Could not submit remote Restore Undo; retrying: {err}");
                }
                Ok(true)
            }
        }
    }

    fn prepare_remote_restore_undo(
        &mut self,
        config: &Path,
        payload: Vec<u8>,
    ) -> io::Result<super::collections::replay::ReplayRequest> {
        use super::collections::{
            replay::{self, ReplayKind, ReplayRequest},
            trash::TrashStore,
        };
        let result: CrossRestoreResult = serde_json::from_slice(&payload)?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let source = storage.collection.id;
        if !self.can_track_saved_restore()
            || source != result.original.collection
            || storage.paths.index() != CollectionPaths::new(config).index()
        {
            return Err(io::Error::other("The original collection is unavailable"));
        }
        if replay::protected_copy_deletions(&storage.paths, source, None)?.contains(&result.original.id) {
            return Err(io::Error::other("The Recycle Bin entry is needed by another Undo or Redo"));
        }
        let trash = TrashStore::new(&storage.paths, source);
        trash.check_cross_restore_reinstatement(&result.original, &result.selected)?;
        if result.before.is_none() {
            let original = result.original.playlist();
            let retained = PlaylistStore::new(&storage.paths, source, original.id).load()?;
            if storage.collection.playlist_order.contains(&original.id)
                || retained.externally_edited
                || retained.manifest != *original
            {
                return Err(io::Error::other("The original deleted playlist changed"));
            }
        }
        let ticket = self.begin_remote_history_replay(false)?;
        let request = ReplayRequest::new(
            ticket.attempt,
            ticket.sequence,
            false,
            source,
            ticket.destination,
            ticket.playlist,
            ReplayKind::Restore,
            payload,
        );
        if request.is_err() {
            self.finish_remote_history_replay(ticket, false);
        }
        request
    }

    /// Reconcile source readiness even after reopening a collection. The
    /// durable request, not the current session history, authorizes this step.
    fn poll_remote_restore_undo_sources(&self, paths: &CollectionPaths, source: CollectionId) -> io::Result<()> {
        use super::collections::{
            replay::{self, ReplayKind},
            trash::TrashStore,
        };
        let trash = TrashStore::new(paths, source);
        for request in replay::requests(paths, source, false)? {
            if request.kind != ReplayKind::Restore || request.redo || request.destination_outcome(paths)?.is_some() {
                continue;
            }
            if request.execution_started(paths)? && !request.restore_source_ready(paths)? {
                // A failed or interrupted preparation must not release the
                // reservation or authorize removal from the destination.
                if let Err(err) = trash.reinstate_remote_restore_source(&request) {
                    log::warn!("Could not prepare remote Restore Undo {}: {err}", request.attempt);
                }
            }
        }
        Ok(())
    }

    fn confirm_remote_restore_undo(&mut self, request: &super::collections::replay::ReplayRequest) -> io::Result<bool> {
        use super::collections::replay::{ReplayKind, ReplayOutcome};
        let Some(ticket) = self.pending_remote_history else { return Ok(false) };
        if request.kind != ReplayKind::Restore
            || request.redo
            || ticket.redo
            || self.collection_id() != Some(request.source)
            || request.attempt != ticket.attempt
            || request.sequence != ticket.sequence
            || request.destination != ticket.destination
            || request.playlist != ticket.playlist
        {
            return Err(io::Error::other("Restore Undo confirmation does not match the pending operation"));
        }
        let Some(entry) = self.collection_history_undo.back().filter(|entry| entry.sequence == ticket.sequence) else {
            return Err(io::Error::other("The pending Restore history entry has changed"));
        };
        let CollectionHistoryAction::RemoteRestore { receipt, .. } = &entry.action else {
            return Err(io::Error::other("The pending Restore history entry has changed"));
        };
        if receipt != &request.payload {
            return Err(io::Error::other("The pending Restore result has changed"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let Some(outcome) = request.outcome(&storage.paths)? else { return Ok(false) };
        match outcome {
            ReplayOutcome::Committed(bytes) => {
                serde_json::from_slice::<()>(&bytes)?;
                if !request.restore_source_ready(&storage.paths)? {
                    return Err(io::Error::other("Restore Undo source preparation has not been confirmed"));
                }
                Ok(self.finish_remote_history_replay(ticket, true))
            }
            ReplayOutcome::Rejected(message) => {
                if request.execution_started(&storage.paths)? {
                    return Err(io::Error::other("Restore Undo needs recovery after execution began"));
                }
                if !self.finish_remote_history_replay(ticket, false) {
                    return Err(io::Error::other("The pending Restore history entry has changed"));
                }
                Err(io::Error::other(message))
            }
        }
    }

    fn replay_remote_restore_at(&mut self, config: &Path, redo: bool) -> io::Result<()> {
        use super::collections::trash::{self, TrashState, TrashStore};
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        if matches!(history.back().map(|entry| &entry.action), Some(CollectionHistoryAction::QueuedRestore { .. })) {
            return self.replay_queued_restore_at(config, redo);
        }
        let Some(CollectionHistoryAction::RemoteRestore { receipt, .. }) = history.back().map(|entry| &entry.action)
        else {
            return Err(io::Error::other("No restoration history is available"));
        };
        let result: CrossRestoreResult = serde_json::from_slice(receipt)?;
        let ticket = self.begin_remote_history_replay(redo)?;
        let outcome = (|| -> io::Result<Option<Vec<u8>>> {
            let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
            if storage.collection.id != result.original.collection
                || storage.paths.index() != CollectionPaths::new(config).index()
            {
                return Err(io::Error::other("The original collection is unavailable"));
            }
            if redo {
                let trash = TrashStore::new(&storage.paths, storage.collection.id);
                if trash.read(result.original.id, TrashState::Committed)? != result.original {
                    return Err(io::Error::other("The original deletion has changed"));
                }
                let next = if result.before.is_none() {
                    self.trash_restore_playlist_with_result(
                        config,
                        result.original.id,
                        result.destination,
                        Some(&result.after.name),
                    )?
                } else {
                    self.trash_restore_items_with_result(
                        config,
                        result.original.id,
                        Some(&result.selected),
                        result.destination,
                        result.after.id,
                    )?
                };
                Ok(Some(serde_json::to_vec(&next)?))
            } else {
                let target = Self::open_selected(config, Some(result.destination), false)?;
                // This destination was opened exclusively for this transaction;
                // its remembered active item is not being played in a window.
                let live = Some(target.snapshot());
                let index =
                    target.check_saved_transfer_playlist_with_live(result.destination, result.after.id, live)?;
                let live = &target.slots[index].stored.as_ref().unwrap().manifest;
                let plan = result.plan_destination_removal(live)?;
                match plan {
                    Some(after) => trash::compensate_item_restore(
                        &storage.paths,
                        &result.original,
                        &result.selected,
                        result.destination,
                        live,
                        &after,
                    )?,
                    None => {
                        trash::compensate_playlist_restore(&storage.paths, &result.original, result.destination, live)?
                    }
                }
                Ok(None)
            }
        })();
        match outcome {
            Ok(receipt) => {
                if let Some(bytes) = receipt {
                    let history =
                        if redo { &mut self.collection_history_redo } else { &mut self.collection_history_undo };
                    if let Some(CollectionHistoryAction::RemoteRestore { receipt, .. }) =
                        history.back_mut().map(|entry| &mut entry.action)
                    {
                        *receipt = bytes;
                    }
                }
                self.finish_remote_history_replay(ticket, true);
                Ok(())
            }
            Err(err) => {
                self.finish_remote_history_replay(ticket, false);
                Err(err)
            }
        }
    }

    #[cfg(test)]
    fn dispatch_restore_undo_replay(
        &mut self,
        request: &super::collections::replay::ReplayRequest,
        live: Option<&Snapshot>,
    ) -> io::Result<bool> {
        self.dispatch_restore_undo_replay_with_playback(request, live, false)
    }

    /// Destination-owner half of remote Restore Undo. The initial call
    /// publishes a plan and claim; subsequent calls wait for source readiness.
    fn dispatch_restore_undo_replay_with_playback(
        &mut self,
        request: &super::collections::replay::ReplayRequest,
        live: Option<&Snapshot>,
        playback_idle: bool,
    ) -> io::Result<bool> {
        use super::collections::{
            replay::{ReplayKind, ReplayOutcome},
            trash::RemoteRestoreUndoPlan,
        };
        if request.kind != ReplayKind::Restore
            || request.redo
            || !self.can_track_saved_restore()
            || self.collection_id() != Some(request.destination)
        {
            return Err(io::Error::other("Invalid Restore Undo destination"));
        }
        let paths = self.storage.as_ref().unwrap().paths.clone();
        if request.destination_outcome(&paths)?.is_some() {
            request.notify_source(&paths)?;
            return Ok(false);
        }
        let started = request.execution_started(&paths)?;
        if self.has_pending_remote_history() || self.has_deferred_restore_undo() {
            if !started {
                request.finish(
                    &paths,
                    ReplayOutcome::Rejected(format!(
                        "Collection '{}' is waiting for another Undo or Redo to finish",
                        self.collection_label
                    )),
                )?;
            }
            return Ok(false);
        }
        if self.dirty {
            return Ok(false);
        }
        let result: CrossRestoreResult = serde_json::from_slice(&request.payload)?;
        if result.original.collection != request.source
            || result.destination != request.destination
            || result.after.id != request.playlist
        {
            return Err(io::Error::other("Invalid Restore Undo result"));
        }
        let active = self.active_playlist_id() == Some(request.playlist);
        let item_restore = result.before.is_some();
        let allow_active_whole = playback_idle
            && live.is_some_and(|snapshot| {
                snapshot.same_contents(self.snapshot()) && snapshot.same_contents(&self.slots[self.active].saved)
            });
        let workspace = if item_restore || allow_active_whole { live } else { None };
        let removing_current = active
            && item_restore
            && live
                .and_then(|snapshot| snapshot.current.and_then(|i| snapshot.ids.get(i)))
                .is_some_and(|id| result.selected.contains(id));
        if !started {
            if active && !item_restore && !allow_active_whole {
                request.finish(
                    &paths,
                    ReplayOutcome::Rejected(format!(
                        "Could not undo restoring playlist '{}' - stop playback and save any changes first",
                        result.after.name
                    )),
                )?;
                return Ok(false);
            }
            let preflight = (|| -> io::Result<RemoteRestoreUndoPlan> {
                let index =
                    self.check_saved_transfer_playlist_with_live(request.destination, request.playlist, workspace)?;
                if removing_current {
                    return Err(io::Error::other("One of the restored items is current"));
                }
                let storage = self.storage.as_ref().unwrap();
                let live = &self.slots[index].stored.as_ref().unwrap().manifest;
                if Self::read_collection(&paths, request.destination)? != storage.collection {
                    return Err(io::Error::other("The destination collection changed"));
                }
                RemoteRestoreUndoPlan::prepare(&paths, request, &storage.collection, live)
            })();
            let plan = match preflight {
                Ok(plan) => plan,
                Err(err) => {
                    // No source or destination mutation for this request has
                    // been authorized yet. Reject without taking a claim.
                    request.finish(
                        &paths,
                        ReplayOutcome::Rejected(format!(
                            "Could not undo restoring playlist '{}' - {err}",
                            result.after.name
                        )),
                    )?;
                    return Ok(false);
                }
            };
            request.persist_restore_destination_plan(&paths, &plan)?;
            if !request.claim_execution(&paths)? {
                return Err(io::Error::other("Restore Undo destination claim changed"));
            }
            return Ok(false);
        }
        let plan = request
            .restore_destination_plan(&paths)?
            .ok_or_else(|| io::Error::other("Missing Restore Undo destination plan"))?;
        plan.validate_request(request)?;
        if !request.restore_source_ready(&paths)? {
            return Ok(false);
        }
        // Playback may have selected a restored item while source preparation
        // was in flight. Keep both sides intact until removal becomes safe.
        if removing_current || (active && !item_restore && !allow_active_whole) {
            return Ok(false);
        }
        // Recheck the live workspace and playback state after source readiness.
        // Never discard an unsaved workspace or interrupt live playback.
        let index = self.playlist_index(request.playlist);
        if index.is_some() {
            self.check_saved_transfer_playlist_with_live(request.destination, request.playlist, workspace)?;
        } else if plan.membership().is_none() {
            return Err(io::Error::other("The destination playlist no longer exists"));
        }
        if Self::read_collection(&paths, request.destination)? != self.storage.as_ref().unwrap().collection {
            return Err(io::Error::other("The destination collection changed"));
        }
        let loaded = match plan.finish_destination(&paths, request) {
            Ok(loaded) => loaded,
            Err(err) => {
                // A failed write may already have modified the disk. Stop
                // saving stale workspace state; reopen before recovery.
                self.writable = false;
                return Err(io::Error::other(format!("{err}; reopen the collection before further changes")));
            }
        };
        if let Some(loaded) = loaded {
            let slot = &mut self.slots[index.expect("Item restore target was checked")];
            slot.saved = Snapshot::from_manifest(&loaded.manifest);
            slot.stored = Some(loaded);
            slot.draft = if active {
                // A saved cursor may be older than the actual decoder cursor.
                Some(slot.saved.clone().with_playback_cursor(live.expect("Active workspace was checked")))
            } else {
                None
            };
            slot.draft_deleted.clear();
            slot.dirty = false;
        } else {
            // Read back the committed membership: the selected playlist may
            // have changed while waiting for the source readiness marker.
            let after = match Self::read_collection(&paths, request.destination) {
                Ok(after) => after,
                Err(err) => {
                    self.writable = false;
                    return Err(err);
                }
            };
            let remaining: Vec<_> =
                self.slots.iter().filter(|slot| slot.id != request.playlist).map(|slot| slot.id).collect();
            if remaining.is_empty() || after.playlist_order != remaining {
                self.writable = false;
                return Err(io::Error::other("Restore Undo membership changed; reopen the collection"));
            }
            let selected = after.active_playlist.or_else(|| self.active_playlist_id());
            self.storage.as_mut().unwrap().collection = after;
            if let Some(index) = index {
                self.slots.remove(index);
            }
            self.active = selected.and_then(|id| self.playlist_index(id)).unwrap_or(0);
        }
        self.record_membership_edit();
        request.finish(&paths, ReplayOutcome::Committed(serde_json::to_vec(&())?))?;
        Ok(true)
    }

    /// Prepare a Redo using the durable queued Restore protocol. Do not
    /// advance history merely because publication succeeded.
    fn prepare_remote_restore_redo(
        &self,
        config: &Path,
        result: &CrossRestoreResult,
        attempt: uuid::Uuid,
    ) -> io::Result<super::collections::trash::QueuedRestoreRequest> {
        use super::collections::trash::{QueuedRestoreTarget, TrashState, TrashStore};
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        if !self.writable
            || self.temporary
            || storage.collection.id != result.original.collection
            || storage.paths.index() != CollectionPaths::new(config).index()
        {
            return Err(io::Error::other("The original collection is unavailable"));
        }
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        if trash.read(result.original.id, TrashState::Committed)? != result.original {
            return Err(io::Error::other("The original deletion has changed"));
        }
        let target = if result.before.is_none() {
            QueuedRestoreTarget::Playlist { name: Some(result.after.name.clone()) }
        } else {
            QueuedRestoreTarget::Items { playlist: result.after.id, selected: result.selected.clone() }
        };
        let operation =
            self.trash_enqueue_restore_for(config, result.original.id, result.destination, target, Some(attempt))?;
        self.queued_restore_request(result.original.id, operation)
    }

    fn pending_restore_redo_request(&self) -> io::Result<Option<super::collections::trash::QueuedRestoreRequest>> {
        use super::collections::trash::{QueuedRestoreRequest, QueuedRestoreTarget};
        let Some(ticket) = self.pending_remote_history.filter(|ticket| ticket.redo) else { return Ok(None) };
        let Some(entry) = self.collection_history_redo.back() else {
            return Err(io::Error::other("The pending Redo history entry is missing"));
        };
        let CollectionHistoryAction::RemoteRestore { receipt, .. } = &entry.action else { return Ok(None) };
        let result: CrossRestoreResult = serde_json::from_slice(receipt)?;
        if entry.sequence != ticket.sequence
            || self.collection_id() != Some(result.original.collection)
            || result.destination != ticket.destination
            || result.after.id != ticket.playlist
        {
            return Err(io::Error::other("The pending Restore Redo history entry has changed"));
        }
        let target = if result.before.is_none() {
            QueuedRestoreTarget::Playlist { name: Some(result.after.name.clone()) }
        } else {
            QueuedRestoreTarget::Items { playlist: result.after.id, selected: result.selected.clone() }
        };
        QueuedRestoreRequest::history_redo(ticket.attempt, result.original, result.destination, target).map(Some)
    }

    fn start_remote_restore_redo(&mut self, config: &Path, result: &CrossRestoreResult) -> io::Result<bool> {
        use super::collections::trash::QueuedRestoreRequest;
        let ticket = self.begin_remote_history_replay(true)?;
        let request = match self.pending_restore_redo_request() {
            Ok(Some(request)) => request,
            other => {
                self.finish_remote_history_replay(ticket, false);
                return Err(other.err().unwrap_or_else(|| io::Error::other("Missing Restore Redo request")));
            }
        };
        let paths = self.storage.as_ref().expect("Restore Redo source was checked").paths.clone();
        // If publication failed after writing the source intent, keep the same
        // reservation and let the existing transfer tick retry the delivery.
        match self.prepare_remote_restore_redo(config, result, ticket.attempt) {
            Ok(published) if published == request => {}
            Ok(_) => {
                // The operation may already be visible to the destination.
                // Keep its reservation instead of treating it as rejected.
                log::warn!("Published Restore Redo {} does not match its reserved request", ticket.attempt);
            }
            Err(err) => {
                let definitely_not_published = match fs::read(request.outbox_path(&paths)) {
                    Err(read_err) if read_err.kind() == io::ErrorKind::NotFound => true,
                    Ok(bytes) => serde_json::from_slice::<QueuedRestoreRequest>(&bytes)
                        .is_ok_and(|existing| existing.operation != ticket.attempt),
                    Err(_) => false,
                };
                if definitely_not_published {
                    self.finish_remote_history_replay(ticket, false);
                    return Err(err);
                }
                log::warn!("Could not finish submitting Restore Redo {}; retrying confirmation: {err}", ticket.attempt);
            }
        }
        self.retry_transfers(true);
        Ok(true)
    }

    fn poll_reserved_restore_redo(
        &mut self,
        ticket: RemoteHistoryReplay,
        request: &super::collections::trash::QueuedRestoreRequest,
    ) -> io::Result<bool> {
        use super::collections::trash::{self, QueuedRestoreOutcome};
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        match trash::queued_restore_outcome(&storage.paths, request)? {
            QueuedRestoreOutcome::Pending => return Ok(false),
            QueuedRestoreOutcome::Cancelled | QueuedRestoreOutcome::Rejected => {
                if !self.finish_remote_history_replay(ticket, false) {
                    return Err(io::Error::other("The pending Restore Redo history entry has changed"));
                }
                return Err(io::Error::other(
                    "The other collection rejected or cancelled the restoration; the deleted data has been kept",
                ));
            }
            QueuedRestoreOutcome::Completed { .. } => {}
        }
        let entry = self
            .collection_history_redo
            .back()
            .filter(|entry| entry.sequence == ticket.sequence)
            .ok_or_else(|| io::Error::other("The pending Restore Redo history entry has changed"))?;
        let CollectionHistoryAction::RemoteRestore { receipt, .. } = &entry.action else {
            return Err(io::Error::other("The pending Restore Redo history entry has changed"));
        };
        let original: CrossRestoreResult = serde_json::from_slice(receipt)?;
        let Some(next) = self.remote_restore_redo_result(&original, request)? else { return Ok(false) };
        let bytes = serde_json::to_vec(&next)?;
        let CollectionHistoryAction::RemoteRestore { receipt, .. } =
            &mut self.collection_history_redo.back_mut().expect("Restore Redo history was checked").action
        else {
            unreachable!("Restore Redo history was checked")
        };
        *receipt = bytes;
        Ok(self.finish_remote_history_replay(ticket, true))
    }

    /// A receipt is usable only after source cleanup has completed. In
    /// particular, a destination acknowledgement alone is not sufficient.
    fn remote_restore_redo_result(
        &self,
        original: &CrossRestoreResult,
        request: &super::collections::trash::QueuedRestoreRequest,
    ) -> io::Result<Option<CrossRestoreResult>> {
        use super::collections::trash::{self, QueuedRestoreOutcome, QueuedRestoreTarget};
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let expected = if original.before.is_none() {
            QueuedRestoreTarget::Playlist { name: Some(original.after.name.clone()) }
        } else {
            QueuedRestoreTarget::Items { playlist: original.after.id, selected: original.selected.clone() }
        };
        if storage.collection.id != original.original.collection
            || request.record != original.original
            || request.destination != original.destination
            || request.target != expected
        {
            return Err(io::Error::other("The Restore Redo request does not match history"));
        }
        match trash::queued_restore_outcome(&storage.paths, request)? {
            QueuedRestoreOutcome::Pending => Ok(None),
            QueuedRestoreOutcome::Cancelled | QueuedRestoreOutcome::Rejected => {
                Err(io::Error::other("The destination did not complete Restore Redo"))
            }
            QueuedRestoreOutcome::Completed { before, after } => {
                if after.id != original.after.id || before.is_some() != original.before.is_some() {
                    return Err(io::Error::other("The Restore Redo receipt does not match history"));
                }
                // The receipt is authoritative even if the destination has
                // since been edited. Position is informational for Restore;
                // the next Undo will validate the actual live manifest.
                let destination_index = Self::read_collection(&storage.paths, request.destination)
                    .ok()
                    .and_then(|collection| collection.playlist_order.iter().position(|id| *id == after.id))
                    .unwrap_or(original.destination_index);
                Ok(Some(CrossRestoreResult {
                    original: request.record.clone(),
                    destination: request.destination,
                    before,
                    after,
                    destination_index,
                    selected: original.selected.clone(),
                }))
            }
        }
    }

    fn queued_restore_request(
        &self,
        deletion: uuid::Uuid,
        operation: uuid::Uuid,
    ) -> io::Result<super::collections::trash::QueuedRestoreRequest> {
        use super::collections::trash::QueuedRestoreRequest;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let path = storage
            .paths
            .collection_dir(storage.collection.id)
            .join("outbox")
            .join(format!("{deletion}.restore-request"));
        let request: QueuedRestoreRequest = serde_json::from_slice(&std::fs::read(path)?)?;
        request.validate()?;
        if request.operation != operation
            || request.record.id != deletion
            || request.record.collection != storage.collection.id
        {
            return Err(io::Error::other("The restoration request has changed"));
        }
        Ok(request)
    }

    fn record_queued_restore(&mut self, request: &super::collections::trash::QueuedRestoreRequest) -> io::Result<()> {
        use super::collections::trash::{QueuedRestoreTarget, TrashContent};
        let playlist = match (&request.target, &request.record.content) {
            (QueuedRestoreTarget::Playlist { .. }, TrashContent::Playlist { before, .. }) => before.id,
            (QueuedRestoreTarget::Items { playlist, .. }, _) => *playlist,
            _ => return Err(io::Error::other("Invalid restoration request")),
        };
        let bytes = serde_json::to_vec(request)?;
        // Retrying publication of the same durable request is not a new edit.
        if self.collection_history_undo.iter().any(|entry| {
            matches!(&entry.action,
            CollectionHistoryAction::QueuedRestore { request, .. } if *request == bytes)
        }) {
            return Ok(());
        }
        let before = self.slots.iter().map(|slot| slot.id).collect();
        self.record_collection_command(
            CollectionHistoryAction::QueuedRestore { destination: request.destination, playlist, request: bytes },
            before,
        );
        Ok(())
    }

    fn replay_queued_restore_at(&mut self, config: &Path, redo: bool) -> io::Result<()> {
        use super::collections::trash::{self, QueuedRestoreOutcome, QueuedRestoreRequest, TrashState, TrashStore};
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let Some(CollectionHistoryAction::QueuedRestore { request, .. }) = history.back().map(|entry| &entry.action)
        else {
            return Err(io::Error::other("No queued restoration history is available"));
        };
        let request: QueuedRestoreRequest = serde_json::from_slice(request)?;
        // A completed queued restoration is the same logical edit as a
        // direct restoration. Promote the receipt in place, never allocate
        // a new history sequence or discard the other history branch.
        if !redo {
            let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
            if !self.writable
                || storage.collection.id != request.record.collection
                || storage.paths.index() != CollectionPaths::new(config).index()
            {
                return Err(io::Error::other("The original collection is unavailable"));
            }
            if let QueuedRestoreOutcome::Completed { before, after } =
                trash::queued_restore_outcome(&storage.paths, &request)?
            {
                // Completion belongs to the source history, regardless of which
                // window owns the destination. Read only its atomic membership
                // manifest here; the actual replay must still validate the live
                // playlist under the destination owner lock. The position is
                // informational, not an authorization to change the destination.
                let collection = Self::read_collection(&storage.paths, request.destination)?;
                let destination_index = collection
                    .playlist_order
                    .iter()
                    .position(|id| *id == after.id)
                    .ok_or_else(|| io::Error::other("The restored playlist no longer exists"))?;
                let selected = match &request.target {
                    trash::QueuedRestoreTarget::Playlist { .. } => Vec::new(),
                    trash::QueuedRestoreTarget::Items { selected, .. } => selected.clone(),
                };
                let result = CrossRestoreResult {
                    original: request.record.clone(),
                    destination: request.destination,
                    before,
                    after,
                    destination_index,
                    selected,
                };
                let receipt = serde_json::to_vec(&result)?;
                let ticket = self.begin_remote_history_replay(false)?;
                self.collection_history_undo.back_mut().expect("History head was checked").action =
                    CollectionHistoryAction::RemoteRestore {
                        destination: result.destination,
                        playlist: result.after.id,
                        receipt,
                    };
                self.finish_remote_history_replay(ticket, false);
                return self.replay_remote_restore_at(config, false);
            }
        }
        let ticket = self.begin_remote_history_replay(redo)?;
        let outcome = (|| -> io::Result<Option<Vec<u8>>> {
            let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
            if storage.collection.id != request.record.collection
                || storage.paths.index() != CollectionPaths::new(config).index()
            {
                return Err(io::Error::other("The original collection is unavailable"));
            }
            let state = trash::queued_restore_outcome(&storage.paths, &request)?;
            match (redo, state) {
                (false, QueuedRestoreOutcome::Cancelled) => Ok(None),
                (false, QueuedRestoreOutcome::Pending) => {
                    let delivered = self.cancel_pending_restore_inner(false, request.operation)?;
                    if delivered {
                        self.deferred_restore_undo = Some(ticket.sequence);
                    }
                    Err(io::Error::other(if delivered {
                        "Cancellation requested. Undo will finish when the destination confirms cancellation."
                    } else {
                        "Restoration is being processed. Try Undo again after it finishes."
                    }))
                }
                (true, QueuedRestoreOutcome::Cancelled) => {
                    let trash = TrashStore::new(&storage.paths, storage.collection.id);
                    if trash.read(request.record.id, TrashState::Committed)? != request.record {
                        return Err(io::Error::other("The original deletion has changed"));
                    }
                    let operation = self.trash_enqueue_restore(
                        config,
                        request.record.id,
                        request.destination,
                        request.target.clone(),
                    )?;
                    self.retry_transfers(true);
                    let next = self.queued_restore_request(request.record.id, operation)?;
                    Ok(Some(serde_json::to_vec(&next)?))
                }
                (_, QueuedRestoreOutcome::Completed { .. }) => {
                    Err(io::Error::other("The restoration has completed; retry Undo"))
                }
                (_, QueuedRestoreOutcome::Rejected) => {
                    Err(io::Error::other("The destination rejected this restoration"))
                }
                _ => Err(io::Error::other("The previous restoration cancellation is not confirmed")),
            }
        })();
        match outcome {
            Ok(next) => {
                if self.deferred_restore_undo == Some(ticket.sequence) {
                    self.deferred_restore_undo = None;
                }
                if let Some(bytes) = next {
                    let history =
                        if redo { &mut self.collection_history_redo } else { &mut self.collection_history_undo };
                    if let Some(CollectionHistoryAction::QueuedRestore { request, .. }) =
                        history.back_mut().map(|entry| &mut entry.action)
                    {
                        *request = bytes;
                    }
                }
                self.finish_remote_history_replay(ticket, true);
                Ok(())
            }
            Err(err) => {
                self.finish_remote_history_replay(ticket, false);
                Err(err)
            }
        }
    }

    /// Finish only the cancellation explicitly requested by Undo. Never replay
    /// a different command if the user has edited the history in the meantime.
    pub(crate) fn poll_deferred_restore_undo(&mut self, global_undo: Option<u64>) -> io::Result<bool> {
        use super::collections::trash::{self, QueuedRestoreOutcome, QueuedRestoreRequest};
        let Some(sequence) = self.deferred_restore_undo else { return Ok(false) };
        let Some(CollectionHistoryAction::QueuedRestore { request, .. }) =
            self.collection_history_undo.iter().find(|entry| entry.sequence == sequence).map(|entry| &entry.action)
        else {
            self.deferred_restore_undo = None;
            return Ok(false);
        };
        let request: QueuedRestoreRequest = serde_json::from_slice(request)?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        match trash::queued_restore_outcome(&storage.paths, &request)? {
            QueuedRestoreOutcome::Pending => Ok(false),
            QueuedRestoreOutcome::Cancelled => {
                if global_undo != Some(sequence) || self.collection_history_sequence(false) != Some(sequence) {
                    self.deferred_restore_undo = None;
                    return Ok(false);
                }
                let ticket = self.begin_remote_history_replay(false)?;
                self.deferred_restore_undo = None;
                Ok(self.finish_remote_history_replay(ticket, true))
            }
            _ => {
                self.deferred_restore_undo = None;
                Ok(false)
            }
        }
    }

    fn check_pending_history_edit(&self) -> io::Result<()> {
        if self.has_pending_remote_history() {
            return Err(io::Error::other("Undo or Redo is waiting for confirmation from the other collection"));
        }
        Ok(())
    }

    pub(crate) fn pending_remote_history_label(&self) -> Option<String> {
        self.pending_remote_history.and_then(|ticket| self.collection_history_action_label(ticket.redo))
    }

    pub(crate) fn has_pending_remote_history(&self) -> bool {
        self.pending_remote_history.is_some()
    }

    /// Only the whole-playlist move belonging to the reserved history entry
    /// may pass the transfer gate. Ordinary moves must wait.
    fn is_reserved_whole_move(&self, request: &super::collections::transfer::MoveRequest) -> bool {
        use super::collections::transfer::MoveTarget;
        let Some(ticket) = self.pending_remote_history else { return false };
        let history = if ticket.redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let Some(entry) = history.back().filter(|entry| entry.sequence == ticket.sequence) else { return false };
        let CollectionHistoryAction::RemoteMove { receipt } = &entry.action else { return false };
        request.id == ticket.attempt
            && request.target == MoveTarget::Collection
            && request.snapshot.id == ticket.playlist
            && request.source == receipt.destination
            && request.destination == receipt.source
            && self.collection_id() == Some(if ticket.redo { request.source } else { request.destination })
            && ticket.destination == (if ticket.redo { request.destination } else { request.source })
            && request.matches_history_placement(
                &receipt.before.name,
                receipt.source_index,
                if ticket.redo { None } else { Some(entry.after.as_slice()) },
            )
            && request.snapshot.name == receipt.after.name
            && request.snapshot.autosave == receipt.after.autosave
            && Snapshot::from_manifest(&request.snapshot).same_contents(&Snapshot::from_manifest(&receipt.after))
    }

    fn is_reserved_item_move(&self, request: &super::collections::transfer::MoveRequest) -> bool {
        use super::collections::transfer::{MoveRequest, MoveTarget};
        let Some(ticket) = self.pending_remote_history else { return false };
        let history = if ticket.redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let Some(entry) = history.back().filter(|entry| entry.sequence == ticket.sequence) else { return false };
        let CollectionHistoryAction::RemoteItemMove { request: previous, compensated } = &entry.action else {
            return false;
        };
        let Ok(previous) = serde_json::from_slice::<MoveRequest>(previous) else { return false };
        if ticket.redo && !*compensated {
            return false;
        }
        let remote_playlist = if ticket.redo {
            let MoveTarget::Playlist(id) = request.target else { return false };
            id
        } else {
            request.snapshot.id
        };
        request.id == ticket.attempt
            && ticket.playlist == remote_playlist
            && self.collection_id() == Some(if ticket.redo { request.source } else { request.destination })
            && ticket.destination == (if ticket.redo { request.destination } else { request.source })
            && self.slots.iter().map(|slot| slot.id).eq(entry.before.iter().copied())
            && entry.before == entry.after
            && request.matches_item_history_reversal(&previous)
    }

    fn is_reserved_history_move(&self, request: &super::collections::transfer::MoveRequest) -> bool {
        self.is_reserved_whole_move(request) || self.is_reserved_item_move(request)
    }

    pub(crate) fn has_deferred_restore_undo(&self) -> bool {
        self.deferred_restore_undo.is_some()
    }

    pub(crate) fn record_remote_copy(&mut self, result: &super::collections::inbox::CopyResult) -> io::Result<()> {
        if !self.writable || self.collection_id().is_none() {
            return Ok(());
        }
        let receipt = serde_json::to_vec(result)?;
        let before = self.slots.iter().map(|slot| slot.id).collect();
        self.record_collection_command(
            CollectionHistoryAction::RemoteCopy {
                destination: result.destination,
                playlist: result.manifest.id,
                name: result.manifest.name.clone(),
                receipt: Some(receipt),
                deletion: None,
            },
            before,
        );
        Ok(())
    }

    pub(crate) fn record_remote_item_copy(
        &mut self,
        destination: CollectionId,
        playlist: PlaylistId,
        request: uuid::Uuid,
    ) {
        if !self.writable || self.collection_id().is_none() || self.collection_id() == Some(destination) {
            return;
        }
        let before = self.slots.iter().map(|slot| slot.id).collect();
        self.record_collection_command(
            CollectionHistoryAction::RemoteItemCopy { destination, playlist, request, deletion: None },
            before,
        );
    }

    pub(crate) fn collection_history_is_remote_item_copy(&self, redo: bool) -> bool {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        history.back().is_some_and(|entry| matches!(&entry.action, CollectionHistoryAction::RemoteItemCopy { .. }))
    }

    pub(crate) fn replay_remote_item_copy(&mut self, redo: bool) -> io::Result<bool> {
        self.replay_item_copy_at(&config_dir(), redo)
    }

    fn replay_item_copy_at(&mut self, config: &Path, redo: bool) -> io::Result<bool> {
        match self.replay_remote_item_copy_at(config, redo) {
            Ok(()) => Ok(false),
            Err(err) if err.get_ref().and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>()).is_some() => {
                let request = self.prepare_item_copy_replay(redo)?;
                self.pending_copy_publication = Some(request);
                self.retry_transfers(true);
                if let Err(err) = self.retry_copy_publication() {
                    log::warn!("Could not submit remote item copy history; retrying: {err}");
                }
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    fn replay_remote_item_copy_at(&mut self, config: &Path, redo: bool) -> io::Result<()> {
        use super::collections::inbox;
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let Some(CollectionHistoryAction::RemoteItemCopy { destination, playlist, request, deletion }) =
            history.back().map(|entry| &entry.action)
        else {
            return Err(io::Error::other("No item copy history is available"));
        };
        let (destination, playlist, mut request, deletion) = (*destination, *playlist, *request, *deletion);
        let ticket = self.begin_remote_history_replay(redo)?;
        let outcome = (|| {
            let (paths, index, index_lock) = Self::open_index(config, false)?;
            if !index.collection_order.contains(&destination) {
                return Err(io::Error::other("Destination collection no longer exists"));
            }
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(paths.collection_dir(destination).join("collection.lock"))?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        CollectionAlreadyOpen {
                            id: destination,
                            name: Self::read_collection(&paths, destination)?.name,
                        },
                    ));
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            }
            drop(index_lock);
            if !Self::read_collection(&paths, destination)?.playlist_order.contains(&playlist) {
                return Err(io::Error::other("Destination playlist no longer exists"));
            }
            if redo && deletion.is_none() {
                request = inbox::requeue_cancelled_items(&paths, destination, playlist, request)?;
                return Ok(None);
            }
            if !redo {
                match inbox::cancel_item_copy(&paths, destination, playlist, request)? {
                    inbox::CopyCancellation::Cancelled => return Ok(None),
                    inbox::CopyCancellation::Missing => return Err(io::Error::other("Item copy request is missing")),
                    inbox::CopyCancellation::ImportStarted => {}
                }
            }
            let mut target = Self::open_storage(paths, destination, Some(lock), false, false)?;
            let result = inbox::read_item_copy_result(&CollectionPaths::new(config), destination, playlist, request)?;
            if redo {
                target.redo_remote_item_copy(
                    &result,
                    deletion.ok_or_else(|| io::Error::other("Missing item deletion record"))?,
                )?;
                Ok(None)
            } else {
                target.undo_remote_item_copy(&result).map(Some)
            }
        })();
        match outcome {
            Ok(deletion) => {
                let history = if redo { &mut self.collection_history_redo } else { &mut self.collection_history_undo };
                if let Some(CollectionHistoryAction::RemoteItemCopy { request: id, deletion: record, .. }) =
                    history.back_mut().map(|entry| &mut entry.action)
                {
                    *id = request;
                    *record = deletion;
                }
                self.finish_remote_history_replay(ticket, true);
                Ok(())
            }
            Err(err) => {
                self.finish_remote_history_replay(ticket, false);
                Err(err)
            }
        }
    }

    pub(crate) fn collection_history_is_remote_copy(&self, redo: bool) -> bool {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        history
            .back()
            .is_some_and(|entry| matches!(&entry.action, CollectionHistoryAction::RemoteCopy { receipt: Some(_), .. }))
    }

    /// True means the other collection must confirm the operation asynchronously.
    pub(crate) fn replay_playlist_copy(&mut self, redo: bool) -> io::Result<bool> {
        self.replay_playlist_copy_at(&config_dir(), redo)
    }

    fn replay_playlist_copy_at(&mut self, config: &Path, redo: bool) -> io::Result<bool> {
        // An imported queued copy has a durable committed receipt. Promote the
        // existing command in place before choosing direct or remote replay.
        // Do not promote a cancelled queued copy on Redo: it must be requeued.
        if !redo && !self.has_pending_remote_history() {
            if let Some(CollectionHistoryAction::RemoteCopy {
                destination,
                playlist,
                name,
                receipt: Some(receipt),
                deletion: None,
            }) = self.collection_history_undo.back_mut().map(|entry| &mut entry.action)
            {
                let queued: super::collections::inbox::CopyResult = serde_json::from_slice(receipt)?;
                if queued.manifest.revision == 0 {
                    match super::collections::inbox::read_copy_result(
                        &CollectionPaths::new(config),
                        *destination,
                        *playlist,
                    ) {
                        Ok(committed) => {
                            *receipt = serde_json::to_vec(&committed)?;
                            *name = committed.manifest.name;
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        match self.replay_direct_remote_copy_at(config, redo) {
            Ok(()) => Ok(false),
            Err(err) if err.get_ref().and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>()).is_some() => {
                // Only the typed exclusive-owner conflict from open_selected is eligible.
                // Queued (revision zero) copies still use their own cancellation protocol.
                let request = self.prepare_playlist_copy_replay(redo)?;
                if !err
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>())
                    .is_some_and(|busy| busy.id == request.destination)
                {
                    let ticket = self.pending_remote_history.expect("Prepared request reserves history");
                    self.finish_remote_history_replay(ticket, false);
                    return Err(err);
                }
                self.pending_copy_publication = Some(request);
                // Publication can fail after durable intent or delivery. Keep the
                // reservation and retry the exact request, never create a new attempt.
                self.retry_transfers(true);
                if let Err(err) = self.retry_copy_publication() {
                    log::warn!("Could not submit remote playlist copy history; retrying: {err}");
                }
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    fn retry_copy_publication(&mut self) -> io::Result<()> {
        let Some(request) = self.pending_copy_publication.as_ref() else { return Ok(()) };
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        request.publish(&storage.paths)?;
        self.pending_copy_publication = None;
        Ok(())
    }

    fn replay_direct_remote_copy_at(&mut self, config: &Path, redo: bool) -> io::Result<()> {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back().ok_or_else(|| io::Error::other("No collection history is available"))?;
        let CollectionHistoryAction::RemoteCopy { receipt: Some(receipt), deletion, destination, .. } = &entry.action
        else {
            return Err(io::Error::other("Copy result is unavailable"));
        };
        let mut result: super::collections::inbox::CopyResult = serde_json::from_slice(receipt)?;
        let deletion = *deletion;
        let destination = *destination;
        let ticket = self.begin_remote_history_replay(redo)?;
        let outcome = (|| {
            if result.manifest.revision == 0 {
                // A queued request must be inspected before opening its collection,
                // since opening normally imports pending copies.
                let (paths, index, index_lock) = Self::open_index(config, false)?;
                if !index.collection_order.contains(&destination) {
                    return Err(io::Error::other("Destination collection no longer exists"));
                }
                let lock = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(paths.collection_dir(destination).join("collection.lock"))?;
                match lock.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Destination collection is open in another window",
                        ));
                    }
                    Err(std::fs::TryLockError::Error(err)) => return Err(err),
                }
                drop(index_lock);
                let collection = Self::read_collection(&paths, destination)?;
                if redo {
                    // The cancelled ID is a permanent tombstone. Publish a new request.
                    let mut manifest = result.manifest.clone();
                    manifest.id = PlaylistId::new();
                    super::collections::inbox::enqueue(&paths, destination, &manifest)?;
                    result = super::collections::inbox::CopyResult::new(destination, manifest);
                    return Ok(None);
                }
                match super::collections::inbox::cancel_pending_copy(&paths, &collection, result.manifest.id)? {
                    super::collections::inbox::CopyCancellation::Cancelled => return Ok(None),
                    super::collections::inbox::CopyCancellation::Missing => {
                        return Err(io::Error::other("Queued copy request is missing"));
                    }
                    super::collections::inbox::CopyCancellation::ImportStarted => {
                        // Retain the same exclusive lock while finishing recovery/import.
                        let mut target = Self::open_storage(paths, destination, Some(lock), false, false)?;
                        let committed = super::collections::inbox::read_copy_result(
                            &CollectionPaths::new(config),
                            destination,
                            result.manifest.id,
                        )?;
                        let deletion = target.undo_remote_copy_with_id(&committed, None, true)?;
                        result = committed;
                        return Ok(Some(deletion));
                    }
                }
            }
            let mut target = Self::open_selected(config, Some(destination), false)?;
            if redo {
                target
                    .redo_remote_copy(&result, deletion.ok_or_else(|| io::Error::other("Missing copy undo record"))?)?;
                Ok(None)
            } else {
                target.undo_remote_copy_with_id(&result, None, true).map(Some)
            }
        })();
        match outcome {
            Ok(deletion) => {
                let history = if redo { &mut self.collection_history_redo } else { &mut self.collection_history_undo };
                if let Some(CollectionHistoryAction::RemoteCopy { deletion: record, receipt, playlist, name, .. }) =
                    history.back_mut().map(|entry| &mut entry.action)
                {
                    *record = deletion;
                    *receipt = Some(serde_json::to_vec(&result)?);
                    *playlist = result.manifest.id;
                    *name = result.manifest.name.clone();
                }
                self.finish_remote_history_replay(ticket, true);
                Ok(())
            }
            Err(err) => {
                self.finish_remote_history_replay(ticket, false);
                Err(err)
            }
        }
    }

    /// Prepare a request from the reserved source history entry. Queued copies
    /// require a separate cancellation protocol and are not dispatched here.
    #[allow(dead_code)]
    pub(crate) fn prepare_playlist_copy_replay(
        &mut self,
        redo: bool,
    ) -> io::Result<super::collections::replay::ReplayRequest> {
        let source = self.collection_id().ok_or_else(|| io::Error::other("Missing source collection"))?;
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back().ok_or_else(|| io::Error::other("No collection history is available"))?;
        let CollectionHistoryAction::RemoteCopy { receipt: Some(receipt), deletion, destination, playlist, .. } =
            &entry.action
        else {
            return Err(io::Error::other("Copy result is unavailable"));
        };
        let result: super::collections::inbox::CopyResult = serde_json::from_slice(receipt)?;
        if result.manifest.revision == 0
            || result.destination != *destination
            || result.manifest.id != *playlist
            || redo != deletion.is_some()
        {
            return Err(io::Error::other("Copy is not ready for remote replay"));
        }
        let payload = serde_json::to_vec(&(&result, *deletion))?;
        let ticket = self.begin_remote_history_replay(redo)?;
        match super::collections::replay::ReplayRequest::new(
            ticket.attempt,
            ticket.sequence,
            ticket.redo,
            source,
            ticket.destination,
            ticket.playlist,
            super::collections::replay::ReplayKind::PlaylistCopy,
            payload,
        ) {
            Ok(request) => Ok(request),
            Err(err) => {
                self.finish_remote_history_replay(ticket, false);
                Err(err)
            }
        }
    }

    /// Prepare a committed item-copy replay without changing the history branch.
    fn prepare_item_copy_replay(&mut self, redo: bool) -> io::Result<super::collections::replay::ReplayRequest> {
        use super::collections::{
            inbox,
            replay::{ReplayKind, ReplayRequest},
        };
        let source = self.collection_id().ok_or_else(|| io::Error::other("Missing source collection"))?;
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let Some(CollectionHistoryAction::RemoteItemCopy { destination, playlist, request, deletion }) =
            history.back().map(|entry| &entry.action)
        else {
            return Err(io::Error::other("No item copy history is available"));
        };
        if redo != deletion.is_some() {
            return Err(io::Error::other("Item copy is not ready for remote replay"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let result = inbox::read_item_copy_result(&storage.paths, *destination, *playlist, *request)?;
        let payload = serde_json::to_vec(&(&result, *deletion))?;
        let ticket = self.begin_remote_history_replay(redo)?;
        match ReplayRequest::new(
            ticket.attempt,
            ticket.sequence,
            ticket.redo,
            source,
            ticket.destination,
            ticket.playlist,
            ReplayKind::ItemCopy,
            payload,
        ) {
            Ok(request) => Ok(request),
            Err(err) => {
                self.finish_remote_history_replay(ticket, false);
                Err(err)
            }
        }
    }

    fn confirm_item_copy_replay(&mut self, request: &super::collections::replay::ReplayRequest) -> io::Result<bool> {
        use super::collections::{
            inbox,
            replay::{ReplayKind, ReplayOutcome},
        };
        let Some(ticket) = self.pending_remote_history else { return Ok(false) };
        if request.kind != ReplayKind::ItemCopy
            || self.collection_id() != Some(request.source)
            || request.attempt != ticket.attempt
            || request.sequence != ticket.sequence
            || request.redo != ticket.redo
            || request.destination != ticket.destination
            || request.playlist != ticket.playlist
        {
            return Err(io::Error::other("Remote item copy confirmation does not match the pending operation"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let Some(outcome) = request.outcome(&storage.paths)? else { return Ok(false) };
        let history = if ticket.redo { &mut self.collection_history_redo } else { &mut self.collection_history_undo };
        let entry = history
            .back_mut()
            .filter(|entry| entry.sequence == ticket.sequence)
            .ok_or_else(|| io::Error::other("The pending history entry has changed"))?;
        let CollectionHistoryAction::RemoteItemCopy { destination, playlist, request: copy, deletion } =
            &mut entry.action
        else {
            return Err(io::Error::other("The pending item copy history entry has changed"));
        };
        let result = inbox::read_item_copy_result(&storage.paths, *destination, *playlist, *copy)?;
        if *destination != ticket.destination
            || *playlist != ticket.playlist
            || serde_json::to_vec(&(&result, *deletion))? != request.payload
        {
            return Err(io::Error::other("The pending item copy result has changed"));
        }
        match outcome {
            ReplayOutcome::Committed(bytes) => {
                let next: Option<uuid::Uuid> = serde_json::from_slice(&bytes)?;
                if next != if ticket.redo { None } else { Some(ticket.attempt) } {
                    return Err(io::Error::other("Invalid remote item copy confirmation"));
                }
                *deletion = next;
                Ok(self.finish_remote_history_replay(ticket, true))
            }
            ReplayOutcome::Rejected(message) => {
                if !self.finish_remote_history_replay(ticket, false) {
                    return Err(io::Error::other("The pending history entry has changed"));
                }
                Err(io::Error::other(message))
            }
        }
    }

    /// Accept only the durable acknowledgement of the exact reserved attempt.
    /// A pending request stays on its original branch until confirmation.
    #[allow(dead_code)]
    pub(crate) fn confirm_playlist_copy_replay(
        &mut self,
        request: &super::collections::replay::ReplayRequest,
    ) -> io::Result<bool> {
        use super::collections::replay::{ReplayKind, ReplayOutcome};
        let Some(ticket) = self.pending_remote_history else { return Ok(false) };
        if request.kind != ReplayKind::PlaylistCopy
            || self.collection_id() != Some(request.source)
            || request.attempt != ticket.attempt
            || request.sequence != ticket.sequence
            || request.redo != ticket.redo
            || request.destination != ticket.destination
            || request.playlist != ticket.playlist
        {
            return Err(io::Error::other("Remote history confirmation does not match the pending operation"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let Some(outcome) = request.outcome(&storage.paths)? else { return Ok(false) };
        let history = if ticket.redo { &mut self.collection_history_redo } else { &mut self.collection_history_undo };
        let entry = history
            .back_mut()
            .filter(|entry| entry.sequence == ticket.sequence)
            .ok_or_else(|| io::Error::other("The pending history entry has changed"))?;
        let CollectionHistoryAction::RemoteCopy { receipt: Some(receipt), deletion, .. } = &mut entry.action else {
            return Err(io::Error::other("The pending copy history entry has changed"));
        };
        let result: super::collections::inbox::CopyResult = serde_json::from_slice(receipt)?;
        if serde_json::to_vec(&(&result, *deletion))? != request.payload {
            return Err(io::Error::other("The pending copy result has changed"));
        }
        match outcome {
            ReplayOutcome::Committed(bytes) => {
                let next: Option<uuid::Uuid> = serde_json::from_slice(&bytes)?;
                if next.is_some() == ticket.redo || next.is_some_and(|id| id.is_nil()) {
                    return Err(io::Error::other("Invalid remote copy confirmation"));
                }
                *deletion = next;
                Ok(self.finish_remote_history_replay(ticket, true))
            }
            ReplayOutcome::Rejected(message) => {
                if !self.finish_remote_history_replay(ticket, false) {
                    return Err(io::Error::other("The pending history entry has changed"));
                }
                Err(io::Error::other(message))
            }
        }
    }

    /// Reconcile the current session's reservation only. Old outbox receipts
    /// remain durable but must not recreate session history after restart.
    pub(crate) fn poll_remote_history_completion(&mut self) -> io::Result<Option<RemoteHistoryCompletion>> {
        let Some(ticket) = self.pending_remote_history else { return Ok(None) };
        let confirmation = if let Some(request) = self.pending_restore_redo_request()? {
            self.poll_reserved_restore_redo(ticket, &request)
        } else if ticket.redo && self.collection_history_is_remote_move(true) {
            self.poll_reserved_whole_move_redo(ticket)
        } else if ticket.redo && self.collection_history_is_remote_item_move(true) {
            self.poll_reserved_item_move_redo(ticket)
        } else {
            let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
            let Some(request) =
                super::collections::replay::source_request(&storage.paths, storage.collection.id, ticket.attempt)?
            else {
                return Ok(None);
            };
            match request.kind {
                super::collections::replay::ReplayKind::ItemCopy => self.confirm_item_copy_replay(&request),
                super::collections::replay::ReplayKind::PlaylistMove => self.confirm_whole_move_replay(&request),
                super::collections::replay::ReplayKind::ItemMove => self.confirm_item_move_replay(&request),
                super::collections::replay::ReplayKind::Restore => self.confirm_remote_restore_undo(&request),
                _ => self.confirm_playlist_copy_replay(&request),
            }
        };
        match confirmation {
            Ok(true) => Ok(Some(RemoteHistoryCompletion::Committed { redo: ticket.redo })),
            Ok(false) => Ok(None),
            Err(err) if !self.has_pending_remote_history() => {
                Ok(Some(RemoteHistoryCompletion::Rejected { redo: ticket.redo, message: err.to_string() }))
            }
            Err(err) => Err(err),
        }
    }

    /// Reserve the next remote command without moving it between branches.
    /// The caller must enforce global chronology and gate new edits while pending.
    #[allow(dead_code)] // No production dispatch until compensating transactions exist.
    pub(crate) fn begin_remote_history_replay(&mut self, redo: bool) -> io::Result<RemoteHistoryReplay> {
        self.begin_remote_history_replay_with_live(redo, None)
    }

    fn begin_remote_history_replay_with_live(
        &mut self,
        redo: bool,
        live: Option<&Snapshot>,
    ) -> io::Result<RemoteHistoryReplay> {
        if self.pending_remote_history.is_some() {
            return Err(io::Error::other("An Undo or Redo transaction is already pending"));
        }
        if !self.writable {
            return Err(io::Error::other("This collection is open for viewing only"));
        }
        if let Some(storage) = &self.storage {
            use super::collections::{replay, transfer};
            // Do not start a second owner-side history replay while this
            // collection owes the final step of a claimed Restore Undo.
            for request in replay::requests(&storage.paths, storage.collection.id, true)? {
                if request.kind == replay::ReplayKind::Restore
                    && !request.redo
                    && request.destination_outcome(&storage.paths)?.is_none()
                    && request.execution_started(&storage.paths)?
                {
                    return Err(io::Error::other("This collection is already finishing a Restore Undo"));
                }
            }
            for request in transfer::requests(&storage.paths, storage.collection.id, false)? {
                if request.has_history_placement() || request.has_item_history_placement() {
                    return Err(io::Error::other("This collection is already finishing a move Undo or Redo"));
                }
            }
            for request in transfer::requests(&storage.paths, storage.collection.id, true)? {
                if (request.has_history_placement() || request.has_item_history_placement())
                    && (request.import_started(&storage.paths)? || request.has_receipt(&storage.paths)?)
                {
                    return Err(io::Error::other("This collection is already finishing a move Undo or Redo"));
                }
            }
        }
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back().ok_or_else(|| io::Error::other("No collection history is available"))?;
        let (destination, playlist) = match &entry.action {
            CollectionHistoryAction::RemoteCopy { destination, playlist, .. }
            | CollectionHistoryAction::RemoteItemCopy { destination, playlist, .. }
            | CollectionHistoryAction::RemoteRestore { destination, playlist, .. }
            | CollectionHistoryAction::QueuedRestore { destination, playlist, .. } => (*destination, *playlist),
            CollectionHistoryAction::RemoteMove { receipt } => {
                let (local, remote) =
                    if redo { (receipt.destination, receipt.source) } else { (receipt.source, receipt.destination) };
                if self.collection_id() != Some(local) || local == remote {
                    return Err(io::Error::other("The move no longer matches these collections"));
                }
                (remote, receipt.after.id)
            }
            CollectionHistoryAction::RemoteItemMove { request, compensated } => {
                use super::collections::transfer::{MoveRequest, MoveTarget};
                let request: MoveRequest = serde_json::from_slice(request)?;
                let MoveTarget::Playlist(target) = request.target else {
                    return Err(io::Error::other("Expected an item move"));
                };
                let (local, local_playlist, remote, remote_playlist) = if redo {
                    if !*compensated {
                        return Err(io::Error::other("The item move is not ready for remote Redo"));
                    }
                    (request.destination, target, request.source, request.snapshot.id)
                } else {
                    (request.source, request.snapshot.id, request.destination, target)
                };
                if self.collection_id() != Some(local) || local == remote || entry.before != entry.after {
                    return Err(io::Error::other("The item move no longer matches these collections"));
                }
                let index = self.check_saved_transfer_playlist_with_live(local, local_playlist, live)?;
                if index != self.active && self.slots[index].snapshot() != &self.slots[index].saved {
                    return Err(io::Error::other("Save the playlist before replaying its item move"));
                }
                if !*compensated || request.has_item_history_placement() {
                    let storage =
                        self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
                    request.completed_item_move_result(&storage.paths)?;
                }
                (remote, remote_playlist)
            }
            _ => return Err(io::Error::other("The next operation is not a supported remote operation")),
        };
        let expected = if redo { &entry.before } else { &entry.after };
        if !self.slots.iter().map(|slot| slot.id).eq(expected.iter().copied()) {
            return Err(io::Error::other("The collection membership or order has changed"));
        }
        let ticket = RemoteHistoryReplay {
            attempt: uuid::Uuid::new_v4(),
            sequence: entry.sequence,
            redo,
            destination,
            playlist,
        };
        self.pending_remote_history = Some(ticket);
        Ok(ticket)
    }

    /// A definitive failure leaves the command retryable. An unknown outcome
    /// must remain pending until transport recovery determines the result.
    /// Returns false for a stale completion; never transfers a different command.
    #[allow(dead_code)]
    pub(crate) fn finish_remote_history_replay(&mut self, ticket: RemoteHistoryReplay, committed: bool) -> bool {
        if self.pending_remote_history != Some(ticket) {
            return false;
        }
        let (source, target) = if ticket.redo {
            (&mut self.collection_history_redo, &mut self.collection_history_undo)
        } else {
            (&mut self.collection_history_undo, &mut self.collection_history_redo)
        };
        if !source.back().is_some_and(|entry| entry.sequence == ticket.sequence) {
            return false;
        }
        if committed {
            target.push_back(source.pop_back().expect("Remote history head was checked"));
        }
        self.pending_remote_history = None;
        self.pending_copy_publication = None;
        true
    }

    pub(crate) fn replay_collection_order(&mut self, redo: bool) -> io::Result<Option<PlaylistId>> {
        self.replay_collection_order_with_origin(redo, None)
    }

    pub(crate) fn replay_collection_order_with_origin(
        &mut self,
        redo: bool,
        playback_origin: Option<PlaylistId>,
    ) -> io::Result<Option<PlaylistId>> {
        if self.pending_remote_history.is_some() {
            return Err(io::Error::other("An Undo or Redo transaction is already pending"));
        }
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let Some(entry) = history.back() else { return Ok(None) };
        if let CollectionHistoryAction::RemoteCopy { name, .. } = &entry.action {
            return Err(io::Error::other(format!("Copy history for playlist '{name}' is not available yet")));
        }
        let expected = if redo { &entry.before } else { &entry.after };
        if !self.slots.iter().map(|slot| slot.id).eq(expected.iter().copied()) {
            if redo {
                self.collection_history_redo = Default::default();
            } else {
                self.collection_history_undo = Default::default();
            }
            return Err(io::Error::other(
                "The collection membership or order has changed; this history is no longer available",
            ));
        }
        if !self.writable {
            return Err(io::Error::other("This collection is open for viewing only"));
        }
        if let Some(origin) = playback_origin {
            if self.collection_duplicate_playback_origin(redo) != Some(origin) {
                return Err(io::Error::other("The original playlist has changed or is unavailable"));
            }
        }
        let mut action = entry.action.clone();
        let mut rebind = None;
        let id = match &mut action {
            CollectionHistoryAction::RemoteRestore { .. } | CollectionHistoryAction::QueuedRestore { .. } => {
                return Err(io::Error::other("Use cross-collection restoration replay"));
            }
            CollectionHistoryAction::RemoteMove { .. }
            | CollectionHistoryAction::QueuedMove { .. }
            | CollectionHistoryAction::RemoteItemMove { .. } => {
                return Err(io::Error::other("Use cross-collection move replay"));
            }
            CollectionHistoryAction::RemoteCopy { .. } | CollectionHistoryAction::RemoteItemCopy { .. } => {
                return Err(io::Error::other("Cross-collection copy replay is not available yet"));
            }
            CollectionHistoryAction::Reorder { id, from, to } => {
                if !self.write_playlist_order(*id, if redo { *to } else { *from })? {
                    return Err(io::Error::other("The playlist order has not changed"));
                }
                *id
            }
            CollectionHistoryAction::Delete { id, name, deletion, snapshot, autosave, restore } => {
                if redo != *restore {
                    let index =
                        self.playlist_index(*id).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
                    if self.slots.len() <= 1 {
                        return Err(io::Error::other("The last playlist cannot be removed"));
                    }
                    let slot = &self.slots[index];
                    if slot.name.as_str() != name.as_str()
                        || slot.autosave != *autosave
                        || !slot.saved.same_contents(snapshot)
                        || !slot.snapshot().same_contents(&slot.saved)
                        || !slot.draft_deleted.is_empty()
                    {
                        return Err(io::Error::other(format!("Playlist '{name}' has changed since restoration")));
                    }
                    let previous = *deletion;
                    *deletion = self.delete_playlist_at_impl(index, false)?;
                    rebind = previous.zip(*deletion);
                } else {
                    let record =
                        deletion.ok_or_else(|| io::Error::other("The playlist deletion record is unavailable"))?;
                    let storage =
                        self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
                    use super::collections::trash::{TrashContent, TrashState, TrashStore};
                    let receipt =
                        TrashStore::new(&storage.paths, storage.collection.id).read(record, TrashState::Committed)?;
                    let members = if *restore { &entry.after } else { &entry.before };
                    let expected_index = members.iter().position(|candidate| candidate == id);
                    if !matches!(&receipt.content, TrashContent::Playlist { before, original_index }
                        if before.id == *id && before.name.as_str() == name.as_str()
                            && before.autosave == *autosave
                            && Snapshot::from_manifest(before).same_contents(snapshot)
                            && Some(*original_index) == expected_index)
                    {
                        return Err(io::Error::other("The playlist deletion record has changed"));
                    }
                    let restored = self.trash_restore_playlist_as(record, None)?;
                    debug_assert_eq!(restored, *id);
                    // Keep the consumed receipt ID as a link for later Restore replay.
                }
                *id
            }
            CollectionHistoryAction::Create { id, name, deletion, duplicate, autosave, .. } => {
                let empty = Snapshot::default();
                let original = duplicate.as_deref().unwrap_or(&empty);
                let matches_original = |snapshot: &Snapshot| {
                    if duplicate.is_some() { snapshot.same_contents(original) } else { snapshot == original }
                };
                if redo {
                    let record = deletion.ok_or_else(|| io::Error::other("The creation undo record is unavailable"))?;
                    let storage =
                        self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
                    use super::collections::trash::{TrashContent, TrashState, TrashStore};
                    let receipt =
                        TrashStore::new(&storage.paths, storage.collection.id).read(record, TrashState::Committed)?;
                    if !matches!(&receipt.content, TrashContent::Playlist { before, original_index }
                        if before.id == *id && before.name.as_str() == name.as_str()
                            && before.autosave == *autosave
                            && matches_original(&Snapshot::from_manifest(before))
                            && *original_index == self.slots.len())
                    {
                        return Err(io::Error::other("The creation undo record has changed"));
                    }
                    let restored = self.trash_restore_playlist_as(record, None)?;
                    debug_assert_eq!(restored, *id);
                    *deletion = None;
                } else {
                    let index =
                        self.playlist_index(*id).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
                    let slot = &self.slots[index];
                    if self.slots.len() <= 1 {
                        return Err(io::Error::other("The last playlist cannot be removed"));
                    }
                    if slot.name.as_str() != name.as_str()
                        || !matches_original(&slot.saved)
                        || !matches_original(slot.snapshot())
                        || !slot.snapshot().same_contents(&slot.saved)
                        || !slot.draft_deleted.is_empty()
                        || slot.autosave != *autosave
                    {
                        return Err(io::Error::other(format!("Playlist '{name}' has changed since creation")));
                    }
                    *deletion = self.delete_playlist_at_with_next(index, false, playback_origin, None)?;
                }
                *id
            }
        };
        let (source, target) = if redo {
            (&mut self.collection_history_redo, &mut self.collection_history_undo)
        } else {
            (&mut self.collection_history_undo, &mut self.collection_history_redo)
        };
        let mut command = source.pop_back().expect("Collection history was checked before writing");
        command.action = action;
        target.push_back(command);
        if let Some((old, new)) = rebind {
            for command in self.collection_history_undo.iter_mut().chain(self.collection_history_redo.iter_mut()) {
                if let CollectionHistoryAction::Delete { deletion, .. } = &mut command.action {
                    if *deletion == Some(old) {
                        *deletion = Some(new);
                    }
                }
            }
        }
        Ok(Some(id))
    }

    fn write_playlist_order(&mut self, id: PlaylistId, to: usize) -> io::Result<bool> {
        if !self.writable {
            return Err(io::Error::other("This collection is open for viewing only"));
        }
        let from = self.playlist_index(id).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
        if to >= self.slots.len() {
            return Err(io::Error::other("The destination position is no longer available"));
        }
        if from == to {
            return Ok(false);
        }
        let active = self.active_playlist_id().ok_or_else(|| io::Error::other("The active playlist is missing"))?;
        let storage = self.storage.as_mut().ok_or_else(|| io::Error::other("Collection storage is unavailable"))?;
        let mut order: Vec<_> = self.slots.iter().map(|slot| slot.id).collect();
        if order != storage.collection.playlist_order {
            return Err(io::Error::other("Save newly added or removed playlists before changing the order"));
        }
        // A previous failed transfer may have left a pending transaction. Do
        // not alter its manifest until the collection has been reopened.
        if !self.temporary && storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()? {
            return Err(io::Error::other("A playlist transfer needs to finish before changing the order"));
        }
        if Self::read_collection(&storage.paths, storage.collection.id)? != storage.collection {
            return Err(io::Error::other("The collection changed on disk; reopen it before changing the order"));
        }
        order.remove(from);
        order.insert(to, id);
        let mut updated = storage.collection.clone();
        updated.playlist_order = order;
        // Preserve the saved active playlist, even if a different one is
        // currently playing. The regular save path still owns that choice.
        let path = storage.paths.collection_manifest(updated.id);
        let bytes = serde_json::to_vec_pretty(&updated)?;
        if let Err(err) = write_atomic(&path, &bytes) {
            // A rename may have succeeded before an fsync error. Reopen to
            // reconcile the durable state rather than overwriting it later.
            self.writable = false;
            return Err(err);
        }
        storage.collection = updated;
        let slot = self.slots.remove(from);
        self.slots.insert(to, slot);
        self.active = self.playlist_index(active).expect("Reordering preserves all playlist IDs");
        Ok(true)
    }

    pub(crate) fn playlist_id_at(&self, index: usize) -> Option<PlaylistId> {
        self.slots.get(index).map(|slot| slot.id)
    }

    /// Browse a working snapshot without switching or committing the active workspace.
    pub(crate) fn playlist_index(&self, id: PlaylistId) -> Option<usize> {
        self.slots.iter().position(|slot| slot.id == id)
    }

    pub(crate) fn playlist_browse_snapshot(&self, id: PlaylistId) -> Option<&Snapshot> {
        self.slots.get(self.playlist_index(id)?).map(Slot::snapshot)
    }

    pub(crate) fn playlist_saved_order(&self, id: PlaylistId) -> Option<&[PlaylistItemId]> {
        Some(&self.slots.get(self.playlist_index(id)?)?.saved.ids)
    }

    pub(crate) fn playlist_browse_name(&self, id: PlaylistId) -> Option<&str> {
        self.slots.get(self.playlist_index(id)?).map(|slot| slot.name.as_str())
    }

    pub(crate) fn playlist_item_index(&self, playlist: PlaylistId, item: PlaylistItemId) -> Option<usize> {
        self.playlist_browse_snapshot(playlist)?.ids.iter().position(|&id| id == item)
    }

    /// Lightweight headers for the Collection panel. No disk work or source
    /// vector copies are required to show the current names and item counts.
    pub(crate) fn playlist_summary_headers(&self, saved: bool) -> Vec<super::collections::summary::PlaylistSummary> {
        self.slots
            .iter()
            .map(|slot| {
                let snapshot = if saved { &slot.saved } else { slot.snapshot() };
                super::collections::summary::PlaylistSummary::unknown(
                    slot.id,
                    slot.name.clone(),
                    snapshot.sources.len(),
                    snapshot.artwork.is_some(),
                )
            })
            .collect()
    }

    /// Build a request only for a playlist the worker needs. A dirty or
    /// temporary snapshot must not overwrite the committed summary. For the
    /// active live playlist the UI must capture its current draft first.
    pub(crate) fn playlist_summary_request(
        &self,
        index: usize,
        saved: bool,
    ) -> Option<super::collections::summary::SummaryRequest> {
        let slot = self.slots.get(index)?;
        let snapshot = if saved { &slot.saved } else { slot.snapshot() };
        let request = super::collections::summary::SummaryRequest::new(
            slot.id,
            slot.name.clone(),
            snapshot.artwork.is_some(),
            snapshot.sources.clone(),
        );
        let origin = if !self.temporary && !slot.dirty && snapshot.same_contents(&slot.saved) {
            slot.stored.as_ref().and_then(|loaded| loaded.summary_origin.clone())
        } else {
            None
        };
        Some(request.with_origin(origin, self.writable))
    }

    pub fn collection_id(&self) -> Option<CollectionId> {
        self.storage.as_ref().filter(|_| !self.temporary).map(|s| s.collection.id)
    }

    pub fn collection_choices(config: &Path) -> io::Result<Vec<(CollectionId, String)>> {
        let (paths, index, _lock) = Self::open_index(config, false)?;
        index.collection_order.into_iter().map(|id| Ok((id, Self::read_collection(&paths, id)?.name))).collect()
    }

    pub fn open_for_switch(id: CollectionId) -> io::Result<Self> {
        Self::open_selected(&config_dir(), Some(id), false)
    }

    /// Open the destination before dropping any source drafts. Only already
    /// committed/autosaved state is flushed; the caller must replace the old
    /// workspace without parking its history after this returns successfully.
    pub(crate) fn prepare_discard_switch(&mut self, id: CollectionId) -> io::Result<Self> {
        self.prepare_discard_switch_at(&config_dir(), id)
    }

    fn prepare_discard_switch_at(&mut self, config: &Path, id: CollectionId) -> io::Result<Self> {
        self.check_pending_history_edit()?;
        if self.has_deferred_restore_undo() {
            return Err(io::Error::other("Undo or Redo is waiting for confirmation from the other collection"));
        }
        if self.temporary || !self.writable || self.collection_id().is_none() {
            return Err(io::Error::other("Cannot discard drafts in this collection"));
        }
        if self.collection_id() == Some(id) {
            return Err(io::Error::other("The destination is already open in this window"));
        }
        let next = Self::open_selected(config, Some(id), false)?;
        self.flush()?;
        Ok(next)
    }

    /// Do not silently discard unsaved drafts or a recoverable temporary session.
    pub fn can_leave(&self) -> bool {
        if self.temporary {
            return self.keep_session
                || (self.slots.len() == 1
                    && self.slots[0].name == "Default playlist"
                    && self.slots[0].snapshot().sources.is_empty()
                    && self.slots[0].snapshot().artwork.is_none()
                    && self.slots[0].snapshot().thumbnail_quality.is_inherited()
                    && self.slots[0].snapshot().import_rules.is_inherited());
        }
        self.unsaved_playlist_ids().is_empty()
    }

    /// Structural drafts only: playback cursor changes alone do not prevent switching.
    pub(crate) fn unsaved_playlist_ids(&self) -> Vec<PlaylistId> {
        self.slots.iter().filter(|slot| !slot.snapshot().same_contents(&slot.saved)).map(|slot| slot.id).collect()
    }

    /// Save one pending workspace without changing Autosave or the active slot.
    /// Return its Trash receipt so the caller can reconcile the correct history.
    pub(crate) fn save_switch_draft(
        &mut self,
        playlist: PlaylistId,
    ) -> io::Result<Option<super::collections::trash::TrashRecord>> {
        self.check_pending_history_edit()?;
        if self.temporary || !self.writable || self.storage.is_none() {
            return Err(io::Error::other("Collection drafts are not writable"));
        }
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        if self.slots[index].snapshot().same_contents(&self.slots[index].saved) {
            return Ok(None);
        }
        if index != self.active {
            return self.save_inactive_workspace(playlist, None);
        }
        self.check_move_source(playlist, None)?;
        self.flush()?;
        let storage = self.storage.as_ref().unwrap();
        let slot = &self.slots[index];
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, playlist);
        let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Playlist has not been saved"))?;
        if !loaded.same_disk_version(&store.load()?) {
            return Err(io::Error::other("Playlist changed on disk; reload before saving"));
        }
        let draft = slot.snapshot().clone();
        self.capture(draft, true, true);
        match self.flush_with_draft_deletion() {
            Ok(receipt) => Ok(receipt),
            Err(err) => {
                self.writable = false;
                Err(io::Error::other(format!("{err}; reopen the collection before further changes")))
            }
        }
    }

    pub fn rename_collection(&mut self, config: &Path, name: &str) -> io::Result<()> {
        let name = name.trim();
        if name.is_empty() || name.contains(['\r', '\n', '\0']) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid collection name"));
        }
        let id = self.collection_id().ok_or_else(|| io::Error::other("No writable permanent collection"))?;
        let (paths, index, _lock) = Self::open_index(config, false)?;
        for &other in &index.collection_order {
            if other != id && Self::read_collection(&paths, other)?.name.eq_ignore_ascii_case(name) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Collection name already exists"));
            }
        }
        let storage = self.storage.as_mut().unwrap();
        let mut collection = storage.collection.clone();
        collection.name = name.to_owned();
        write_atomic(&paths.collection_manifest(id), &serde_json::to_vec_pretty(&collection)?)?;
        storage.collection = collection;
        self.collection_label = name.to_owned();
        Ok(())
    }

    pub fn edit_collection_index(&self, config: &Path, move_by: Option<isize>) -> io::Result<()> {
        let id = self.collection_id().ok_or_else(|| io::Error::other("No writable permanent collection"))?;
        let (paths, mut index, _lock) = Self::open_index(config, false)?;
        let pos = index
            .collection_order
            .iter()
            .position(|&other| other == id)
            .ok_or_else(|| io::Error::other("Collection is not in the index"))?;
        if let Some(delta) = move_by {
            let next = pos.saturating_add_signed(delta).min(index.collection_order.len() - 1);
            index.collection_order.swap(pos, next);
        } else {
            index.default_collection = Some(id);
        }
        write_atomic(&paths.index(), &serde_json::to_vec_pretty(&index)?)
    }

    pub fn collection_management_state(&self, config: &Path) -> io::Result<(bool, bool, bool, bool)> {
        let id = self.collection_id().ok_or_else(|| io::Error::other("No writable permanent collection"))?;
        let (_, index, _lock) = Self::open_index(config, false)?;
        let pos = index
            .collection_order
            .iter()
            .position(|&other| other == id)
            .ok_or_else(|| io::Error::other("Collection is not in the index"))?;
        Ok((
            pos > 0,
            pos + 1 < index.collection_order.len(),
            index.default_collection == Some(id),
            index.collection_order.len() > 1,
        ))
    }

    /// Acquire a replacement before removing the current collection from the index.
    /// Keep its files intact for later recovery; never delete media files.
    pub fn remove_collection(&self, config: &Path) -> io::Result<Self> {
        let id = self.collection_id().ok_or_else(|| io::Error::other("No writable permanent collection"))?;
        if !self.can_leave() {
            return Err(io::Error::other("Save unsaved playlists before deleting the collection"));
        }
        if let Some(storage) = &self.storage {
            let trash = super::collections::trash::TrashStore::new(&storage.paths, id);
            trash.recover_cross_outgoing(&storage.paths)?;
            trash.recover_cross_playlist_outgoing(&storage.paths)?;
            if trash.has_pending_cross_restore()? {
                return Err(io::Error::other(
                    "Finish restoring deleted items or playlists to another collection before deleting this collection",
                ));
            }
        }
        let (paths, mut index, _lock) = Self::open_index(config, false)?;
        // Publication holds the same index lock, so a new inbound Restore
        // cannot appear between this check and removal from the index.
        if super::collections::trash::has_queued_restore_requests(&paths.collection_dir(id).join("inbox"))?
            || super::collections::trash::has_outgoing_restore_to(&paths, &index, id)?
        {
            return Err(io::Error::other("Finish incoming restorations before deleting this collection"));
        }
        let mut replacement = None;
        for other in index.collection_order.iter().copied().filter(|&other| other != id) {
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(paths.collection_dir(other).join("collection.lock"))?;
            if lock.try_lock().is_err() {
                continue;
            }
            replacement =
                Some((other, Self::open_storage(CollectionPaths::new(config), other, Some(lock), false, false)?));
            break;
        }
        let (other, next) = replacement.ok_or_else(|| io::Error::other("No other writable collection is available"))?;
        index.collection_order.retain(|&entry| entry != id);
        if index.default_collection == Some(id) {
            index.default_collection = Some(other);
        }
        write_atomic(&paths.index(), &serde_json::to_vec_pretty(&index)?)?;
        Ok(next)
    }

    /// Ordered collection index entries for administrative clients.
    pub fn list_collections(config: &Path) -> io::Result<Vec<CollectionListItem>> {
        let (paths, index, _index_lock) = Self::open_index(config, false)?;
        let mut collections = Vec::with_capacity(index.collection_order.len());
        for id in index.collection_order {
            let collection = Self::read_collection(&paths, id)?;
            collections.push(CollectionListItem {
                id,
                name: collection.name,
                is_default: index.default_collection == Some(id),
            });
        }
        Ok(collections)
    }

    fn read_collection(paths: &CollectionPaths, id: CollectionId) -> io::Result<CollectionManifest> {
        let collection: CollectionManifest = serde_json::from_slice(&fs::read(paths.collection_manifest(id))?)?;
        collection.validate().map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if collection.id != id {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Collection ID mismatch"));
        }
        Ok(collection)
    }

    pub fn create_collection(config: &Path, name: &str) -> io::Result<CollectionId> {
        let name = name.trim();
        if name.is_empty() || name.contains(['\r', '\n', '\0']) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid collection name"));
        }
        let (paths, mut index, _index_lock) = Self::open_index(config, true)?;
        for &id in &index.collection_order {
            if Self::read_collection(&paths, id)?.name.eq_ignore_ascii_case(name) {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Collection name already exists"));
            }
        }
        let mut collection = CollectionManifest::new(name.into());
        let playlist = PlaylistManifest::new("Default playlist".into());
        collection.playlist_order.push(playlist.id);
        collection.active_playlist = Some(playlist.id);
        let stage = config.join(format!(".collections-create-{}", collection.id));
        fs::create_dir(&stage)?;
        let result = (|| -> io::Result<()> {
            let staged = CollectionPaths::new(&stage);
            PlaylistStore::new(&staged, collection.id, playlist.id).create(playlist)?;
            write_atomic(&staged.collection_manifest(collection.id), &serde_json::to_vec_pretty(&collection)?)?;
            sync_directory(&staged.collection_dir(collection.id))?;
            // Publish a complete collection before adding its ID to the index.
            // On a failed index commit, leave an unindexed directory for recovery.
            fs::rename(staged.collection_dir(collection.id), paths.collection_dir(collection.id))?;
            sync_directory(paths.index().parent().ok_or_else(|| io::Error::other("Missing index directory"))?)?;
            index.collection_order.push(collection.id);
            if index.default_collection.is_none() {
                index.default_collection = Some(collection.id);
            }
            write_atomic(&paths.index(), &serde_json::to_vec_pretty(&index)?)
        })();
        let _ = fs::remove_dir_all(&stage);
        result?;
        Ok(collection.id)
    }

    pub fn snapshot(&self) -> &Snapshot {
        self.slots[self.active].snapshot()
    }
    pub fn name(&self) -> &str {
        &self.slots[self.active].name
    }
    pub fn autosave(&self) -> bool {
        self.slots[self.active].autosave
    }

    /// Exact transfer plans include the saved playback cursor and revision.
    /// Keep a newer live cursor in memory while such an intent is outstanding.
    fn transfer_pins_playback_save(&self, playlist: PlaylistId) -> bool {
        use super::collections::{
            replay::{self, ReplayKind},
            transfer::{self, MoveTarget},
        };
        if !self.writable || self.temporary {
            return false;
        }
        if let Some(ticket) = self.pending_remote_history {
            if self.collection_history_is_remote_item_move(ticket.redo) {
                return true;
            }
        }
        let Some(storage) = &self.storage else { return false };
        let pinned = (|| -> io::Result<bool> {
            if transfer::requests(&storage.paths, storage.collection.id, false)?.iter().any(|request| {
                (request.has_item_history_placement() || request.has_history_placement())
                    && request.snapshot.id == playlist
            }) {
                return Ok(true);
            }
            for request in transfer::requests(&storage.paths, storage.collection.id, true)? {
                if request.has_item_history_placement() && request.target == MoveTarget::Playlist(playlist) {
                    return Ok(true);
                }
            }
            for request in replay::requests(&storage.paths, storage.collection.id, true)? {
                if request.kind == ReplayKind::Restore
                    && !request.redo
                    && request.playlist == playlist
                    && request.execution_started(&storage.paths)?
                    && request.destination_outcome(&storage.paths)?.is_none()
                {
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        // If a pending intent cannot be inspected, do not invalidate it with
        // a nonessential playback-position write.
        pinned.unwrap_or(true)
    }

    pub fn capture(&mut self, mut snapshot: Snapshot, exact: bool, manual: bool) {
        snapshot.normalize();
        let slot = &self.slots[self.active];
        let would_save = (manual
            || ((self.temporary || slot.autosave) && (exact || snapshot.needs_autosave(&slot.saved))))
            && slot.saved != snapshot;
        let defer_cursor =
            would_save && snapshot.same_contents(&slot.saved) && self.transfer_pins_playback_save(slot.id);
        let slot = &mut self.slots[self.active];
        if would_save && !defer_cursor {
            slot.saved = snapshot.clone();
            slot.dirty = true;
            self.dirty = true;
        }
        if manual && slot.stored.is_none() {
            self.dirty = true;
        }
        slot.draft = Some(snapshot);
    }

    /// Addition history is not a user deletion and must never create Trash.
    pub(crate) fn replay_addition(
        &mut self,
        before: Snapshot,
        after: Snapshot,
        ids: &[PlaylistItemId],
    ) -> io::Result<()> {
        self.replay_local_edit(before, after, Some(ids))
    }

    /// Persist local history edits before the runtime history is advanced.
    /// A pure reorder affects the whole playlist; title edits and additions
    /// identify their affected items. None of these operations creates Trash.
    pub(crate) fn replay_local_edit(
        &mut self,
        before: Snapshot,
        after: Snapshot,
        ids: Option<&[PlaylistItemId]>,
    ) -> io::Result<()> {
        if !self.writable || self.storage.is_none() {
            return Err(io::Error::other("This playlist is not writable"));
        }
        if !self.temporary {
            self.check_move_source(self.slots[self.active].id, ids)?;
        }
        // Flush the current state first, using the existing conflict checks.
        self.capture(before, true, false);
        if let Err(err) = self.flush() {
            self.writable = false;
            return Err(io::Error::other(format!("{err}; reopen the collection before further changes")));
        }
        let previous_draft = self.snapshot().clone();
        self.capture(after, true, false);
        if let Err(err) = self.flush() {
            // A pending manifest write may already have reached disk. Do not
            // allow the unchanged runtime playlist to overwrite it. Keep the
            // working view consistent with the still unchanged runtime list.
            self.slots[self.active].draft = Some(previous_draft);
            self.writable = false;
            return Err(io::Error::other(format!("{err}; reopen the collection before further changes")));
        }
        Ok(())
    }

    /// Replay one parked local command. The caller replaces its history only
    /// after this returns successfully; failed writes leave that history intact.
    #[allow(dead_code)] // Global history routing will call this in a later phase.
    pub(crate) fn replay_parked_local_history(
        &mut self,
        playlist: PlaylistId,
        expected_name: &str,
        expected: &Snapshot,
        history: &super::ParkedPlaylistHistory,
        redo: bool,
    ) -> io::Result<(Snapshot, Option<super::ParkedPlaylistHistory>)> {
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        let slot = &self.slots[index];
        if index == self.active || slot.name != expected_name || !slot.snapshot().same_contents(expected) {
            return Err(io::Error::other("Playlist contents or name have changed"));
        }
        let before = slot.snapshot().clone();
        let draft_context =
            (self.writable && !self.temporary && !slot.autosave).then_some(slot.draft_deleted.as_slice());
        let (after, mut next_history, draft_deletion, restoration) = history
            .preview_replay(playlist, &before, redo, draft_context)
            .ok_or_else(|| io::Error::other("This playlist change cannot be undone or redone here"))?;
        if let Some((restore, source)) = restoration {
            let replacement = self.replay_saved_restore(&restore, redo, true, Some(&after))?;
            if let (Some(new), Some(parked)) = (replacement, &mut next_history) {
                parked.replace_replayed_restoration(source, new, &restore.ids);
            }
        } else if let Some((ids, Some(deletion))) = draft_deletion.as_ref() {
            let replacement = self.replay_inactive_saved_deletion(playlist, &before, &after, ids, *deletion, redo)?;
            if let (Some(new), Some(parked)) = (replacement, &mut next_history) {
                parked.replace_replayed_deletion(*deletion, new, ids);
            }
        } else if let Some((ids, None)) = draft_deletion {
            let mut markers = slot.draft_deleted.clone();
            if redo {
                if !ids.iter().all(|id| before.ids.contains(id) && !after.ids.contains(id)) {
                    return Err(io::Error::other("The deleted items have changed"));
                }
                for id in &ids {
                    if slot.saved.ids.contains(id) && !markers.contains(id) {
                        markers.push(*id);
                    }
                }
            } else {
                if !ids.iter().all(|id| {
                    !before.ids.contains(id)
                        && after.ids.contains(id)
                        && (!slot.saved.ids.contains(id) || markers.contains(id))
                }) {
                    return Err(io::Error::other("The deleted items have changed"));
                }
                markers.retain(|id| !ids.contains(id));
            }
            self.replay_inactive_edit_with_markers(playlist, &before, after, Some(&ids), Some(markers.clone()))?;
            if let Some(parked) = &mut next_history {
                if parked.draft_deleted.is_some() {
                    parked.draft_deleted = Some(markers);
                }
            }
        } else {
            self.replay_inactive_local_edit(playlist, &before, after, None)?;
        }
        Ok((self.slots[index].snapshot().clone(), next_history))
    }

    /// Replay a durable Delete using the same Trash transactions as explicit
    /// deletion/restoration, without switching the active workspace.
    fn replay_inactive_saved_deletion(
        &mut self,
        playlist: PlaylistId,
        before: &Snapshot,
        after: &Snapshot,
        ids: &[PlaylistItemId],
        deletion: uuid::Uuid,
        redo: bool,
    ) -> io::Result<Option<uuid::Uuid>> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        if !self.can_track_inactive_restore(playlist) || ids.is_empty() {
            return Err(io::Error::other("Saved deletion replay is unavailable"));
        }
        self.check_move_source(playlist, None)?;
        let index = self.playlist_index(playlist).unwrap();
        let slot = &self.slots[index];
        if !slot.snapshot().same_contents(before) || slot.dirty || (slot.autosave && !before.same_contents(&slot.saved))
        {
            return Err(io::Error::other("Playlist contents have changed; save pending changes first"));
        }
        let storage = self.storage.as_ref().unwrap();
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, playlist);
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        let disk = store.load()?;
        if disk.externally_edited || !slot.stored.as_ref().is_some_and(|old| old.same_disk_version(&disk)) {
            return Err(io::Error::other("Playlist changed on disk; reload before replaying history"));
        }
        trash.recover_items(&disk.manifest)?;
        if trash
            .list()?
            .iter()
            .any(|(state, record)| *state == TrashState::Prepared && record.playlist().id == playlist)
        {
            return Err(io::Error::other("A previous deletion needs to finish first"));
        }
        if redo {
            before.check_restore_removal(&slot.saved, ids)?;
            let mut predicted = before.clone();
            predicted.remove_entries(ids);
            if !predicted.same_contents(after) {
                return Err(io::Error::other("The deleted items have changed"));
            }
            self.delete_saved_items_from(playlist, ids, None, true)
        } else {
            let record = trash.read(deletion, TrashState::Committed)?;
            let TrashContent::Items { before: original, removed } = &record.content else {
                return Err(io::Error::other("The original deletion is no longer available"));
            };
            if original.id != playlist
                || (!record.is_draft_save() && removed.len() != ids.len())
                || !ids.iter().all(|id| removed.contains(id))
                || !original.entries.iter().filter(|entry| !removed.contains(&entry.id)).map(|entry| entry.id).eq(slot
                    .saved
                    .ids
                    .iter()
                    .copied())
            {
                return Err(io::Error::other("The original deletion or playlist order has changed"));
            }
            let next = record.restore_selected_into(&disk.manifest, ids)?;
            let predicted = before.with_restored_entries(&Snapshot::from_manifest(&next), ids)?;
            if !predicted.same_contents(after) {
                return Err(io::Error::other("The restored item positions or contents have changed"));
            }
            self.trash_restore_selected_items_impl(deletion, Some(ids), Some(playlist))?;
            Ok(None)
        }
    }

    /// Replay a non-Trash history edit in an inactive workspace without switching
    /// the active playlist or committing a manual-save draft.
    pub(crate) fn replay_inactive_local_edit(
        &mut self,
        playlist: PlaylistId,
        before: &Snapshot,
        after: Snapshot,
        ids: Option<&[PlaylistItemId]>,
    ) -> io::Result<()> {
        self.replay_inactive_edit_with_markers(playlist, before, after, ids, None)
    }

    fn replay_inactive_edit_with_markers(
        &mut self,
        playlist: PlaylistId,
        before: &Snapshot,
        mut after: Snapshot,
        ids: Option<&[PlaylistItemId]>,
        markers: Option<Vec<PlaylistItemId>>,
    ) -> io::Result<()> {
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        if !self.writable || self.storage.is_none() || index == self.active {
            return Err(io::Error::other("Inactive playlist is not writable"));
        }
        if !self.slots[index].snapshot().same_contents(before) {
            return Err(io::Error::other("Playlist contents have changed"));
        }
        if !self.temporary {
            self.check_move_source(playlist, ids)?;
        }
        // Preserve the saved playback target by persistent identity, not index.
        let current = self.slots[index].snapshot();
        after.current = current
            .current
            .and_then(|i| current.ids.get(i))
            .and_then(|id| after.ids.iter().position(|candidate| candidate == id));
        after.position = after.current.and(current.position);
        after.normalize();
        if after.sources.len() != after.ids.len()
            || after.ids.iter().collect::<std::collections::HashSet<_>>().len() != after.ids.len()
        {
            return Err(io::Error::other("Invalid playlist history identities"));
        }
        // Only explicit Delete commands may create Trash records.
        if markers.is_some() && (self.temporary || self.slots[index].autosave) {
            return Err(io::Error::other("Only unsaved deletions can be replayed"));
        }
        if markers.as_ref().unwrap_or(&self.slots[index].draft_deleted).iter().any(|id| after.ids.contains(id)) {
            return Err(io::Error::other("Playlist deletion history has changed"));
        }
        self.flush()?;
        let storage = self.storage.as_ref().unwrap();
        let slot = &self.slots[index];
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, playlist);
        let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Playlist has not been saved"))?;
        if !loaded.same_disk_version(&store.load()?) {
            return Err(io::Error::other("Playlist changed on disk; reload before saving"));
        }
        let previous = slot.snapshot().clone();
        let previous_markers = slot.draft_deleted.clone();
        let slot = &mut self.slots[index];
        if let Some(markers) = markers {
            slot.draft_deleted = markers;
        }
        if self.temporary || slot.autosave {
            slot.saved = after.clone();
            slot.dirty = true;
            self.dirty = true;
        }
        slot.draft = Some(after);
        if let Err(err) = self.flush() {
            self.slots[index].draft = Some(previous);
            self.slots[index].draft_deleted = previous_markers;
            self.writable = false;
            return Err(io::Error::other(format!("{err}; reopen the collection before further changes")));
        }
        Ok(())
    }

    pub(crate) fn can_undo_draft_deletion(&self) -> bool {
        self.writable && !self.temporary && self.storage.is_some() && !self.autosave()
    }

    pub(crate) fn draft_history_context(&self) -> Option<&[PlaylistItemId]> {
        self.can_undo_draft_deletion().then(|| self.slots[self.active].draft_deleted.as_slice())
    }

    pub(crate) fn undo_draft_deletion(&mut self, ids: &[PlaylistItemId]) -> io::Result<()> {
        if !self.can_undo_draft_deletion() {
            return Err(io::Error::other("Only unsaved deletions can be undone"));
        }
        self.check_move_source(self.slots[self.active].id, Some(ids))?;
        self.slots[self.active].draft_deleted.retain(|id| !ids.contains(id));
        Ok(())
    }

    /// Persist an autosaved deletion before changing the visible playlist.
    /// For manual-save playlists, remember explicit deletions until flush.
    /// Temporary playlists retain their existing semantics.
    #[cfg(test)]
    pub(crate) fn trash_delete_items(&mut self, snapshot: Snapshot, ids: &[PlaylistItemId]) -> io::Result<bool> {
        self.trash_delete_items_tracked(snapshot, ids).map(|id| id.is_some())
    }

    pub(crate) fn can_undo_saved_deletion(&self) -> bool {
        self.writable && !self.temporary && self.storage.is_some() && self.autosave()
    }

    pub(crate) fn undo_saved_deletion(
        &mut self,
        snapshot: Snapshot,
        deletion: uuid::Uuid,
        ids: &[PlaylistItemId],
    ) -> io::Result<()> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        if !self.can_track_saved_restore() {
            return Err(io::Error::other("Saved deletion undo is unavailable"));
        }
        self.capture(snapshot, true, false);
        self.flush()?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let slot = &self.slots[self.active];
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, slot.id);
        let loaded = store.load()?;
        trash.recover_items(&loaded.manifest)?;
        let record = trash.read(deletion, TrashState::Committed)?;
        let TrashContent::Items { before, removed } = &record.content else {
            return Err(io::Error::other("The original deletion is no longer available"));
        };
        if before.id != slot.id
            || ids.is_empty()
            || (!record.is_draft_save() && removed.len() != ids.len())
            || !ids.iter().all(|id| removed.contains(id))
            || !before.entries.iter().filter(|entry| !removed.contains(&entry.id)).map(|entry| entry.id).eq(slot
                .saved
                .ids
                .iter()
                .copied())
        {
            return Err(io::Error::other("The original deletion or playlist order has changed"));
        }
        self.trash_restore_selected_items_impl(deletion, Some(ids), None).map(|_| ())
    }

    /// A redo of an already saved deletion is durable even with Autosave off.
    pub(crate) fn redo_manual_saved_deletion(
        &mut self,
        snapshot: Snapshot,
        ids: &[PlaylistItemId],
    ) -> io::Result<Option<uuid::Uuid>> {
        if !self.can_undo_draft_deletion() {
            return Err(io::Error::other("Saved deletion redo is unavailable"));
        }
        let playlist = self.slots[self.active].id;
        self.check_move_source(playlist, Some(ids))?;
        if ids.is_empty() || !ids.iter().all(|id| snapshot.ids.contains(id)) {
            return Err(io::Error::other("The deleted items have changed"));
        }
        snapshot.check_restore_removal(&self.slots[self.active].saved, ids).map_err(|_| {
            io::Error::other("An item to be deleted has unsaved changes; save or revert those changes first")
        })?;
        self.capture(snapshot, true, false);
        self.flush()?;
        self.delete_saved_items_from(playlist, ids, None, true)
    }

    pub(crate) fn trash_delete_items_tracked(
        &mut self,
        snapshot: Snapshot,
        ids: &[PlaylistItemId],
    ) -> io::Result<Option<uuid::Uuid>> {
        if !self.writable || self.temporary || self.storage.is_none() || ids.is_empty() {
            return Ok(None);
        }
        let playlist = self.slots[self.active].id;
        self.check_move_source(playlist, Some(ids))?;
        if !self.autosave() {
            let slot = &mut self.slots[self.active];
            for id in ids {
                if snapshot.ids.contains(id) && slot.saved.ids.contains(id) && !slot.draft_deleted.contains(id) {
                    slot.draft_deleted.push(*id);
                }
            }
            return Ok(None);
        }
        self.capture(snapshot, true, false);
        self.flush()?;
        self.delete_saved_items_from(playlist, ids, None, false)
    }

    fn delete_saved_items_from(
        &mut self,
        playlist: PlaylistId,
        ids: &[PlaylistItemId],
        origin: Option<super::collections::trash::RestoreOrigin>,
        preserve_draft: bool,
    ) -> io::Result<Option<uuid::Uuid>> {
        self.delete_saved_items_with_id(playlist, ids, origin, preserve_draft, None)
    }

    // Remote replay can supply its durable attempt identity before mutation.
    fn delete_saved_items_with_id(
        &mut self,
        playlist: PlaylistId,
        ids: &[PlaylistItemId],
        origin: Option<super::collections::trash::RestoreOrigin>,
        preserve_draft: bool,
        deletion: Option<uuid::Uuid>,
    ) -> io::Result<Option<uuid::Uuid>> {
        use super::collections::trash::{TrashContent, TrashRecord, TrashStore};
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, playlist);
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        let slot = &mut self.slots[index];
        let mut loaded = store.load()?;
        if loaded.externally_edited || !slot.stored.as_ref().is_some_and(|old| old.same_disk_version(&loaded)) {
            return Err(io::Error::other("Playlist changed on disk; reload before deleting"));
        }
        trash.recover_items(&loaded.manifest)?;
        let mut record = TrashRecord::new(
            storage.collection.id,
            TrashContent::Items { before: loaded.manifest.clone(), removed: ids.to_vec() },
        )?;
        if let Some(id) = deletion {
            record.id = id;
        }
        record.restore_origin = origin;
        trash.prepare(&record)?;
        loaded.manifest.entries.retain(|entry| !ids.contains(&entry.id));
        if loaded.manifest.current.is_some_and(|id| ids.contains(&id)) {
            loaded.manifest.current = None;
            loaded.manifest.position = None;
        }
        if let Err(err) = store.save(&mut loaded) {
            // A durable playlist intent may already exist. Roll it forward and
            // accept only the exact expected deletion, never an unrelated edit.
            store.recover()?;
            let recovered = store.load()?;
            let mut expected = loaded.manifest.clone();
            expected.revision = record
                .playlist()
                .revision
                .checked_add(1)
                .ok_or_else(|| io::Error::other("Playlist revision overflow"))?;
            if recovered.manifest != expected {
                trash.recover_items(&recovered.manifest)?;
                return Err(err);
            }
            loaded = recovered;
        }
        let saved = Snapshot::from_manifest(&loaded.manifest);
        let mut working = saved.clone();
        if preserve_draft {
            working = slot.snapshot().clone();
            working.remove_entries(ids);
        }
        slot.saved = saved;
        slot.draft = Some(working);
        slot.stored = Some(loaded);
        slot.draft_deleted.retain(|id| !ids.contains(id));
        // The deletion is already durable. A failed Trash rename must not
        // cause the UI to resurrect the removed items on the next autosave.
        if let Err(err) = trash.commit(record.id) {
            log::warn!("Could not finalize trash record {}: {err}", record.id);
        }
        Ok(Some(record.id))
    }

    pub(crate) fn can_track_saved_restore(&self) -> bool {
        self.writable && !self.temporary && self.storage.is_some()
    }

    pub(crate) fn can_track_inactive_restore(&self, destination: PlaylistId) -> bool {
        self.can_track_saved_restore()
            && self.active_playlist_id() != Some(destination)
            && self.playlist_index(destination).is_some()
    }

    /// An explicit Restore is durable even with Autosave off. Do not route
    /// its Undo through the ordinary draft-delete mechanism. Update the saved
    /// version and the working copy independently.
    pub(crate) fn replay_active_restore(
        &mut self,
        snapshot: Snapshot,
        restore: &super::InactiveRestoreHistory,
        redo: bool,
    ) -> io::Result<Option<uuid::Uuid>> {
        if !self.can_track_saved_restore() || self.active_playlist_id() != Some(restore.destination) {
            return Err(io::Error::other("The destination playlist is no longer available for Undo/Redo"));
        }
        self.capture(snapshot, true, false);
        if self.autosave() {
            self.flush()?;
        }
        self.replay_saved_restore(restore, redo, true, None)
    }

    pub(crate) fn replay_inactive_restore(
        &mut self,
        restore: &super::InactiveRestoreHistory,
        redo: bool,
    ) -> io::Result<Option<uuid::Uuid>> {
        if !self.can_track_inactive_restore(restore.destination) {
            return Err(io::Error::other("The destination playlist is no longer available for Undo/Redo"));
        }
        self.replay_saved_restore(restore, redo, false, None)
    }

    fn replay_saved_restore(
        &mut self,
        restore: &super::InactiveRestoreHistory,
        redo: bool,
        local_history: bool,
        expected_working: Option<&Snapshot>,
    ) -> io::Result<Option<uuid::Uuid>> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        let destination = restore.destination;
        self.check_move_source(destination, None)?;
        let index = self
            .playlist_index(destination)
            .ok_or_else(|| io::Error::other("The destination playlist is unavailable"))?;
        let slot = &self.slots[index];
        if slot.dirty || (slot.autosave && !slot.snapshot().same_contents(&slot.saved)) {
            return Err(io::Error::other("The destination playlist has pending saved changes; save them first"));
        }
        let selected: std::collections::HashSet<_> = restore.ids.iter().copied().collect();
        if selected.is_empty()
            || selected.len() != restore.ids.len()
            || !selected.iter().all(|id| restore.after.contains(id))
        {
            return Err(io::Error::other("Invalid restoration history"));
        }
        let before: Vec<_> = restore.after.iter().copied().filter(|id| !selected.contains(id)).collect();
        let expected = if redo { &before } else { &restore.after };
        if &slot.saved.ids != expected {
            return Err(io::Error::other("The destination playlist order has changed"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        let disk = PlaylistStore::new(&storage.paths, storage.collection.id, destination).load()?;
        if disk.externally_edited || !slot.stored.as_ref().is_some_and(|old| old.same_disk_version(&disk)) {
            return Err(io::Error::other("Playlist changed on disk; reload before Undo/Redo"));
        }
        if trash.pending_restores()?.iter().any(|(_, target)| *target == destination) {
            return Err(io::Error::other("A previous restoration needs to finish first"));
        }
        trash.recover_items(&disk.manifest)?;
        if trash
            .list()?
            .iter()
            .any(|(state, record)| *state == TrashState::Prepared && record.playlist().id == destination)
        {
            return Err(io::Error::other("A previous deletion needs to finish first"));
        }
        if redo {
            let deletion =
                restore.deletion.ok_or_else(|| io::Error::other("The restoration undo record is unavailable"))?;
            let record = trash.read(deletion, TrashState::Committed)?;
            let TrashContent::Items { before: original, removed } = &record.content else {
                return Err(io::Error::other("The restoration undo record has changed"));
            };
            // A linked ordinary Delete can replace the compensating record when
            // replaying Delete -> Restore. Only a local history replay in the original destination
            // may accept that exact ordinary record; all identity/order checks remain.
            let origin_matches = record.restore_origin == Some(restore.origin)
                || (local_history && restore.origin.playlist == destination && record.restore_origin.is_none());
            if !origin_matches
                || original.id != destination
                || removed.len() != restore.ids.len()
                || !restore.ids.iter().all(|id| removed.contains(id))
                || !original.entries.iter().map(|entry| entry.id).eq(restore.after.iter().copied())
            {
                return Err(io::Error::other("The restoration undo record has changed"));
            }
            // Verify insertion would produce the original order before writing.
            let next = record.restore_selected_into(&disk.manifest, &restore.ids)?;
            if !next.entries.iter().map(|entry| entry.id).eq(restore.after.iter().copied()) {
                return Err(io::Error::other("The restored item positions have changed"));
            }
            if let Some(expected) = expected_working {
                let predicted = slot.snapshot().with_restored_entries(&Snapshot::from_manifest(&next), &restore.ids)?;
                if !predicted.same_contents(expected) {
                    return Err(io::Error::other("The restored item positions or contents have changed"));
                }
            }
            self.trash_restore_selected_items_impl(deletion, Some(&restore.ids), Some(destination))?;
            Ok(None)
        } else {
            slot.snapshot().check_restore_removal(&slot.saved, &restore.ids)?;
            if let Some(expected) = expected_working {
                let mut predicted = slot.snapshot().clone();
                predicted.remove_entries(&restore.ids);
                if !predicted.same_contents(expected) {
                    return Err(io::Error::other("The restored items have changed"));
                }
            }
            self.delete_saved_items_from(destination, &restore.ids, Some(restore.origin), true)
        }
    }

    pub(crate) fn trash_records(&self) -> io::Result<Vec<super::collections::trash::TrashRecord>> {
        use super::collections::trash::{TrashState, TrashStore};
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        if self.writable && !self.temporary {
            trash.recover_cross_outgoing(&storage.paths)?;
            trash.recover_cross_playlist_outgoing(&storage.paths)?;
        }
        let mut records: Vec<_> = trash
            .list()?
            .into_iter()
            .filter_map(|(state, record)| (state == TrashState::Committed).then_some(record))
            .collect();
        records.reverse();
        Ok(records)
    }

    #[cfg(test)]
    pub(crate) fn trash_purge(&self, deletion: uuid::Uuid) -> io::Result<()> {
        self.trash_purge_selected(deletion, None).map(|_| ())
    }

    pub(crate) fn trash_purge_selected(
        &self,
        deletion: uuid::Uuid,
        selected: Option<&[PlaylistItemId]>,
    ) -> io::Result<usize> {
        if !self.writable || self.temporary {
            return Err(io::Error::other("This collection cannot permanently remove deleted items"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        super::collections::trash::TrashStore::new(&storage.paths, storage.collection.id)
            .purge_selected(deletion, selected)
    }

    pub(crate) fn trash_expire(&self, days: u32, removed: &mut Vec<uuid::Uuid>) -> io::Result<()> {
        if days == 0 || !self.writable || self.temporary {
            return Ok(());
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let store = super::collections::trash::TrashStore::new(&storage.paths, storage.collection.id);
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(io::Error::other)?.as_secs();
        let ids = store.expired_ids(now, days)?;
        for id in ids {
            store.purge(id)?;
            removed.push(id);
        }
        Ok(())
    }

    /// Restore a committed deletion to its original saved playlist. The caller
    /// must capture current UI edits first and refresh the view on success.
    #[cfg(test)]
    pub(crate) fn trash_restore_items(&mut self, deletion: uuid::Uuid) -> io::Result<usize> {
        self.trash_restore_selected_items(deletion, None, None)
    }

    /// Restore a subset, optionally appending to another playlist in this collection.
    pub(crate) fn trash_restore_selected_items(
        &mut self,
        deletion: uuid::Uuid,
        selection: Option<&[PlaylistItemId]>,
        destination: Option<PlaylistId>,
    ) -> io::Result<usize> {
        self.trash_restore_selected_items_impl(deletion, selection, destination)
    }

    fn trash_restore_selected_items_impl(
        &mut self,
        deletion: uuid::Uuid,
        selection: Option<&[PlaylistItemId]>,
        destination: Option<PlaylistId>,
    ) -> io::Result<usize> {
        self.trash_restore_selected_items_for_replay(deletion, selection, destination, None)
    }

    fn trash_restore_selected_items_for_replay(
        &mut self,
        deletion: uuid::Uuid,
        selection: Option<&[PlaylistItemId]>,
        destination: Option<PlaylistId>,
        replay: Option<&super::collections::replay::ReplayRequest>,
    ) -> io::Result<usize> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        if !self.writable || self.temporary {
            return Err(io::Error::other("This collection cannot restore deleted items"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        let record = trash.read(deletion, TrashState::Committed)?;
        let TrashContent::Items { before, removed } = &record.content else {
            return Err(io::Error::other("Select a media item deletion to restore"));
        };
        let selected = selection.unwrap_or(removed);
        let destination = destination.unwrap_or(before.id);
        if self.slots.iter().any(|slot| {
            slot.id != destination && slot.saved.ids.iter().chain(&slot.snapshot().ids).any(|id| selected.contains(id))
        }) {
            return Err(io::Error::other("A selected item already exists in another playlist"));
        }
        let index = self
            .slots
            .iter()
            .position(|slot| slot.id == destination)
            .ok_or_else(|| io::Error::other("The destination playlist is unavailable"))?;
        self.check_move_source(destination, None)?;
        let slot = &mut self.slots[index];
        // A manual-save draft is independent of the authoritative saved version.
        if slot.dirty || (slot.autosave && !slot.snapshot().same_contents(&slot.saved)) {
            return Err(io::Error::other("Save pending playlist changes before restoring deleted items"));
        }
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, destination);
        let mut loaded = store.load()?;
        if loaded.externally_edited || !slot.stored.as_ref().is_some_and(|old| old.same_disk_version(&loaded)) {
            return Err(io::Error::other("Playlist changed on disk; reload before restoring"));
        }
        let next = record.restore_selected_into(&loaded.manifest, selected)?;
        let working = slot.snapshot().with_restored_entries(&Snapshot::from_manifest(&next), selected)?;
        trash.prepare_selected_restore_for_replay(&record, &loaded.manifest, &next, selected, replay)?;
        loaded.manifest = next.clone();
        if let Err(err) = store.save(&mut loaded) {
            let recovery = store.recover().and_then(|_| store.load());
            match recovery {
                Ok(recovered) if recovered.manifest == next => loaded = recovered,
                _ => {
                    self.writable = false;
                    return Err(err);
                }
            }
        }
        let mut saved = Snapshot::from_manifest(&loaded.manifest);
        saved.normalize();
        slot.saved = saved;
        slot.draft = Some(working);
        slot.stored = Some(loaded);
        slot.draft_deleted.retain(|id| !selected.contains(id));
        if let Err(err) = trash.recover_restore(deletion, &next) {
            self.writable = false;
            log::warn!("Restored items but could not finalize trash record {deletion}: {err}");
        }
        Ok(selected.len())
    }

    /// Try a direct restore first; only an occupied destination owner lock
    /// permits automatic queuing. Never queue after a failed transaction.
    pub(crate) fn trash_restore_to_collection_auto(
        &mut self,
        config: &Path,
        deletion: uuid::Uuid,
        destination: CollectionId,
        target: super::collections::trash::QueuedRestoreTarget,
    ) -> io::Result<RestoreOutcome> {
        use super::collections::trash::QueuedRestoreTarget;
        let direct = match &target {
            QueuedRestoreTarget::Playlist { name } => {
                self.trash_restore_playlist_with_result(config, deletion, destination, name.as_deref())
            }
            QueuedRestoreTarget::Items { playlist, selected } => {
                self.trash_restore_items_with_result(config, deletion, Some(selected), destination, *playlist)
            }
        }
        .map(|result| {
            let outcome = if result.before.is_none() {
                RestoreOutcome::Playlist
            } else {
                RestoreOutcome::Items(result.selected.len())
            };
            if let Err(err) = self.record_remote_restore(&result) {
                log::warn!("Restoration completed but could not be added to Undo history: {err}");
            }
            outcome
        });
        match direct {
            Err(err)
                if err
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>())
                    .is_some_and(|busy| busy.id == destination) =>
            {
                let result = self.trash_enqueue_restore(config, deletion, destination, target);
                // Publication may fail after the outbox is written.
                self.retry_transfers(true);
                result.map(|operation| {
                    if let Err(err) = self.queued_restore_request(deletion, operation).and_then(|request| self.record_queued_restore(&request)) {
                        log::warn!("Restoration queued but could not be added to Undo history: {err}");
                    }
                    RestoreOutcome::Queued(operation)
                }).map_err(|err| {
                    io::Error::other(format!("Could not finish submitting restoration: {err}. Check Outgoing restoration requests before retrying."))
                })
            }
            other => other,
        }
    }

    /// Queue a restoration without taking the destination owner lock. The
    /// request is only a durable intent; the source deletion stays in Trash.
    /// A later owner-side processor will validate the live destination and
    /// acknowledge the durable restoration before source cleanup.
    pub(crate) fn trash_enqueue_restore(
        &self,
        config: &Path,
        deletion: uuid::Uuid,
        destination: CollectionId,
        target: super::collections::trash::QueuedRestoreTarget,
    ) -> io::Result<uuid::Uuid> {
        self.trash_enqueue_restore_for(config, deletion, destination, target, None)
    }

    fn trash_enqueue_restore_for(
        &self,
        config: &Path,
        deletion: uuid::Uuid,
        destination: CollectionId,
        mut target: super::collections::trash::QueuedRestoreTarget,
        attempt: Option<uuid::Uuid>,
    ) -> io::Result<uuid::Uuid> {
        use super::collections::trash::{QueuedRestoreTarget, TrashContent, TrashState, TrashStore};
        if !self.writable || self.temporary {
            return Err(io::Error::other("This collection cannot restore deleted items or playlists"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        if storage.collection.id == destination || storage.paths.index() != CollectionPaths::new(config).index() {
            return Err(io::Error::other("Select another collection in the current library"));
        }
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        if attempt.is_none() {
            trash.recover_cross_outgoing(&storage.paths)?;
            trash.recover_cross_playlist_outgoing(&storage.paths)?;
        }
        let record = trash.read(deletion, TrashState::Committed)?;
        // Hold the index lock through publication, not the destination owner
        // lock. A destination which is already open can still receive requests.
        let (paths, index, _lock) = Self::open_index(config, false)?;
        if !index.collection_order.contains(&storage.collection.id) || !index.collection_order.contains(&destination) {
            return Err(io::Error::other("The source or destination collection is unavailable"));
        }
        // Canonicalize the requested operation before checking for an existing
        // outbox. A retry of that exact operation is safe even if the owner
        // has already restored the playlist and its receipt is still pending
        // source acknowledgement.
        match (&record.content, &mut target) {
            (TrashContent::Playlist { .. }, QueuedRestoreTarget::Playlist { name }) => {
                if let Some(value) = name {
                    *value = value.trim().to_owned();
                }
            }
            (TrashContent::Items { before, removed }, QueuedRestoreTarget::Items { selected, .. }) => {
                if selected.is_empty()
                    || selected.iter().any(|id| !removed.contains(id))
                    || selected.iter().collect::<std::collections::HashSet<_>>().len() != selected.len()
                {
                    return Err(io::Error::other("Invalid restoration selection"));
                }
                *selected = before.entries.iter().filter(|e| selected.contains(&e.id)).map(|e| e.id).collect();
            }
            _ => return Err(io::Error::other("Restoration request does not match the deleted content")),
        }
        if trash.has_queued_restore(record.id)? {
            return if let Some(attempt) = attempt {
                trash.enqueue_restore_for(&paths, &record, destination, target, Some(attempt))
            } else {
                trash.enqueue_restore(&paths, &record, destination, target)
            };
        }
        let collection = Self::read_collection(&paths, destination)?;
        match (&record.content, &target) {
            (TrashContent::Playlist { before, .. }, QueuedRestoreTarget::Playlist { .. }) => {
                if self.slots.iter().any(|slot| slot.id == before.id)
                    || storage.collection.playlist_order.contains(&before.id)
                    || collection.playlist_order.contains(&before.id)
                {
                    return Err(io::Error::other("The deleted playlist already exists in the source or destination"));
                }
                self.check_move_source(before.id, None)?;
                if paths.index().with_file_name("playlist-move.pending.json").try_exists()? {
                    return Err(io::Error::other("A playlist transfer must finish before restoring"));
                }
                let retained = PlaylistStore::new(&paths, storage.collection.id, before.id).load()?;
                if retained.externally_edited || retained.manifest != *before {
                    return Err(io::Error::other("The deleted playlist changed on disk; cannot restore it"));
                }
            }
            (TrashContent::Items { before, .. }, QueuedRestoreTarget::Items { playlist, selected }) => {
                if !collection.playlist_order.contains(playlist) {
                    return Err(io::Error::other("The destination playlist is unavailable"));
                }
                if self.slots.iter().any(|slot| {
                    slot.snapshot().ids.iter().any(|id| selected.contains(id))
                        || slot.saved.ids.iter().any(|id| selected.contains(id))
                }) {
                    return Err(io::Error::other("A selected item already exists in the source collection"));
                }
                self.check_move_source(before.id, Some(selected))?;
            }
            _ => return Err(io::Error::other("Restoration request does not match the deleted content")),
        }
        if let Some(attempt) = attempt {
            trash.enqueue_restore_for(&paths, &record, destination, target, Some(attempt))
        } else {
            trash.enqueue_restore(&paths, &record, destination, target)
        }
    }

    /// Restore into a different permanent collection, opened exclusively for
    /// this operation. The source remains active and its drafts are untouched.
    pub(crate) fn trash_restore_items_with_result(
        &mut self,
        config: &Path,
        deletion: uuid::Uuid,
        selection: Option<&[PlaylistItemId]>,
        destination: CollectionId,
        playlist: PlaylistId,
    ) -> io::Result<CrossRestoreResult> {
        use super::collections::transfer;
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        if !self.writable || self.temporary {
            return Err(io::Error::other("This collection cannot restore deleted items"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        if storage.collection.id == destination || storage.paths.index() != CollectionPaths::new(config).index() {
            return Err(io::Error::other("Select another collection in the current library"));
        }
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        trash.recover_cross_outgoing(&storage.paths)?;
        trash.recover_cross_playlist_outgoing(&storage.paths)?;
        let record = trash.read(deletion, TrashState::Committed)?;
        let TrashContent::Items { before, removed } = &record.content else {
            return Err(io::Error::other("Select a media item deletion to restore"));
        };
        let selected = selection.unwrap_or(removed);
        if self.slots.iter().any(|slot| {
            slot.snapshot().ids.iter().any(|id| selected.contains(id))
                || slot.saved.ids.iter().any(|id| selected.contains(id))
        }) {
            return Err(io::Error::other("A selected item already exists in the source collection"));
        }
        self.check_move_source(before.id, Some(selected))?;
        // open_selected takes the exclusive owner lock without waiting for it.
        let target = Self::open_selected(config, Some(destination), false)?;
        let target_storage = target.storage.as_ref().ok_or_else(|| io::Error::other("Missing destination storage"))?;
        if !target.writable || !target_storage.collection.playlist_order.contains(&playlist) {
            return Err(io::Error::other("The destination playlist is unavailable"));
        }
        if target.slots.iter().any(|slot| slot.snapshot().ids.iter().any(|id| selected.contains(id)))
            || transfer::pending_source_overlaps(&storage.paths, destination, playlist, selected)?
        {
            return Err(io::Error::other("The destination already contains a selected item or is finishing a move"));
        }
        target.check_move_source(playlist, None)?;
        let store = PlaylistStore::new(&storage.paths, destination, playlist);
        let mut loaded = store.load()?;
        if loaded.externally_edited {
            return Err(io::Error::other(format!("The destination playlist changed outside {APP_DISPLAY_NAME}")));
        }
        let destination_index = target_storage
            .collection
            .playlist_order
            .iter()
            .position(|id| *id == playlist)
            .ok_or_else(|| io::Error::other("The destination playlist is unavailable"))?;
        let destination_before = loaded.manifest.clone();
        let next = record.restore_selected_into(&loaded.manifest, selected)?;
        let selected_ids =
            next.entries.iter().filter(|entry| selected.contains(&entry.id)).map(|entry| entry.id).collect();
        trash.prepare_cross_restore(&storage.paths, &record, destination, &loaded.manifest, &next, selected)?;
        loaded.manifest = next.clone();
        if let Err(err) = store.save(&mut loaded) {
            // No target edits may occur until its receipt has been reconciled.
            // On failure the source journal protects the deleted entries.
            return Err(err);
        }
        TrashStore::recover_cross_incoming(&storage.paths, &target_storage.collection)?;
        trash.recover_cross_outgoing(&storage.paths)?;
        trash.recover_cross_playlist_outgoing(&storage.paths)?;
        // Best effort: terminal receipts are also cleaned on destination open.
        if let Err(err) = TrashStore::recover_cross_incoming(&storage.paths, &target_storage.collection) {
            log::warn!("Could not clean up restoration receipt: {err}");
        }
        Ok(CrossRestoreResult {
            original: record,
            destination,
            before: Some(destination_before),
            after: loaded.manifest,
            destination_index,
            selected: selected_ids,
        })
    }

    /// Restore a deleted whole playlist into a different, currently closed
    /// permanent collection. Neither collection's active playback is changed.
    pub(crate) fn trash_restore_playlist_with_result(
        &mut self,
        config: &Path,
        deletion: uuid::Uuid,
        destination: CollectionId,
        name: Option<&str>,
    ) -> io::Result<CrossRestoreResult> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        if !self.writable || self.temporary {
            return Err(io::Error::other("This collection cannot restore deleted playlists"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        if storage.collection.id == destination || storage.paths.index() != CollectionPaths::new(config).index() {
            return Err(io::Error::other("Select another collection in the current library"));
        }
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        trash.recover_cross_playlist_outgoing(&storage.paths)?;
        let record = trash.read(deletion, TrashState::Committed)?;
        let TrashContent::Playlist { before, .. } = &record.content else {
            return Err(io::Error::other("Select a deleted playlist to restore"));
        };
        if self.slots.iter().any(|slot| slot.id == before.id) {
            return Err(io::Error::other("The deleted playlist already exists in the source collection"));
        }
        if storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()? {
            return Err(io::Error::other("A playlist transfer must finish before restoring"));
        }
        self.check_move_source(before.id, None)?;
        let target = Self::open_selected(config, Some(destination), false)?;
        let target_storage = target.storage.as_ref().ok_or_else(|| io::Error::other("Missing destination storage"))?;
        if !target.writable || target.temporary {
            return Err(io::Error::other("The destination collection cannot be edited"));
        }
        let target_collection = &target_storage.collection;
        if target_collection.playlist_order.contains(&before.id) || target.slots.iter().any(|slot| slot.id == before.id)
        {
            return Err(io::Error::other("The destination already contains this playlist"));
        }
        let requested_name = name.unwrap_or(&before.name).trim();
        if requested_name.is_empty() || requested_name.contains(['\r', '\n', '\0']) {
            return Err(io::Error::other("Invalid playlist name"));
        }
        for &id in &target_collection.playlist_order {
            let loaded = PlaylistStore::new(&storage.paths, destination, id).load()?;
            if loaded.manifest.name.eq_ignore_ascii_case(requested_name) {
                return Err(io::Error::other(format!(
                    "A playlist named '{requested_name}' already exists in collection '{}'",
                    target_collection.name
                )));
            }
        }
        target.check_move_source(before.id, None)?;
        if storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()? {
            return Err(io::Error::other("A playlist transfer must finish before restoring"));
        }
        let target_store = PlaylistStore::new(&storage.paths, destination, before.id);
        // A retained pair in the source is authoritative. A stale destination
        // pair is a conflict even when it is not referenced by membership.
        let retained = PlaylistStore::new(&storage.paths, storage.collection.id, before.id).load()?;
        if retained.externally_edited || retained.manifest != *before {
            return Err(io::Error::other("The deleted playlist changed on disk; cannot restore it"));
        }
        if storage.paths.playlist_manifest(destination, before.id).try_exists()?
            || storage.paths.playlist_m3u8(destination, before.id).try_exists()?
            || storage.paths.playlist_manifest(destination, before.id).with_extension("pending.json").try_exists()?
        {
            return Err(io::Error::other("Destination playlist files already exist"));
        }
        // Do not restore an ID already owned by another collection. Read
        // membership, not old orphaned JSON/M3U8 pairs.
        let (paths, index, _index_lock) = Self::open_index(config, false)?;
        for id in index.collection_order {
            if id != storage.collection.id
                && id != destination
                && Self::read_collection(&paths, id)?.playlist_order.contains(&before.id)
            {
                return Err(io::Error::other("This playlist is already present in another collection"));
            }
        }
        let mut restored = before.clone();
        restored.name = requested_name.to_owned();
        restored.revision = 1; // PlaylistStore::create starts a new pair at revision 1.
        restored.validate().map_err(io::Error::other)?;
        trash.prepare_cross_playlist(&storage.paths, &record, destination, &restored)?;
        // Once armed, recovery owns all following steps, including failures.
        let committed = target_store.create(restored)?;
        let mut updated = target_collection.clone();
        updated.playlist_order.push(before.id);
        updated.validate().map_err(io::Error::other)?;
        write_atomic(&storage.paths.collection_manifest(destination), &serde_json::to_vec_pretty(&updated)?)?;
        TrashStore::recover_cross_playlist_incoming(&storage.paths, &mut updated)?;
        trash.recover_cross_playlist_outgoing(&storage.paths)?;
        if let Err(err) = TrashStore::recover_cross_playlist_incoming(&storage.paths, &mut updated) {
            log::warn!("Could not remove restored playlist receipt: {err}");
        }
        Ok(CrossRestoreResult {
            original: record,
            destination,
            before: None,
            after: committed.manifest,
            destination_index: updated.playlist_order.len() - 1,
            selected: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn whole_restore_history(
        &self,
        id: PlaylistId,
        deletion: uuid::Uuid,
    ) -> Option<super::WholeRestoreHistory> {
        let index = self.playlist_index(id)?;
        let stored = self.slots[index].stored.as_ref()?;
        Some(super::WholeRestoreHistory {
            playlist: id,
            name: stored.manifest.name.clone(),
            revision: stored.manifest.revision,
            index,
            origin: super::collections::trash::RestoreOrigin { playlist: id, deletion },
            deletion: None,
        })
    }

    /// Compensate a whole-playlist restoration without switching the active
    /// workspace or deleting the retained playlist files.
    pub(crate) fn replay_whole_restore(
        &mut self,
        history: &super::WholeRestoreHistory,
        redo: bool,
    ) -> io::Result<Option<uuid::Uuid>> {
        use super::collections::trash::{TrashContent, TrashRecord, TrashState, TrashStore};
        if !self.can_track_saved_restore() {
            return Err(io::Error::other("This collection cannot undo or redo playlist restoration"));
        }
        let id = history.playlist;
        let active = self.active_playlist_id().ok_or_else(|| io::Error::other("The active playlist is missing"))?;
        self.check_move_source(id, None)?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        if self.slots.iter().map(|slot| slot.id).collect::<Vec<_>>() != storage.collection.playlist_order
            || Self::read_collection(&storage.paths, storage.collection.id)? != storage.collection
            || storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()?
        {
            return Err(io::Error::other("The collection changed or a playlist transfer needs to finish"));
        }
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        if trash.has_pending_cross_restore()?
            || !super::collections::trash::pending_queued_requests(&storage.paths, storage.collection.id)?.is_empty()
            || trash.pending_restores()?.iter().any(|(_, target)| *target == id)
            || trash.pending_playlist_restores()?.iter().any(|intent| intent.record.playlist().id == id)
            || trash.list()?.iter().any(|(state, record)| *state == TrashState::Prepared && record.playlist().id == id)
        {
            return Err(io::Error::other("A previous deletion or restoration needs to finish first"));
        }
        if redo {
            let deletion =
                history.deletion.ok_or_else(|| io::Error::other("The restoration undo record is unavailable"))?;
            let record = trash.read(deletion, TrashState::Committed)?;
            let TrashContent::Playlist { before, original_index } = &record.content else {
                return Err(io::Error::other("The restoration undo record has changed"));
            };
            if record.restore_origin != Some(history.origin)
                || before.id != id
                || before.revision != history.revision
                || before.name != history.name
                || *original_index != history.index
                || history.index > self.slots.len()
            {
                return Err(io::Error::other("The restored playlist or its position has changed"));
            }
            self.trash_restore_playlist_as(deletion, None)?;
            return Ok(None);
        }
        let index = self.playlist_index(id).ok_or_else(|| io::Error::other("The restored playlist is unavailable"))?;
        if id == active || storage.collection.active_playlist == Some(id) || self.slots.len() <= 1 {
            return Err(io::Error::other("The active or last playlist cannot be removed"));
        }
        let slot = &self.slots[index];
        let loaded = PlaylistStore::new(&storage.paths, storage.collection.id, id).load()?;
        if index != history.index
            || slot.dirty
            || slot.draft.is_some()
            || !slot.draft_deleted.is_empty()
            || loaded.externally_edited
            || !slot.stored.as_ref().is_some_and(|old| old.same_disk_version(&loaded))
            || loaded.manifest.revision != history.revision
            || loaded.manifest.name != history.name
        {
            return Err(io::Error::other("The restored playlist has changed since restoration"));
        }
        let mut record = TrashRecord::new(
            storage.collection.id,
            TrashContent::Playlist { before: loaded.manifest, original_index: index },
        )?;
        record.restore_origin = Some(history.origin);
        let mut updated = storage.collection.clone();
        updated.playlist_order.remove(index);
        updated.validate().map_err(io::Error::other)?;
        let bytes = serde_json::to_vec_pretty(&updated)?;
        trash.prepare(&record)?;
        if let Err(err) = write_atomic(&storage.paths.collection_manifest(updated.id), &bytes) {
            self.writable = false;
            return Err(err);
        }
        self.storage.as_mut().unwrap().collection = updated;
        self.slots.remove(index);
        self.active = self.playlist_index(active).expect("Undo preserves the active playlist");
        if let Err(err) = trash.commit(record.id) {
            self.writable = false;
            log::warn!("Could not finalize playlist restoration undo {}: {err}", record.id);
        }
        Ok(Some(record.id))
    }

    /// Restore the retained playlist pair without activating it or saving drafts.
    #[cfg(test)]
    pub(crate) fn trash_restore_playlist(&mut self, deletion: uuid::Uuid) -> io::Result<PlaylistId> {
        self.trash_restore_playlist_as(deletion, None)
    }

    pub(crate) fn trash_restore_playlist_as(
        &mut self,
        deletion: uuid::Uuid,
        name: Option<&str>,
    ) -> io::Result<PlaylistId> {
        self.trash_restore_playlist_as_for_replay(deletion, name, None)
    }

    fn trash_restore_playlist_as_for_replay(
        &mut self,
        deletion: uuid::Uuid,
        name: Option<&str>,
        replay: Option<&super::collections::replay::ReplayRequest>,
    ) -> io::Result<PlaylistId> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        if !self.writable || self.temporary {
            return Err(io::Error::other("This collection cannot restore deleted playlists"));
        }
        let active = self.active_playlist_id().ok_or_else(|| io::Error::other("The active playlist is missing"))?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        let record = trash.read(deletion, TrashState::Committed)?;
        let TrashContent::Playlist { before, original_index } = &record.content else {
            return Err(io::Error::other("Select a deleted playlist to restore"));
        };
        if self.slots.iter().any(|slot| slot.id == before.id) || storage.collection.playlist_order.contains(&before.id)
        {
            return Err(io::Error::other("The playlist already exists in this collection"));
        }
        let name = name.unwrap_or(&before.name).trim();
        if !self.valid_name(name, false) {
            return Err(io::Error::other(format!("A playlist named '{name}' already exists or the name is empty")));
        }
        let new_name = (name != before.name.as_str()).then(|| name.to_owned());
        if self.slots.iter().map(|slot| slot.id).collect::<Vec<_>>() != storage.collection.playlist_order {
            return Err(io::Error::other("Save newly added or removed playlists before restoring"));
        }
        if storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()? {
            return Err(io::Error::other("A playlist transfer needs to finish before restoring"));
        }
        self.check_move_source(before.id, None)?;
        if Self::read_collection(&storage.paths, storage.collection.id)? != storage.collection {
            return Err(io::Error::other("The collection changed on disk; reopen it before restoring"));
        }
        // The draft name can differ from the durable name. Check both so a
        // later discard or crash cannot introduce a duplicate on disk.
        for &other in &storage.collection.playlist_order {
            let saved = PlaylistStore::new(&storage.paths, storage.collection.id, other).load()?;
            if saved.manifest.name.eq_ignore_ascii_case(name) {
                return Err(io::Error::other(format!(
                    "A saved playlist named '{name}' already exists; save or discard any pending renames first"
                )));
            }
        }
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, before.id);
        let mut loaded = store.load()?;
        if loaded.externally_edited || loaded.manifest != *before {
            return Err(io::Error::other("The deleted playlist changed on disk; cannot safely restore it"));
        }
        let id = before.id;
        let at = (*original_index).min(self.slots.len());
        let mut updated = storage.collection.clone();
        updated.playlist_order.insert(at, id);
        updated.validate().map_err(io::Error::other)?;
        let bytes = serde_json::to_vec_pretty(&updated)?;
        let intent = trash.prepare_playlist_restore_for_replay(&record, new_name, replay)?;
        let expected = intent.expected_manifest()?;
        if expected != *before {
            loaded.manifest = expected.clone();
            if let Err(err) = store.save(&mut loaded) {
                self.writable = false;
                return Err(err);
            }
        }
        if let Err(err) = write_atomic(&storage.paths.collection_manifest(updated.id), &bytes) {
            self.writable = false;
            return Err(err);
        }
        self.storage.as_mut().unwrap().collection = updated;
        self.slots.insert(
            at,
            Slot {
                name: expected.name.clone(),
                autosave: expected.autosave,
                saved: Snapshot::from_manifest(&expected),
                id,
                stored: Some(loaded),
                dirty: false,
                draft: None,
                draft_deleted: Vec::new(),
            },
        );
        self.active = self.playlist_index(active).expect("Restoration preserves active playlist");
        if let Err(err) = trash.recover_playlist_restore(&intent, true, &expected) {
            self.writable = false;
            log::warn!("Restored playlist but could not finalize trash record {deletion}: {err}");
        }
        Ok(id)
    }

    pub(crate) fn trash_restore_playlist_recorded(
        &mut self,
        deletion: uuid::Uuid,
        name: Option<&str>,
    ) -> io::Result<PlaylistId> {
        let before = self.slots.iter().map(|slot| slot.id).collect();
        let original_name = {
            use super::collections::trash::{TrashState, TrashStore};
            let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
            TrashStore::new(&storage.paths, storage.collection.id)
                .read(deletion, TrashState::Committed)?
                .playlist()
                .name
                .clone()
        };
        let id = self.trash_restore_playlist_as(deletion, name)?;
        let index = self.playlist_index(id).expect("Restored playlist exists");
        let slot = &self.slots[index];
        let action = CollectionHistoryAction::Delete {
            restore: true,
            id,
            name: slot.name.clone(),
            deletion: Some(deletion),
            snapshot: Box::new(slot.saved.clone()),
            autosave: slot.autosave,
        };
        // A renamed receipt cannot be replayed against the older deletion snapshot.
        if original_name != self.slots[index].name {
            self.record_membership_edit();
        }
        self.record_collection_command(action, before);
        Ok(id)
    }

    /// Set explicit artwork for a playlist without activating it or committing
    /// unrelated manual drafts. Saved and working artwork stay in sync.
    pub(crate) fn set_playlist_artwork(&mut self, id: PlaylistId, artwork: Option<PlaylistArtwork>) -> io::Result<()> {
        self.check_pending_history_edit()?;
        if !self.writable || self.storage.is_none() {
            return Err(io::Error::other("This playlist is open for viewing only"));
        }
        if let Some(artwork) = &artwork {
            artwork.validate().map_err(io::Error::other)?;
        }
        let index = self.playlist_index(id).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        if !self.temporary {
            self.check_move_source(id, None)?;
        }
        if self.slots[index].saved.artwork == artwork {
            return Ok(());
        }
        self.flush()?;
        // Inactive artwork must not overwrite edits made by another window.
        if index != self.active {
            let storage = self.storage.as_ref().unwrap();
            let slot = &self.slots[index];
            let store = PlaylistStore::new(&storage.paths, storage.collection.id, id);
            let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Playlist has not been saved"))?;
            if !loaded.same_disk_version(&store.load()?) {
                return Err(io::Error::other("Playlist changed on disk; reopen it before changing the thumbnail"));
            }
        }
        let slot = &mut self.slots[index];
        let previous = slot.saved.artwork.clone();
        slot.saved.artwork = artwork.clone();
        if let Some(draft) = &mut slot.draft {
            draft.artwork = artwork;
        }
        slot.dirty = true;
        self.dirty = true;
        if let Err(err) = self.flush() {
            self.writable = false;
            let slot = &mut self.slots[index];
            slot.saved.artwork = previous.clone();
            if let Some(draft) = &mut slot.draft {
                draft.artwork = previous;
            }
            return Err(err);
        }
        Ok(())
    }

    /// Set thumbnail quality for a playlist without activating it or committing
    /// unrelated manual drafts. Saved and working quality stay in sync.
    pub(crate) fn set_playlist_thumbnail_overrides(
        &mut self,
        id: PlaylistId,
        quality: ThumbnailOverrides,
    ) -> io::Result<()> {
        self.check_pending_history_edit()?;
        if !self.writable || self.storage.is_none() {
            return Err(io::Error::other("This playlist is open for viewing only"));
        }
        let index = self.playlist_index(id).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        if !self.temporary {
            self.check_move_source(id, None)?;
        }
        if self.slots[index].saved.thumbnail_quality == quality {
            return Ok(());
        }
        self.flush()?;
        // Inactive quality settings must not overwrite edits made by another window.
        if index != self.active {
            let storage = self.storage.as_ref().unwrap();
            let slot = &self.slots[index];
            let store = PlaylistStore::new(&storage.paths, storage.collection.id, id);
            let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Playlist has not been saved"))?;
            if !loaded.same_disk_version(&store.load()?) {
                return Err(io::Error::other("Playlist changed on disk; reopen it before changing thumbnail quality"));
            }
        }
        let slot = &mut self.slots[index];
        let previous = slot.saved.thumbnail_quality.clone();
        slot.saved.thumbnail_quality = quality;
        if let Some(draft) = &mut slot.draft {
            draft.thumbnail_quality = quality;
        }
        slot.dirty = true;
        self.dirty = true;
        if let Err(err) = self.flush() {
            self.writable = false;
            let slot = &mut self.slots[index];
            slot.saved.thumbnail_quality = previous;
            if let Some(draft) = &mut slot.draft {
                draft.thumbnail_quality = previous;
            }
            return Err(err);
        }
        Ok(())
    }

    /// Set import rules for a playlist without activating it or committing
    /// unrelated manual drafts. Saved and working rules stay in sync.
    pub(crate) fn set_playlist_import_overrides(&mut self, id: PlaylistId, rules: ImportOverrides) -> io::Result<()> {
        self.check_pending_history_edit()?;
        if !self.writable || self.storage.is_none() {
            return Err(io::Error::other("This playlist is open for viewing only"));
        }
        let index = self.playlist_index(id).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        if !self.temporary {
            self.check_move_source(id, None)?;
        }
        if self.slots[index].saved.import_rules == rules {
            return Ok(());
        }
        self.flush()?;
        // Inactive rules settings must not overwrite edits made by another window.
        if index != self.active {
            let storage = self.storage.as_ref().unwrap();
            let slot = &self.slots[index];
            let store = PlaylistStore::new(&storage.paths, storage.collection.id, id);
            let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Playlist has not been saved"))?;
            if !loaded.same_disk_version(&store.load()?) {
                return Err(io::Error::other("Playlist changed on disk; reopen it before changing import rules"));
            }
        }
        let slot = &mut self.slots[index];
        let previous = slot.saved.import_rules.clone();
        slot.saved.import_rules = rules;
        if let Some(draft) = &mut slot.draft {
            draft.import_rules = rules;
        }
        slot.dirty = true;
        self.dirty = true;
        if let Err(err) = self.flush() {
            self.writable = false;
            let slot = &mut self.slots[index];
            slot.saved.import_rules = previous;
            if let Some(draft) = &mut slot.draft {
                draft.import_rules = previous;
            }
            return Err(err);
        }
        Ok(())
    }

    pub fn set_autosave(&mut self, enabled: bool) {
        if self.slots[self.active].autosave != enabled {
            self.slots[self.active].autosave = enabled;
            self.slots[self.active].dirty = true;
            self.dirty = true;
        }
    }

    /// Enabling Autosave is a Save boundary, including the Trash receipt for
    /// explicitly deleted draft items. Disabling it retains the saved state.
    pub(crate) fn change_autosave(
        &mut self,
        snapshot: Snapshot,
        enabled: bool,
    ) -> io::Result<Option<super::collections::trash::TrashRecord>> {
        if !self.writable {
            return Err(io::Error::other("This playlist is open for viewing only"));
        }
        if self.autosave() == enabled {
            return Ok(None);
        }
        if !enabled {
            // Capture the last autosaved state before turning Autosave off.
            self.capture(snapshot.clone(), true, false);
        }
        self.set_autosave(enabled);
        self.capture(snapshot, true, false);
        match self.flush_with_draft_deletion() {
            Ok(receipt) => Ok(receipt),
            Err(err) => {
                // The playlist or Trash intent may already be durable. Do not
                // roll back in memory or allow further writes over recovery.
                self.writable = false;
                Err(io::Error::other(format!("{err}; reopen the collection before further changes")))
            }
        }
    }

    /// Save a specific inactive workspace, optionally changing its Autosave flag.
    /// Never change the active slot or capture the live player state here.
    pub(crate) fn save_inactive_workspace(
        &mut self,
        playlist: PlaylistId,
        autosave: Option<bool>,
    ) -> io::Result<Option<super::collections::trash::TrashRecord>> {
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        if index == self.active || !self.writable || self.storage.is_none() {
            return Err(io::Error::other("Inactive playlist is not writable"));
        }
        if autosave == Some(self.slots[index].autosave) {
            return Ok(None);
        }
        if !self.temporary {
            self.check_move_source(playlist, None)?;
        }
        self.flush()?;
        let storage = self.storage.as_ref().unwrap();
        let slot = &self.slots[index];
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, playlist);
        let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Playlist has not been saved"))?;
        if !loaded.same_disk_version(&store.load()?) {
            return Err(io::Error::other("Playlist changed on disk; reload before saving"));
        }
        let slot = &mut self.slots[index];
        if autosave != Some(false) {
            slot.saved = slot.snapshot().clone();
        }
        if let Some(enabled) = autosave {
            slot.autosave = enabled;
        }
        slot.dirty = true;
        self.dirty = true;
        let mut receipt = None;
        if let Err(err) = self.flush_inner(Some((playlist, &mut receipt))) {
            self.writable = false;
            return Err(io::Error::other(format!("{err}; reopen the collection before further changes")));
        }
        Ok(receipt)
    }

    pub fn switch(&mut self, index: usize) -> bool {
        if index == self.active || index >= self.slots.len() {
            return false;
        }
        self.active = index;
        self.dirty = true;
        true
    }

    pub fn can_delete(&self) -> bool {
        self.writable && self.slots.len() > 1
    }

    pub fn delete_active(&mut self) -> io::Result<bool> {
        self.check_pending_history_edit()?;
        if !self.can_delete() {
            return Ok(false);
        }
        self.delete_playlist_at(self.active)
    }

    pub(crate) fn delete_inactive(&mut self, id: PlaylistId) -> io::Result<bool> {
        self.check_pending_history_edit()?;
        let index = self.playlist_index(id).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
        if !self.can_delete() || index == self.active || self.temporary || self.storage.is_none() {
            return Err(io::Error::other("The playlist is active, read-only or cannot be deleted"));
        }
        if self.slots[index].snapshot() != &self.slots[index].saved {
            return Err(io::Error::other("Save the playlist before deleting"));
        }
        self.delete_playlist_at(index)
    }

    pub(crate) fn delete_playlist_recorded(&mut self, id: PlaylistId) -> io::Result<bool> {
        self.check_pending_history_edit()?;
        let index = self.playlist_index(id).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
        if !self.can_delete() {
            return Ok(false);
        }
        if !self.can_track_saved_restore() {
            return if index == self.active { self.delete_active() } else { self.delete_inactive(id) };
        }
        self.flush()?;
        let slot = &self.slots[index];
        if slot.snapshot() != &slot.saved || !slot.draft_deleted.is_empty() {
            return Err(io::Error::other("Save the playlist before deleting"));
        }
        let before = self.slots.iter().map(|slot| slot.id).collect();
        let name = slot.name.clone();
        let snapshot = Box::new(slot.saved.clone());
        let autosave = slot.autosave;
        let deletion = self.delete_playlist_at_impl(index, false)?;
        self.record_collection_command(
            CollectionHistoryAction::Delete { id, name, deletion, snapshot, autosave, restore: false },
            before,
        );
        Ok(true)
    }

    fn delete_playlist_at(&mut self, index: usize) -> io::Result<bool> {
        self.delete_playlist_at_impl(index, true).map(|_| true)
    }

    fn delete_playlist_at_impl(&mut self, index: usize, record_history: bool) -> io::Result<Option<uuid::Uuid>> {
        self.delete_playlist_at_with_next(index, record_history, None, None)
    }

    fn delete_playlist_at_with_next(
        &mut self,
        index: usize,
        record_history: bool,
        preferred: Option<PlaylistId>,
        replay_deletion: Option<uuid::Uuid>,
    ) -> io::Result<Option<uuid::Uuid>> {
        use super::collections::trash::{TrashContent, TrashRecord, TrashStore};
        let next = if let Some(target) = preferred {
            let target = self
                .playlist_index(target)
                .filter(|target| *target != index)
                .ok_or_else(|| io::Error::other("The original playlist no longer exists"))?;
            target - usize::from(index < target)
        } else if index == self.active {
            index.min(self.slots.len() - 2)
        } else {
            self.active - usize::from(index < self.active)
        };
        if self.temporary || self.storage.is_none() {
            self.slots.remove(index);
            self.active = next;
            self.dirty = true;
            if record_history {
                self.record_membership_edit();
            }
            return Ok(None);
        }
        let playlist = self.slots[index].id;
        self.check_move_source(playlist, None)?;
        self.flush()?;
        let storage = self.storage.as_mut().unwrap();
        if storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()? {
            return Err(io::Error::other("A playlist transfer needs to finish before deleting"));
        }
        if Self::read_collection(&storage.paths, storage.collection.id)? != storage.collection {
            return Err(io::Error::other("The collection changed on disk; reopen it before deleting"));
        }
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, playlist);
        let loaded = store.load()?;
        if !self.slots[index].stored.as_ref().is_some_and(|old| old.same_disk_version(&loaded)) {
            return Err(io::Error::other("The playlist changed on disk; reopen it before deleting"));
        }
        let trash = TrashStore::new(&storage.paths, storage.collection.id);
        trash.recover_items(&loaded.manifest)?;
        let mut record = TrashRecord::new(
            storage.collection.id,
            TrashContent::Playlist { before: loaded.manifest, original_index: index },
        )?;
        if let Some(id) = replay_deletion {
            record.id = id;
        }
        let mut updated = storage.collection.clone();
        updated.playlist_order.remove(index);
        updated.active_playlist = Some(updated.playlist_order[next]);
        updated.validate().map_err(io::Error::other)?;
        let bytes = serde_json::to_vec_pretty(&updated)?;
        trash.prepare(&record)?;
        if let Err(err) = write_atomic(&storage.paths.collection_manifest(updated.id), &bytes) {
            // A rename may already have succeeded. Preserve the intent and
            // prevent further writes until recovery on reopening.
            self.writable = false;
            return Err(err);
        }
        storage.collection = updated;
        self.slots.remove(index);
        self.active = next;
        if record_history {
            self.record_membership_edit();
        }
        if let Err(err) = trash.commit(record.id) {
            log::warn!("Could not finalize playlist trash record {}: {err}", record.id);
        }
        Ok(Some(record.id))
    }

    pub fn valid_name(&self, name: &str, rename: bool) -> bool {
        !name.trim().is_empty()
            && !self
                .slots
                .iter()
                .enumerate()
                .any(|(i, s)| (!rename || i != self.active) && s.name.eq_ignore_ascii_case(name.trim()))
    }

    pub fn suggested_name(&self, base: &str) -> String {
        if self.valid_name(base, false) {
            return base.into();
        }
        (2..).map(|i| format!("{base} {i}")).find(|name| self.valid_name(name, false)).unwrap()
    }

    pub fn create(&mut self, name: String) {
        self.slots.push(Slot::new(name, self.writable && !self.temporary));
        self.active = self.slots.len() - 1;
        self.dirty = true;
        self.record_membership_edit();
    }

    pub(crate) fn create_recorded(&mut self, name: String) -> io::Result<()> {
        self.check_pending_history_edit()?;
        if !self.writable || !self.valid_name(&name, false) {
            return Err(io::Error::other("Choose a unique playlist name in a writable collection"));
        }
        if !self.can_track_saved_restore() {
            self.create(name);
            return Ok(());
        }
        self.flush()?;
        let storage = self.storage.as_ref().unwrap();
        if Self::read_collection(&storage.paths, storage.collection.id)? != storage.collection
            || storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()?
        {
            return Err(io::Error::other("The collection changed or a playlist transfer needs to finish"));
        }
        let before = self.slots.iter().map(|slot| slot.id).collect();
        let slot = Slot::new(name.clone(), true);
        let id = slot.id;
        self.slots.push(slot);
        self.active = self.slots.len() - 1;
        self.dirty = true;
        if let Err(err) = self.flush() {
            self.writable = false;
            self.record_membership_edit();
            return Err(err);
        }
        self.record_collection_command(
            CollectionHistoryAction::Create {
                id,
                name,
                deletion: None,
                duplicate: None,
                playback_origin: None,
                autosave: true,
            },
            before,
        );
        Ok(())
    }

    /// Only an unchanged active duplicate can hand its live queue back to
    /// its exact original workspace. Position/current are not content edits.
    pub(crate) fn collection_duplicate_playback_origin(&self, redo: bool) -> Option<PlaylistId> {
        if redo || !self.writable {
            return None;
        }
        let CollectionHistoryAction::Create { id, duplicate: Some(copy), playback_origin: Some((source, ids)), .. } =
            &self.collection_history_undo.back()?.action
        else {
            return None;
        };
        if self.active_playlist_id() != Some(*id) || !self.snapshot().same_contents(copy) {
            return None;
        }
        let original = self.playlist_browse_snapshot(*source)?;
        if &original.ids != ids {
            return None;
        }
        let mut expected = copy.as_ref().clone();
        expected.ids = ids.clone();
        if !original.same_contents(&expected) || self.check_move_source(*source, None).is_err() {
            return None;
        }
        let storage = self.storage.as_ref()?;
        let slot = self.slots.get(self.playlist_index(*source)?)?;
        let disk = PlaylistStore::new(&storage.paths, storage.collection.id, *source).load().ok()?;
        if !slot.stored.as_ref()?.same_disk_version(&disk) {
            return None;
        }
        Some(*source)
    }

    /// Whether the next replay removes the active workspace. The player must
    /// protect its live playback and local history before executing it.
    pub(crate) fn collection_replay_removes_active(&self, redo: bool) -> bool {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        match history.back().map(|entry| &entry.action) {
            Some(CollectionHistoryAction::Create { id, .. }) => !redo && Some(*id) == self.active_playlist_id(),
            Some(CollectionHistoryAction::Delete { id, restore, .. }) => {
                redo != *restore && Some(*id) == self.active_playlist_id()
            }
            _ => false,
        }
    }

    /// A missing playlist may retain local history only while a collection
    /// command can bring that same identity back.
    pub(crate) fn collection_history_can_restore(&self, id: PlaylistId) -> bool {
        self.collection_history_undo.iter().any(|entry| entry.before.contains(&id) && !entry.after.contains(&id))
            || self.collection_history_redo.iter().any(|entry| entry.after.contains(&id) && !entry.before.contains(&id))
    }

    pub(crate) fn collection_history_is_reorder(&self, redo: bool) -> bool {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        history.back().is_some_and(|entry| matches!(&entry.action, CollectionHistoryAction::Reorder { .. }))
    }

    pub(crate) fn collection_deletion_boundary(&self, deletion: uuid::Uuid) -> super::HistoryBoundary {
        let sequence = self.collection_history_redo.iter().rev().find_map(|entry| match &entry.action {
            CollectionHistoryAction::Create { deletion: Some(id), .. }
            | CollectionHistoryAction::Delete { deletion: Some(id), restore: true, .. }
                if *id == deletion =>
            {
                Some(entry.sequence)
            }
            _ => None,
        });
        let undo_sequence = self.collection_history_undo.iter().rev().find_map(|entry| match &entry.action {
            CollectionHistoryAction::Delete { deletion: Some(id), restore: false, .. } if *id == deletion => {
                Some(entry.sequence)
            }
            _ => None,
        });
        let mut boundary = super::HistoryBoundary::lost_branch(sequence, true);
        boundary.merge(super::HistoryBoundary::lost_branch(undo_sequence, false));
        boundary
    }

    pub fn duplicate(&mut self, name: String, mut snapshot: Snapshot) -> bool {
        if !self.writable || !self.valid_name(&name, false) {
            return false;
        }
        snapshot.normalize();
        let mut slot = Slot::new(name, !self.temporary);
        snapshot.ids = snapshot.sources.iter().map(|_| PlaylistItemId::new()).collect();
        slot.saved = snapshot;
        self.slots.push(slot);
        self.active = self.slots.len() - 1;
        self.dirty = true;
        self.record_membership_edit();
        true
    }

    /// Duplicate the working snapshot without activating either playlist.
    pub(crate) fn duplicate_inactive(&mut self, source: PlaylistId, name: &str) -> io::Result<PlaylistId> {
        self.check_pending_history_edit()?;
        self.duplicate_workspace(source, name, false)
    }

    /// Duplicate the captured active working snapshot and publish its identity
    /// before the player transfers its live queue to the new workspace.
    pub(crate) fn duplicate_active_recorded(&mut self, name: String, snapshot: Snapshot) -> io::Result<PlaylistId> {
        self.check_pending_history_edit()?;
        if !self.can_track_saved_restore() {
            if !self.duplicate(name, snapshot) {
                return Err(io::Error::other("Could not duplicate playlist"));
            }
            self.flush()?;
            return Ok(self.slots[self.active].id);
        }
        let source = self.active_playlist_id().ok_or_else(|| io::Error::other("The active playlist is missing"))?;
        self.capture(snapshot, true, false);
        self.duplicate_workspace(source, &name, true)
    }

    fn duplicate_workspace(&mut self, source: PlaylistId, name: &str, activate: bool) -> io::Result<PlaylistId> {
        let index = self.playlist_index(source).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        let name = name.trim();
        if !self.writable || (index == self.active) != activate || !self.valid_name(name, false) {
            return Err(io::Error::other("Playlist is unavailable or the new name is already in use or empty"));
        }
        if !self.temporary {
            self.check_move_source(source, None)?;
        }
        self.flush()?;
        let storage = self.storage.as_mut().ok_or_else(|| io::Error::other("Collection storage is unavailable"))?;
        if !self.temporary && storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()? {
            return Err(io::Error::other("A playlist transfer needs to finish first"));
        }
        if Self::read_collection(&storage.paths, storage.collection.id)? != storage.collection {
            return Err(io::Error::other("The collection changed on disk; reopen it before duplicating"));
        }
        let before = self.slots.iter().map(|slot| slot.id).collect();
        let original = &self.slots[index];
        let disk = PlaylistStore::new(&storage.paths, storage.collection.id, source).load()?;
        if !original.stored.as_ref().is_some_and(|saved| saved.same_disk_version(&disk)) {
            return Err(io::Error::other("The playlist changed on disk; reopen it before duplicating"));
        }
        let mut slot = Slot::new(name.to_owned(), !self.temporary);
        let mut snapshot = original.snapshot().clone();
        snapshot.normalize();
        snapshot.ids = snapshot.sources.iter().map(|_| PlaylistItemId::new()).collect();
        let manifest = PlaylistManifest {
            version: super::collections::FORMAT_VERSION,
            id: slot.id,
            name: slot.name.clone(),
            autosave: slot.autosave,
            revision: 0,
            artwork: snapshot.artwork.clone(),
            thumbnail_quality: snapshot.thumbnail_quality,
            import_rules: snapshot.import_rules,
            entries: snapshot
                .sources
                .iter()
                .zip(&snapshot.ids)
                .enumerate()
                .map(|(i, (source, id))| PlaylistEntry {
                    id: *id,
                    source: source.clone(),
                    custom_title: snapshot.custom_titles.get(&i).cloned(),
                    thumbnail_selection: snapshot.thumbnail_selections.get(&i).copied(),
                })
                .collect(),
            current: snapshot.current.and_then(|i| snapshot.ids.get(i).copied()),
            position: snapshot.position,
        };
        let mut updated = storage.collection.clone();
        updated.playlist_order.push(slot.id);
        if activate {
            updated.active_playlist = Some(slot.id);
        }
        updated.validate().map_err(io::Error::other)?;
        let bytes = serde_json::to_vec_pretty(&updated)?;
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, slot.id);
        slot.stored = Some(store.create(manifest)?);
        if let Err(err) = write_atomic(&storage.paths.collection_manifest(updated.id), &bytes) {
            // Publication may have succeeded before an fsync error. Do not retry blindly.
            self.writable = false;
            return Err(err);
        }
        storage.collection = updated;
        slot.saved = snapshot;
        slot.dirty = false;
        let id = slot.id;
        let action = CollectionHistoryAction::Create {
            id,
            name: slot.name.clone(),
            deletion: None,
            duplicate: Some(Box::new(slot.saved.clone())),
            playback_origin: activate.then(|| (source, original.snapshot().ids.clone())),
            autosave: slot.autosave,
        };
        self.slots.push(slot);
        if activate {
            self.active = self.slots.len() - 1;
        }
        if self.can_track_saved_restore() {
            self.record_collection_command(action, before);
        } else {
            self.record_membership_edit();
        }
        Ok(id)
    }

    /// Append independent copies to an inactive playlist without changing the
    /// active workspace or committing unrelated unsaved destination edits.
    pub fn copy_items(&mut self, target: usize, source: &Snapshot, indices: &[usize]) -> io::Result<usize> {
        if !self.writable || target == self.active || target >= self.slots.len() {
            return Err(io::Error::other("Destination playlist is not writable"));
        }
        if indices.is_empty() || indices.iter().any(|&i| i >= source.sources.len()) {
            return Err(io::Error::other("Invalid playlist selection"));
        }
        let slot = &self.slots[target];
        if slot.snapshot().sources != slot.saved.sources
            || slot.snapshot().ids != slot.saved.ids
            || slot.snapshot().custom_titles != slot.saved.custom_titles
            || slot.snapshot().thumbnail_selections != slot.saved.thumbnail_selections
            || slot.snapshot().artwork != slot.saved.artwork
            || slot.snapshot().thumbnail_quality != slot.saved.thumbnail_quality
            || slot.snapshot().import_rules != slot.saved.import_rules
        {
            return Err(io::Error::other("Save destination playlist edits before copying"));
        }
        // Finish earlier writes before changing the destination.
        self.flush()?;
        let slot = &mut self.slots[target];
        let copies: Vec<_> = indices
            .iter()
            .map(|&i| PlaylistEntry {
                id: PlaylistItemId::new(),
                source: source.sources[i].clone(),
                custom_title: source.custom_titles.get(&i).cloned(),
                thumbnail_selection: source.thumbnail_selections.get(&i).copied(),
            })
            .collect();
        fn append(snapshot: &mut Snapshot, entries: &[PlaylistEntry]) {
            for entry in entries {
                let index = snapshot.sources.len();
                snapshot.sources.push(entry.source.clone());
                snapshot.ids.push(entry.id);
                if let Some(title) = &entry.custom_title {
                    snapshot.custom_titles.insert(index, title.clone());
                }
                if let Some(selection) = entry.thumbnail_selection {
                    snapshot.thumbnail_selections.insert(index, selection);
                }
            }
        }
        append(&mut slot.saved, &copies);
        if let Some(draft) = &mut slot.draft {
            append(draft, &copies);
        }
        slot.dirty = true;
        self.dirty = true;
        self.flush()?;
        Ok(copies.len())
    }

    pub(crate) fn check_title_edit(&self, id: PlaylistItemId) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::other("This playlist is read-only"));
        }
        if self.temporary {
            return Ok(());
        }
        self.check_move_source(self.slots[self.active].id, Some(&[id]))
    }

    fn check_move_source(&self, playlist: PlaylistId, selected: Option<&[PlaylistItemId]>) -> io::Result<()> {
        let Some(storage) = &self.storage else { return Err(io::Error::other("The source collection is unavailable")) };
        use super::collections::transfer;
        if transfer::requests(&storage.paths, storage.collection.id, false)?
            .iter()
            .any(|request| request.snapshot.id == playlist)
        {
            return Err(io::Error::other("A move from this playlist is already waiting to finish"));
        }
        if transfer::unfinished_import(&storage.paths, storage.collection.id, playlist, selected)? {
            return Err(io::Error::other("These items were received in a previous move that has not finished yet"));
        }
        Ok(())
    }

    pub fn move_items(&mut self, target: usize, source: &Snapshot, indices: &[usize]) -> io::Result<usize> {
        if !self.writable || target == self.active || target >= self.slots.len() || indices.is_empty() {
            return Err(io::Error::other("Invalid move destination or selection"));
        }
        let same_contents = |a: &Snapshot, b: &Snapshot| a.same_contents(b);
        if !same_contents(source, &self.slots[self.active].saved)
            || !same_contents(self.slots[target].snapshot(), &self.slots[target].saved)
        {
            return Err(io::Error::other("Save both playlist edits before moving"));
        }
        if indices.iter().any(|&i| i >= source.ids.len()) || indices.windows(2).any(|w| w[0] >= w[1]) {
            return Err(io::Error::other("The selected items have changed; select them again"));
        }
        let selected: Vec<_> = indices.iter().map(|&i| source.ids[i]).collect();
        self.check_move_source(self.slots[self.active].id, Some(&selected))?;
        self.flush()?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let src =
            self.slots[self.active].stored.as_ref().ok_or_else(|| io::Error::other("Save source playlist first"))?;
        let dst =
            self.slots[target].stored.as_ref().ok_or_else(|| io::Error::other("Save destination playlist first"))?;
        let mut src_next = src.manifest.clone();
        let mut dst_next = dst.manifest.clone();
        let moved: std::collections::HashSet<_> = indices.iter().map(|&i| source.ids[i]).collect();
        if dst_next.entries.iter().any(|entry| moved.contains(&entry.id)) {
            return Err(io::Error::other("Destination already contains a moved item ID"));
        }
        dst_next.entries.extend(src_next.entries.iter().filter(|entry| moved.contains(&entry.id)).cloned());
        src_next.entries.retain(|entry| !moved.contains(&entry.id));
        src_next.current = source.current.and_then(|i| source.ids.get(i).copied()).filter(|id| !moved.contains(id));
        src_next.position = src_next.current.and(source.position);
        let result = move_items_transaction(&storage.paths, storage.collection.id, dst, src, dst_next, src_next);
        if let Err(err) = result {
            // Do not allow stale in-memory snapshots to overwrite a committed intent.
            self.writable = false;
            return Err(io::Error::other(format!("{err}; reopen collection before further writes")));
        }
        for index in [self.active, target] {
            let slot = &mut self.slots[index];
            let loaded = match PlaylistStore::new(&storage.paths, storage.collection.id, slot.id).load() {
                Ok(loaded) => loaded,
                Err(err) => {
                    self.writable = false;
                    return Err(err);
                }
            };
            let m = &loaded.manifest;
            slot.saved = Snapshot {
                sources: m.entries.iter().map(|e| e.source.clone()).collect(),
                ids: m.entries.iter().map(|e| e.id).collect(),
                custom_titles: m
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, e)| e.custom_title.clone().map(|t| (i, t)))
                    .collect(),
                thumbnail_selections: m
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, entry)| entry.thumbnail_selection.map(|selection| (i, selection)))
                    .collect(),
                current: m.current.and_then(|id| m.entries.iter().position(|e| e.id == id)),
                artwork: m.artwork.clone(),
                thumbnail_quality: m.thumbnail_quality,
                import_rules: m.import_rules,
                position: m.position,
            };
            slot.draft = None;
            slot.draft_deleted.clear();
            slot.stored = Some(loaded);
        }
        Ok(indices.len())
    }

    #[cfg(test)]
    pub(crate) fn move_playlist_with_result(
        &mut self,
        target: &mut Self,
        snapshot: &Snapshot,
    ) -> io::Result<PlaylistMoveResult> {
        self.move_playlist_at(self.active, target, snapshot, None, false)
    }

    #[cfg(test)]
    pub(crate) fn move_inactive_playlist_with_result(
        &mut self,
        id: PlaylistId,
        target: &mut Self,
    ) -> io::Result<PlaylistMoveResult> {
        let index = self.inactive_move_index(id)?;
        let snapshot = self.slots[index].snapshot().clone();
        self.move_playlist_at(index, target, &snapshot, None, false)
    }

    pub(crate) fn move_playlist_recorded(
        &mut self,
        target: &mut Self,
        snapshot: &Snapshot,
    ) -> io::Result<PlaylistMoveResult> {
        self.move_playlist_recorded_at(self.active, target, snapshot)
    }

    pub(crate) fn move_inactive_playlist_recorded(
        &mut self,
        id: PlaylistId,
        target: &mut Self,
    ) -> io::Result<PlaylistMoveResult> {
        let index = self.inactive_move_index(id)?;
        let snapshot = self.slots[index].snapshot().clone();
        self.move_playlist_recorded_at(index, target, &snapshot)
    }

    fn move_playlist_recorded_at(
        &mut self,
        index: usize,
        target: &mut Self,
        snapshot: &Snapshot,
    ) -> io::Result<PlaylistMoveResult> {
        let before = self.slots.iter().map(|slot| slot.id).collect();
        let receipt = self.move_playlist_at(index, target, snapshot, None, true)?;
        target.record_membership_edit();
        self.record_collection_command(
            CollectionHistoryAction::RemoteMove { receipt: Box::new(receipt.clone()) },
            before,
        );
        Ok(receipt)
    }

    pub(crate) fn collection_history_is_remote_move(&self, redo: bool) -> bool {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        history.back().is_some_and(|entry| {
            matches!(
                &entry.action,
                CollectionHistoryAction::RemoteMove { .. } | CollectionHistoryAction::QueuedMove { .. }
            )
        })
    }

    /// True means that both collection owners must finish the inverse move
    /// before the reserved history command can move between branches.
    pub(crate) fn replay_whole_move(&mut self, redo: bool, live: &Snapshot, playback_idle: bool) -> io::Result<bool> {
        self.replay_whole_move_with_live(&config_dir(), redo, Some(live), playback_idle)
    }

    #[cfg(test)]
    fn replay_whole_move_at(&mut self, config: &Path, redo: bool) -> io::Result<bool> {
        self.replay_whole_move_with_live(config, redo, None, false)
    }

    fn replay_whole_move_with_live(
        &mut self,
        config: &Path,
        redo: bool,
        live: Option<&Snapshot>,
        playback_idle: bool,
    ) -> io::Result<bool> {
        use super::collections::{
            replay::{ReplayKind, ReplayRequest},
            transfer::MoveRequest,
        };
        let busy = match self.replay_direct_remote_move_with_live(config, redo, live, playback_idle) {
            Ok(()) => return Ok(false),
            Err(err) if err.get_ref().and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>()).is_some() => err,
            Err(err) => return Err(err),
        };
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let Some(entry) = history.back() else { return Err(busy) };
        let CollectionHistoryAction::RemoteMove { receipt } = &entry.action else { return Err(busy) };
        let receipt = (**receipt).clone();
        let local = self.collection_id().ok_or_else(|| io::Error::other("Missing source collection"))?;
        let other = if redo { receipt.source } else { receipt.destination };
        if !busy
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>())
            .is_some_and(|err| err.id == other)
        {
            return Err(busy);
        }
        let paths = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?.paths.clone();
        let order = if redo { Self::read_collection(&paths, other)?.playlist_order } else { entry.after.clone() };
        let ticket = self.begin_remote_history_replay(redo)?;
        if redo {
            // This instance is the owner of the moved playlist. Persist the
            // inverse MoveRequest here; normal outgoing processing publishes
            // the same attempt if initial publication fails.
            let request = match self.plan_reverse_playlist_move(&receipt, order, ticket.attempt, live, playback_idle) {
                Ok(request) => request,
                Err(err) => {
                    self.finish_remote_history_replay(ticket, false);
                    return Err(err);
                }
            };
            if let Err(err) = self.stage_reverse_playlist_move(&request) {
                // A failed sync can occur after writing the source intent.
                // Release history only when absence is actually established.
                if matches!(MoveRequest::source_request(&paths, local, ticket.attempt), Ok(None)) {
                    self.finish_remote_history_replay(ticket, false);
                    return Err(err);
                }
                log::warn!("Could not verify staged playlist move {}: {err}", ticket.attempt);
            } else if let Err(err) = request.publish(&paths) {
                log::warn!("Could not publish playlist move {}: {err}", ticket.attempt);
            }
        } else {
            // Undo is initiated by the original source, not the current owner.
            // Ask the other instance to stage the inverse move itself.
            let request = serde_json::to_vec(&(&receipt, &order)).map_err(io::Error::from).and_then(|payload| {
                ReplayRequest::new(
                    ticket.attempt,
                    ticket.sequence,
                    false,
                    local,
                    ticket.destination,
                    ticket.playlist,
                    ReplayKind::PlaylistMove,
                    payload,
                )
            });
            match request {
                Ok(request) => {
                    self.pending_copy_publication = Some(request);
                    if let Err(err) = self.retry_copy_publication() {
                        log::warn!("Could not submit remote playlist move history; retrying: {err}");
                    }
                }
                Err(err) => {
                    self.finish_remote_history_replay(ticket, false);
                    return Err(err);
                }
            }
        }
        self.retry_transfers(true);
        Ok(true)
    }

    #[cfg(test)]
    fn replay_direct_remote_move_at(&mut self, config: &Path, redo: bool) -> io::Result<()> {
        self.replay_direct_remote_move_with_live(config, redo, None, false)
    }

    fn replay_direct_remote_move_with_live(
        &mut self,
        config: &Path,
        redo: bool,
        live: Option<&Snapshot>,
        playback_idle: bool,
    ) -> io::Result<()> {
        if !self.writable || self.pending_remote_history.is_some() {
            return Err(io::Error::other("The collection is not available for Undo or Redo"));
        }
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back().ok_or_else(|| io::Error::other("No collection history is available"))?;
        if matches!(&entry.action, CollectionHistoryAction::QueuedMove { .. }) {
            return self.replay_queued_move(redo);
        }
        let CollectionHistoryAction::RemoteMove { receipt } = &entry.action else {
            return Err(io::Error::other("Move history is unavailable"));
        };
        let receipt = (**receipt).clone();
        let expected = if redo { &entry.before } else { &entry.after };
        if !self.slots.iter().map(|slot| slot.id).eq(expected.iter().copied()) {
            return Err(io::Error::other("The collection membership or order has changed"));
        }
        let (local, remote) =
            if redo { (receipt.destination, receipt.source) } else { (receipt.source, receipt.destination) };
        if self.collection_id() != Some(local) || local == remote {
            return Err(io::Error::other("The move no longer matches these collections"));
        }
        // Opening a different collection acquires its exclusive writer lock.
        let mut target = Self::open_selected(config, Some(remote), false)?;
        let owner = if redo { &*self } else { &target };
        if owner.playlist_index(receipt.after.id) != Some(receipt.destination_index) {
            return Err(io::Error::other("The moved playlist position has changed"));
        }
        let reversed = if redo {
            self.reverse_playlist_move_inner(&mut target, &receipt, true, live, playback_idle)?
        } else {
            target.reverse_playlist_move_inner(self, &receipt, true, None, true)?
        };
        // Only a confirmed successful move changes the branch or receipt.
        let (from, to) = if redo {
            (&mut self.collection_history_redo, &mut self.collection_history_undo)
        } else {
            (&mut self.collection_history_undo, &mut self.collection_history_redo)
        };
        let mut command = from.pop_back().expect("Move history head was checked");
        command.action = CollectionHistoryAction::RemoteMove { receipt: Box::new(reversed) };
        to.push_back(command);
        Ok(())
    }

    pub(crate) fn queue_item_move_recorded(
        &mut self,
        destination: CollectionId,
        playlist: PlaylistId,
        snapshot: &Snapshot,
        indices: &[usize],
    ) -> io::Result<()> {
        self.check_pending_history_edit()?;
        use super::collections::transfer::MoveTarget;
        let before = self.slots.iter().map(|slot| slot.id).collect();
        let request =
            self.queue_move_at(self.active, destination, MoveTarget::Playlist(playlist), snapshot, indices)?;
        self.record_collection_command(
            CollectionHistoryAction::RemoteItemMove { request: serde_json::to_vec(&request)?, compensated: false },
            before,
        );
        Ok(())
    }

    pub(crate) fn collection_history_is_remote_item_move(&self, redo: bool) -> bool {
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        history.back().is_some_and(|entry| matches!(&entry.action, CollectionHistoryAction::RemoteItemMove { .. }))
    }

    pub(crate) fn replay_remote_item_move(&mut self, redo: bool, live: &Snapshot) -> io::Result<bool> {
        self.replay_item_move_at(&config_dir(), redo, Some(live))
    }

    fn replay_item_move_at(&mut self, config: &Path, redo: bool, live: Option<&Snapshot>) -> io::Result<bool> {
        use super::collections::{
            replay::{ReplayKind, ReplayRequest},
            transfer::{MoveRequest, MoveTarget},
        };
        let busy = match self.replay_remote_item_move_with_live(config, redo, live) {
            Ok(()) => return Ok(false),
            Err(err) if err.get_ref().and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>()).is_some() => err,
            Err(err) => return Err(err),
        };
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back().ok_or_else(|| io::Error::other("Missing item move history"))?;
        let CollectionHistoryAction::RemoteItemMove { request, compensated } = &entry.action else { return Err(busy) };
        if redo && !*compensated {
            return Err(busy);
        }
        let previous: MoveRequest = serde_json::from_slice(request)?;
        let MoveTarget::Playlist(target) = previous.target else { return Err(busy) };
        let local = self.collection_id().ok_or_else(|| io::Error::other("Missing collection"))?;
        let remote = if redo { previous.source } else { previous.destination };
        let receiving_playlist = previous.snapshot.id;
        if !busy
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>())
            .is_some_and(|err| err.id == remote)
        {
            return Err(busy);
        }
        let paths = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?.paths.clone();
        let manifest = if redo {
            if !Self::read_collection(&paths, remote)?.playlist_order.contains(&receiving_playlist) {
                return Err(io::Error::other("The destination playlist no longer exists"));
            }
            let loaded = PlaylistStore::new(&paths, remote, receiving_playlist).load()?;
            if loaded.externally_edited {
                return Err(io::Error::other("The destination playlist has changed"));
            }
            loaded.manifest
        } else {
            let index = self.check_saved_transfer_playlist_with_live(local, previous.snapshot.id, live)?;
            self.slots[index]
                .stored
                .as_ref()
                .ok_or_else(|| io::Error::other("Missing saved playlist"))?
                .manifest
                .clone()
        };
        let ticket = self.begin_remote_history_replay_with_live(redo, live)?;
        if redo {
            let plan = match self.plan_reverse_item_move(&previous, &manifest, ticket.attempt, live) {
                Ok(plan) => plan,
                Err(err) => {
                    self.finish_remote_history_replay(ticket, false);
                    return Err(err);
                }
            };
            if let Err(err) = self.stage_reverse_playlist_move(&plan) {
                if matches!(MoveRequest::source_request(&paths, local, ticket.attempt), Ok(None)) {
                    self.finish_remote_history_replay(ticket, false);
                    return Err(err);
                }
                log::warn!("Could not verify staged item move {}: {err}", ticket.attempt);
            } else if let Err(err) = plan.publish(&paths) {
                log::warn!("Could not publish item move {}: {err}", ticket.attempt);
            }
        } else {
            let request = serde_json::to_vec(&(&previous, &manifest)).map_err(io::Error::from).and_then(|payload| {
                ReplayRequest::new(
                    ticket.attempt,
                    ticket.sequence,
                    false,
                    local,
                    ticket.destination,
                    target,
                    ReplayKind::ItemMove,
                    payload,
                )
            });
            match request {
                Ok(request) => {
                    self.pending_copy_publication = Some(request);
                    if let Err(err) = self.retry_copy_publication() {
                        log::warn!("Could not submit remote item move; retrying: {err}");
                    }
                }
                Err(err) => {
                    self.finish_remote_history_replay(ticket, false);
                    return Err(err);
                }
            }
        }
        self.retry_transfers(true);
        Ok(true)
    }

    #[cfg(test)]
    fn replay_remote_item_move_at(&mut self, config: &Path, redo: bool) -> io::Result<()> {
        self.replay_remote_item_move_with_live(config, redo, None)
    }

    fn replay_remote_item_move_with_live(
        &mut self,
        config: &Path,
        redo: bool,
        live: Option<&Snapshot>,
    ) -> io::Result<()> {
        use super::collections::transfer::{MoveRequest, MoveState, MoveTarget};
        if !self.writable || self.pending_remote_history.is_some() {
            return Err(io::Error::other("The collection is not available for Undo or Redo"));
        }
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back().ok_or_else(|| io::Error::other("No item move history is available"))?;
        let CollectionHistoryAction::RemoteItemMove { request, compensated } = &entry.action else {
            return Err(io::Error::other("No item move history is available"));
        };
        let mut compensated = *compensated;
        let mut request: MoveRequest = serde_json::from_slice(request)?;
        let MoveTarget::Playlist(playlist) = request.target else {
            return Err(io::Error::other("Expected an item move"));
        };
        let expected = if redo { &entry.before } else { &entry.after };
        let (local, remote) = if compensated && redo {
            (request.destination, request.source)
        } else {
            (request.source, request.destination)
        };
        if self.collection_id() != Some(local)
            || local == remote
            || !self.slots.iter().map(|slot| slot.id).eq(expected.iter().copied())
        {
            return Err(io::Error::other("The collection membership or order has changed"));
        }
        if compensated {
            let mut other = Self::open_selected(config, Some(remote), false)?;
            let closed = other.snapshot().clone();
            let (_, inverse) = if redo {
                other.reverse_item_move_with_live(self, &request, Some(&closed), live, true)?
            } else {
                self.reverse_item_move_with_live(&mut other, &request, live, Some(&closed), false)?
            };
            request = inverse;
        } else {
            let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
            let state = request.state(&storage.paths)?;
            if redo {
                if state != MoveState::Cancelled {
                    return Err(io::Error::other("The previous move has not been cancelled"));
                }
                let index = self.check_saved_transfer_playlist(local, request.snapshot.id)?;
                let slot = &self.slots[index];
                if !slot.saved.same_contents(&Snapshot::from_manifest(&request.snapshot)) {
                    return Err(io::Error::other("The source playlist has changed"));
                }
                let snapshot = slot.saved.clone();
                let indices: Vec<_> = snapshot
                    .ids
                    .iter()
                    .enumerate()
                    .filter_map(|(i, id)| request.selected.contains(id).then_some(i))
                    .collect();
                if indices.len() != request.selected.len() {
                    return Err(io::Error::other("The selected items have changed"));
                }
                request = self.queue_move_at(index, remote, MoveTarget::Playlist(playlist), &snapshot, &indices)?;
            } else if state == MoveState::Completed {
                let mut other = Self::open_selected(config, Some(remote), false)?;
                request.completed_item_move_result(&self.storage.as_ref().unwrap().paths)?;
                let closed = other.snapshot().clone();
                let (_, inverse) =
                    self.reverse_item_move_with_live(&mut other, &request, live, Some(&closed), false)?;
                request = inverse;
                compensated = true;
            } else if state != MoveState::Cancelled {
                // Acquire the destination writer lock without importing the request.
                let lock = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(storage.paths.collection_dir(remote).join("collection.lock"))?;
                match lock.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Destination collection is open in another window",
                        ));
                    }
                    Err(std::fs::TryLockError::Error(err)) => return Err(err),
                }
                if !request.request_cancel(&storage.paths)?
                    || !request.reject(&storage.paths)?
                    || request.state(&storage.paths)? != MoveState::Cancelled
                {
                    return Err(io::Error::other("The move has already started or cancellation is not confirmed"));
                }
            }
        }
        let bytes = serde_json::to_vec(&request)?;
        let (from, to) = if redo {
            (&mut self.collection_history_redo, &mut self.collection_history_undo)
        } else {
            (&mut self.collection_history_undo, &mut self.collection_history_redo)
        };
        let mut command = from.pop_back().expect("Item move history head was checked");
        command.action = CollectionHistoryAction::RemoteItemMove { request: bytes, compensated };
        to.push_back(command);
        Ok(())
    }

    /// Record a whole-playlist request only after publication succeeds.
    pub(crate) fn queue_playlist_move_recorded(
        &mut self,
        id: PlaylistId,
        destination: CollectionId,
        snapshot: &Snapshot,
    ) -> io::Result<()> {
        self.check_pending_history_edit()?;
        use super::collections::transfer::MoveTarget;
        let index = self.playlist_index(id).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
        if index != self.active {
            self.inactive_move_index(id)?;
        }
        let before = self.slots.iter().map(|slot| slot.id).collect();
        let request = self.queue_move_at(index, destination, MoveTarget::Collection, snapshot, &[])?;
        let bytes = serde_json::to_vec(&request)?;
        self.record_collection_command(
            CollectionHistoryAction::QueuedMove { name: request.snapshot.name.clone(), request: bytes },
            before,
        );
        Ok(())
    }

    fn replay_queued_move(&mut self, redo: bool) -> io::Result<()> {
        use super::collections::transfer::{MoveRequest, MoveState, MoveTarget};
        let history = if redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back().ok_or_else(|| io::Error::other("No move history is available"))?;
        let CollectionHistoryAction::QueuedMove { request, .. } = &entry.action else {
            return Err(io::Error::other("No queued move history is available"));
        };
        let mut request: MoveRequest = serde_json::from_slice(request)?;
        let expected = if redo { &entry.before } else { &entry.after };
        if !self.slots.iter().map(|slot| slot.id).eq(expected.iter().copied())
            || self.collection_id() != Some(request.source)
            || request.target != MoveTarget::Collection
        {
            return Err(io::Error::other("The collection or playlist order has changed"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("The source collection is unavailable"))?;
        if redo {
            if request.state(&storage.paths)? != MoveState::Cancelled {
                return Err(io::Error::other("The previous move has not been cancelled"));
            }
            // Until the live workspace is wired to replay, never capture a stale active snapshot.
            let index = self.inactive_move_index(request.snapshot.id)?;
            let slot = &self.slots[index];
            if slot.name != request.snapshot.name
                || slot.autosave != request.snapshot.autosave
                || !slot.snapshot().same_contents(&Snapshot::from_manifest(&request.snapshot))
            {
                return Err(io::Error::other("The source playlist has changed"));
            }
            let snapshot = slot.snapshot().clone();
            request = self.queue_move_at(index, request.destination, MoveTarget::Collection, &snapshot, &[])?;
        } else {
            if request.state(&storage.paths)? != MoveState::Cancelled {
                // Do not open the destination: opening it can process the move first.
                let lock = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(storage.paths.collection_dir(request.destination).join("collection.lock"))?;
                match lock.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Destination collection is open in another window",
                        ));
                    }
                    Err(std::fs::TryLockError::Error(err)) => return Err(err),
                }
                if !request.request_cancel(&storage.paths)?
                    || !request.reject(&storage.paths)?
                    || request.state(&storage.paths)? != MoveState::Cancelled
                {
                    return Err(io::Error::other("The move has already started or cancellation is not confirmed"));
                }
            }
        }
        let bytes = serde_json::to_vec(&request)?;
        let (from, to) = if redo {
            (&mut self.collection_history_redo, &mut self.collection_history_undo)
        } else {
            (&mut self.collection_history_undo, &mut self.collection_history_redo)
        };
        let mut command = from.pop_back().expect("Queued move history head was checked");
        command.action = CollectionHistoryAction::QueuedMove { name: request.snapshot.name.clone(), request: bytes };
        to.push_back(command);
        Ok(())
    }

    fn inactive_move_index(&self, id: PlaylistId) -> io::Result<usize> {
        let index = self.playlist_index(id).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
        if index == self.active || !self.writable || self.temporary || self.slots.len() < 2 {
            return Err(io::Error::other("The playlist is active, read-only or cannot be moved"));
        }
        if self.slots[index].snapshot() != &self.slots[index].saved {
            return Err(io::Error::other("Save the playlist before moving"));
        }
        Ok(index)
    }

    /// Reverse a completed move using the same durable two-collection protocol.
    /// The returned receipt can itself be reversed for Redo.
    #[allow(dead_code)] // Unrecorded storage replay (also used in tests).
    pub(crate) fn reverse_playlist_move(
        &mut self,
        target: &mut Self,
        receipt: &PlaylistMoveResult,
    ) -> io::Result<PlaylistMoveResult> {
        self.reverse_playlist_move_inner(target, receipt, false, None, false)
    }

    /// Validate and build an inverse move before persisting its intent.
    /// Only the owner of the moved playlist can stage it.
    fn plan_reverse_playlist_move(
        &self,
        receipt: &PlaylistMoveResult,
        expected_order: Vec<PlaylistId>,
        attempt: uuid::Uuid,
        live: Option<&Snapshot>,
        playback_idle: bool,
    ) -> io::Result<super::collections::transfer::MoveRequest> {
        use super::collections::transfer::{MoveRequest, MoveTarget};
        if !self.writable
            || self.temporary
            || self.collection_id() != Some(receipt.destination)
            || receipt.source == receipt.destination
            || receipt.before.id != receipt.after.id
            || self.slots.len() < 2
        {
            return Err(io::Error::other("The moved playlist is unavailable"));
        }
        let index = self
            .playlist_index(receipt.after.id)
            .ok_or_else(|| io::Error::other("The moved playlist no longer exists"))?;
        let slot = &self.slots[index];
        let allow_active = playback_idle
            && live
                .is_some_and(|snapshot| snapshot.same_contents(slot.snapshot()) && snapshot.same_contents(&slot.saved));
        if index == self.active && !allow_active {
            return Err(io::Error::other(format!(
                "Could not move playlist '{}' - stop playback and save any changes first",
                slot.name
            )));
        }
        if index != receipt.destination_index
            || slot.dirty
            || !slot.draft_deleted.is_empty()
            || slot.name != receipt.after.name
            || slot.autosave != receipt.after.autosave
            || !slot.saved.same_contents(&Snapshot::from_manifest(&receipt.after))
            || !slot.snapshot().same_contents(&slot.saved)
        {
            return Err(io::Error::other("The moved playlist is active or has been modified"));
        }
        self.check_move_source(receipt.after.id, None)?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing source storage"))?;
        let destination = Self::read_collection(&storage.paths, receipt.source)?;
        if destination.playlist_order != expected_order {
            return Err(io::Error::other("The destination playlist order has changed"));
        }
        let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Missing saved playlist"))?;
        let mut request = MoveRequest::new(
            receipt.destination,
            receipt.source,
            MoveTarget::Collection,
            loaded.manifest.clone(),
            Vec::new(),
        )?
        .with_placement(receipt.before.name.clone(), receipt.source_index, expected_order)?;
        request.id = attempt;
        if self.has_pending_remote_history() && !self.is_reserved_whole_move(&request) {
            return Err(io::Error::other("Another Undo or Redo is already pending"));
        }
        Ok(request)
    }

    fn stage_reverse_playlist_move(&self, request: &super::collections::transfer::MoveRequest) -> io::Result<()> {
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing source storage"))?;
        if self.collection_id() != Some(request.source) {
            return Err(io::Error::other("Wrong source collection for inverse move"));
        }
        let loaded = self
            .slots
            .iter()
            .find(|slot| slot.id == request.snapshot.id)
            .and_then(|slot| slot.stored.as_ref())
            .ok_or_else(|| io::Error::other("Missing saved playlist"))?;
        request.stage(&storage.paths, loaded)
    }

    #[cfg(test)]
    fn prepare_reverse_playlist_move(
        &mut self,
        receipt: &PlaylistMoveResult,
        expected_order: Vec<PlaylistId>,
        attempt: uuid::Uuid,
    ) -> io::Result<super::collections::transfer::MoveRequest> {
        let request = self.plan_reverse_playlist_move(receipt, expected_order, attempt, None, false)?;
        self.stage_reverse_playlist_move(&request)?;
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing source storage"))?;
        request.publish(&storage.paths)?;
        Ok(request)
    }

    fn reverse_move_matches_history(
        receipt: &PlaylistMoveResult,
        request: &super::collections::transfer::MoveRequest,
        expected_order: Option<&[PlaylistId]>,
    ) -> bool {
        use super::collections::transfer::MoveTarget;
        request.source == receipt.destination
            && request.destination == receipt.source
            && request.target == MoveTarget::Collection
            && request.snapshot.id == receipt.after.id
            && request.snapshot.name == receipt.after.name
            && request.snapshot.autosave == receipt.after.autosave
            && request.matches_history_placement(&receipt.before.name, receipt.source_index, expected_order)
            && Snapshot::from_manifest(&request.snapshot).same_contents(&Snapshot::from_manifest(&receipt.after))
    }

    fn confirmed_reverse_playlist_move(
        paths: &CollectionPaths,
        receipt: &PlaylistMoveResult,
        request: &super::collections::transfer::MoveRequest,
    ) -> io::Result<Option<PlaylistMoveResult>> {
        use super::collections::transfer::MoveState;
        if !Self::reverse_move_matches_history(receipt, request, None) {
            return Err(io::Error::other("Reverse move does not match history"));
        }
        if request.state(paths)? != MoveState::Completed {
            return Ok(None);
        }
        let result =
            request.whole_move_result(paths)?.ok_or_else(|| io::Error::other("Missing reverse move result"))?;
        if result.destination_index != receipt.source_index {
            return Err(io::Error::other("Reverse move position does not match history"));
        }
        Ok(Some(PlaylistMoveResult {
            transaction: request.id,
            source: request.source,
            destination: request.destination,
            source_index: receipt.destination_index,
            destination_index: result.destination_index,
            before: request.snapshot.clone(),
            after: result.manifest,
        }))
    }

    fn confirm_reserved_whole_move(&mut self, request: &super::collections::transfer::MoveRequest) -> io::Result<bool> {
        if !self.is_reserved_whole_move(request) {
            return Ok(false);
        }
        let ticket = self.pending_remote_history.expect("Reserved move was checked");
        let history = if ticket.redo { &self.collection_history_redo } else { &self.collection_history_undo };
        let entry = history.back().expect("Reserved history head was checked");
        let CollectionHistoryAction::RemoteMove { receipt } = &entry.action else { unreachable!() };
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let Some(reversed) = Self::confirmed_reverse_playlist_move(&storage.paths, receipt, request)? else {
            return Ok(false);
        };
        let expected = if ticket.redo { &entry.after } else { &entry.before };
        if !self.slots.iter().map(|slot| slot.id).eq(expected.iter().copied()) {
            return Err(io::Error::other("The completed move does not match collection history"));
        }
        let history = if ticket.redo { &mut self.collection_history_redo } else { &mut self.collection_history_undo };
        history.back_mut().expect("Reserved history head was checked").action =
            CollectionHistoryAction::RemoteMove { receipt: Box::new(reversed) };
        Ok(self.finish_remote_history_replay(ticket, true))
    }

    /// The history initiator requests an inverse move from the current owner.
    /// The durable MoveRequest, not the replay claim, is the authority for
    /// actual writes. Repeated dispatch resumes exactly the same attempt.
    fn dispatch_item_move_replay(
        &mut self,
        request: &super::collections::replay::ReplayRequest,
        live: Option<&Snapshot>,
    ) -> io::Result<bool> {
        use super::collections::{
            replay::{ReplayKind, ReplayOutcome},
            transfer::{MoveRequest, MoveState, MoveTarget},
        };
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let paths = storage.paths.clone();
        let owner = storage.collection.id;
        let (previous, manifest): (MoveRequest, PlaylistManifest) = serde_json::from_slice(&request.payload)?;
        if request.kind != ReplayKind::ItemMove
            || request.redo
            || request.destination != owner
            || previous.source != request.source
            || previous.destination != owner
            || previous.target != MoveTarget::Playlist(request.playlist)
            || previous.snapshot.id != manifest.id
        {
            return Err(io::Error::other("Invalid inverse item move request"));
        }
        // Validate both sides of the replay intent, even on a retry.
        let started = request.execution_started(&paths)?;
        if request.destination_outcome(&paths)?.is_some() {
            return Ok(false);
        }
        let mut staged = MoveRequest::source_request(&paths, owner, request.attempt)?;
        if staged.is_none() {
            // Without a durable move intent, no import or source deletion can
            // have happened. It is safe to reject or rebuild a claim interrupted
            // before staging. Never rebuild a request that has been staged.
            if self.has_pending_remote_history() || self.has_deferred_restore_undo() {
                request.finish(
                    &paths,
                    ReplayOutcome::Rejected(format!(
                        "Collection '{}' is waiting for another Undo or Redo to finish",
                        self.collection_label
                    )),
                )?;
                return Ok(false);
            }
            if self.dirty {
                return Ok(true);
            }
            if super::collections::transfer::requests(&paths, owner, false)?
                .iter()
                .any(|r| r.has_history_placement() || r.has_item_history_placement())
            {
                request.finish(
                    &paths,
                    ReplayOutcome::Rejected(format!(
                        "Collection '{}' is already finishing another item move",
                        self.collection_label
                    )),
                )?;
                return Ok(false);
            }
            let plan = match self.plan_reverse_item_move(&previous, &manifest, request.attempt, live) {
                Ok(plan) => plan,
                Err(err) => {
                    request.finish(&paths, ReplayOutcome::Rejected(err.to_string()))?;
                    return Ok(false);
                }
            };
            if !started && !request.claim_execution(&paths)? {
                return Ok(true);
            }
            match self.stage_reverse_playlist_move(&plan) {
                Ok(()) => staged = Some(plan),
                Err(err) => match MoveRequest::source_request(&paths, owner, request.attempt)? {
                    Some(actual) if actual == plan => staged = Some(actual),
                    Some(_) => return Err(io::Error::other("Inverse move intent changed")),
                    None => {
                        request.finish(&paths, ReplayOutcome::Rejected(err.to_string()))?;
                        return Ok(false);
                    }
                },
            }
        }
        let move_request = staged.expect("Inverse move intent was read or staged");
        if move_request.id != request.attempt
            || !move_request.matches_item_history_reversal(&previous)
            || !move_request.matches_item_history_destination(&manifest, false)
        {
            return Err(io::Error::other("Inverse move does not match the replay request"));
        }
        match move_request.state(&paths)? {
            MoveState::Completed => {
                move_request.completed_item_move_result(&paths)?;
                request.finish(&paths, ReplayOutcome::Committed(serde_json::to_vec(&move_request)?))?;
                Ok(false)
            }
            MoveState::Cancelled => {
                request.finish(
                    &paths,
                    ReplayOutcome::Rejected("The return move was rejected; the original items were kept".into()),
                )?;
                Ok(false)
            }
            _ => {
                move_request.ensure_published(&paths)?;
                Ok(true)
            }
        }
    }

    fn dispatch_whole_move_replay(
        &mut self,
        request: &super::collections::replay::ReplayRequest,
        live: Option<&Snapshot>,
        playback_idle: bool,
    ) -> io::Result<bool> {
        use super::collections::{
            replay::{ReplayKind, ReplayOutcome},
            transfer::{MoveRequest, MoveState},
        };
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let paths = storage.paths.clone();
        let owner = storage.collection.id;
        let (receipt, order): (PlaylistMoveResult, Vec<PlaylistId>) = serde_json::from_slice(&request.payload)?;
        if request.kind != ReplayKind::PlaylistMove
            || request.redo
            || request.destination != owner
            || receipt.source != request.source
            || receipt.destination != owner
            || receipt.before.id != request.playlist
            || receipt.after.id != request.playlist
        {
            return Err(io::Error::other("Invalid inverse playlist move request"));
        }
        // Validate both sides of the replay intent, even on a retry.
        let started = request.execution_started(&paths)?;
        if request.destination_outcome(&paths)?.is_some() {
            return Ok(false);
        }
        let mut staged = MoveRequest::source_request(&paths, owner, request.attempt)?;
        if staged.is_none() {
            // Without a durable move intent, no import or source deletion can
            // have happened. It is safe to reject or rebuild a claim interrupted
            // before staging. Never rebuild a request that has been staged.
            if self.has_pending_remote_history() || self.has_deferred_restore_undo() {
                request.finish(
                    &paths,
                    ReplayOutcome::Rejected(format!(
                        "Collection '{}' is waiting for another Undo or Redo to finish",
                        self.collection_label
                    )),
                )?;
                return Ok(false);
            }
            if self.dirty {
                return Ok(true);
            }
            if super::collections::transfer::requests(&paths, owner, false)?
                .iter()
                .any(|r| r.has_history_placement() || r.has_item_history_placement())
            {
                request.finish(
                    &paths,
                    ReplayOutcome::Rejected(format!(
                        "Collection '{}' is already finishing another playlist move",
                        self.collection_label
                    )),
                )?;
                return Ok(false);
            }
            let plan =
                match self.plan_reverse_playlist_move(&receipt, order.clone(), request.attempt, live, playback_idle) {
                    Ok(plan) => plan,
                    Err(err) => {
                        request.finish(&paths, ReplayOutcome::Rejected(err.to_string()))?;
                        return Ok(false);
                    }
                };
            if !started && !request.claim_execution(&paths)? {
                return Ok(true);
            }
            match self.stage_reverse_playlist_move(&plan) {
                Ok(()) => staged = Some(plan),
                Err(err) => match MoveRequest::source_request(&paths, owner, request.attempt)? {
                    Some(actual) if actual == plan => staged = Some(actual),
                    Some(_) => return Err(io::Error::other("Inverse move intent changed")),
                    None => {
                        request.finish(&paths, ReplayOutcome::Rejected(err.to_string()))?;
                        return Ok(false);
                    }
                },
            }
        }
        let move_request = staged.expect("Inverse move intent was read or staged");
        if move_request.id != request.attempt
            || !Self::reverse_move_matches_history(&receipt, &move_request, Some(&order))
        {
            return Err(io::Error::other("Inverse move does not match the replay request"));
        }
        match move_request.state(&paths)? {
            MoveState::Completed => {
                if Self::confirmed_reverse_playlist_move(&paths, &receipt, &move_request)?.is_none() {
                    return Err(io::Error::other("Missing completed inverse move result"));
                }
                request.finish(&paths, ReplayOutcome::Committed(serde_json::to_vec(&move_request)?))?;
                Ok(false)
            }
            MoveState::Cancelled => {
                request.finish(
                    &paths,
                    ReplayOutcome::Rejected("The return move was rejected; the original playlist was kept".into()),
                )?;
                Ok(false)
            }
            _ => {
                move_request.ensure_published(&paths)?;
                Ok(true)
            }
        }
    }

    fn confirm_item_move_replay(&mut self, request: &super::collections::replay::ReplayRequest) -> io::Result<bool> {
        use super::collections::{
            replay::{ReplayKind, ReplayOutcome},
            transfer::MoveRequest,
        };
        let Some(ticket) = self.pending_remote_history else { return Ok(false) };
        if request.kind != ReplayKind::ItemMove
            || ticket.redo
            || request.redo
            || self.collection_id() != Some(request.source)
            || request.destination != ticket.destination
            || request.attempt != ticket.attempt
            || request.sequence != ticket.sequence
            || request.playlist != ticket.playlist
        {
            return Err(io::Error::other("Inverse move confirmation does not match reserved history"));
        }
        let entry = self
            .collection_history_undo
            .back()
            .filter(|entry| entry.sequence == ticket.sequence)
            .ok_or_else(|| io::Error::other("The pending move history has changed"))?;
        let CollectionHistoryAction::RemoteItemMove { request: previous, .. } = &entry.action else {
            return Err(io::Error::other("The pending move history has changed"));
        };
        let (original, manifest): (MoveRequest, PlaylistManifest) = serde_json::from_slice(&request.payload)?;
        if serde_json::from_slice::<MoveRequest>(previous)? != original || original.snapshot.id != manifest.id {
            return Err(io::Error::other("The pending move result has changed"));
        }
        let paths = &self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?.paths;
        match request.outcome(paths)? {
            None => Ok(false),
            Some(ReplayOutcome::Rejected(message)) => {
                if let Some(actual) = MoveRequest::source_request(paths, ticket.destination, ticket.attempt)? {
                    if !self.is_reserved_item_move(&actual)
                        || actual.state(paths)? != super::collections::transfer::MoveState::Cancelled
                    {
                        return Err(io::Error::other("The rejected inverse move has no matching cancellation"));
                    }
                }
                if !self.finish_remote_history_replay(ticket, false) {
                    return Err(io::Error::other("The pending move history has changed"));
                }
                Err(io::Error::other(message))
            }
            Some(ReplayOutcome::Committed(bytes)) => {
                let actual: MoveRequest = serde_json::from_slice(&bytes)?;
                if MoveRequest::source_request(paths, ticket.destination, ticket.attempt)?.as_ref() != Some(&actual)
                    || !self.is_reserved_item_move(&actual)
                {
                    return Err(io::Error::other("The confirmed inverse move does not match the source intent"));
                }
                if !actual.matches_item_history_destination(&manifest, false) {
                    return Err(io::Error::other("The confirmed item move placement has changed"));
                }
                self.confirm_reserved_item_move(&actual)
            }
        }
    }

    fn confirm_whole_move_replay(&mut self, request: &super::collections::replay::ReplayRequest) -> io::Result<bool> {
        use super::collections::{
            replay::{ReplayKind, ReplayOutcome},
            transfer::MoveRequest,
        };
        let Some(ticket) = self.pending_remote_history else { return Ok(false) };
        if request.kind != ReplayKind::PlaylistMove
            || ticket.redo
            || request.redo
            || self.collection_id() != Some(request.source)
            || request.destination != ticket.destination
            || request.attempt != ticket.attempt
            || request.sequence != ticket.sequence
            || request.playlist != ticket.playlist
        {
            return Err(io::Error::other("Inverse move confirmation does not match reserved history"));
        }
        let entry = self
            .collection_history_undo
            .back()
            .filter(|entry| entry.sequence == ticket.sequence)
            .ok_or_else(|| io::Error::other("The pending move history has changed"))?;
        let CollectionHistoryAction::RemoteMove { receipt } = &entry.action else {
            return Err(io::Error::other("The pending move history has changed"));
        };
        if serde_json::to_vec(&(&**receipt, &entry.after))? != request.payload {
            return Err(io::Error::other("The pending move result has changed"));
        }
        let paths = &self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?.paths;
        match request.outcome(paths)? {
            None => Ok(false),
            Some(ReplayOutcome::Rejected(message)) => {
                if let Some(actual) = MoveRequest::source_request(paths, ticket.destination, ticket.attempt)? {
                    if !self.is_reserved_whole_move(&actual)
                        || actual.state(paths)? != super::collections::transfer::MoveState::Cancelled
                    {
                        return Err(io::Error::other("The rejected inverse move has no matching cancellation"));
                    }
                }
                if !self.finish_remote_history_replay(ticket, false) {
                    return Err(io::Error::other("The pending move history has changed"));
                }
                Err(io::Error::other(message))
            }
            Some(ReplayOutcome::Committed(bytes)) => {
                let actual: MoveRequest = serde_json::from_slice(&bytes)?;
                if MoveRequest::source_request(paths, ticket.destination, ticket.attempt)?.as_ref() != Some(&actual)
                    || !self.is_reserved_whole_move(&actual)
                {
                    return Err(io::Error::other("The confirmed inverse move does not match the source intent"));
                }
                self.confirm_reserved_whole_move(&actual)
            }
        }
    }

    fn poll_reserved_item_move_redo(&mut self, ticket: RemoteHistoryReplay) -> io::Result<bool> {
        use super::collections::transfer::{MoveRequest, MoveState};
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let request = MoveRequest::source_request(&storage.paths, storage.collection.id, ticket.attempt)?;
        // Redo stages synchronously. A later successful read finding no intent
        // resolves a previous ambiguous staging error without mutating data.
        let Some(request) = request else {
            if !self.finish_remote_history_replay(ticket, false) {
                return Err(io::Error::other("The pending move history has changed"));
            }
            return Err(io::Error::other("Could not save the item move request"));
        };
        if !self.is_reserved_item_move(&request) {
            return Err(io::Error::other("The staged move does not match reserved history"));
        }
        if request.state(&storage.paths)? == MoveState::Cancelled {
            if !self.finish_remote_history_replay(ticket, false) {
                return Err(io::Error::other("The pending move history has changed"));
            }
            return Err(io::Error::other("The destination rejected the move; the original items were kept"));
        }
        self.confirm_reserved_item_move(&request)
    }

    fn poll_reserved_whole_move_redo(&mut self, ticket: RemoteHistoryReplay) -> io::Result<bool> {
        use super::collections::transfer::{MoveRequest, MoveState};
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let request = MoveRequest::source_request(&storage.paths, storage.collection.id, ticket.attempt)?;
        // Redo stages synchronously. A later successful read finding no intent
        // resolves a previous ambiguous staging error without mutating data.
        let Some(request) = request else {
            if !self.finish_remote_history_replay(ticket, false) {
                return Err(io::Error::other("The pending move history has changed"));
            }
            return Err(io::Error::other("Could not save the playlist move request"));
        };
        if !self.is_reserved_whole_move(&request) {
            return Err(io::Error::other("The staged move does not match reserved history"));
        }
        if request.state(&storage.paths)? == MoveState::Cancelled {
            if !self.finish_remote_history_replay(ticket, false) {
                return Err(io::Error::other("The pending move history has changed"));
            }
            return Err(io::Error::other("The destination rejected the move; the original playlist was kept"));
        }
        self.confirm_reserved_whole_move(&request)
    }

    fn reverse_playlist_move_inner(
        &mut self,
        target: &mut Self,
        receipt: &PlaylistMoveResult,
        preserve_history: bool,
        live: Option<&Snapshot>,
        playback_idle: bool,
    ) -> io::Result<PlaylistMoveResult> {
        if self.collection_id() != Some(receipt.destination)
            || target.collection_id() != Some(receipt.source)
            || receipt.before.id != receipt.after.id
        {
            return Err(io::Error::other("The move no longer matches these collections"));
        }
        let index = self
            .playlist_index(receipt.after.id)
            .ok_or_else(|| io::Error::other("The moved playlist no longer exists"))?;
        let slot = &self.slots[index];
        let active = index == self.active;
        let allow_active = playback_idle
            && live
                .is_none_or(|snapshot| snapshot.same_contents(slot.snapshot()) && snapshot.same_contents(&slot.saved));
        if (active && !allow_active)
            || !slot.draft_deleted.is_empty()
            || slot.name != receipt.after.name
            || slot.autosave != receipt.after.autosave
            || !slot.saved.same_contents(&Snapshot::from_manifest(&receipt.after))
            || !slot.snapshot().same_contents(&slot.saved)
        {
            return Err(io::Error::other(format!(
                "Could not reverse moving playlist '{}' - it is active or has been modified",
                slot.name
            )));
        }
        let snapshot = if active { live.unwrap_or(slot.snapshot()).clone() } else { slot.snapshot().clone() };
        self.move_playlist_at(
            index,
            target,
            &snapshot,
            Some((&receipt.before.name, receipt.source_index)),
            preserve_history,
        )
    }

    fn move_playlist_at(
        &mut self,
        index: usize,
        target: &mut Self,
        snapshot: &Snapshot,
        placement: Option<(&str, usize)>,
        preserve_history: bool,
    ) -> io::Result<PlaylistMoveResult> {
        if !self.writable || !target.writable || self.temporary || target.temporary || self.slots.len() < 2 {
            return Err(io::Error::other(
                "Moving requires two writable permanent collections and another source playlist",
            ));
        }
        let saved = &self.slots[index].saved;
        if snapshot.sources != saved.sources
            || snapshot.ids != saved.ids
            || snapshot.custom_titles != saved.custom_titles
            || snapshot.thumbnail_selections != saved.thumbnail_selections
            || snapshot.artwork != saved.artwork
            || snapshot.thumbnail_quality != saved.thumbnail_quality
            || snapshot.import_rules != saved.import_rules
        {
            return Err(io::Error::other("Save source playlist edits before moving"));
        }
        self.check_move_source(self.slots[index].id, None)?;
        if let Some(destination) = &target.storage {
            if super::collections::transfer::pending_source_overlaps(
                &destination.paths,
                destination.collection.id,
                self.slots[index].id,
                &snapshot.ids,
            )? {
                return Err(io::Error::other(
                    "The destination collection is still finishing an earlier move involving this playlist",
                ));
            }
        }
        let destination_index = placement.map_or(target.slots.len(), |(_, index)| index);
        if let Some((name, _)) = placement {
            if destination_index > target.slots.len()
                || target.slots.iter().any(|slot| slot.name.eq_ignore_ascii_case(name))
            {
                return Err(io::Error::other(format!(
                    "Could not restore playlist '{}' - its name or position is unavailable",
                    name
                )));
            }
        }
        if index == self.active {
            self.capture(snapshot.clone(), true, true);
        }
        self.flush()?;
        target.flush()?;
        let source = self.storage.as_mut().ok_or_else(|| io::Error::other("Missing source storage"))?;
        let destination = target.storage.as_mut().ok_or_else(|| io::Error::other("Missing destination storage"))?;
        let slot = &self.slots[index];
        let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Save source playlist first"))?;
        // Reject collisions instead of silently merging identities.
        if target.slots.iter().any(|other| other.id == slot.id) {
            return Err(io::Error::other("Destination already contains this playlist ID"));
        }
        let name = if let Some((name, _)) = placement {
            name.to_owned()
        } else if target.slots.iter().any(|other| other.name.eq_ignore_ascii_case(&slot.name)) {
            (2..)
                .map(|i| format!("{} {i}", slot.name))
                .find(|name| !target.slots.iter().any(|other| other.name.eq_ignore_ascii_case(name)))
                .unwrap()
        } else {
            slot.name.clone()
        };
        let result = move_playlist_transaction(
            &source.paths,
            &source.collection,
            &destination.collection,
            loaded,
            name.clone(),
            destination_index,
        );
        let (source_next, destination_next, stored, transaction) = match result {
            Ok(result) => result,
            Err(err) => {
                self.writable = false;
                target.writable = false;
                return Err(io::Error::other(format!("{err}; reopen collections before further writes")));
            }
        };
        let receipt = PlaylistMoveResult {
            transaction,
            source: source.collection.id,
            destination: destination.collection.id,
            source_index: index,
            destination_index,
            before: loaded.manifest.clone(),
            after: stored.manifest.clone(),
        };
        source.collection = source_next;
        destination.collection = destination_next;
        let mut slot = self.slots.remove(index);
        slot.name = name.clone();
        slot.stored = Some(stored);
        slot.draft = None;
        slot.draft_deleted.clear();
        target.slots.insert(destination_index, slot);
        if destination_index <= target.active {
            target.active += 1;
        }
        if index == self.active {
            self.active = 0;
        } else if index < self.active {
            self.active -= 1;
        }
        if !preserve_history {
            self.record_membership_edit();
            target.record_membership_edit();
        }
        Ok(receipt)
    }

    // The transfer processor may remove an idle active workspace only for
    // a history move with an explicitly authorized replacement.
    fn finish_playlist_move(
        &mut self,
        request: &super::collections::transfer::MoveRequest,
        allow_active: bool,
    ) -> io::Result<bool> {
        if !self.writable || self.temporary || self.dirty {
            return Ok(false);
        }
        let reserved = self.is_reserved_whole_move(request);
        if self.has_pending_remote_history() && !reserved {
            return Ok(false);
        }
        let Some(storage) = self.storage.as_mut() else { return Ok(false) };
        if storage.collection.id != request.source {
            return Ok(false);
        }
        let index = self.slots.iter().position(|slot| slot.id == request.snapshot.id);
        if let Some(index) = index {
            let slot = &self.slots[index];
            if (index == self.active && !allow_active)
                || self.slots.len() <= 1
                || slot.dirty
                || (request.has_history_placement() && !slot.draft_deleted.is_empty())
                || (if allow_active {
                    !slot.snapshot().same_contents(&slot.saved)
                } else {
                    slot.snapshot() != &slot.saved
                })
                || !slot.stored.as_ref().is_some_and(|stored| stored.manifest == request.snapshot)
            {
                return Ok(false);
            }
        }
        // Preserve the queued command only when its order snapshot still describes
        // the live collection and no later collection command/redo branch intervenes.
        let before: Vec<_> = self.slots.iter().map(|slot| slot.id).collect();
        let recorded = index.is_some()
            && self.collection_history_redo.is_empty()
            && self.collection_history_undo.back().is_some_and(|entry| {
                entry.before == before
                    && entry.after == before
                    && matches!(&entry.action, CollectionHistoryAction::QueuedMove { request: bytes, .. }
                        if serde_json::from_slice::<super::collections::transfer::MoveRequest>(bytes)
                            .is_ok_and(|queued| queued == *request))
            });
        let result = if recorded && request.has_receipt(&storage.paths)? {
            match request.whole_move_result(&storage.paths) {
                Ok(result) => result,
                Err(err) => {
                    log::warn!("Could not read move history result {}: {err}", request.id);
                    None
                }
            }
        } else {
            None
        };
        let replacement = index
            .filter(|&index| index == self.active && allow_active)
            .map(|index| self.slots[if index + 1 < self.slots.len() { index + 1 } else { index - 1 }].id);
        match request.cleanup_source_playlist_with_replacement(&storage.paths, &mut storage.collection, replacement) {
            Ok(true) => {
                if let Some(index) = index {
                    if storage.collection.playlist_order.contains(&request.snapshot.id) {
                        return Err(io::Error::other("Completed move still belongs to source collection"));
                    }
                    self.slots.remove(index);
                    if index == self.active {
                        self.active = index.min(self.slots.len() - 1);
                    } else if index < self.active {
                        self.active -= 1;
                    }
                    if let Some(result) = result {
                        let after = self.slots.iter().map(|slot| slot.id).collect();
                        let command =
                            self.collection_history_undo.back_mut().expect("Queued move history head was checked");
                        command.after = after;
                        command.action = CollectionHistoryAction::RemoteMove {
                            receipt: Box::new(PlaylistMoveResult {
                                transaction: request.id,
                                source: request.source,
                                destination: request.destination,
                                source_index: index,
                                destination_index: result.destination_index,
                                before: request.snapshot.clone(),
                                after: result.manifest,
                            }),
                        };
                    } else if !reserved {
                        self.record_membership_edit();
                    }
                }
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(err) => {
                // The membership update may have reached disk before an I/O
                // error. Do not let a stale workspace overwrite it.
                self.writable = false;
                Err(err)
            }
        }
    }

    /// A native watcher gates the existing UI tick; only unresolved requests
    /// (or a platform without a native watcher) use the timer fallback.
    pub(crate) fn transfer_wakeup(&mut self, fallback_due: bool) -> bool {
        self.maintain_transaction_history();
        if !self.writable || self.temporary {
            return false;
        }
        let Some(storage) = self.storage.as_mut() else { return false };
        if storage.watch.is_none() {
            storage.watch = Some(super::collections::watch::TransferWatch::new(
                &storage.paths.collection_dir(storage.collection.id),
            ));
        }
        storage.watch.as_mut().unwrap().ready(fallback_due) || (storage.retry_transfers && fallback_due)
    }

    pub(crate) fn retry_transfers(&mut self, retry: bool) {
        if let Some(storage) = self.storage.as_mut() {
            storage.retry_transfers = retry;
        }
    }

    /// Reconcile durable history messages on the existing transfer tick.
    pub(crate) fn poll_remote_replay_transport(&mut self) -> io::Result<bool> {
        if !self.writable || self.temporary {
            return Ok(false);
        }
        let publication = self.retry_copy_publication();
        let Some(storage) = &self.storage else { return Ok(false) };
        let transport = super::collections::replay::poll_transport(&storage.paths, storage.collection.id);
        publication?;
        let retry = transport?;
        if retry {
            self.poll_remote_restore_undo_sources(&storage.paths, storage.collection.id)?;
        }
        Ok(retry)
    }

    /// Process remote history requests while owning the destination.
    /// Keep processing other attempts if a single attempt needs recovery.
    #[cfg(test)]
    pub(crate) fn poll_playlist_copy_replays(&mut self, live: Option<&Snapshot>) -> io::Result<(bool, Option<String>)> {
        self.poll_replays_with_playback(live, false)
    }

    pub(crate) fn poll_replays_with_playback(
        &mut self,
        live: Option<&Snapshot>,
        playback_idle: bool,
    ) -> io::Result<(bool, Option<String>)> {
        use super::collections::replay::{self, ReplayKind, ReplayOutcome};
        if !self.writable || self.temporary {
            return Ok((false, None));
        }
        let Some(storage) = &self.storage else { return Ok((false, None)) };
        let paths = storage.paths.clone();
        let collection = storage.collection.id;
        let mut retry = false;
        let mut notice = None;
        for request in replay::requests(&paths, collection, true)? {
            if request.kind == ReplayKind::Restore && !request.redo {
                if request.destination_outcome(&paths)?.is_some() {
                    continue;
                }
                if !self.writable {
                    retry = true;
                    break;
                }
                let active_before = self.active_playlist_id();
                match self.dispatch_restore_undo_replay_with_playback(&request, live, playback_idle) {
                    Ok(_) => retry |= request.destination_outcome(&paths)?.is_none(),
                    Err(err) => {
                        retry = true;
                        log::warn!("Could not finish remote Restore Undo {}: {err}", request.attempt);
                        notice = Some(format!("Could not finish a Restore Undo - {err}"));
                    }
                }
                if active_before != self.active_playlist_id()
                    || (self.active_playlist_id() == Some(request.playlist)
                        && live.is_some_and(|snapshot| !snapshot.same_contents(self.snapshot())))
                {
                    // Let the player reconcile its live rows before processing
                    // another request against the previously captured snapshot.
                    retry = true;
                    break;
                }
                continue;
            }
            if matches!(request.kind, ReplayKind::PlaylistMove | ReplayKind::ItemMove) {
                if request.destination_outcome(&paths)?.is_some() {
                    continue;
                }
                if !self.writable {
                    retry = true;
                    break;
                }
                let result = if request.kind == ReplayKind::ItemMove {
                    self.dispatch_item_move_replay(&request, live)
                } else {
                    self.dispatch_whole_move_replay(&request, live, playback_idle)
                };
                match result {
                    Ok(waiting) => retry |= waiting,
                    Err(err) => {
                        retry = true;
                        let subject =
                            if request.kind == ReplayKind::ItemMove { "playlist item move" } else { "playlist move" };
                        log::warn!("Could not finish inverse {subject} {}: {err}", request.attempt);
                        notice = Some(format!("Could not finish a {subject} Undo or Redo - {err}"));
                    }
                }
                continue;
            }
            if !matches!(request.kind, ReplayKind::PlaylistCopy | ReplayKind::ItemCopy)
                || request.destination_outcome(&paths)?.is_some()
            {
                continue;
            }
            if !self.writable {
                retry = true;
                break;
            }
            let before = self.slots.iter().map(|slot| slot.id).collect::<Vec<_>>();
            let active_before = self.active_playlist_id();
            let edit = self.last_history_edit;
            let result = if self.has_pending_remote_history() || self.has_deferred_restore_undo() {
                // Opposing requests must not deadlock or change reserved history.
                // Never reject a claim that might already have mutated data.
                match request.execution_started(&paths) {
                    Ok(false) => request
                        .finish(
                            &paths,
                            ReplayOutcome::Rejected(format!(
                                "Collection '{}' is waiting for another Undo or Redo to finish",
                                self.collection_label
                            )),
                        )
                        .map(|()| false),
                    Ok(true) => {
                        retry = true;
                        continue;
                    }
                    Err(err) => Err(err),
                }
            } else if self.dirty && !request.execution_started(&paths)? {
                retry = true;
                continue;
            } else {
                match request.kind {
                    ReplayKind::ItemCopy => self.dispatch_item_copy_replay(&request, live),
                    _ => self.dispatch_playlist_copy_replay_with_live(&request, live, playback_idle),
                }
            };
            // A mutation can change live membership before its receipt is written.
            if self.last_history_edit == edit && !self.slots.iter().map(|slot| slot.id).eq(before) {
                self.record_membership_edit();
            }
            if let Err(err) = result {
                retry = true;
                log::warn!("Could not finish remote copy replay {}: {err}", request.attempt);
                notice = Some(format!("Could not finish a remote copy Undo or Redo - {err}"));
            }
            if active_before != self.active_playlist_id() {
                // The caller must replace the removed workspace before any other replay.
                retry = true;
                break;
            }
            if live.is_some_and(|snapshot| !snapshot.same_contents(self.snapshot()))
                && request.kind == ReplayKind::ItemCopy
                && self.active_playlist_id() == Some(request.playlist)
            {
                // The caller must reconcile the live workspace before another request.
                retry = true;
                break;
            }
        }
        Ok((retry, notice))
    }

    pub(crate) fn has_pending_copies(&self) -> io::Result<bool> {
        let Some(storage) = &self.storage else { return Ok(false) };
        let inbox = storage.paths.collection_dir(storage.collection.id).join("inbox");
        let entries = match fs::read_dir(inbox) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "json" || ext == "items")
                && entry.file_type()?.is_file()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Housekeeping is separate from applying destination writes so a failed
    /// acknowledgement cannot prevent a committed playlist reaching the UI.
    pub(crate) fn poll_restore_confirmations(&self, progress: &mut RestoreProgress) -> io::Result<()> {
        if !self.writable || self.temporary {
            return Ok(());
        }
        let Some(storage) = &self.storage else { return Ok(()) };
        let trash = super::collections::trash::TrashStore::new(&storage.paths, storage.collection.id);
        let (outgoing, incoming) = if self.has_pending_remote_history() {
            progress.retry = true;
            let Some(request) = self.pending_restore_redo_request()? else { return Ok(()) };
            // No other Restore may consume a Trash record while this history
            // entry is reserved. Service precisely its own outbox request.
            (trash.recover_queued_outgoing_for(&storage.paths, true, Some(&request)), Ok(()))
        } else {
            (
                trash.recover_queued_outgoing(&storage.paths, true),
                super::collections::trash::service_queued_confirmations(&storage.paths, storage.collection.id),
            )
        };
        match outgoing {
            Ok(completion) => {
                progress.finished += completion.finished;
                progress.cancelled += completion.cancelled;
                progress.rejected += completion.rejected;
            }
            Err(err) => {
                progress.retry = true;
                return Err(err);
            }
        }
        if incoming.is_err() {
            progress.retry = true;
        }
        incoming
    }

    /// Import queued restorations without replacing the live playlist or its
    /// unsaved draft. The destination owns all writes; source cleanup is separate.
    pub(crate) fn poll_queued_restores(&mut self, live: &Snapshot, progress: &mut RestoreProgress) -> io::Result<()> {
        use super::collections::trash::{self, QueuedRestoreTarget};
        if !self.writable || self.temporary {
            return Ok(());
        }
        let Some(storage) = &self.storage else { return Ok(()) };
        if self.has_pending_remote_history() {
            progress.retry = true;
            // Opposing history Redos must not wait forever for each other's
            // reservation. Reject only unstarted history requests; ordinary
            // queued restorations are still deferred as before.
            for request in trash::pending_queued_requests(&storage.paths, storage.collection.id)? {
                if request.history_redo {
                    trash::reject_queued_restore(&storage.paths, &request)?;
                }
            }
            return Ok(());
        }
        let requests = match trash::pending_queued_requests(&storage.paths, storage.collection.id) {
            Ok(requests) => requests,
            Err(err) => {
                self.writable = false;
                return Err(err);
            }
        };
        if requests.is_empty() {
            return Ok(());
        }
        if self.dirty {
            progress.retry = true;
            for request in &requests {
                if request.history_redo {
                    trash::reject_queued_restore(&storage.paths, request)?;
                }
            }
            return Ok(());
        }
        let disk = Self::read_collection(&storage.paths, storage.collection.id)?;
        if disk != storage.collection || !disk.playlist_order.iter().copied().eq(self.slots.iter().map(|slot| slot.id))
        {
            self.writable = false;
            return Err(io::Error::other("Collection changed on disk; reopen it before restoring"));
        }
        let mut live = live.clone();
        for request in requests {
            let storage = self.storage.as_mut().unwrap();
            let (playlist, selected, whole) = match &request.target {
                QueuedRestoreTarget::Playlist { name } => {
                    let original = request.record.playlist();
                    let name = name.as_deref().unwrap_or(&original.name);
                    if self.slots.iter().any(|slot| slot.id == original.id || slot.name.eq_ignore_ascii_case(name)) {
                        if request.history_redo {
                            trash::reject_queued_restore(&storage.paths, &request)?;
                        }
                        progress.notice = Some(format!(
                            "Could not restore playlist \"{name}\" into \"{}\" because its name or identity is already in use.",
                            storage.collection.name
                        ));
                        continue;
                    }
                    (original.id, original.entries.iter().map(|entry| entry.id).collect::<Vec<_>>(), true)
                }
                QueuedRestoreTarget::Items { playlist, selected } => (*playlist, selected.clone(), false),
            };
            let selected: std::collections::HashSet<_> = selected.into_iter().collect();
            if live.ids.iter().any(|id| selected.contains(id))
                || self
                    .slots
                    .iter()
                    .any(|slot| slot.saved.ids.iter().chain(&slot.snapshot().ids).any(|id| selected.contains(id)))
            {
                if request.history_redo {
                    trash::reject_queued_restore(&storage.paths, &request)?;
                }
                progress.notice = Some(format!(
                    "Could not restore \"{}\" because some of its items already exist in collection \"{}\" or its unsaved changes.",
                    request.record.playlist().name,
                    storage.collection.name
                ));
                continue;
            }
            let slot_index = if whole { None } else { self.slots.iter().position(|slot| slot.id == playlist) };
            if !whole && slot_index.is_none() {
                if request.history_redo {
                    trash::reject_queued_restore(&storage.paths, &request)?;
                }
                progress.notice = Some(format!(
                    "Could not restore items from \"{}\" because the destination playlist is no longer available.",
                    request.record.playlist().name
                ));
                continue;
            }
            if let Some(index) = slot_index {
                let slot = &self.slots[index];
                if request.history_redo
                    && (slot.dirty
                        || !slot.snapshot().same_contents(&slot.saved)
                        || !slot.draft_deleted.is_empty()
                        || (index == self.active && !live.same_contents(&slot.saved)))
                {
                    trash::reject_queued_restore(&storage.paths, &request)?;
                    progress.notice = Some(format!(
                        "Could not redo restoring items into playlist '{}' - it has unsaved changes",
                        slot.name
                    ));
                    continue;
                }
                if slot.dirty {
                    progress.retry = true;
                    continue;
                }
                let loaded = PlaylistStore::new(&storage.paths, storage.collection.id, playlist).load();
                if !loaded.as_ref().is_ok_and(|loaded| {
                    !loaded.externally_edited
                        && slot.stored.as_ref().is_some_and(|stored| stored.same_disk_version(loaded))
                }) {
                    if request.history_redo {
                        trash::reject_queued_restore(&storage.paths, &request)?;
                    }
                    progress.notice = Some(format!(
                        "Could not restore items into \"{}\" because the playlist changed on disk. Reopen this collection.",
                        slot.name
                    ));
                    continue;
                }
            }
            let loaded = match trash::process_queued_restore(&storage.paths, &mut storage.collection, &request) {
                Ok(Some(loaded)) => loaded,
                Ok(None) => continue,
                Err(err) => {
                    // A persisted destination intent means writes may already
                    // have reached disk. Never let stale slots overwrite them.
                    if !matches!(
                        request.inbox_path(&storage.paths).with_extension("restore-receipt").try_exists(),
                        Ok(false)
                    ) {
                        self.writable = false;
                        return Err(err);
                    }
                    if request.history_redo {
                        // No write intent exists. The rejection helper also
                        // rechecks the source intent and terminal records.
                        trash::reject_queued_restore(&storage.paths, &request)?;
                    }
                    log::warn!("Could not apply restoration request {}: {err}", request.operation);
                    progress.notice = Some(format!(
                        "Could not restore \"{}\" into \"{}\" because the saved data could not be verified or conflicts with existing data. The deleted data has been kept.",
                        request.record.playlist().name,
                        storage.collection.name
                    ));
                    continue;
                }
            };
            if let Some(index) = slot_index {
                let slot = &mut self.slots[index];
                let appended: Vec<_> =
                    loaded.manifest.entries.iter().filter(|entry| selected.contains(&entry.id)).cloned().collect();
                let saved = Snapshot::from_manifest(&loaded.manifest);
                if index == self.active {
                    if request.history_redo {
                        // History Redo requires a clean workspace. Follow the
                        // actual restored order while preserving its live cursor.
                        live = saved.clone().with_playback_cursor(&live);
                        progress.active_reconciled = true;
                    } else {
                        live.append_entries(&appended);
                    }
                    slot.draft = Some(live.clone());
                    progress.active_added.extend(appended);
                } else if let Some(draft) = &mut slot.draft {
                    if request.history_redo {
                        *draft = saved.clone().with_playback_cursor(draft);
                    } else {
                        draft.append_entries(&appended);
                    }
                }
                slot.saved = saved;
                slot.stored = Some(loaded);
            } else {
                let manifest = &loaded.manifest;
                self.slots.push(Slot {
                    name: manifest.name.clone(),
                    autosave: manifest.autosave,
                    saved: Snapshot::from_manifest(manifest),
                    id: manifest.id,
                    stored: Some(loaded),
                    dirty: false,
                    draft: None,
                    draft_deleted: Vec::new(),
                });
            }
            if let Some(transfer) = RestoreCacheTransfer::new(&request.record, &request.target) {
                progress.cache_transfers.push(transfer);
            }
            progress.received += 1;
            if request.history_redo {
                // The previous workspace history cannot assume the old
                // manifest or collection membership after a remote Redo.
                self.record_membership_edit();
                progress.history_changed_playlists.push(playlist);
            }
        }
        Ok(())
    }

    /// Process both sides of immutable move requests. Only a saved source with
    /// matching content and a durable destination receipt can be removed.
    /// Runtime changes are returned even if a later request encounters an error.
    #[cfg(test)]
    pub(crate) fn poll_moves(&mut self, live: &Snapshot, progress: &mut MoveProgress) -> io::Result<()> {
        self.poll_moves_with_playback(live, false, progress)
    }

    pub(crate) fn poll_moves_with_playback(
        &mut self,
        live: &Snapshot,
        playback_idle: bool,
        progress: &mut MoveProgress,
    ) -> io::Result<()> {
        // A reservation must not prevent its own move from reaching completion.
        // Keep the existing retry behavior for all other transfer requests.
        let reserved = self.has_pending_remote_history();
        if reserved {
            progress.retry = true;
        }
        use super::collections::transfer::{self, MoveTarget};
        if !self.writable || self.temporary {
            return Ok(());
        }
        let Some(storage) = self.storage.as_ref() else { return Ok(()) };
        let mut incoming = transfer::requests(&storage.paths, storage.collection.id, true)?;
        let mut outgoing = transfer::requests(&storage.paths, storage.collection.id, false)?;
        // A source-only resolution cannot certify that a returning destination
        // has detached its identities. Leave it visible for manual recovery.
        let mut blocked = Vec::new();
        for request in &incoming {
            if request.source_retained(&storage.paths)? {
                blocked.push(request.id);
            }
        }
        incoming.retain(|request| !blocked.contains(&request.id));
        if reserved {
            for request in &incoming {
                if !self.is_reserved_history_move(request)
                    && (request.has_history_placement() || request.has_item_history_placement())
                    && !request.import_started(&storage.paths)?
                    && !request.has_receipt(&storage.paths)?
                {
                    request.reject(&storage.paths)?;
                }
            }
            incoming.retain(|request| self.is_reserved_history_move(request));
            outgoing.retain(|request| self.is_reserved_history_move(request));
        }
        if incoming.is_empty() && outgoing.is_empty() {
            return Ok(());
        }
        if self.dirty {
            progress.retry = true;
            return Ok(());
        }
        let disk = Self::read_collection(&storage.paths, storage.collection.id)?;
        if disk != storage.collection || !disk.playlist_order.iter().copied().eq(self.slots.iter().map(|slot| slot.id))
        {
            self.writable = false;
            return Err(io::Error::other("Collection changed on disk; reopen it before processing transfers"));
        }
        let mut live = live.clone();
        for request in incoming {
            let storage = self.storage.as_ref().unwrap();
            if request.rejected(&storage.paths)?
                || (request.cancellation_requested(&storage.paths)?
                    && !request.import_started(&storage.paths)?
                    && !request.has_receipt(&storage.paths)?)
            {
                match request.reject(&storage.paths) {
                    Ok(true) => {
                        progress.notice = Some(format!(
                            "Move from \"{}\" cancelled. The original items were kept.",
                            request.snapshot.name
                        ));
                    }
                    Ok(false) => {}
                    Err(err) => {
                        log::warn!("Could not confirm cancellation {}: {err}", request.id);
                        progress.retry = true;
                    }
                }
                continue;
            }
            // A committed receipt may precede the wake-up (e.g. after a crash).
            // Do not re-import or require the original playlist to remain intact.
            if request.has_receipt(&storage.paths)? {
                if let Err(err) = request.notify_source(&storage.paths) {
                    log::warn!("Could not deliver move receipt {}: {err}", request.id);
                    progress.retry = true;
                    progress.notice = Some(format!(
                        "Received \"{}\", but could not notify the source collection yet.",
                        request.snapshot.name
                    ));
                }
                continue;
            }
            if request.destination_waits_for_previous_move(&storage.paths)? {
                progress.notice = Some(format!(
                    "Waiting to receive \"{}\" until an earlier move in this collection has finished.",
                    request.snapshot.name
                ));
                progress.retry = true;
                continue;
            }
            let id = match request.target {
                MoveTarget::Collection => request.snapshot.id,
                MoveTarget::Playlist(id) => id,
            };
            let started = request.import_started(&storage.paths)?;
            let slot_index = self.slots.iter().position(|slot| slot.id == id);
            if request.has_item_history_placement() {
                let checked = self
                    .check_saved_transfer_playlist_with_live(storage.collection.id, id, Some(&live))
                    .and_then(|index| {
                        let slot = &self.slots[index];
                        if !slot.snapshot().same_contents(&slot.saved)
                            || !slot.stored.as_ref().is_some_and(|loaded| {
                                request.matches_item_history_destination(&loaded.manifest, started)
                            })
                        {
                            return Err(io::Error::other(
                                "The saved destination playlist no longer matches the item move",
                            ));
                        }
                        Ok(())
                    });
                if let Err(err) = checked {
                    if !started {
                        request.reject(&storage.paths)?;
                    } else {
                        progress.retry = true;
                    }
                    progress.notice = Some(format!("Could not receive items for Undo or Redo - {err}"));
                    continue;
                }
            }
            // A history inverse move promises an exact name and position.
            // Reject definite pre-import conflicts instead of waiting forever
            // or disabling the entire destination workspace. Never reject a
            // started import; its durable state must be recovered instead.
            if request.has_history_placement()
                && !started
                && (!request.destination_order_matches(&storage.collection.playlist_order, false)
                    || self.slots.iter().any(|slot| slot.name.eq_ignore_ascii_case(request.destination_name()))
                    || slot_index.is_some()
                    || storage.paths.playlist_manifest(storage.collection.id, id).try_exists()?
                    || storage.paths.playlist_m3u8(storage.collection.id, id).try_exists()?)
            {
                if request.reject(&storage.paths)? {
                    progress.notice = Some(format!(
                        "Could not receive playlist '{}' - its name, identity or position is unavailable",
                        request.destination_name()
                    ));
                }
                continue;
            }
            if request.target == MoveTarget::Collection
                && self
                    .slots
                    .iter()
                    .any(|slot| slot.id != id && slot.name.eq_ignore_ascii_case(request.destination_name()))
            {
                progress.notice = Some(format!(
                    "Could not receive playlist \"{}\" because a playlist with that name already exists here.",
                    request.snapshot.name
                ));
                progress.retry = true;
                continue;
            }
            if matches!(request.target, MoveTarget::Playlist(_)) && slot_index.is_none() {
                progress.notice = Some(format!(
                    "Could not receive items from \"{}\" because the destination playlist no longer exists.",
                    request.snapshot.name
                ));
                continue;
            }
            if !started
                && ((request.target == MoveTarget::Collection
                    && (slot_index.is_some()
                        || storage.paths.playlist_manifest(storage.collection.id, id).try_exists()?
                        || storage.paths.playlist_m3u8(storage.collection.id, id).try_exists()?))
                    || (matches!(request.target, MoveTarget::Playlist(_))
                        && slot_index.is_some_and(|index| {
                            request.selected.iter().any(|id| self.slots[index].saved.ids.contains(id))
                        })))
            {
                progress.notice = Some(format!(
                    "Could not receive \"{}\" because this collection already contains the playlist or items being moved.",
                    request.snapshot.name
                ));
                continue;
            }
            if let Some(index) = slot_index {
                let slot = &self.slots[index];
                if slot.dirty {
                    progress.retry = true;
                    continue;
                }
                let loaded = PlaylistStore::new(&storage.paths, storage.collection.id, id).load();
                if !loaded.as_ref().is_ok_and(|loaded| {
                    !loaded.externally_edited
                        && slot.stored.as_ref().is_some_and(|stored| stored.same_disk_version(loaded))
                }) {
                    progress.notice = Some(format!(
                        "Could not receive items in \"{}\" because the playlist has changed on disk. Reopen the collection.",
                        slot.name
                    ));
                    continue;
                }
                if matches!(request.target, MoveTarget::Playlist(_)) {
                    let draft = if index == self.active { &live } else { slot.snapshot() };
                    if request.selected.iter().any(|id| draft.ids.contains(id) && !slot.saved.ids.contains(id)) {
                        progress.notice = Some(format!(
                            "Could not receive items in \"{}\" because an incoming item is already in its unsaved changes.",
                            slot.name
                        ));
                        continue;
                    }
                }
            }
            let storage = self.storage.as_mut().unwrap();
            let loaded = match request.import_destination(&storage.paths, &mut storage.collection) {
                Ok(Some(loaded)) => loaded,
                Ok(None) => continue,
                Err(err) => {
                    // A write may have reached disk before a later error. Do
                    // not allow a stale workspace to overwrite recovered data.
                    self.writable = false;
                    return Err(err);
                }
            };
            if let Some(index) = slot_index {
                let slot = &mut self.slots[index];
                let previous: std::collections::HashSet<_> = slot.saved.ids.iter().copied().collect();
                let appended: Vec<_> =
                    loaded.manifest.entries.iter().filter(|entry| !previous.contains(&entry.id)).cloned().collect();
                if request.has_item_history_placement() {
                    // The exact committed order may insert items between
                    // existing rows. Never reconstruct it using append_entries.
                    // Preflight required saved content with no draft changes.
                    if index == self.active {
                        live = Snapshot::from_manifest(&loaded.manifest).with_playback_cursor(&live);
                        slot.draft = Some(live.clone());
                        progress.active_reconciled = true;
                    } else {
                        slot.draft = None;
                    }
                    progress.history_changed_playlists.push(slot.id);
                } else if index == self.active {
                    live.append_entries(&appended);
                    slot.draft = Some(live.clone());
                    progress.active_added.extend(appended);
                } else if let Some(draft) = &mut slot.draft {
                    draft.append_entries(&appended);
                }
                slot.saved = Snapshot::from_manifest(&loaded.manifest);
                slot.stored = Some(loaded);
            } else {
                let manifest = &loaded.manifest;
                let index = storage
                    .collection
                    .playlist_order
                    .iter()
                    .position(|id| *id == manifest.id)
                    .ok_or_else(|| io::Error::other("Received playlist is missing from collection"))?;
                self.slots.insert(
                    index,
                    Slot {
                        name: manifest.name.clone(),
                        autosave: manifest.autosave,
                        saved: Snapshot::from_manifest(manifest),
                        id: manifest.id,
                        stored: Some(loaded),
                        dirty: false,
                        draft: None,
                        draft_deleted: Vec::new(),
                    },
                );
                if index <= self.active {
                    self.active += 1;
                }
            }
            progress.received += 1;
            if let Err(err) = request.notify_source(&storage.paths) {
                log::warn!("Could not deliver move receipt {}: {err}", request.id);
                progress.retry = true;
                progress.notice = Some(format!(
                    "Received \"{}\", but could not notify the source collection yet.",
                    request.snapshot.name
                ));
            }
            if (request.has_history_placement() || request.has_item_history_placement()) && !reserved {
                self.record_membership_edit();
            }
        }
        for request in outgoing {
            let storage = self.storage.as_ref().unwrap();
            if request.rejected(&storage.paths)? {
                continue;
            }
            if !request.has_receipt(&storage.paths)? {
                // Publication is idempotent and can resume after a crash. A
                // successful publication waits for the destination's wake-up,
                // not for another scan of the remote receipt every two seconds.
                if let Err(err) = request.ensure_published(&storage.paths) {
                    log::warn!("Could not send move request {}: {err}", request.id);
                    progress.notice = Some(format!(
                        "Could not send the move request for \"{}\". The original playlist is still here.",
                        request.snapshot.name
                    ));
                    progress.retry = true;
                }
                continue;
            }
            let index = self.slots.iter().position(|slot| slot.id == request.snapshot.id);
            if let Some(index) = index {
                let slot = &self.slots[index];
                if request.has_item_history_placement()
                    && (!slot.snapshot().same_contents(&slot.saved) || !slot.draft_deleted.is_empty())
                {
                    progress.notice =
                        Some(format!("Save playlist '{}' to finish its item move Undo or Redo", slot.name));
                    progress.retry = true;
                    continue;
                }
                let draft = if index == self.active { &live } else { slot.snapshot() };
                if slot.dirty || !draft.same_contents(&slot.saved) {
                    progress.notice = Some(format!(
                        "Could not finish moving \"{}\" because it has unsaved changes. The original playlist was kept.",
                        slot.name
                    ));
                    progress.retry = true;
                    continue;
                }
                let expected_after = if matches!(request.target, MoveTarget::Playlist(_)) {
                    Some(request.expected_source_after_items()?)
                } else {
                    None
                };
                if !slot.stored.as_ref().is_some_and(|stored| {
                    stored.manifest == request.snapshot || expected_after.as_ref() == Some(&stored.manifest)
                }) {
                    progress.notice = Some(format!(
                        "Could not finish moving \"{}\" because the source playlist changed after the request. The original playlist was kept.",
                        slot.name
                    ));
                    continue;
                }
                let loaded = PlaylistStore::new(&storage.paths, storage.collection.id, slot.id).load();
                if !loaded.as_ref().is_ok_and(|loaded| {
                    !loaded.externally_edited
                        && slot.stored.as_ref().is_some_and(|stored| stored.same_disk_version(loaded))
                }) {
                    progress.notice = Some(format!(
                        "Could not finish moving \"{}\" because the source playlist changed on disk. The original playlist was kept.",
                        slot.name
                    ));
                    continue;
                }
            }
            match request.target {
                MoveTarget::Collection => {
                    let allow_active = index == Some(self.active)
                        && request.has_history_placement()
                        && playback_idle
                        && live.same_contents(self.snapshot())
                        && live.same_contents(&self.slots[self.active].saved)
                        && self.slots[self.active].draft_deleted.is_empty();
                    if (index == Some(self.active) && !allow_active) || (index.is_some() && self.slots.len() <= 1) {
                        progress.notice = Some(format!(
                            "Playlist \"{}\" was received. Switch to another playlist to finish moving it.",
                            request.snapshot.name
                        ));
                        progress.retry = true;
                        continue;
                    }
                    if let Some(index) = index {
                        if !allow_active && self.slots[index].snapshot() != &self.slots[index].saved {
                            progress.notice = Some(format!(
                                "Could not finish moving \"{}\" because its playback state has unsaved changes.",
                                request.snapshot.name
                            ));
                            progress.retry = true;
                            continue;
                        }
                    }
                    if self.finish_playlist_move(&request, allow_active)? {
                        progress.finished += 1;
                        if allow_active {
                            // The player must replace its live workspace before another transfer.
                            progress.retry = true;
                            break;
                        }
                    } else {
                        progress.retry = true;
                    }
                }
                MoveTarget::Playlist(_) => {
                    let Some(index) = index else {
                        progress.notice = Some(format!(
                            "Could not finish moving items because the source playlist \"{}\" no longer exists.",
                            request.snapshot.name
                        ));
                        continue;
                    };
                    let draft = if index == self.active { &live } else { self.slots[index].snapshot() };
                    if index == self.active
                        && draft.current.and_then(|i| draft.ids.get(i)).is_some_and(|id| request.selected.contains(id))
                    {
                        progress.notice = Some(format!(
                            "Could not finish moving items from \"{}\" because one is currently open for playback. Open another item first.",
                            request.snapshot.name
                        ));
                        progress.retry = true;
                        continue;
                    }
                    let result = request.cleanup_source_items(&storage.paths).and_then(|done| {
                        if !done {
                            return Ok(None);
                        }
                        PlaylistStore::new(&storage.paths, storage.collection.id, request.snapshot.id).load().map(Some)
                    });
                    let loaded = match result {
                        Ok(Some(loaded)) => loaded,
                        Ok(None) => continue,
                        Err(err) => {
                            self.writable = false;
                            return Err(err);
                        }
                    };
                    let slot = &mut self.slots[index];
                    let removed: Vec<_> =
                        slot.saved.ids.iter().copied().filter(|id| request.selected.contains(id)).collect();
                    if request.has_item_history_placement() {
                        if index == self.active {
                            live = Snapshot::from_manifest(&loaded.manifest).with_playback_cursor(&live);
                            slot.draft = Some(live.clone());
                            progress.active_reconciled = true;
                        } else {
                            slot.draft = None;
                        }
                        progress.history_changed_playlists.push(slot.id);
                    } else if index == self.active {
                        live.remove_entries(&request.selected);
                        slot.draft = Some(live.clone());
                        progress.active_removed.extend(removed);
                    } else if let Some(draft) = &mut slot.draft {
                        draft.remove_entries(&request.selected);
                    }
                    slot.saved = Snapshot::from_manifest(&loaded.manifest);
                    slot.stored = Some(loaded);
                    progress.finished += 1;
                    if request.has_item_history_placement() && !reserved {
                        self.record_membership_edit();
                    }
                }
            }
        }
        Ok(())
    }

    /// Initial integration: the source remains open, while the destination
    /// must be closed. Never replace a playlist identity in another live workspace.
    pub(crate) fn resolve_keep_both_closed_destination(
        &mut self,
        attempt: uuid::Uuid,
        live: &Snapshot,
    ) -> io::Result<()> {
        use super::collections::transfer::MoveRequest;
        self.check_pending_history_edit()?;
        if !self.writable || self.temporary || self.dirty || self.has_deferred_restore_undo() {
            return Err(io::Error::other("Save collection changes and finish pending Undo or Redo first"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("The source collection is unavailable"))?;
        let paths = storage.paths.clone();
        let source = storage.collection.id;
        let request = MoveRequest::source_request(&paths, source, attempt)?
            .ok_or_else(|| io::Error::other("The original move request is missing"))?;
        let index = self
            .playlist_index(request.snapshot.id)
            .ok_or_else(|| io::Error::other("The original playlist is missing"))?;
        let slot = &self.slots[index];
        if slot.dirty
            || !slot.snapshot().same_contents(&slot.saved)
            || (index == self.active && !live.same_contents(&slot.saved))
        {
            return Err(io::Error::other("Save the original playlist before resolving the move"));
        }
        if Self::read_collection(&paths, source)? != storage.collection {
            return Err(io::Error::other("The source collection changed on disk; reopen it first"));
        }
        match fs::symlink_metadata(paths.collection_dir(request.destination)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let already_retained = request.source_retained(&paths)?;
                request.retain_source_with_missing_destination(&paths)?;
                if !already_retained {
                    self.record_membership_edit();
                }
                return Ok(());
            }
            Err(err) => return Err(err),
            Ok(_) => {}
        }
        // Do not open the destination through Library: opening it can process
        // pending transfers. Keep its owner lock until all disk writes finish.
        Self::read_collection(&paths, request.destination)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths.collection_dir(request.destination).join("collection.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Close the destination collection before resolving the move",
                ));
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        let already_resolved = request.manually_resolved(&paths)?;
        let result = request.commit_keep_both_destination(&paths);
        // Once committed, the old queued move cannot be replayed as a normal
        // move. Use the existing conservative collection history boundary.
        if !already_resolved && request.manually_resolved(&paths)? {
            self.record_membership_edit();
        }
        result
    }

    pub(crate) fn can_offer_destination_move_resolution(&self, attempt: uuid::Uuid) -> bool {
        use super::collections::transfer::{self, MoveTarget};
        let Some(storage) = self.storage.as_ref().filter(|_| self.writable && !self.temporary) else {
            return false;
        };
        transfer::incoming_move_status_requests(&storage.paths, storage.collection.id).is_ok_and(|requests| {
            requests.iter().any(|request| {
                request.id == attempt
                    && request.target == MoveTarget::Collection
                    && !request.has_history_placement()
                    && request.resolution_has_receipt(&storage.paths).unwrap_or(false)
                    && self.playlist_index(request.snapshot.id).is_some_and(|index| index != self.active)
            })
        })
    }

    /// Replace only an inactive workspace; never change the decoder's live identity.
    pub(crate) fn resolve_destination_move(&mut self, attempt: uuid::Uuid) -> io::Result<PlaylistId> {
        use super::collections::transfer::{self, MoveTarget};
        self.check_pending_history_edit()?;
        if !self.writable || self.temporary || self.dirty || self.has_deferred_restore_undo() {
            return Err(io::Error::other("Save collection changes and finish pending Undo or Redo first"));
        }
        let storage =
            self.storage.as_ref().ok_or_else(|| io::Error::other("The destination collection is unavailable"))?;
        let paths = storage.paths.clone();
        let destination = storage.collection.id;
        let before = storage.collection.clone();
        let request = transfer::incoming_move_status_requests(&paths, destination)?
            .into_iter()
            .find(|request| request.id == attempt)
            .ok_or_else(|| io::Error::other("The received move is no longer pending"))?;
        if request.target != MoveTarget::Collection
            || request.has_history_placement()
            || !request.resolution_has_receipt(&paths)?
        {
            return Err(io::Error::other("Only received whole-playlist moves can be resolved here"));
        }
        let old = request.snapshot.id;
        let index = self.playlist_index(old).ok_or_else(|| io::Error::other("The received playlist is missing"))?;
        let slot = &self.slots[index];
        if index == self.active || slot.dirty || !slot.snapshot().same_contents(&slot.saved) {
            return Err(io::Error::other("Switch to another playlist and save changes before resolving the move"));
        }
        if Self::read_collection(&paths, destination)? != before {
            return Err(io::Error::other("The destination collection changed on disk; reopen it first"));
        }
        let source_lock = match fs::symlink_metadata(paths.collection_dir(request.source)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
            Ok(_) => {
                Self::read_collection(&paths, request.source)?;
                let lock = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(paths.collection_dir(request.source).join("collection.lock"))?;
                match lock.try_lock() {
                    Ok(()) => Some(lock),
                    Err(std::fs::TryLockError::WouldBlock) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Close the source collection before resolving the move",
                        ));
                    }
                    Err(std::fs::TryLockError::Error(err)) => return Err(err),
                }
            }
        };
        let result = if source_lock.is_some() {
            request.commit_keep_both_destination(&paths)
        } else {
            request.keep_destination_with_missing_source(&paths)
        };
        // A failed commit may have replaced membership already. Never save
        // the old workspace after an ambiguous outcome.
        let refreshed = (|| -> io::Result<()> {
            result?;
            let after = Self::read_collection(&paths, destination)?;
            let new =
                *after.playlist_order.get(index).ok_or_else(|| io::Error::other("Replacement playlist is missing"))?;
            let mut expected = before.clone();
            expected.playlist_order[index] = new;
            if new == old || after != expected {
                return Err(io::Error::other("Unexpected collection membership after resolution"));
            }
            let loaded = PlaylistStore::new(&paths, destination, new).load()?;
            if loaded.externally_edited {
                return Err(io::Error::other("Replacement playlist changed on disk"));
            }
            self.slots[index] = Slot {
                id: new,
                name: loaded.manifest.name.clone(),
                autosave: loaded.manifest.autosave,
                saved: Snapshot::from_manifest(&loaded.manifest),
                stored: Some(loaded),
                dirty: false,
                draft: None,
                draft_deleted: Vec::new(),
            };
            self.storage.as_mut().unwrap().collection = after;
            self.record_membership_edit();
            Ok(())
        })();
        if let Err(err) = refreshed {
            self.writable = false;
            return Err(io::Error::other(format!("{err}; reopen the collection before further changes")));
        }
        Ok(old)
    }

    /// Advisory UI eligibility only; the resolver repeats its safety checks.
    pub(crate) fn can_offer_source_move_resolution(&self, attempt: uuid::Uuid) -> bool {
        use super::collections::transfer::{MoveRequest, MoveTarget};
        let Some(storage) = self.storage.as_ref().filter(|_| self.writable && !self.temporary) else {
            return false;
        };
        let Ok(Some(request)) = MoveRequest::source_request(&storage.paths, storage.collection.id, attempt) else {
            return false;
        };
        request.target == MoveTarget::Collection
            && !request.has_history_placement()
            && (request.resolution_has_receipt(&storage.paths).unwrap_or(false)
                || matches!(fs::symlink_metadata(storage.paths.collection_dir(request.destination)),
                    Err(err) if err.kind() == io::ErrorKind::NotFound))
    }

    /// Inspect pending moves without importing, acknowledging or removing anything.
    pub fn move_pending_summary(&self, inbound: bool) -> io::Result<Vec<(String, String, uuid::Uuid, bool)>> {
        use super::collections::transfer::{self, MoveTarget};
        let Some(storage) = self.storage.as_ref().filter(|_| !self.temporary) else { return Ok(Vec::new()) };
        let paths = &storage.paths;
        let mut rows = Vec::new();
        let requests = if inbound {
            transfer::incoming_move_status_requests(paths, storage.collection.id)?
        } else {
            transfer::outgoing_move_status_requests(paths, storage.collection.id)?
        };
        for request in requests {
            let other = if inbound { request.source } else { request.destination };
            let other_name =
                Self::read_collection(paths, other).map(|c| c.name).unwrap_or_else(|_| "Unavailable collection".into());
            let direction = if inbound { "from" } else { "to" };
            let label = match request.target {
                MoveTarget::Collection => {
                    format!("Move playlist \"{}\" {direction} {other_name}", request.snapshot.name)
                }
                MoveTarget::Playlist(_) => format!(
                    "Move {} item(s) {direction} {other_name} (source: {})",
                    request.selected.len(),
                    request.snapshot.name
                ),
            };
            if request.manual_cleanup_pending(paths)? {
                rows.push((
                    label,
                    "Move resolved manually, but old playlist files still need cleanup. Close the destination collection and resolve the move again.".into(),
                    request.id,
                    false,
                ));
                continue;
            }
            if request.source_retained(paths)? {
                rows.push((
                    label,
                    "The original playlist was retained manually. This received playlist still needs resolution."
                        .into(),
                    request.id,
                    false,
                ));
                continue;
            }
            let receipt = match request.has_receipt(paths) {
                Ok(receipt) => receipt,
                Err(err) => {
                    log::warn!("Could not inspect move confirmation {}: {err}", request.id);
                    rows.push((
                        label,
                        "Could not verify that the destination saved the move. The original items will be kept.".into(),
                        request.id,
                        false,
                    ));
                    continue;
                }
            };
            let started = request.import_started(paths)?;
            let cancelling = request.cancellation_requested(paths)?;
            let rejected = request.rejected(paths)?;
            let can_cancel = self.writable && !receipt && !started && !rejected && (inbound || !cancelling);
            let status = if rejected {
                "Move rejected; waiting to notify the source collection"
            } else if cancelling && !receipt && !started {
                "Cancellation requested; waiting for the destination to confirm"
            } else if !self.writable {
                "Waiting for this collection to be opened for editing"
            } else if self.dirty {
                "Waiting for collection changes to be saved"
            } else if inbound {
                if receipt {
                    if !paths.collection_manifest(request.source).is_file() {
                        "Items saved, but the source collection is unavailable. Recovery required; keep both transaction records."
                    } else if request.verify_source_intent(paths).is_err() {
                        "Items saved, but the original move request is missing or invalid. Recovery required."
                    } else {
                        "Items saved; open the source collection and check its pending moves to finish removal of the originals."
                    }
                } else if request.target == MoveTarget::Collection
                    && self.slots.iter().any(|slot| {
                        slot.id != request.snapshot.id && slot.name.eq_ignore_ascii_case(&request.snapshot.name)
                    })
                {
                    "A playlist with this name already exists here"
                } else if let MoveTarget::Playlist(id) = request.target {
                    match self.slots.iter().find(|slot| slot.id == id) {
                        None => "The destination playlist no longer exists",
                        Some(slot) if slot.dirty => "Waiting for destination playlist changes to be saved",
                        Some(_) => "Waiting for automatic processing",
                    }
                } else {
                    "Waiting for automatic processing"
                }
            } else if !receipt {
                if !paths.collection_manifest(request.destination).is_file() {
                    "The destination collection is unavailable; the original items are kept"
                } else {
                    "Waiting for the destination to save the move"
                }
            } else if let Some(index) = self.slots.iter().position(|slot| slot.id == request.snapshot.id) {
                let slot = &self.slots[index];
                if slot.dirty || !slot.snapshot().same_contents(&slot.saved) {
                    "The destination saved the move, but the original playlist has unsaved changes"
                } else if !slot.stored.as_ref().is_some_and(|stored| {
                    stored.manifest == request.snapshot
                        || request.expected_source_after_items().is_ok_and(|after| stored.manifest == after)
                }) {
                    if request.check_keep_both_playlists(paths).is_ok() {
                        "The original playlist changed after the move was requested; both saved playlists still exist"
                    } else {
                        "The original playlist changed after the move was requested; it has been kept"
                    }
                } else if request.target == MoveTarget::Collection && self.slots.len() <= 1 {
                    "Create another playlist in this collection and switch to it to finish moving this playlist"
                } else if index == self.active
                    && request.target == MoveTarget::Collection
                    && !request.has_history_placement()
                {
                    "The destination saved the playlist; switch to another playlist to finish moving it"
                } else if index == self.active
                    && slot
                        .snapshot()
                        .current
                        .and_then(|i| slot.snapshot().ids.get(i))
                        .is_some_and(|id| request.selected.contains(id))
                {
                    "One of the items is open for playback; open another item to finish moving it"
                } else {
                    "The destination saved the move; waiting to remove the original items"
                }
            } else {
                "The destination saved the move; waiting to verify source removal"
            };
            let status = if inbound
                && receipt
                && !rejected
                && request.target == MoveTarget::Collection
                && !request.has_history_placement()
                && request.verify_source_intent(paths).is_ok()
            {
                match Self::read_collection(paths, request.source) {
                    Ok(source) if source.active_playlist == Some(request.snapshot.id) => {
                        if source.playlist_order.len() <= 1 {
                            format!("Create another playlist in '{}' and switch to it to finish the move", source.name)
                        } else {
                            format!("Waiting for you to switch to another playlist in '{}'", source.name)
                        }
                    }
                    _ => status.into(),
                }
            } else {
                status.into()
            };
            rows.push((label, status, request.id, can_cancel));
        }
        Ok(rows)
    }

    /// Read transfer status only on opening/refreshing Recycle Bin or on a
    /// transfer notification. Never read all these manifests from render().
    pub(crate) fn restore_request_summary(&self) -> io::Result<Vec<RestoreRequestRow>> {
        use super::collections::trash::{self, QueuedRestoreTarget};
        let Some(storage) = &self.storage else { return Ok(Vec::new()) };
        if self.temporary {
            return Ok(Vec::new());
        }
        let mut rows = Vec::new();
        for inbound in [true, false] {
            for row in trash::queued_restore_summaries(&storage.paths, storage.collection.id, inbound)? {
                let request = row.request;
                let peer = if inbound { request.record.collection } else { request.destination };
                let peer_name = Self::read_collection(&storage.paths, peer)
                    .map(|collection| collection.name)
                    .unwrap_or_else(|_| format!("Unavailable collection ({peer})"));
                let source_name = &request.record.playlist().name;
                let mut status = row.status.to_owned();
                let target = match &request.target {
                    QueuedRestoreTarget::Playlist { name } => {
                        let name = name.as_deref().unwrap_or(source_name);
                        if inbound
                            && row.can_cancel
                            && self.slots.iter().any(|slot| {
                                slot.name.eq_ignore_ascii_case(name) || slot.id == request.record.playlist().id
                            })
                        {
                            status = format!("Playlist name or identity already in use: {name}");
                        }
                        format!("Playlist: {name}")
                    }
                    QueuedRestoreTarget::Items { playlist, selected } => {
                        let name = if inbound {
                            let slot = self.slots.iter().find(|slot| slot.id == *playlist);
                            if row.can_cancel {
                                if slot.is_none() {
                                    status = "Destination playlist is no longer available".into();
                                } else if self.dirty || slot.is_some_and(|slot| slot.dirty) {
                                    status = "Waiting for destination changes to be saved".into();
                                }
                            }
                            slot.map(|slot| slot.name.clone())
                        } else {
                            fs::read(storage.paths.playlist_manifest(request.destination, *playlist))
                                .ok()
                                .and_then(|bytes| serde_json::from_slice::<PlaylistManifest>(&bytes).ok())
                                .filter(|manifest| manifest.id == *playlist && manifest.validate().is_ok())
                                .map(|manifest| manifest.name)
                        }
                        .unwrap_or_else(|| format!("Unavailable playlist ({playlist})"));
                        format!("{} item(s) from {source_name} → {name}", selected.len())
                    }
                };
                rows.push(RestoreRequestRow {
                    operation: request.operation,
                    deletion: request.record.id,
                    inbound,
                    label: format!("{target} - {} {peer_name}", if inbound { "from" } else { "to" }),
                    status,
                    can_cancel: self.writable && row.can_cancel,
                });
            }
        }
        Ok(rows)
    }

    /// Request cancellation from the source, or reject from the destination.
    /// A successful outgoing call means the request was delivered, not that
    /// cancellation won the race against the destination's write intent.
    pub(crate) fn cancel_pending_restore(&mut self, inbound: bool, operation: uuid::Uuid) -> io::Result<bool> {
        self.check_pending_history_edit()?;
        self.cancel_pending_restore_inner(inbound, operation)
    }

    // History replay already owns the reservation. Only the public entry
    // point checks for conflicting user actions.
    fn cancel_pending_restore_inner(&mut self, inbound: bool, operation: uuid::Uuid) -> io::Result<bool> {
        use super::collections::trash::{self, TrashStore};
        if !self.writable || self.temporary {
            return Ok(false);
        }
        // An I/O error can leave a durable cancellation awaiting publication.
        // Schedule a reconciliation even when the immediate call fails.
        self.retry_transfers(true);
        let Some(storage) = self.storage.as_ref() else { return Ok(false) };
        let result = if inbound {
            let request = trash::pending_queued_requests(&storage.paths, storage.collection.id)?
                .into_iter()
                .find(|request| request.operation == operation);
            match request {
                Some(request) => trash::reject_queued_restore(&storage.paths, &request)?,
                None => false,
            }
        } else {
            let index_path = storage.paths.index();
            let config =
                index_path.parent().and_then(|p| p.parent()).ok_or_else(|| io::Error::other("Missing library root"))?;
            let (paths, index, _lock) = Self::open_index(config, false)?;
            TrashStore::new(&paths, storage.collection.id).cancel_queued_restore(&paths, &index, operation)?
        };
        Ok(result)
    }

    pub fn cancel_pending_move(&mut self, inbound: bool, id: uuid::Uuid) -> io::Result<bool> {
        self.check_pending_history_edit()?;
        if !self.writable || self.temporary {
            return Ok(false);
        }
        let Some(storage) = self.storage.as_mut() else { return Ok(false) };
        let Some(request) = super::collections::transfer::requests(&storage.paths, storage.collection.id, inbound)?
            .into_iter()
            .find(|request| request.id == id)
        else {
            return Ok(false);
        };
        if inbound { request.reject(&storage.paths) } else { request.request_cancel(&storage.paths) }
    }

    /// Read-only snapshot for the Transactions menu, never part of periodic polling.
    pub(crate) fn replay_inventory(&self) -> io::Result<super::collections::replay::ReplayInventory> {
        let Some(storage) = self.storage.as_ref().filter(|_| !self.temporary) else {
            return Ok(super::collections::replay::ReplayInventory::default());
        };
        super::collections::replay::inventory(&storage.paths, storage.collection.id)
    }

    pub(crate) fn visible_replay_inventory(&self) -> io::Result<super::collections::replay::ReplayInventory> {
        let Some(storage) = self.storage.as_ref().filter(|_| !self.temporary) else {
            return Ok(super::collections::replay::ReplayInventory::default());
        };
        super::collections::replay::visible_inventory(&storage.paths, storage.collection.id)
    }

    pub(crate) fn transfer_history(&self) -> io::Result<Vec<super::collections::transaction_history::HistoryRow>> {
        let Some(storage) = self.storage.as_ref().filter(|_| !self.temporary) else { return Ok(Vec::new()) };
        super::collections::transaction_history::visible(&storage.paths, storage.collection.id)
    }

    // Consumed by the collection properties UI in C.3.2b.
    #[allow(dead_code)]
    pub(crate) fn collection_thumbnail_overrides(
        &self,
    ) -> io::Result<super::collections::thumbnail_quality::ThumbnailOverrides> {
        if let Some(storage) = self.storage.as_ref().filter(|_| !self.temporary) {
            return super::collections::thumbnail_quality::load(&storage.paths, storage.collection.id);
        }
        if let Some((paths, id)) = &self.read_only_quality_origin {
            return super::collections::thumbnail_quality::load(paths, *id);
        }
        Ok(Default::default())
    }

    #[allow(dead_code)]
    pub(crate) fn set_collection_thumbnail_overrides(
        &mut self,
        overrides: super::collections::thumbnail_quality::ThumbnailOverrides,
    ) -> io::Result<()> {
        let storage = self
            .storage
            .as_ref()
            .filter(|_| self.writable && !self.temporary)
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "Reopen the collection for editing"))?;
        // Do not silently overwrite malformed settings.
        super::collections::thumbnail_quality::load(&storage.paths, storage.collection.id)?;
        super::collections::thumbnail_quality::save(&storage.paths, storage.collection.id, overrides)
    }

    // Used by the import rules properties UI.
    #[allow(dead_code)]
    pub(crate) fn collection_import_overrides(&self) -> io::Result<super::collections::import_rules::ImportOverrides> {
        if let Some(storage) = self.storage.as_ref().filter(|_| !self.temporary) {
            return super::collections::import_rules::load(&storage.paths, storage.collection.id);
        }
        if let Some((paths, id)) = &self.read_only_quality_origin {
            return super::collections::import_rules::load(paths, *id);
        }
        Ok(Default::default())
    }

    #[allow(dead_code)]
    pub(crate) fn set_collection_import_overrides(
        &mut self,
        overrides: super::collections::import_rules::ImportOverrides,
    ) -> io::Result<()> {
        let storage = self
            .storage
            .as_ref()
            .filter(|_| self.writable && !self.temporary)
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "Reopen the collection for editing"))?;
        // Do not silently overwrite malformed settings.
        super::collections::import_rules::load(&storage.paths, storage.collection.id)?;
        super::collections::import_rules::save(&storage.paths, storage.collection.id, overrides)
    }

    pub(crate) fn transaction_history_retention_days(&self) -> io::Result<u16> {
        let storage = self
            .storage
            .as_ref()
            .filter(|_| !self.temporary)
            .ok_or_else(|| io::Error::other("No persistent collection"))?;
        super::collections::transaction_history::retention_days(&storage.paths, storage.collection.id)
    }

    pub(crate) fn set_transaction_history_retention_days(&mut self, days: u16) -> io::Result<()> {
        let storage = self
            .storage
            .as_ref()
            .filter(|_| self.writable && !self.temporary)
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "Reopen the collection for editing"))?;
        super::collections::transaction_history::set_retention_days(&storage.paths, storage.collection.id, days)?;
        self.last_transaction_history_cleanup = None;
        Ok(())
    }

    fn maintain_transaction_history(&mut self) {
        if !self.writable
            || self.temporary
            || self
                .last_transaction_history_cleanup
                .is_some_and(|last| last.elapsed() < std::time::Duration::from_secs(86_400))
        {
            return;
        }
        let Some(storage) = self.storage.as_ref() else { return };
        // Throttle even failed scans; never repeat filesystem scans on every UI tick.
        self.last_transaction_history_cleanup = Some(std::time::Instant::now());
        if let Err(err) = super::collections::transaction_history::expire_history(
            &storage.paths,
            storage.collection.id,
            std::time::SystemTime::now(),
        ) {
            log::warn!("Could not expire transaction history: {err}");
        }
    }

    pub(crate) fn dismiss_transfer_history(&self, key: Option<&str>) -> io::Result<usize> {
        let storage = self
            .storage
            .as_ref()
            .filter(|_| self.writable && !self.temporary)
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "Reopen the collection for editing"))?;
        super::collections::transaction_history::dismiss(&storage.paths, storage.collection.id, key)
    }

    pub(crate) fn dismiss_replay_history(&self, attempt: Option<uuid::Uuid>) -> io::Result<usize> {
        let storage = self
            .storage
            .as_ref()
            .filter(|_| self.writable && !self.temporary)
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "Reopen the collection for editing"))?;
        super::collections::replay::dismiss_history(&storage.paths, storage.collection.id, attempt)
    }

    pub(crate) fn replay_collection_name(&self, id: CollectionId) -> String {
        if let Some(storage) = &self.storage {
            if storage.collection.id == id {
                return storage.collection.name.clone();
            }
            if let Ok(collection) = Self::read_collection(&storage.paths, id) {
                return collection.name;
            }
        }
        format!("Unavailable collection ({id})")
    }

    pub fn inbox_pending_summary(&self) -> io::Result<Vec<(String, String)>> {
        let Some(storage) = self.storage.as_ref().filter(|_| !self.temporary) else { return Ok(Vec::new()) };
        let ready = if !self.writable {
            "Waiting for this collection to be opened for editing"
        } else if self.dirty {
            "Waiting for collection changes to be saved"
        } else {
            "Waiting for automatic processing"
        };
        super::collections::inbox::describe_pending(
            &storage.paths,
            storage.collection.id,
            |target| {
                let Some(slot) = self.slots.iter().find(|slot| slot.id == target) else {
                    return (target.to_string(), "The destination playlist is no longer in this collection".into());
                };
                let status = if !self.writable || self.dirty {
                    ready.into()
                } else if slot.dirty {
                    "Waiting for playlist changes to be saved".into()
                } else {
                    match PlaylistStore::new(&storage.paths, storage.collection.id, target).load() {
                        Ok(loaded)
                            if !loaded.externally_edited
                                && slot.stored.as_ref().is_some_and(|stored| stored.same_disk_version(&loaded)) =>
                        {
                            ready.into()
                        }
                        Ok(_) => "Destination playlist changed on disk".into(),
                        Err(err) => {
                            log::warn!("Could not read destination playlist {target}: {err}");
                            "Could not read the saved destination playlist".into()
                        }
                    }
                };
                (slot.name.clone(), status)
            },
            ready,
        )
    }

    /// Import new playlists without replacing the live workspace or its drafts.
    /// Existing slot indices remain stable. Only the collection owner may write.
    pub fn poll_inbox(&mut self, active_added: &mut Vec<PlaylistEntry>) -> io::Result<usize> {
        if self.has_pending_remote_history() {
            return Ok(0);
        }
        if !self.writable || self.temporary || self.dirty {
            return Ok(0);
        }
        let Some(storage) = self.storage.as_mut() else { return Ok(0) };
        let inbox = storage.paths.collection_dir(storage.collection.id).join("inbox");
        let entries = match fs::read_dir(inbox) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        let mut pending = false;
        for entry in entries {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "json" || ext == "items")
                && entry.file_type()?.is_file()
            {
                pending = true;
                break;
            }
        }
        if !pending {
            return Ok(0);
        }
        let result = (|| {
            let disk: CollectionManifest =
                serde_json::from_slice(&fs::read(storage.paths.collection_manifest(storage.collection.id))?)?;
            if disk != storage.collection {
                return Err(io::Error::other("Collection changed on disk; reopen before importing"));
            }
            let old_len = self.slots.len();
            if !disk.playlist_order.iter().copied().eq(self.slots.iter().map(|slot| slot.id)) {
                return Err(io::Error::other("Playlist order changed; reopen before importing"));
            }
            super::collections::inbox::import_pending(&storage.paths, &mut storage.collection)?;
            let mut added = Vec::new();
            for &id in &storage.collection.playlist_order[old_len..] {
                let loaded = PlaylistStore::new(&storage.paths, storage.collection.id, id).load()?;
                let manifest = &loaded.manifest;
                let saved = Snapshot {
                    sources: manifest.entries.iter().map(|entry| entry.source.clone()).collect(),
                    ids: manifest.entries.iter().map(|entry| entry.id).collect(),
                    custom_titles: manifest
                        .entries
                        .iter()
                        .enumerate()
                        .filter_map(|(i, entry)| entry.custom_title.clone().map(|title| (i, title)))
                        .collect(),
                    thumbnail_selections: manifest
                        .entries
                        .iter()
                        .enumerate()
                        .filter_map(|(i, entry)| entry.thumbnail_selection.map(|selection| (i, selection)))
                        .collect(),
                    current: manifest.current.and_then(|id| manifest.entries.iter().position(|entry| entry.id == id)),
                    artwork: manifest.artwork.clone(),
                    thumbnail_quality: manifest.thumbnail_quality,
                    import_rules: manifest.import_rules,
                    position: manifest.position,
                };
                if loaded.externally_edited {
                    return Err(io::Error::other("Imported playlist changed on disk"));
                }
                added.push(Slot {
                    name: manifest.name.clone(),
                    autosave: manifest.autosave,
                    saved,
                    id,
                    stored: Some(loaded),
                    dirty: false,
                    draft: None,
                    draft_deleted: Vec::new(),
                });
            }
            let count = added.len();
            self.slots.extend(added);
            let active = self.active;
            let slots = std::cell::RefCell::new(&mut self.slots);
            let imported = super::collections::inbox::import_items(
                &storage.paths,
                &storage.collection,
                |loaded| {
                    slots.borrow().iter().any(|slot| {
                        slot.id == loaded.manifest.id
                            && !slot.dirty
                            && slot.stored.as_ref().is_some_and(|stored| stored.same_disk_version(loaded))
                    })
                },
                |loaded| {
                    let manifest = &loaded.manifest;
                    if let Some((index, slot)) =
                        slots.borrow_mut().iter_mut().enumerate().find(|(_, slot)| slot.id == manifest.id)
                    {
                        let previous: std::collections::HashSet<_> = slot.saved.ids.iter().copied().collect();
                        let appended: Vec<_> =
                            manifest.entries.iter().filter(|e| !previous.contains(&e.id)).cloned().collect();
                        if let Some(draft) = &mut slot.draft {
                            for entry in &appended {
                                let index = draft.sources.len();
                                draft.sources.push(entry.source.clone());
                                draft.ids.push(entry.id);
                                if let Some(title) = &entry.custom_title {
                                    draft.custom_titles.insert(index, title.clone());
                                }
                                if let Some(selection) = entry.thumbnail_selection {
                                    draft.thumbnail_selections.insert(index, selection);
                                }
                            }
                        }
                        if index == active {
                            active_added.extend(appended);
                        }
                        slot.saved = Snapshot {
                            sources: manifest.entries.iter().map(|e| e.source.clone()).collect(),
                            ids: manifest.entries.iter().map(|e| e.id).collect(),
                            custom_titles: manifest
                                .entries
                                .iter()
                                .enumerate()
                                .filter_map(|(i, e)| e.custom_title.clone().map(|t| (i, t)))
                                .collect(),
                            thumbnail_selections: manifest
                                .entries
                                .iter()
                                .enumerate()
                                .filter_map(|(i, entry)| entry.thumbnail_selection.map(|selection| (i, selection)))
                                .collect(),
                            current: manifest.current.and_then(|id| manifest.entries.iter().position(|e| e.id == id)),
                            artwork: manifest.artwork.clone(),
                            thumbnail_quality: manifest.thumbnail_quality,
                            import_rules: manifest.import_rules,
                            position: manifest.position,
                        };
                        slot.stored = Some(loaded);
                    }
                },
            )?;
            Ok(count + imported)
        })();
        if result.is_err() {
            // An import may have committed the collection before failing to load
            // its slots. Never let a stale workspace overwrite that manifest.
            self.writable = false;
        }
        result
    }

    pub fn inbox_playlist_choices(config: &Path, target: CollectionId) -> io::Result<Vec<(PlaylistId, String)>> {
        let (paths, index, _lock) = Self::open_index(config, false)?;
        if !index.collection_order.contains(&target) {
            return Err(io::Error::other("Destination collection no longer exists"));
        }
        let collection = Self::read_collection(&paths, target)?;
        collection
            .playlist_order
            .into_iter()
            .map(|id| {
                let manifest: PlaylistManifest =
                    serde_json::from_slice(&fs::read(paths.playlist_manifest(target, id))?)?;
                manifest.validate().map_err(io::Error::other)?;
                if manifest.id != id {
                    return Err(io::Error::other("Invalid destination playlist ID"));
                }
                Ok((id, manifest.name))
            })
            .collect()
    }

    /// Stage a cross-instance move without changing either playlist. The source
    /// owner must later finish it only after a matching durable receipt.
    #[cfg(test)]
    pub(crate) fn queue_move(
        &mut self,
        destination: CollectionId,
        target: super::collections::transfer::MoveTarget,
        snapshot: &Snapshot,
        indices: &[usize],
    ) -> io::Result<()> {
        let index = self.active;
        self.queue_move_at(index, destination, target, snapshot, indices).map(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn queue_inactive_playlist_move(&mut self, id: PlaylistId, destination: CollectionId) -> io::Result<()> {
        let index = self.inactive_move_index(id)?;
        let snapshot = self.slots[index].snapshot().clone();
        self.queue_move_at(index, destination, super::collections::transfer::MoveTarget::Collection, &snapshot, &[])
            .map(|_| ())
    }

    fn queue_move_at(
        &mut self,
        index: usize,
        destination: CollectionId,
        target: super::collections::transfer::MoveTarget,
        snapshot: &Snapshot,
        indices: &[usize],
    ) -> io::Result<super::collections::transfer::MoveRequest> {
        use super::collections::transfer::{MoveRequest, MoveTarget};
        if !self.writable || self.temporary {
            return Err(io::Error::other("The source collection must be open for editing"));
        }
        if matches!(target, MoveTarget::Collection) && self.slots.len() < 2 {
            return Err(io::Error::other("Cannot move the last playlist in a collection"));
        }
        let saved = &self.slots[index].saved;
        if snapshot.sources != saved.sources
            || snapshot.ids != saved.ids
            || snapshot.custom_titles != saved.custom_titles
            || snapshot.thumbnail_selections != saved.thumbnail_selections
            || snapshot.artwork != saved.artwork
            || snapshot.thumbnail_quality != saved.thumbnail_quality
            || snapshot.import_rules != saved.import_rules
        {
            return Err(io::Error::other("Save the source playlist before moving"));
        }
        if matches!(target, MoveTarget::Playlist(_))
            && (indices.is_empty()
                || indices.iter().any(|&i| i >= snapshot.ids.len())
                || indices.windows(2).any(|w| w[0] >= w[1]))
        {
            return Err(io::Error::other("The selected items have changed; select them again"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("The source collection is unavailable"))?;
        if destination == storage.collection.id {
            return Err(io::Error::other("Choose another collection"));
        }
        let dest = Self::read_collection(&storage.paths, destination)?;
        if let MoveTarget::Playlist(id) = target {
            if !dest.playlist_order.contains(&id) {
                return Err(io::Error::other("The destination playlist no longer exists"));
            }
        }
        let selected: Vec<_> = if matches!(target, MoveTarget::Collection) {
            Vec::new()
        } else {
            indices.iter().map(|&i| snapshot.ids[i]).collect()
        };
        self.check_move_source(
            self.slots[index].id,
            if matches!(target, MoveTarget::Collection) { None } else { Some(&selected) },
        )?;
        if index == self.active {
            self.capture(snapshot.clone(), true, true);
        }
        self.flush()?;
        let storage = self.storage.as_ref().unwrap();
        let loaded = self.slots[index]
            .stored
            .as_ref()
            .ok_or_else(|| io::Error::other("Save the source playlist before moving"))?;
        let request = MoveRequest::new(storage.collection.id, destination, target, loaded.manifest.clone(), selected)?;
        request.stage(&storage.paths, loaded)?;
        // If publication fails, the durable source intent remains available for retry.
        request.publish(&storage.paths)?;
        Ok(request)
    }

    pub fn queue_item_copy(
        config: &Path,
        collection: CollectionId,
        target: PlaylistId,
        source: &Snapshot,
        indices: &[usize],
    ) -> io::Result<(uuid::Uuid, Vec<PlaylistItemId>)> {
        if indices.is_empty()
            || indices.iter().any(|&i| i >= source.sources.len())
            || indices.windows(2).any(|w| w[0] >= w[1])
        {
            return Err(io::Error::other("Invalid playlist selection"));
        }
        let (paths, index, _lock) = Self::open_index(config, false)?;
        if !index.collection_order.contains(&collection)
            || !Self::read_collection(&paths, collection)?.playlist_order.contains(&target)
        {
            return Err(io::Error::other("Destination playlist no longer exists"));
        }
        let entries: Vec<_> = indices
            .iter()
            .map(|&i| PlaylistEntry {
                id: PlaylistItemId::new(),
                source: source.sources[i].clone(),
                custom_title: source.custom_titles.get(&i).cloned(),
                thumbnail_selection: source.thumbnail_selections.get(&i).copied(),
            })
            .collect();
        let ids = entries.iter().map(|entry| entry.id).collect();
        let request = super::collections::inbox::enqueue_items(&paths, collection, target, entries)?;
        Ok((request, ids))
    }

    #[cfg(test)]
    pub fn queue_playlist_copy(
        config: &Path,
        target: CollectionId,
        name: &str,
        autosave: bool,
        snapshot: Snapshot,
    ) -> io::Result<(PlaylistId, Vec<PlaylistItemId>)> {
        let result = Self::queue_playlist_copy_with_result(config, target, name, autosave, snapshot)?;
        Ok((result.manifest.id, result.manifest.entries.iter().map(|entry| entry.id).collect()))
    }

    pub(crate) fn queue_playlist_copy_with_result(
        config: &Path,
        target: CollectionId,
        name: &str,
        autosave: bool,
        mut snapshot: Snapshot,
    ) -> io::Result<super::collections::inbox::CopyResult> {
        if snapshot.ids.len() != snapshot.sources.len() {
            return Err(io::Error::other("Invalid source playlist"));
        }
        snapshot.normalize();
        let (paths, index, _index_lock) = Self::open_index(config, false)?;
        if !index.collection_order.contains(&target) {
            return Err(io::Error::other("Destination collection no longer exists"));
        }
        let mut manifest = PlaylistManifest::new(name.to_owned());
        manifest.autosave = autosave;
        manifest.artwork = snapshot.artwork.clone();
        manifest.thumbnail_quality = snapshot.thumbnail_quality;
        manifest.import_rules = snapshot.import_rules;
        manifest.entries = snapshot
            .sources
            .into_iter()
            .enumerate()
            .map(|(i, source)| PlaylistEntry {
                id: PlaylistItemId::new(),
                source,
                custom_title: snapshot.custom_titles.get(&i).cloned(),
                thumbnail_selection: snapshot.thumbnail_selections.get(&i).copied(),
            })
            .collect();
        manifest.current = snapshot.current.and_then(|i| manifest.entries.get(i).map(|entry| entry.id));
        manifest.position = snapshot.position;
        super::collections::inbox::enqueue(&paths, target, &manifest)?;
        Ok(super::collections::inbox::CopyResult::new(target, manifest))
    }

    /// Queue only if the destination is owned by another window. Never fall
    /// back after a copy has started or on unrelated storage failures.
    pub(crate) fn copy_or_queue_playlist(
        config: &Path,
        destination: CollectionId,
        name: &str,
        autosave: bool,
        snapshot: Snapshot,
    ) -> io::Result<(super::collections::inbox::CopyResult, bool)> {
        match Self::open_selected(config, Some(destination), false) {
            Ok(mut target) => target.copy_playlist_with_result(name, autosave, snapshot).map(|result| (result, false)),
            Err(err)
                if err
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>())
                    .is_some_and(|busy| busy.id == destination) =>
            {
                Self::queue_playlist_copy_with_result(config, destination, name, autosave, snapshot)
                    .map(|result| (result, true))
            }
            Err(err) => Err(err),
        }
    }

    /// Copy the live contents of a playlist into another, exclusively owned
    /// collection. The destination's active playlist is left unchanged.
    #[cfg(test)]
    pub fn copy_playlist(&mut self, name: &str, autosave: bool, snapshot: Snapshot) -> io::Result<String> {
        Ok(self.copy_playlist_with_result(name, autosave, snapshot)?.manifest.name)
    }

    pub(crate) fn copy_playlist_with_result(
        &mut self,
        name: &str,
        autosave: bool,
        mut snapshot: Snapshot,
    ) -> io::Result<super::collections::inbox::CopyResult> {
        let destination = self.collection_id().ok_or_else(|| io::Error::other("Missing destination collection"))?;
        if !self.writable || snapshot.ids.len() != snapshot.sources.len() {
            return Err(io::Error::other("Destination is not writable or source playlist is invalid"));
        }
        snapshot.normalize();
        self.flush()?;
        let name = self.suggested_name(name);
        let mut slot = Slot::new(name.clone(), autosave);
        snapshot.ids = snapshot.sources.iter().map(|_| PlaylistItemId::new()).collect();
        slot.saved = snapshot;
        let id = slot.id;
        self.slots.push(slot);
        self.dirty = true;
        self.record_membership_edit();
        self.flush()?;
        let manifest = self
            .playlist_index(id)
            .and_then(|index| self.slots[index].stored.as_ref())
            .ok_or_else(|| io::Error::other("Committed copy is unavailable"))?
            .manifest
            .clone();
        Ok(super::collections::inbox::CopyResult::new(destination, manifest))
    }

    /// Storage-only compensation; the caller must exclusively own the destination
    /// and must not have a live player workspace for this playlist.
    #[allow(dead_code)] // Global dispatch is added separately.
    pub(crate) fn undo_remote_item_copy(
        &mut self,
        result: &super::collections::inbox::ItemCopyResult,
    ) -> io::Result<uuid::Uuid> {
        self.undo_remote_item_copy_with_id(result, None)
    }

    fn undo_remote_item_copy_with_id(
        &mut self,
        result: &super::collections::inbox::ItemCopyResult,
        deletion: Option<uuid::Uuid>,
    ) -> io::Result<uuid::Uuid> {
        let ids = self.check_remote_item_copy_undo(result, None)?;
        self.commit_item_copy_undo(result, &ids, deletion, false)
    }

    fn commit_item_copy_undo(
        &mut self,
        result: &super::collections::inbox::ItemCopyResult,
        ids: &[PlaylistItemId],
        deletion: Option<uuid::Uuid>,
        preserve_live: bool,
    ) -> io::Result<uuid::Uuid> {
        let id = self
            .delete_saved_items_with_id(result.playlist, ids, None, preserve_live, deletion)?
            .ok_or_else(|| io::Error::other("Missing item copy undo record"))?;
        if deletion.is_some() && !self.recover_item_copy_undo(result, id)? {
            return Err(io::Error::other("Could not confirm the item copy Undo"));
        }
        Ok(id)
    }

    /// Confirm only the exact attempt-specific deletion and its durable
    /// post-delete manifest. Never infer success from absent item IDs alone.
    fn recover_item_copy_undo(
        &self,
        result: &super::collections::inbox::ItemCopyResult,
        deletion: uuid::Uuid,
    ) -> io::Result<bool> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        if self.collection_id() != Some(result.destination)
            || !Self::read_collection(&storage.paths, result.destination)?.playlist_order.contains(&result.playlist)
            || super::collections::inbox::read_item_copy_result(
                &storage.paths,
                result.destination,
                result.playlist,
                result.request,
            )? != *result
        {
            return Ok(false);
        }
        let trash = TrashStore::new(&storage.paths, result.destination);
        let record = match trash.read(deletion, TrashState::Committed) {
            Ok(record) => record,
            Err(err) if err.kind() == io::ErrorKind::NotFound => match trash.read(deletion, TrashState::Prepared) {
                Ok(record) => record,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(err) => return Err(err),
            },
            Err(err) => return Err(err),
        };
        let TrashContent::Items { before, removed } = &record.content else { return Ok(false) };
        if before.id != result.playlist
            || record.is_draft_save()
            || record.restore_origin.is_some()
            || removed.len() != result.entries.len()
            || result.entries.iter().map(|(_, entry)| entry.id).collect::<std::collections::HashSet<_>>().len()
                != removed.len()
            || !result.entries.iter().all(|(_, entry)| removed.contains(&entry.id) && before.entries.contains(entry))
        {
            return Ok(false);
        }
        let mut expected = before.clone();
        expected.entries.retain(|entry| !removed.contains(&entry.id));
        if expected.current.is_some_and(|id| removed.contains(&id)) {
            expected.current = None;
            expected.position = None;
        }
        expected.revision =
            before.revision.checked_add(1).ok_or_else(|| io::Error::other("Playlist revision overflow"))?;
        let loaded = PlaylistStore::new(&storage.paths, result.destination, result.playlist).load()?;
        if loaded.externally_edited || loaded.manifest != expected {
            return Ok(false);
        }
        sync_directory(&storage.paths.collection_dir(result.destination))?;
        trash.commit(deletion)?;
        Ok(true)
    }

    fn check_remote_item_copy_undo(
        &self,
        result: &super::collections::inbox::ItemCopyResult,
        live: Option<&Snapshot>,
    ) -> io::Result<Vec<PlaylistItemId>> {
        let ids = self.check_remote_item_copy_target(result, live)?;
        if self.active_playlist_id() == Some(result.playlist)
            && live
                .and_then(|snapshot| snapshot.current.and_then(|i| snapshot.ids.get(i)))
                .is_some_and(|id| ids.contains(id))
        {
            return Err(io::Error::other(format!(
                "Could not undo copying items into playlist '{}' - one of the copied items is current",
                self.name()
            )));
        }
        let slot = &self.slots[self.playlist_index(result.playlist).unwrap()];
        let manifest = &slot.stored.as_ref().unwrap().manifest;
        if !result.entries.iter().all(|(_, entry)| manifest.entries.iter().any(|live| live == entry)) {
            return Err(io::Error::other("The copied items have been modified or removed"));
        }
        Ok(ids)
    }

    pub(crate) fn redo_remote_item_copy(
        &mut self,
        result: &super::collections::inbox::ItemCopyResult,
        deletion: uuid::Uuid,
    ) -> io::Result<usize> {
        let ids = self.check_remote_item_copy_redo(result, deletion, None)?;
        self.trash_restore_selected_items_impl(deletion, Some(&ids), Some(result.playlist))
    }

    fn check_remote_item_copy_redo(
        &self,
        result: &super::collections::inbox::ItemCopyResult,
        deletion: uuid::Uuid,
        live: Option<&Snapshot>,
    ) -> io::Result<Vec<PlaylistItemId>> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        let ids = self.check_remote_item_copy_target(result, live)?;
        let storage = self.storage.as_ref().unwrap();
        let record = TrashStore::new(&storage.paths, result.destination).read(deletion, TrashState::Committed)?;
        if record.is_draft_save()
            || record.restore_origin.is_some()
            || !matches!(&record.content, TrashContent::Items { before, removed }
            if before.id == result.playlist && removed.len() == ids.len()
                && ids.iter().all(|id| removed.contains(id))
                && result.entries.iter().all(|(_, entry)| before.entries.iter().any(|old| old == entry)))
        {
            return Err(io::Error::other("The item copy undo record has changed"));
        }
        if self.slots.iter().any(|slot| slot.saved.ids.iter().chain(&slot.snapshot().ids).any(|id| ids.contains(id))) {
            return Err(io::Error::other("A copied item already exists in this collection"));
        }
        Ok(ids)
    }

    fn check_remote_item_copy_target(
        &self,
        result: &super::collections::inbox::ItemCopyResult,
        live: Option<&Snapshot>,
    ) -> io::Result<Vec<PlaylistItemId>> {
        let ids: Vec<_> = result.entries.iter().map(|(_, entry)| entry.id).collect();
        if ids.is_empty() || ids.iter().copied().collect::<std::collections::HashSet<_>>().len() != ids.len() {
            return Err(io::Error::other("Invalid copied item identities"));
        }
        self.check_saved_transfer_playlist_with_live(result.destination, result.playlist, live)?;
        Ok(ids)
    }

    fn check_saved_transfer_playlist(&self, collection: CollectionId, playlist: PlaylistId) -> io::Result<usize> {
        self.check_saved_transfer_playlist_with_live(collection, playlist, None)
    }

    fn check_saved_transfer_playlist_with_live(
        &self,
        collection: CollectionId,
        playlist: PlaylistId,
        live: Option<&Snapshot>,
    ) -> io::Result<usize> {
        if !self.can_track_saved_restore() || self.collection_id() != Some(collection) {
            return Err(io::Error::other("The collection is unavailable for editing"));
        }
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("The playlist no longer exists"))?;
        let slot = &self.slots[index];
        if (index == self.active
            && !live
                .is_some_and(|snapshot| snapshot.same_contents(slot.snapshot()) && snapshot.same_contents(&slot.saved)))
            || slot.dirty
            || slot.stored.is_none()
            || !slot.snapshot().same_contents(&slot.saved)
            || !slot.draft_deleted.is_empty()
        {
            return Err(io::Error::other(format!("Playlist '{}' is active or has unsaved changes", slot.name)));
        }
        self.check_move_source(playlist, None)?;
        let storage = self.storage.as_ref().unwrap();
        let disk = PlaylistStore::new(&storage.paths, collection, playlist).load()?;
        if disk.externally_edited || !slot.stored.as_ref().unwrap().same_disk_version(&disk) {
            return Err(io::Error::other("Playlist changed on disk; reload before Undo/Redo"));
        }
        let trash = super::collections::trash::TrashStore::new(&storage.paths, collection);
        if trash.pending_restores()?.iter().any(|(_, target)| *target == playlist) {
            return Err(io::Error::other("A previous restoration needs to finish first"));
        }
        trash.recover_items(&disk.manifest)?;
        if trash.list()?.iter().any(|(state, record)| {
            *state == super::collections::trash::TrashState::Prepared && record.playlist().id == playlist
        }) {
            return Err(io::Error::other("A previous deletion needs to finish first"));
        }
        Ok(index)
    }

    /// Only the current owner of the moved items may stage an inverse. The
    /// other owner's saved manifest is a proposal, checked again at import.
    fn plan_reverse_item_move(
        &self,
        previous: &super::collections::transfer::MoveRequest,
        destination: &PlaylistManifest,
        attempt: uuid::Uuid,
        live: Option<&Snapshot>,
    ) -> io::Result<super::collections::transfer::MoveRequest> {
        use super::collections::transfer::{MoveRequest, MoveTarget};
        let MoveTarget::Playlist(id) = previous.target else {
            return Err(io::Error::other("Expected an item move"));
        };
        let index = self.check_saved_transfer_playlist_with_live(previous.destination, id, live)?;
        let slot = &self.slots[index];
        if !slot.snapshot().same_contents(&slot.saved) {
            return Err(io::Error::other("Save the moved items' playlist before Undo or Redo"));
        }
        if index == self.active
            && live
                .and_then(|snapshot| snapshot.current.and_then(|i| snapshot.ids.get(i)))
                .is_some_and(|id| previous.selected.contains(id))
        {
            return Err(io::Error::other(format!(
                "Could not move items from playlist '{}' - one of the moved items is current",
                slot.name
            )));
        }
        let loaded = slot.stored.as_ref().ok_or_else(|| io::Error::other("Missing saved playlist"))?;
        let selected = loaded
            .manifest
            .entries
            .iter()
            .filter(|entry| previous.selected.contains(&entry.id))
            .map(|entry| entry.id)
            .collect();
        let mut request = MoveRequest::new(
            previous.destination,
            previous.source,
            MoveTarget::Playlist(previous.snapshot.id),
            loaded.manifest.clone(),
            selected,
        )?
        .with_item_restore_placement(previous, destination)?;
        request.id = attempt;
        if !request.matches_item_history_reversal(previous) {
            return Err(io::Error::other("The moved items no longer match their history"));
        }
        if self.has_pending_remote_history() && !self.is_reserved_item_move(&request) {
            return Err(io::Error::other("Another Undo or Redo is already pending"));
        }
        Ok(request)
    }

    /// Confirm only a matching durable completion from both collection owners.
    /// A compensation plan from an earlier direct replay is also supported;
    /// it is the new inverse request that must have a durable completion.
    fn confirm_reserved_item_move(&mut self, request: &super::collections::transfer::MoveRequest) -> io::Result<bool> {
        use super::collections::transfer::{MoveRequest, MoveState};
        if !self.is_reserved_item_move(request) {
            return Ok(false);
        }
        let ticket = self.pending_remote_history.expect("Reserved item move was checked");
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        if MoveRequest::source_request(&storage.paths, request.source, ticket.attempt)?.as_ref() != Some(request) {
            return Err(io::Error::other("The inverse item move does not match the source intent"));
        }
        match request.state(&storage.paths)? {
            MoveState::Completed => {
                request.completed_item_move_result(&storage.paths)?;
            }
            MoveState::Cancelled => {
                if !self.finish_remote_history_replay(ticket, false) {
                    return Err(io::Error::other("The pending item move history has changed"));
                }
                return Err(io::Error::other("The destination rejected the item move; the original items were kept"));
            }
            _ => return Ok(false),
        }
        let history = if ticket.redo { &mut self.collection_history_redo } else { &mut self.collection_history_undo };
        history.back_mut().expect("Reserved item move history was checked").action =
            CollectionHistoryAction::RemoteItemMove { request: serde_json::to_vec(request)?, compensated: true };
        Ok(self.finish_remote_history_replay(ticket, true))
    }

    /// Compensate an original queued move after its durable completion is verified.
    /// The returned plan is for the inverse of this compensation, not a queued request.
    #[cfg(test)]
    pub(crate) fn undo_completed_item_move(
        &mut self,
        other: &mut Self,
        request: &super::collections::transfer::MoveRequest,
    ) -> io::Result<(uuid::Uuid, super::collections::transfer::MoveRequest)> {
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        request.completed_item_move_result(&storage.paths)?;
        self.reverse_item_move_plan(other, request)
    }

    /// Apply a previously verified inverse plan. Both collections must be owned
    /// exclusively; neither affected playlist may be active or contain a draft.
    /// Return the actual transaction ID and a fresh inverse placement plan.
    #[cfg(test)]
    fn reverse_item_move_plan(
        &mut self,
        other: &mut Self,
        plan: &super::collections::transfer::MoveRequest,
    ) -> io::Result<(uuid::Uuid, super::collections::transfer::MoveRequest)> {
        self.reverse_item_move_with_live(other, plan, None, None, true)
    }

    /// The closed collection has no running decoder. Only the live sending
    /// workspace needs protection of its current item. Saved manifests stay
    /// unchanged until the durable two-playlist transaction commits.
    fn reverse_item_move_with_live(
        &mut self,
        other: &mut Self,
        plan: &super::collections::transfer::MoveRequest,
        receiving_live: Option<&Snapshot>,
        sending_live: Option<&Snapshot>,
        protect_sender: bool,
    ) -> io::Result<(uuid::Uuid, super::collections::transfer::MoveRequest)> {
        use super::collections::transfer::{MoveRequest, MoveTarget};
        let MoveTarget::Playlist(other_id) = plan.target else {
            return Err(io::Error::other("Expected an item move"));
        };
        let index = self.check_saved_transfer_playlist_with_live(plan.source, plan.snapshot.id, receiving_live)?;
        let other_index = other.check_saved_transfer_playlist_with_live(plan.destination, other_id, sending_live)?;
        if protect_sender
            && other_index == other.active
            && sending_live
                .and_then(|snapshot| snapshot.current.and_then(|i| snapshot.ids.get(i)))
                .is_some_and(|id| plan.selected.contains(id))
        {
            return Err(io::Error::other(format!(
                "Could not move items from playlist '{}' - one of the moved items is current",
                other.slots[other_index].name
            )));
        }
        let receiving_cursor = if index == self.active { receiving_live } else { None };
        let sending_cursor = if other_index == other.active { sending_live } else { None };
        let storage = self.storage.as_ref().unwrap();
        let other_storage = other.storage.as_ref().unwrap();
        if storage.paths.collection_dir(plan.destination) != other_storage.paths.collection_dir(plan.destination) {
            return Err(io::Error::other("Collections belong to different storage roots"));
        }
        let destination = self.slots[index].stored.as_ref().unwrap();
        let source = other.slots[other_index].stored.as_ref().unwrap();
        let mut destination_next = destination.manifest.clone();
        destination_next.entries = plan.plan_item_move_restore(&destination.manifest, &source.manifest)?;
        let mut source_next = source.manifest.clone();
        let selected: Vec<_> = source
            .manifest
            .entries
            .iter()
            .filter(|entry| plan.selected.contains(&entry.id))
            .map(|entry| entry.id)
            .collect();
        let inverse = MoveRequest::new(
            plan.destination,
            plan.source,
            MoveTarget::Playlist(plan.snapshot.id),
            source.manifest.clone(),
            selected,
        )?;
        source_next.entries.retain(|entry| !plan.selected.contains(&entry.id));
        if source_next.current.is_some_and(|id| plan.selected.contains(&id)) {
            source_next.current = None;
            source_next.position = None;
        }
        let committed = (|| {
            let transaction = super::collections::storage::cross_item_move_transaction(
                &storage.paths,
                plan.source,
                plan.destination,
                destination,
                source,
                destination_next,
                source_next,
            )?;
            let restored = PlaylistStore::new(&storage.paths, plan.source, plan.snapshot.id).load()?;
            let removed = PlaylistStore::new(&storage.paths, plan.destination, other_id).load()?;
            Ok::<_, io::Error>((transaction, restored, removed))
        })();
        let (transaction, restored, removed) = match committed {
            Ok(result) => result,
            Err(err) => {
                self.writable = false;
                other.writable = false;
                return Err(io::Error::other(format!("{err}; reopen collections before further writes")));
            }
        };
        for (slot, loaded, cursor) in [
            (&mut self.slots[index], restored, receiving_cursor),
            (&mut other.slots[other_index], removed, sending_cursor),
        ] {
            slot.saved = Snapshot::from_manifest(&loaded.manifest);
            slot.stored = Some(loaded);
            slot.draft = cursor.map(|live| slot.saved.clone().with_playback_cursor(live));
            slot.draft_deleted.clear();
            slot.dirty = false;
        }
        Ok((transaction, inverse))
    }

    /// Active targets require a current live snapshot and caller-side reconciliation.
    fn dispatch_item_copy_replay(
        &mut self,
        request: &super::collections::replay::ReplayRequest,
        live: Option<&Snapshot>,
    ) -> io::Result<bool> {
        use super::collections::{
            inbox,
            replay::{ReplayKind, ReplayOutcome},
        };
        if request.kind != ReplayKind::ItemCopy
            || !self.can_track_saved_restore()
            || self.collection_id() != Some(request.destination)
        {
            return Ok(false);
        }
        let paths = self.storage.as_ref().unwrap().paths.clone();
        if request.destination_outcome(&paths)?.is_some() {
            request.notify_source(&paths)?;
            return Ok(false);
        }
        let (result, deletion): (inbox::ItemCopyResult, Option<uuid::Uuid>) = serde_json::from_slice(&request.payload)?;
        if result.destination != request.destination
            || result.playlist != request.playlist
            || request.redo != deletion.is_some()
            || inbox::read_item_copy_result(&paths, result.destination, result.playlist, result.request)? != result
        {
            return Err(io::Error::other("Invalid committed item copy replay"));
        }
        if request.execution_started(&paths)? {
            if !request.redo && self.recover_item_copy_undo(&result, request.attempt)? {
                self.record_membership_edit();
                request.finish(&paths, ReplayOutcome::Committed(serde_json::to_vec(&Some(request.attempt))?))?;
                return Ok(true);
            }
            return Err(io::Error::other("The interrupted item copy Undo or Redo needs recovery"));
        }
        let checked = match deletion {
            Some(id) => self.check_remote_item_copy_redo(&result, id, live),
            None => self.check_remote_item_copy_undo(&result, live),
        };
        let ids = match checked {
            Ok(ids) => ids,
            Err(err) => {
                // No replay mutation has been claimed. The source retains its history.
                request.finish(&paths, ReplayOutcome::Rejected(err.to_string()))?;
                return Ok(false);
            }
        };
        if !request.claim_execution(&paths)? {
            return Err(io::Error::other("Item copy replay needs recovery before it can continue"));
        }
        // Conservatively discard destination collection snapshots even if a
        // later durable write fails. The source reservation is independent.
        self.record_membership_edit();
        let active = self.active_playlist_id() == Some(result.playlist);
        if active {
            // Preserve the actual playback cursor, not the last autosaved cursor.
            self.slots[self.active].draft = live.cloned();
        }
        let next = if let Some(id) = deletion {
            self.trash_restore_selected_items_for_replay(id, Some(&ids), Some(result.playlist), Some(request))?;
            if !self.writable || request.destination_outcome(&paths)?.is_none() {
                return Err(io::Error::other("Item copy Redo needs recovery before confirmation"));
            }
            None
        } else {
            Some(self.commit_item_copy_undo(&result, &ids, Some(request.attempt), active)?)
        };
        request.finish(&paths, ReplayOutcome::Committed(serde_json::to_vec(&next)?))?;
        Ok(true)
    }

    /// Execute a committed whole-playlist copy replay on its owning instance.
    /// A started attempt without a result requires recovery, not another mutation.
    #[cfg(test)]
    pub(crate) fn dispatch_playlist_copy_replay(
        &mut self,
        request: &super::collections::replay::ReplayRequest,
    ) -> io::Result<bool> {
        self.dispatch_playlist_copy_replay_with_live(request, None, false)
    }

    fn dispatch_playlist_copy_replay_with_live(
        &mut self,
        request: &super::collections::replay::ReplayRequest,
        live: Option<&Snapshot>,
        playback_idle: bool,
    ) -> io::Result<bool> {
        use super::collections::inbox::CopyResult;
        use super::collections::replay::{ReplayKind, ReplayOutcome};
        if request.kind != ReplayKind::PlaylistCopy
            || !self.writable
            || self.temporary
            || self.collection_id() != Some(request.destination)
        {
            return Ok(false);
        }
        let paths = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?.paths.clone();
        if request.destination_outcome(&paths)?.is_some() {
            request.notify_source(&paths)?;
            return Ok(false);
        }
        let (result, deletion): (CopyResult, Option<uuid::Uuid>) = serde_json::from_slice(&request.payload)?;
        if result.destination != request.destination
            || result.manifest.id != request.playlist
            || result.manifest.revision == 0
            || request.redo != deletion.is_some()
        {
            return Err(io::Error::other("Invalid committed playlist copy replay"));
        }
        result.manifest.validate().map_err(io::Error::other)?;
        // A previously claimed operation must never pass through preflight again.
        if request.execution_started(&paths)? {
            if !request.redo && self.recover_playlist_copy_undo(request, &result)? {
                self.record_membership_edit();
                request.finish(&paths, ReplayOutcome::Committed(serde_json::to_vec(&Some(request.attempt))?))?;
                return Ok(true);
            }
            return Err(io::Error::other(format!(
                "Could not confirm Undo or Redo for playlist '{}' - the interrupted operation needs recovery",
                result.manifest.name
            )));
        }
        // A conflict detected before any mutation is a definitive rejection,
        // not an interrupted execution. Do not write .history-started for it.
        // Once execution is claimed, errors remain unresolved until recovery
        // establishes whether a durable mutation took place.
        // Only the player can authorize removal of its active workspace.
        // A remembered playback cursor is harmless when the decoder is idle.
        let allow_active = playback_idle
            && live.is_some_and(|snapshot| {
                snapshot.same_contents(self.snapshot()) && snapshot.same_contents(&self.slots[self.active].saved)
            });
        if let Some(reason) = self.playlist_copy_replay_conflict(&result, deletion, allow_active)? {
            request.finish(&paths, ReplayOutcome::Rejected(reason))?;
            return Ok(true);
        }
        if !request.claim_execution(&paths)? {
            return Err(io::Error::other("Playlist copy replay needs recovery before it can continue"));
        }
        let deletion = if let Some(deletion) = deletion {
            self.redo_remote_copy_for_replay(&result, deletion, Some(request))?;
            if !self.writable || request.destination_outcome(&paths)?.is_none() {
                return Err(io::Error::other("Playlist copy Redo needs recovery before confirmation"));
            }
            None
        } else {
            let deletion = self.undo_remote_copy_with_id(&result, Some(request.attempt), allow_active)?;
            if !self.recover_playlist_copy_undo(request, &result)? {
                return Err(io::Error::other("Could not confirm the playlist copy Undo"));
            }
            Some(deletion)
        };
        // Destination history cannot retain stale membership snapshots.
        self.record_membership_edit();
        request.finish(&paths, ReplayOutcome::Committed(serde_json::to_vec(&deletion)?))?;
        Ok(true)
    }

    /// Recover only an Undo with an exact, attempt-specific deletion record
    /// and matching durable membership. Absence of evidence is not rejection.
    fn recover_playlist_copy_undo(
        &self,
        request: &super::collections::replay::ReplayRequest,
        result: &super::collections::inbox::CopyResult,
    ) -> io::Result<bool> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let manifest = &result.manifest;
        if self.playlist_index(manifest.id).is_some()
            || Self::read_collection(&storage.paths, result.destination)? != storage.collection
            || storage.collection.playlist_order.contains(&manifest.id)
        {
            return Ok(false);
        }
        let trash = TrashStore::new(&storage.paths, result.destination);
        let record = match trash.read(request.attempt, TrashState::Committed) {
            Ok(record) => record,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match trash.read(request.attempt, TrashState::Prepared) {
                    Ok(record) => record,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                    Err(err) => return Err(err),
                }
            }
            Err(err) => return Err(err),
        };
        let TrashContent::Playlist { before, .. } = &record.content else { return Ok(false) };
        if before.id != manifest.id
            || before.name != manifest.name
            || before.autosave != manifest.autosave
            || !Snapshot::from_manifest(before).same_contents(&Snapshot::from_manifest(manifest))
        {
            return Ok(false);
        }
        let loaded = PlaylistStore::new(&storage.paths, result.destination, manifest.id).load()?;
        if loaded.externally_edited || loaded.manifest != *before {
            return Ok(false);
        }
        super::collections::storage::sync_directory(&storage.paths.collection_dir(result.destination))?;
        trash.commit(request.attempt)?;
        Ok(true)
    }

    /// Check only definite, non-mutating conflicts before claiming an attempt.
    /// I/O errors are deliberately not converted into permanent rejections.
    fn playlist_copy_replay_conflict(
        &self,
        result: &super::collections::inbox::CopyResult,
        deletion: Option<uuid::Uuid>,
        allow_active: bool,
    ) -> io::Result<Option<String>> {
        let manifest = &result.manifest;
        if let Some(deletion) = deletion {
            use super::collections::trash::{TrashContent, TrashState, TrashStore};
            let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
            let record = match TrashStore::new(&storage.paths, result.destination).read(deletion, TrashState::Committed)
            {
                Ok(record) => record,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Ok(Some(format!(
                        "Could not redo copying playlist '{}' - its Recycle Bin record is missing",
                        manifest.name
                    )));
                }
                Err(err) => return Err(err),
            };
            let matches_original = matches!(&record.content, TrashContent::Playlist { before, .. }
                if before.id == manifest.id && before.name == manifest.name && before.autosave == manifest.autosave
                    && Snapshot::from_manifest(before).same_contents(&Snapshot::from_manifest(manifest)));
            if !matches_original {
                return Ok(Some(format!(
                    "Could not redo copying playlist '{}' - its Recycle Bin record has changed",
                    manifest.name
                )));
            }
            if self.playlist_index(manifest.id).is_some() {
                return Ok(Some(format!(
                    "Could not redo copying playlist '{}' - a playlist with the same ID already exists",
                    manifest.name
                )));
            }
            if !self.valid_name(&manifest.name, false) {
                return Ok(Some(format!(
                    "Could not redo copying playlist '{}' - that name is already in use",
                    manifest.name
                )));
            }
            return Ok(None);
        }
        let Some(index) = self.playlist_index(manifest.id) else {
            return Ok(Some(format!(
                "Could not undo copying playlist '{}' - the copy no longer exists",
                manifest.name
            )));
        };
        if self.slots.len() <= 1 {
            return Ok(Some(format!(
                "Could not undo copying playlist '{}' - it is the last playlist in the destination collection",
                manifest.name
            )));
        }
        if index == self.active && !allow_active {
            return Ok(Some(format!(
                "Could not undo copying playlist '{}' - it is active in the other window; stop playback and save any changes first",
                manifest.name
            )));
        }
        let slot = &self.slots[index];
        if slot.name != manifest.name
            || slot.autosave != manifest.autosave
            || !slot.saved.same_contents(&Snapshot::from_manifest(manifest))
            || !slot.snapshot().same_contents(&slot.saved)
            || !slot.draft_deleted.is_empty()
        {
            return Ok(Some(format!(
                "Could not undo copying playlist '{}' - the copy has been modified",
                manifest.name
            )));
        }
        Ok(None)
    }

    /// Compensate a committed copy while exclusively owning its destination.
    /// A caller must retain the returned trash ID for Redo.
    #[allow(dead_code)] // Dispatch is added separately.
    pub(crate) fn undo_remote_copy(
        &mut self,
        result: &super::collections::inbox::CopyResult,
    ) -> io::Result<uuid::Uuid> {
        self.undo_remote_copy_with_id(result, None, false)
    }

    fn undo_remote_copy_with_id(
        &mut self,
        result: &super::collections::inbox::CopyResult,
        replay_deletion: Option<uuid::Uuid>,
        allow_active: bool,
    ) -> io::Result<uuid::Uuid> {
        if !self.writable || self.collection_id() != Some(result.destination) {
            return Err(io::Error::other("The destination collection is unavailable for editing"));
        }
        let manifest = &result.manifest;
        let index = self
            .playlist_index(manifest.id)
            .ok_or_else(|| io::Error::other(format!("Copied playlist '{}' no longer exists", manifest.name)))?;
        let slot = &self.slots[index];
        if (index == self.active && !allow_active) || self.slots.len() <= 1 {
            return Err(io::Error::other(format!(
                "Could not undo copying playlist '{}' - it is active in the destination collection",
                manifest.name
            )));
        }
        if slot.name != manifest.name
            || slot.autosave != manifest.autosave
            || !slot.saved.same_contents(&Snapshot::from_manifest(manifest))
            || !slot.snapshot().same_contents(&slot.saved)
            || !slot.draft_deleted.is_empty()
        {
            return Err(io::Error::other(format!(
                "Could not undo copying playlist '{}' - the copy has been modified",
                manifest.name
            )));
        }
        self.delete_playlist_at_with_next(index, false, None, replay_deletion)?
            .ok_or_else(|| io::Error::other("Missing copy undo record"))
    }

    /// Restore the exact copy removed by Undo, retaining all persistent IDs.
    #[allow(dead_code)] // Dispatch is added separately.
    pub(crate) fn redo_remote_copy(
        &mut self,
        result: &super::collections::inbox::CopyResult,
        deletion: uuid::Uuid,
    ) -> io::Result<PlaylistId> {
        self.redo_remote_copy_for_replay(result, deletion, None)
    }

    fn redo_remote_copy_for_replay(
        &mut self,
        result: &super::collections::inbox::CopyResult,
        deletion: uuid::Uuid,
        replay: Option<&super::collections::replay::ReplayRequest>,
    ) -> io::Result<PlaylistId> {
        use super::collections::trash::{TrashContent, TrashState, TrashStore};
        if !self.writable || self.collection_id() != Some(result.destination) {
            return Err(io::Error::other("The destination collection is unavailable for editing"));
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let record = TrashStore::new(&storage.paths, result.destination).read(deletion, TrashState::Committed)?;
        let manifest = &result.manifest;
        if !matches!(&record.content, TrashContent::Playlist { before, .. }
            if before.id == manifest.id && before.name == manifest.name && before.autosave == manifest.autosave
                && Snapshot::from_manifest(before).same_contents(&Snapshot::from_manifest(manifest)))
        {
            return Err(io::Error::other("The copy undo record has changed"));
        }
        self.trash_restore_playlist_as_for_replay(deletion, None, replay)
    }

    /// Persist only the playlist name, leaving saved content and its draft alone.
    pub(crate) fn rename_active_recorded(&mut self, expected: &str, name: &str) -> io::Result<bool> {
        self.check_pending_history_edit()?;
        self.rename_recorded_at(self.active, expected, name)
    }

    /// Record additions without activating the target or committing a manual draft.
    pub(crate) fn add_inactive_recorded(
        &mut self,
        playlist: PlaylistId,
        sources: Vec<MediaSource>,
        parked: Option<(&str, &Snapshot, &super::ParkedPlaylistHistory)>,
    ) -> io::Result<Option<(String, Snapshot, super::ParkedPlaylistHistory)>> {
        self.check_pending_history_edit()?;
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        if index == self.active || !self.writable || self.storage.is_none() {
            return Err(io::Error::other("This playlist is no longer available for editing"));
        }
        if sources.is_empty() {
            return Ok(None);
        }
        let slot = &self.slots[index];
        let name = slot.name.clone();
        let before = slot.snapshot().clone();
        let draft_context = (!self.temporary && !slot.autosave).then_some(slot.draft_deleted.as_slice());
        let mut scratch = super::Playlist::new(crate::settings::RepeatMode::Off, false);
        scratch.add(before.sources.clone());
        for (i, item) in scratch.items.iter_mut().enumerate() {
            item.persistent_id = before.ids[i];
            item.custom_title = before.custom_titles.get(&i).cloned();
            item.thumbnail_selection = before.thumbnail_selections.get(&i).copied();
        }
        scratch.current = before.current;
        if let Some((expected_name, expected, history)) = parked {
            if expected_name != name.as_str()
                || !expected.same_contents(&before)
                || !history.matches_draft_context(draft_context)
                || !scratch.resume_history(history.clone())
            {
                return Err(io::Error::other("The playlist history no longer matches its contents"));
            }
        }
        let range = scratch.insert_recorded(scratch.items.len(), sources);
        let mut after = before.clone();
        for item in &scratch.items[range] {
            after.append_entries(&[PlaylistEntry {
                id: item.persistent_id,
                source: item.source.clone(),
                custom_title: item.custom_title.clone(),
                thumbnail_selection: item.thumbnail_selection,
            }]);
        }
        let sequence = scratch.last_history_edit();
        let history = scratch
            .park_history(draft_context)
            .ok_or_else(|| io::Error::other("Could not record playlist addition"))?;
        self.replay_inactive_local_edit(playlist, &before, after, None)?;
        self.last_history_edit = sequence;
        Ok(Some((name, self.slots[index].snapshot().clone(), history)))
    }

    /// Clear an inactive workspace as one recorded deletion, without activating it.
    pub(crate) fn clear_inactive_recorded(
        &mut self,
        playlist: PlaylistId,
        parked: Option<(&str, &Snapshot, &super::ParkedPlaylistHistory)>,
    ) -> io::Result<Option<(String, Snapshot, super::ParkedPlaylistHistory)>> {
        self.check_pending_history_edit()?;
        if !self.can_track_inactive_restore(playlist) {
            return Err(io::Error::other("This playlist is no longer available for editing"));
        }
        let index = self.playlist_index(playlist).unwrap();
        let slot = &self.slots[index];
        let name = slot.name.clone();
        let before = slot.snapshot().clone();
        if before.ids.is_empty() {
            return Ok(None);
        }
        let autosave = slot.autosave;
        let draft_context = (!autosave).then_some(slot.draft_deleted.as_slice());
        let mut scratch = super::Playlist::new(crate::settings::RepeatMode::Off, false);
        scratch.add(before.sources.clone());
        for (i, item) in scratch.items.iter_mut().enumerate() {
            item.persistent_id = before.ids[i];
            item.custom_title = before.custom_titles.get(&i).cloned();
            item.thumbnail_selection = before.thumbnail_selections.get(&i).copied();
        }
        scratch.current = before.current;
        if let Some((expected_name, expected, history)) = parked {
            if expected_name != name.as_str()
                || !expected.same_contents(&before)
                || !history.matches_draft_context(draft_context)
                || !scratch.resume_history(history.clone())
            {
                return Err(io::Error::other("The playlist history no longer matches its contents"));
            }
        }
        let runtime_ids = scratch.items.iter().map(|item| item.id).collect();
        scratch.remove_ids_recorded(&runtime_ids);
        let sequence = scratch.last_history_edit();
        let mut markers = slot.draft_deleted.clone();
        let mut after = before.clone();
        after.remove_entries(&before.ids);
        self.check_move_source(playlist, Some(&before.ids))?;
        if autosave {
            if !before.same_contents(&self.slots[index].saved) {
                return Err(io::Error::other("Save pending changes before clearing this playlist"));
            }
            self.flush()?;
            let receipt = self.delete_saved_items_from(playlist, &before.ids, None, false)?;
            scratch.set_latest_history_deletion(receipt);
        } else {
            for id in &before.ids {
                if self.slots[index].saved.ids.contains(id) && !markers.contains(id) {
                    markers.push(*id);
                }
            }
            self.replay_inactive_edit_with_markers(playlist, &before, after, Some(&before.ids), Some(markers.clone()))?;
        }
        let history = scratch
            .park_history((!autosave).then_some(markers.as_slice()))
            .ok_or_else(|| io::Error::other("Could not record playlist deletion"))?;
        self.last_history_edit = sequence;
        Ok(Some((name, self.slots[index].snapshot().clone(), history)))
    }

    /// Rename an inactive playlist without activating it or committing its draft.
    /// Keep a prepared history private until the name-only commit succeeds.
    pub(crate) fn rename_inactive_recorded(
        &mut self,
        playlist: PlaylistId,
        name: &str,
        parked: Option<(&str, &Snapshot, &super::ParkedPlaylistHistory)>,
    ) -> io::Result<Option<(String, Snapshot, super::ParkedPlaylistHistory)>> {
        self.check_pending_history_edit()?;
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        if index == self.active || !self.writable {
            return Err(io::Error::other("This playlist is no longer available for editing"));
        }
        let slot = &self.slots[index];
        let before = slot.name.clone();
        let after = name.trim().to_owned();
        if before == after {
            return Ok(None);
        }
        let snapshot = slot.snapshot().clone();
        if parked.is_some_and(|(expected_name, expected, _)| {
            expected_name != before.as_str() || !expected.same_contents(&snapshot)
        }) {
            return Err(io::Error::other("The playlist contents or name have changed"));
        }
        let draft_context = (self.writable && !self.temporary && self.storage.is_some() && !slot.autosave)
            .then_some(slot.draft_deleted.as_slice());
        let (history, sequence) = super::ParkedPlaylistHistory::with_recorded_rename(
            parked.map(|(_, _, history)| history),
            &snapshot.ids,
            draft_context,
            super::PlaylistRenameHistory { playlist, before: before.clone(), after: after.clone() },
        )
        .ok_or_else(|| io::Error::other("The playlist history no longer matches its contents"))?;
        if !self.rename_recorded_at(index, &before, &after)? {
            return Ok(None);
        }
        self.last_history_edit = sequence;
        Ok(Some((after, snapshot, history)))
    }

    fn rename_recorded_at(&mut self, index: usize, expected: &str, name: &str) -> io::Result<bool> {
        if !self.writable
            || self.slots[index].name != expected
            || name.trim().is_empty()
            || self.slots.iter().enumerate().any(|(i, slot)| i != index && slot.name.eq_ignore_ascii_case(name.trim()))
        {
            return Err(io::Error::other("The playlist name changed, is unavailable or is already in use"));
        }
        let name = name.trim();
        if name == expected {
            return Ok(false);
        }
        let id = self.slots[index].id;
        if !self.temporary && self.storage.is_some() {
            self.check_move_source(id, None)?;
            use super::collections::trash::{TrashState, TrashStore};
            let storage = self.storage.as_ref().unwrap();
            let trash = TrashStore::new(&storage.paths, storage.collection.id);
            if storage.paths.index().with_file_name("playlist-move.pending.json").try_exists()?
                || trash.has_pending_cross_restore()?
                || trash.pending_restores()?.iter().any(|(_, target)| *target == id)
                || trash.pending_playlist_restores()?.iter().any(|intent| intent.record.playlist().id == id)
                || trash
                    .list()?
                    .iter()
                    .any(|(state, record)| *state == TrashState::Prepared && record.playlist().id == id)
            {
                return Err(io::Error::other("A previous deletion or restoration needs to finish first"));
            }
        }
        // New workspaces need their initial manifest before a name-only update.
        if self.slots[index].stored.is_none() {
            if self.storage.is_none() {
                self.slots[index].name = name.to_owned();
                self.slots[index].dirty = true;
                self.dirty = true;
                return Ok(true);
            }
            self.slots[index].dirty = true;
            self.dirty = true;
            self.flush()?;
        }
        let storage = self.storage.as_ref().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        let slot = &mut self.slots[index];
        let store = PlaylistStore::new(&storage.paths, storage.collection.id, id);
        let mut disk = store.load()?;
        if disk.externally_edited
            || disk.manifest.name != expected
            || !slot.stored.as_ref().is_some_and(|old| old.same_disk_version(&disk))
        {
            return Err(io::Error::other("The playlist changed on disk; reload before renaming"));
        }
        disk.manifest.name = name.to_owned();
        if let Err(err) = store.save(&mut disk) {
            // Resolve an interrupted name-only commit before updating history.
            let mut intended = disk.manifest.clone();
            intended.revision =
                intended.revision.checked_add(1).ok_or_else(|| io::Error::other("Playlist revision overflow"))?;
            let recovered = store.recover().and_then(|_| store.load());
            match recovered {
                Ok(next) if next.manifest == intended => disk = next,
                Ok(next) if slot.stored.as_ref().is_some_and(|old| old.same_disk_version(&next)) => return Err(err),
                _ => {
                    self.writable = false;
                    return Err(io::Error::other(format!(
                        "Could not confirm the saved playlist name; reopen the collection - {err}"
                    )));
                }
            }
        }
        slot.stored = Some(disk);
        slot.name = name.to_owned();
        Ok(true)
    }

    /// Advance parked rename history only after a successful name-only commit.
    #[allow(dead_code)] // Called by global history routing in a later phase.
    pub(crate) fn replay_parked_rename(
        &mut self,
        playlist: PlaylistId,
        expected_name: &str,
        expected: &Snapshot,
        history: &super::ParkedPlaylistHistory,
        redo: bool,
    ) -> io::Result<(String, super::ParkedPlaylistHistory)> {
        let index = self.playlist_index(playlist).ok_or_else(|| io::Error::other("Playlist no longer exists"))?;
        let slot = &self.slots[index];
        let draft_context =
            (self.writable && !self.temporary && !slot.autosave).then_some(slot.draft_deleted.as_slice());
        if index == self.active
            || slot.name != expected_name
            || !slot.snapshot().same_contents(expected)
            || !history.matches_draft_context(draft_context)
        {
            return Err(io::Error::other("Playlist contents or name have changed"));
        }
        let (change, next) = history
            .preview_rename(redo)
            .ok_or_else(|| io::Error::other("This playlist name change cannot be undone or redone"))?;
        let (before, after) = if redo { (&change.before, &change.after) } else { (&change.after, &change.before) };
        if change.playlist != playlist || before.as_str() != expected_name {
            return Err(io::Error::other("The playlist name has changed"));
        }
        if !self.rename_recorded_at(index, before, after)? {
            return Err(io::Error::other("The playlist name has already changed"));
        }
        Ok((after.clone(), next))
    }

    #[cfg(test)]
    pub fn rename(&mut self, name: String) {
        self.slots[self.active].name = name;
        self.slots[self.active].dirty = true;
        self.dirty = true;
    }

    /// Explicitly launched media must not replace an already saved playlist.
    /// This temporary workspace is not written unless the user saves or edits
    /// the library (e.g. switches to another playlist or enables autosave).
    pub fn start_launch_playlist(&mut self) {
        if self.snapshot().sources.is_empty() {
            return;
        }
        let name = self.suggested_name("Launch playlist");
        self.slots.push(Slot::new(name, false));
        self.active = self.slots.len() - 1;
    }

    pub fn flush(&mut self) -> std::io::Result<()> {
        self.flush_inner(None)
    }

    /// Return only the active playlist's newly committed draft deletion.
    pub(crate) fn flush_with_draft_deletion(&mut self) -> io::Result<Option<super::collections::trash::TrashRecord>> {
        let mut receipt = None;
        self.flush_inner(Some((self.slots[self.active].id, &mut receipt)))?;
        Ok(receipt)
    }

    fn flush_inner(
        &mut self,
        mut receipt: Option<(PlaylistId, &mut Option<super::collections::trash::TrashRecord>)>,
    ) -> io::Result<()> {
        if !self.writable || !self.dirty {
            return Ok(());
        }
        let storage = self.storage.as_mut().ok_or_else(|| io::Error::other("Missing collection storage"))?;
        for slot in self.slots.iter_mut().filter(|slot| slot.dirty) {
            if slot.saved.sources.len() != slot.saved.ids.len() {
                return Err(io::Error::other("Playlist source and ID counts differ"));
            }
            let entries = slot
                .saved
                .sources
                .iter()
                .zip(&slot.saved.ids)
                .enumerate()
                .map(|(i, (source, id))| PlaylistEntry {
                    id: *id,
                    source: source.clone(),
                    custom_title: slot.saved.custom_titles.get(&i).cloned(),
                    thumbnail_selection: slot.saved.thumbnail_selections.get(&i).copied(),
                })
                .collect();
            let manifest = PlaylistManifest {
                version: super::collections::FORMAT_VERSION,
                id: slot.id,
                name: slot.name.clone(),
                autosave: slot.autosave,
                revision: slot.stored.as_ref().map_or(0, |loaded| loaded.manifest.revision),
                artwork: slot.saved.artwork.clone(),
                thumbnail_quality: slot.saved.thumbnail_quality,
                import_rules: slot.saved.import_rules,
                entries,
                current: slot.saved.current.and_then(|i| slot.saved.ids.get(i).copied()),
                position: slot.saved.position,
            };
            let store = PlaylistStore::new(&storage.paths, storage.collection.id, slot.id);
            if let Some(loaded) = &mut slot.stored {
                let removed: Vec<_> = loaded
                    .manifest
                    .entries
                    .iter()
                    .filter(|entry| slot.draft_deleted.contains(&entry.id) && !slot.saved.ids.contains(&entry.id))
                    .map(|entry| entry.id)
                    .collect();
                if !self.temporary && !removed.is_empty() {
                    use super::collections::trash::{TrashContent, TrashRecord, TrashStore};
                    let trash = TrashStore::new(&storage.paths, storage.collection.id);
                    let disk = store.load()?;
                    if !loaded.same_disk_version(&disk) {
                        return Err(io::Error::other("Playlist changed on disk; reload before saving"));
                    }
                    trash.recover_items(&disk.manifest)?;
                    let mut expected = manifest.clone();
                    expected.revision = disk
                        .manifest
                        .revision
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("Playlist revision overflow"))?;
                    let record = TrashRecord::new(
                        storage.collection.id,
                        TrashContent::Items { before: disk.manifest.clone(), removed: removed.clone() },
                    )?
                    .with_expected_after(expected.clone())?;
                    trash.prepare(&record)?;
                    let mut next = disk;
                    next.manifest = manifest;
                    if let Err(err) = store.save(&mut next) {
                        store.recover()?;
                        let recovered = store.load()?;
                        if recovered.manifest != expected {
                            trash.recover_items(&recovered.manifest)?;
                            return Err(err);
                        }
                        next = recovered;
                    }
                    *loaded = next;
                    slot.draft_deleted.retain(|id| !removed.contains(id));
                    match trash.commit(record.id) {
                        Ok(()) => {
                            if let Some((id, output)) = receipt.as_mut() {
                                if *id == slot.id {
                                    **output = Some(record);
                                }
                            }
                        }
                        Err(err) => log::warn!("Could not finalize trash record {}: {err}", record.id),
                    }
                } else {
                    loaded.manifest = manifest;
                    store.save(loaded)?;
                }
            } else {
                slot.stored = Some(store.create(manifest)?);
            }
            slot.dirty = false;
        }
        let mut collection = storage.collection.clone();
        collection.playlist_order = self.slots.iter().map(|slot| slot.id).collect();
        collection.active_playlist = Some(self.slots[self.active].id);
        if collection != storage.collection {
            write_atomic(&storage.paths.collection_manifest(collection.id), &serde_json::to_vec_pretty(&collection)?)?;
            storage.collection = collection;
        }
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn snapshot(name: &str, position: f64) -> Snapshot {
        Snapshot {
            sources: vec![MediaSource::File(std::env::temp_dir().join(name))],
            ids: vec![PlaylistItemId::new()],
            current: Some(0),
            position: Some(position),
            ..Default::default()
        }
    }

    #[test]
    fn workspace_cache_protection_includes_saved_drafts_and_inactive_slots() {
        let mut library = Library::empty(true);
        let saved = PlaylistItemId::new();
        let draft = PlaylistItemId::new();
        let deleted = PlaylistItemId::new();
        library.slots[0].saved.ids.push(saved);
        library.slots[0].draft = Some(Snapshot { ids: vec![draft], ..Snapshot::default() });
        library.slots[0].draft_deleted.push(deleted);
        let mut inactive = Slot::new("Inactive".into(), false);
        let inactive_id = PlaylistItemId::new();
        inactive.saved.ids.push(inactive_id);
        let inactive_owner = inactive.id;
        library.slots.push(inactive);
        let mut protection = super::super::HistoryCacheProtection::default();
        library.collect_workspace_cache_protection(&mut protection);
        let owner = library.slots[0].id;
        assert_eq!(protection.items.len(), 4);
        for item in [saved, draft, deleted] {
            assert!(protection.items.contains(&(owner, item)));
        }
        assert!(protection.items.contains(&(inactive_owner, inactive_id)));
    }

    #[test]
    fn global_history_redo_invalidation_preserves_undo_and_ignores_replay() {
        let root = std::env::temp_dir().join(format!("mavplayer-history-branch-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        let mut active = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        let mut inactive = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        let mut seen = 0;
        let mut parked = Vec::new();
        let source = |name: &str| MediaSource::File(PathBuf::from(name));
        inactive.insert_recorded(0, vec![source("one.mp4")]);
        inactive.insert_recorded(1, vec![source("two.mp4")]);
        assert!(invalidate_global_redo(&mut seen, &mut inactive, &mut library, &mut parked));
        active.insert_recorded(0, vec![source("three.mp4")]);
        assert!(invalidate_global_redo(&mut seen, &mut active, &mut library, &mut parked));
        assert!(library.reorder_playlist(first, 1).unwrap());
        assert!(invalidate_global_redo(&mut seen, &mut active, &mut library, &mut parked));
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        assert!(active.undo_reorder());
        assert!(inactive.undo_reorder());
        parked.push(inactive.park_history(None).unwrap());
        let previous = seen;
        assert!(!invalidate_global_redo(&mut seen, &mut active, &mut library, &mut parked));
        assert_eq!(seen, previous);
        assert!(active.history_sequence(true).is_some());
        assert!(library.collection_history_sequence(true).is_some());
        assert!(parked[0].history_sequence(true).is_some());
        assert!(active.redo_reorder());
        assert!(!invalidate_global_redo(&mut seen, &mut active, &mut library, &mut parked));
        assert!(active.undo_reorder());
        assert!(!library.reorder_playlist(first, 0).unwrap());
        assert!(library.reorder_playlist(first, usize::MAX).is_err());
        let mut other_window = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        other_window.insert_recorded(0, vec![source("other.mp4")]);
        assert!(!invalidate_global_redo(&mut seen, &mut active, &mut library, &mut parked));
        assert!(active.history_sequence(true).is_some());
        assert!(parked[0].history_sequence(true).is_some());
        // A collection edit invalidates all playlist redo branches.
        assert!(library.reorder_playlist(first, 1).unwrap());
        assert!(invalidate_global_redo(&mut seen, &mut active, &mut library, &mut parked));
        assert!(active.history_sequence(true).is_none());
        assert!(parked[0].history_sequence(true).is_none());
        assert!(parked[0].history_sequence(false).is_some());
        assert!(library.collection_history_sequence(false).is_some());
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        // A new playlist edit also invalidates the collection redo branch.
        active.insert_recorded(0, vec![source("new.mp4")]);
        assert!(invalidate_global_redo(&mut seen, &mut active, &mut library, &mut parked));
        assert!(library.collection_history_sequence(true).is_none());
        assert!(active.history_sequence(false).is_some());
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn global_history_untracked_edit_invalidates_redo_and_keeps_newer_undo() {
        let mut library = Library::empty(true);
        let mut active = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        let mut inactive = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        let source = |name: &str| MediaSource::File(PathBuf::from(name));
        let mut seen = 0;
        inactive.insert_recorded(0, vec![source("older.mp4")]);
        active.insert_recorded(0, vec![source("active.mp4")]);
        inactive.insert_recorded(1, vec![source("newer.mp4")]);
        let newer = inactive.history_sequence(false);
        inactive.insert_recorded(2, vec![source("future.mp4")]);
        assert!(invalidate_global_redo(&mut seen, &mut inactive, &mut library, std::iter::empty()));
        assert!(inactive.undo_reorder());
        let mut parked = inactive.park_history(None).unwrap();
        assert!(parked.history_sequence(true).is_some());

        let boundary = active.record_untracked_content_edit();
        library.prune_collection_history_boundary(boundary);
        parked.prune_history_boundary(boundary);
        assert!(invalidate_global_redo(&mut seen, &mut active, &mut library, std::iter::once(&mut parked)));
        assert!(active.history_sequence(false).is_none());
        assert!(parked.history_sequence(true).is_none());
        assert_eq!(parked.history_sequence(false), newer);
        assert!(parked.distant_history_sequence(false) == newer);
        assert_eq!(active.items.len(), 1);
    }

    #[test]
    fn global_history_budget_evicts_chronological_endpoints() {
        let root = std::env::temp_dir().join(format!("mavplayer-history-budget-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        let mut active = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        let mut inactive = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        active.insert_recorded(0, vec![MediaSource::File(PathBuf::from("old.mp4"))]);
        assert!(library.reorder_playlist(first, 1).unwrap());
        inactive.insert_recorded(0, vec![MediaSource::File(PathBuf::from("new.mp4"))]);
        let oldest = active.history_sequence(false).unwrap();
        let newest = inactive.history_sequence(false).unwrap();
        assert!(inactive.undo_reorder());
        let mut parked = inactive.park_history(None).unwrap();
        let undo = [
            active.distant_history_sequence(false),
            library.distant_collection_history_sequence(false),
            parked.distant_history_sequence(false),
        ]
        .into_iter()
        .flatten()
        .min();
        let redo = parked.distant_history_sequence(true);
        assert_eq!(undo, Some(oldest));
        assert_eq!(redo, Some(newest));
        let boundary = super::super::HistoryBoundary::evict_distant(undo, redo).unwrap();
        active.prune_history_boundary(boundary);
        library.prune_collection_history_boundary(boundary);
        parked.prune_history_boundary(boundary);
        assert!(active.history_sequence(false).is_none());
        assert!(library.collection_history_sequence(false).is_some());
        assert_eq!(parked.history_sequence(true), Some(newest));
        let boundary = super::super::HistoryBoundary::evict_distant(None, redo).unwrap();
        parked.prune_history_boundary(boundary);
        assert!(parked.is_empty());
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn global_history_trash_boundary_prunes_across_workspaces() {
        for redo in [false, true] {
            let root = std::env::temp_dir().join(format!("mavplayer-history-trash-{}", uuid::Uuid::new_v4()));
            let mut library = Library::open(&root).unwrap();
            let first = library.active_playlist_id().unwrap();
            library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
            let mut active = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
            let mut inactive = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
            let source = |name: &str| MediaSource::File(PathBuf::from(name));
            active.insert_recorded(0, vec![source("first.mp4")]);
            assert!(library.reorder_playlist(first, 1).unwrap());
            inactive.add(vec![source("deleted.mp4")]);
            let item = inactive.items[0].id;
            inactive.remove_ids_recorded(&std::collections::HashSet::from([item]));
            let deletion = uuid::Uuid::new_v4();
            inactive.set_latest_history_deletion(Some(deletion));
            active.insert_recorded(1, vec![source("second.mp4")]);
            assert!(library.reorder_playlist(first, 0).unwrap());
            let expected_active = active.history_sequence(false).unwrap();
            let expected_collection = library.collection_history_sequence(false).unwrap();
            if redo {
                for _ in 0..2 {
                    assert!(active.undo_reorder());
                    assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
                }
                assert!(inactive.undo_reorder());
            }
            let mut parked = inactive.park_history(None).unwrap();
            let mut boundary = active.expired_deletion_boundary(deletion);
            boundary.merge(parked.expired_deletion_boundary(deletion));
            active.prune_history_boundary(boundary);
            library.prune_collection_history_boundary(boundary);
            parked.prune_history_boundary(boundary);
            assert!(parked.is_empty());
            if redo {
                assert!(active.history_sequence(true).unwrap() < expected_active);
                assert!(library.collection_history_sequence(true).unwrap() < expected_collection);
                assert!(active.redo_reorder());
                assert_eq!(library.replay_collection_order(true).unwrap(), Some(first));
                assert!(active.history_sequence(true).is_none());
                assert!(library.collection_history_sequence(true).is_none());
            } else {
                assert_eq!(active.history_sequence(false), Some(expected_active));
                assert_eq!(library.collection_history_sequence(false), Some(expected_collection));
                assert!(active.undo_reorder());
                assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
                assert!(active.history_sequence(false).is_none());
                assert!(library.collection_history_sequence(false).is_none());
            }
            drop(library);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn collection_lifecycle_active_duplicate_undo_redo() {
        let root = std::env::temp_dir().join(format!("mavplayer-active-duplicate-history-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let original = library.active_playlist_id().unwrap();
        let quality = ThumbnailOverrides {
            frequency: Some(crate::engine::thumbnails::ThumbnailFrequency::High),
            resolution: Some(crate::engine::thumbnails::ThumbnailResolution::Ultra),
        };
        let rules = ImportOverrides {
            filmstrip: Some(false),
            waveform_video: Some(true),
            average_color: Some(true),
            frame_difference: Some(false),
            ..Default::default()
        };
        let mut source = snapshot("duplicate.mp4", 12.0);
        source.thumbnail_quality = quality;
        source.import_rules = rules;
        library.capture(source.clone(), true, true);
        library.flush().unwrap();
        let duplicate = library.duplicate_active_recorded("Copy".into(), source.clone()).unwrap();
        assert_eq!(library.active_playlist_id(), Some(duplicate));
        let copy = library.snapshot().clone();
        assert_ne!(source.ids, copy.ids);
        assert_eq!(source.sources, copy.sources);
        assert_eq!(copy.thumbnail_quality, quality);
        assert_eq!(copy.import_rules, rules);
        let sequence = library.collection_history_sequence(false);
        assert!(library.collection_replay_removes_active(false));
        let mut draft = copy.clone();
        draft.artwork = None;
        draft.custom_titles.insert(0, "Unsaved change".into());
        library.slots[library.active].draft = Some(draft.clone());
        assert!(library.replay_collection_order(false).is_err());
        assert_eq!(library.collection_history_sequence(false), sequence);
        assert_eq!(library.active_playlist_id(), Some(duplicate));
        assert_eq!(library.snapshot(), &draft);
        library.slots[library.active].draft = None;
        for cycle in 0..2 {
            if cycle != 0 {
                assert!(library.switch(1));
            }
            assert!(library.collection_replay_removes_active(false));
            assert_eq!(library.replay_collection_order(false).unwrap(), Some(duplicate));
            assert_eq!(library.active_playlist_id(), Some(original));
            assert_eq!(library.snapshot(), &source);
            assert_eq!(library.replay_collection_order(true).unwrap(), Some(duplicate));
            assert_eq!(library.playlist_browse_snapshot(duplicate), Some(&copy));
        }
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_lifecycle_duplicate_playback_origin() {
        let root = std::env::temp_dir().join(format!("mavplayer-duplicate-playback-origin-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let origin = library.active_playlist_id().unwrap();
        let mut source = snapshot("same.mp4", 12.0);
        source.sources.push(source.sources[0].clone());
        source.ids.push(PlaylistItemId::new());
        source.current = Some(1);
        library.capture(source.clone(), true, true);
        library.flush().unwrap();
        library.create_recorded("Neighbor".into()).unwrap();
        let neighbor = library.active_playlist_id().unwrap();
        assert!(library.switch(0));
        let duplicate = library.duplicate_active_recorded("Copy".into(), source.clone()).unwrap();
        let copy = library.snapshot().clone();
        assert_eq!(library.collection_duplicate_playback_origin(false), Some(origin));
        assert_eq!(library.collection_duplicate_playback_origin(true), None);
        // A position-only draft must not prevent a handoff during playback.
        let mut progressed = copy.clone();
        progressed.position = Some(14.0);
        library.capture(progressed, false, false);
        let original_index = library.playlist_index(origin).unwrap();
        let mut changed = source.clone();
        changed.ids.swap(0, 1);
        library.slots[original_index].draft = Some(changed);
        assert_eq!(library.collection_duplicate_playback_origin(false), None);
        let sequence = library.collection_history_sequence(false);
        assert!(library.replay_collection_order_with_origin(false, Some(origin)).is_err());
        assert_eq!(library.collection_history_sequence(false), sequence);
        assert_eq!(library.active_playlist_id(), Some(duplicate));
        library.slots[original_index].draft = Some(source.clone());
        assert_eq!(library.replay_collection_order_with_origin(false, Some(origin)).unwrap(), Some(duplicate));
        assert_eq!(library.active_playlist_id(), Some(origin));
        assert_ne!(library.active_playlist_id(), Some(neighbor));
        assert_eq!(library.snapshot(), &source);
        assert_eq!(library.replay_collection_order(true).unwrap(), Some(duplicate));
        assert_eq!(library.playlist_browse_snapshot(duplicate), Some(&copy));
        assert_eq!(library.active_playlist_id(), Some(origin));
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_lifecycle_mixed_order_history() {
        let root = std::env::temp_dir().join(format!("mavplayer-mixed-order-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        let second = library.slots[1].id;
        let order = |library: &Library| library.slots.iter().map(|slot| slot.id).collect::<Vec<_>>();
        let mut states = vec![order(&library)];
        assert!(library.reorder_playlist(second, 0).unwrap());
        states.push(order(&library));
        library.create_recorded("Created".into()).unwrap();
        let created = library.active_playlist_id().unwrap();
        states.push(order(&library));
        assert!(library.switch(library.playlist_index(first).unwrap()));
        library.flush().unwrap();
        let duplicate = library.duplicate_inactive(second, "Copy").unwrap();
        states.push(order(&library));
        assert!(library.reorder_playlist(duplicate, 0).unwrap());
        states.push(order(&library));
        assert!(library.delete_playlist_recorded(created).unwrap());
        states.push(order(&library));
        let receipt = library.trash_records().unwrap().pop().unwrap();
        assert_eq!(library.trash_restore_playlist_recorded(receipt.id, None).unwrap(), created);
        states.push(order(&library));
        for _ in 0..3 {
            for expected in states[..states.len() - 1].iter().rev() {
                assert!(library.replay_collection_order(false).unwrap().is_some());
                assert_eq!(&order(&library), expected);
                assert_eq!(library.active_playlist_id(), Some(first));
            }
            assert!(!library.has_collection_history(false));
            for expected in states.iter().skip(1) {
                assert!(library.replay_collection_order(true).unwrap().is_some());
                assert_eq!(&order(&library), expected);
                assert_eq!(library.active_playlist_id(), Some(first));
            }
            assert!(!library.has_collection_history(true));
        }
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_lifecycle_delete_restore_chain() {
        let root = std::env::temp_dir().join(format!("mavplayer-restore-chain-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let active = library.active_playlist_id().unwrap();
        library.create_recorded("Restore chain".into()).unwrap();
        let id = library.active_playlist_id().unwrap();
        library.capture(snapshot("restore.mp4", 12.0), true, true);
        library.flush().unwrap();
        assert!(library.switch(0));
        library.flush().unwrap();
        assert!(library.delete_playlist_recorded(id).unwrap());
        let receipt = library.trash_records().unwrap().pop().unwrap();
        assert_eq!(library.trash_restore_playlist_recorded(receipt.id, None).unwrap(), id);
        for _ in 0..3 {
            assert_eq!(library.replay_collection_order(false).unwrap(), Some(id));
            assert!(library.playlist_index(id).is_none());
            assert_eq!(library.replay_collection_order(false).unwrap(), Some(id));
            assert!(library.playlist_index(id).is_some());
            assert_eq!(library.replay_collection_order(true).unwrap(), Some(id));
            assert!(library.playlist_index(id).is_none());
            assert_eq!(library.replay_collection_order(true).unwrap(), Some(id));
            assert!(library.playlist_index(id).is_some());
            assert_eq!(library.active_playlist_id(), Some(active));
            assert!(library.trash_records().unwrap().is_empty());
        }
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_lifecycle_deleted_local_history() {
        let root = std::env::temp_dir().join(format!("mavplayer-local-history-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let active = library.active_playlist_id();
        library.create_recorded("Original".into()).unwrap();
        let owner = library.active_playlist_id().unwrap();
        let saved = snapshot("clip.mp4", 10.0);
        library.capture(saved.clone(), true, true);
        library.flush().unwrap();
        assert!(library.rename_active_recorded("Original", "Renamed").unwrap());
        let mut queue = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        queue.add(saved.sources.clone());
        queue.items[0].persistent_id = saved.ids[0];
        queue.record_playlist_rename(super::super::PlaylistRenameHistory {
            playlist: owner,
            before: "Original".into(),
            after: "Renamed".into(),
        });
        let history = queue.park_history(library.draft_history_context()).unwrap();
        assert!(library.switch(0));
        library.flush().unwrap();
        assert!(library.delete_playlist_recorded(owner).unwrap());
        assert!(library.collection_history_can_restore(owner));
        assert!(library.playlist_index(owner).is_none());
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(owner));
        let (name, history) = library.replay_parked_rename(owner, "Renamed", &saved, &history, false).unwrap();
        assert_eq!(name, "Original");
        let (name, _) = library.replay_parked_rename(owner, &name, &saved, &history, true).unwrap();
        assert_eq!(name, "Renamed");
        assert_eq!(library.replay_collection_order(true).unwrap(), Some(owner));
        assert!(library.collection_history_can_restore(owner));
        assert_eq!(library.active_playlist_id(), active);
        let sequence = library.collection_history_sequence(false);
        library.prune_collection_history_boundary(super::super::HistoryBoundary::lost_branch(sequence, false));
        assert!(!library.collection_history_can_restore(owner));
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_lifecycle_delete_undo_redo() {
        let root = std::env::temp_dir().join(format!("mavplayer-delete-history-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let original = library.active_playlist_id().unwrap();
        library.create_recorded("Deleted".into()).unwrap();
        let deleted = library.active_playlist_id().unwrap();
        library.capture(snapshot("deleted.mp4", 12.0), true, true);
        library.flush().unwrap();
        let saved = library.snapshot().clone();
        assert!(library.switch(0));
        library.flush().unwrap();
        assert!(library.delete_playlist_recorded(deleted).unwrap());
        let sequence = library.collection_history_sequence(false);
        for _ in 0..2 {
            assert_eq!(library.replay_collection_order(false).unwrap(), Some(deleted));
            assert_eq!(library.playlist_browse_snapshot(deleted), Some(&saved));
            assert_eq!(library.playlist_index(deleted), Some(1));
            assert_eq!(library.active_playlist_id(), Some(original));
            assert_eq!(library.collection_history_sequence(true), sequence);
            assert!(library.switch(1));
            assert!(library.collection_replay_removes_active(true));
            let mut changed = saved.clone();
            changed.custom_titles.insert(0, "Unsaved title".into());
            library.slots[library.active].draft = Some(changed.clone());
            assert!(library.replay_collection_order(true).is_err());
            assert_eq!(library.snapshot(), &changed);
            assert_eq!(library.collection_history_sequence(true), sequence);
            let mut progressed = saved.clone();
            progressed.position = Some(13.0);
            library.slots[library.active].draft = Some(progressed);
            assert_eq!(library.replay_collection_order(true).unwrap(), Some(deleted));
            assert!(library.playlist_index(deleted).is_none());
            assert_eq!(library.active_playlist_id(), Some(original));
            assert_eq!(library.trash_records().unwrap().len(), 1);
        }
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_lifecycle_create_undo_redo() {
        let root = std::env::temp_dir().join(format!("mavplayer-create-history-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let original = library.active_playlist_id().unwrap();
        library.create_recorded("Created".into()).unwrap();
        let created = library.active_playlist_id().unwrap();
        let sequence = library.collection_history_sequence(false);
        assert!(library.collection_replay_removes_active(false));
        for cycle in 0..2 {
            if cycle == 1 {
                assert!(library.switch(1));
                assert!(library.collection_replay_removes_active(false));
            }
            assert_eq!(library.replay_collection_order(false).unwrap(), Some(created));
            assert!(library.playlist_index(created).is_none());
            assert_eq!(library.active_playlist_id(), Some(original));
            assert_eq!(library.collection_history_sequence(true), sequence);
            assert_eq!(library.replay_collection_order(true).unwrap(), Some(created));
            assert_eq!(library.playlist_index(created), Some(1));
            assert_eq!(library.active_playlist_id(), Some(original));
        }
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn global_history_membership_edits_discard_stale_order_and_redo() {
        let root = std::env::temp_dir().join(format!("mavplayer-membership-history-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        let mut active = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        let mut seen = library.last_history_edit();
        for operation in 0..4 {
            active.insert_recorded(0, vec![MediaSource::File(PathBuf::from("first.mp4"))]);
            assert!(invalidate_global_redo(&mut seen, &mut active, &mut library, std::iter::empty()));
            let from = library.playlist_index(first).unwrap();
            let to = if from == 0 { 1 } else { 0 };
            assert!(library.reorder_playlist(first, to).unwrap());
            assert!(invalidate_global_redo(&mut seen, &mut active, &mut library, std::iter::empty()));
            assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
            assert!(active.undo_reorder());
            assert!(active.history_sequence(true).is_some());
            assert!(library.collection_history_sequence(true).is_some());
            match operation {
                0 => library.create("Created".into()),
                1 => assert!(library.duplicate("Duplicate".into(), snapshot("duplicate.mp4", 0.))),
                2 => assert!(library.delete_active().unwrap()),
                _ => {
                    library.copy_playlist("Copied", false, snapshot("copied.mp4", 0.)).unwrap();
                }
            }
            assert!(invalidate_global_redo(&mut seen, &mut active, &mut library, std::iter::empty()));
            assert!(active.history_sequence(true).is_none());
            assert!(!library.has_collection_history(false));
            assert!(!library.has_collection_history(true));
            library.flush().unwrap();
        }
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_history_remote_replay_waits_for_confirmation() {
        let root = std::env::temp_dir().join(format!("mavplayer-remote-replay-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        let active = library.active_playlist_id().unwrap();
        let to = 1 - library.playlist_index(active).unwrap();
        let before = library.slots.iter().map(|slot| slot.id).collect();
        library.record_collection_command(
            CollectionHistoryAction::RemoteCopy {
                destination: CollectionId::new(),
                playlist: PlaylistId::new(),
                name: "Copy".into(),
                receipt: None,
                deletion: None,
            },
            before,
        );
        let sequence = library.collection_history_sequence(false).unwrap();
        let failed = library.begin_remote_history_replay(false).unwrap();
        assert!(library.reorder_playlist(active, to).is_err());
        assert!(library.set_playlist_artwork(library.active_playlist_id().unwrap(), None).is_err());
        let quality = ThumbnailOverrides {
            frequency: Some(crate::engine::thumbnails::ThumbnailFrequency::High),
            resolution: Some(crate::engine::thumbnails::ThumbnailResolution::Ultra),
        };
        let rules = ImportOverrides {
            filmstrip: Some(false),
            waveform_video: Some(true),
            average_color: Some(true),
            frame_difference: Some(false),
            ..Default::default()
        };
        assert!(library.set_playlist_thumbnail_overrides(active, quality).is_err());
        assert!(library.set_playlist_import_overrides(active, rules).is_err());
        let mut moves = MoveProgress::default();
        let mut restores = RestoreProgress::default();
        let live = library.snapshot().clone();
        assert_eq!(library.poll_inbox(&mut Vec::new()).unwrap(), 0);
        library.poll_moves(&live, &mut moves).unwrap();
        library.poll_queued_restores(&live, &mut restores).unwrap();
        assert!(moves.retry && restores.retry);
        assert!(library.cancel_pending_restore(false, uuid::Uuid::new_v4()).is_err());
        assert!(library.begin_remote_history_replay(false).is_err());
        assert!(library.replay_collection_order(false).is_err());
        library.prune_collection_history_boundary(super::super::HistoryBoundary::lost_branch(Some(sequence), false));
        assert_eq!(library.collection_history_sequence(false), Some(sequence));
        assert_eq!(library.collection_history_sequence(true), None);
        assert!(library.finish_remote_history_replay(failed, false));
        let retry = library.begin_remote_history_replay(false).unwrap();
        assert_ne!(failed.attempt, retry.attempt);
        assert!(!library.finish_remote_history_replay(failed, true));
        assert!(library.finish_remote_history_replay(retry, true));
        assert_eq!(library.collection_history_sequence(false), None);
        assert_eq!(library.collection_history_sequence(true), Some(sequence));
        assert!(!library.finish_remote_history_replay(retry, true));
        let redo = library.begin_remote_history_replay(true).unwrap();
        library.clear_collection_redo_history();
        library.prune_collection_history_boundary(super::super::HistoryBoundary::lost_branch(Some(sequence), true));
        assert_eq!(library.collection_history_sequence(true), Some(sequence));
        assert!(library.finish_remote_history_replay(redo, true));
        assert_eq!(library.collection_history_sequence(false), Some(sequence));
        assert_eq!(library.collection_history_sequence(true), None);
        let stale = library.begin_remote_history_replay(false).unwrap();
        library.record_membership_edit();
        assert!(!library.finish_remote_history_replay(stale, true));
        assert!(library.has_pending_remote_history());
        assert_eq!(library.collection_history_sequence(true), None);
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_history_remote_copy_placeholder_preserves_chronology() {
        let root = std::env::temp_dir().join(format!("mavplayer-remote-history-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        assert!(library.reorder_playlist(first, 1).unwrap());
        let older = library.collection_history_sequence(false).unwrap();
        let before: Vec<_> = library.slots.iter().map(|slot| slot.id).collect();
        let bytes = library.collection_history_bytes();
        let destination = CollectionId::new();
        let playlist = PlaylistId::new();
        let name = "Remote copy".repeat(128);
        let payload_bytes = name.capacity();
        library.record_collection_command(
            CollectionHistoryAction::RemoteCopy {
                destination,
                playlist,
                name: name.clone(),
                receipt: None,
                deletion: None,
            },
            before.clone(),
        );
        let sequence = library.collection_history_sequence(false).unwrap();
        assert!(sequence > older);
        assert!(library.collection_history_bytes() >= bytes + payload_bytes);
        assert_eq!(library.collection_history_action_label(false), Some(format!("Undo Copy Playlist \"{name}\"")));
        let entry = library.collection_history_undo.back().unwrap();
        assert_eq!(entry.before, entry.after);
        assert!(matches!(&entry.action, CollectionHistoryAction::RemoteCopy {
            destination: d, playlist: p, ..
        } if *d == destination && *p == playlist));
        assert!(library.replay_collection_order(false).is_err());
        assert_eq!(library.collection_history_sequence(false), Some(sequence));
        assert_eq!(library.collection_history_sequence(true), None);
        assert_eq!(library.slots.iter().map(|slot| slot.id).collect::<Vec<_>>(), before);
        assert_eq!(library.active_playlist_id(), Some(first));
        library.trim_collection_history_to(0);
        assert_eq!(library.collection_history_bytes(), 0);
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn global_history_sequence_includes_collection_order() {
        let root = std::env::temp_dir().join(format!("mavplayer-history-sequence-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        let mut playlist = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        playlist.insert_recorded(0, vec![MediaSource::File(PathBuf::from("first.mp4"))]);
        let local = playlist.history_sequence(false).unwrap();
        assert!(library.reorder_playlist(first, 1).unwrap());
        let collection = library.collection_history_sequence(false).unwrap();
        assert!(local < collection);
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        assert_eq!(library.collection_history_sequence(true), Some(collection));
        assert_eq!(library.replay_collection_order(true).unwrap(), Some(first));
        assert_eq!(library.collection_history_sequence(false), Some(collection));
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_playlist_reorder_preserves_active_and_unsaved_drafts() {
        let root = std::env::temp_dir().join(format!("mavplayer-reorder-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        library.set_autosave(false);
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        library.copy_playlist("Third", false, snapshot("third.mp4", 0.)).unwrap();
        let second = library.slots[1].id;
        let third = library.slots[2].id;
        let draft = snapshot("unsaved.mp4", 12.);
        library.capture(draft.clone(), false, false);
        assert_eq!(library.collection_history_action_label(false), None);
        assert!(library.reorder_playlist(first, 2).unwrap());
        let name = library.playlist_browse_name(first).unwrap().to_owned();
        assert_eq!(library.collection_history_action_label(false), Some(format!("Undo Move Playlist \"{name}\"")));
        assert_eq!(library.active_playlist_id(), Some(first));
        assert_eq!(library.snapshot(), &draft);
        assert_eq!(library.slots.iter().map(|slot| slot.id).collect::<Vec<_>>(), vec![second, third, first]);
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        assert_eq!(library.collection_history_action_label(true), Some(format!("Redo Move Playlist \"{name}\"")));
        assert_eq!(library.slots.iter().map(|slot| slot.id).collect::<Vec<_>>(), vec![first, second, third]);
        assert_eq!(library.replay_collection_order(false).unwrap(), None);
        assert_eq!(library.replay_collection_order(true).unwrap(), Some(first));
        assert_eq!(library.snapshot(), &draft);
        assert_eq!(library.active_playlist_id(), Some(first));
        assert!(!library.reorder_playlist(first, 2).unwrap());
        assert!(library.reorder_playlist(first, 3).is_err());
        drop(library);
        let mut restored = Library::open(&root).unwrap();
        assert_eq!(restored.active_playlist_id(), Some(first));
        assert_ne!(restored.snapshot(), &draft);
        assert_eq!(restored.slots.iter().map(|slot| slot.id).collect::<Vec<_>>(), vec![second, third, first]);
        restored.writable = false;
        assert!(restored.reorder_playlist(first, 0).is_err());
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_lifecycle_history_replay_failure_preserves_command() {
        let root = std::env::temp_dir().join(format!("mavplayer-lifecycle-history-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        assert!(library.reorder_playlist(first, 1).unwrap());
        let sequence = library.collection_history_sequence(false).unwrap();
        let edit = library.last_history_edit();
        library.writable = false;
        assert!(library.replay_collection_order(false).is_err());
        assert_eq!(library.collection_history_sequence(false), Some(sequence));
        assert_eq!(library.collection_history_sequence(true), None);
        assert_eq!(library.playlist_index(first), Some(1));
        library.writable = true;
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        assert_eq!(library.collection_history_sequence(true), Some(sequence));
        assert_eq!(library.last_history_edit(), edit);
        library.writable = false;
        assert!(library.replay_collection_order(true).is_err());
        assert_eq!(library.collection_history_sequence(true), Some(sequence));
        assert_eq!(library.collection_history_sequence(false), None);
        library.writable = true;
        assert_eq!(library.replay_collection_order(true).unwrap(), Some(first));
        assert_eq!(library.collection_history_sequence(false), Some(sequence));
        assert_eq!(library.last_history_edit(), edit);
        assert_eq!(library.active_playlist_id(), Some(first));
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_history_without_local_step_limit() {
        let root = std::env::temp_dir().join(format!("mavplayer-order-limit-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        for i in 0..40 {
            assert!(library.reorder_playlist(first, if i % 2 == 0 { 1 } else { 0 }).unwrap());
        }
        assert_eq!(library.collection_history_undo.len(), 40);
        assert!(library.collection_history_bytes() < super::super::HISTORY_BUDGET_BYTES);
        for _ in 0..40 {
            assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        }
        assert_eq!(library.replay_collection_order(false).unwrap(), None);
        for _ in 0..40 {
            assert_eq!(library.replay_collection_order(true).unwrap(), Some(first));
        }
        assert_eq!(library.replay_collection_order(true).unwrap(), None);
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_history_budget_keeps_nearest_order_change() {
        let root = std::env::temp_dir().join(format!("mavplayer-order-budget-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        library.copy_playlist("Third", false, snapshot("third.mp4", 0.)).unwrap();
        assert!(library.reorder_playlist(first, 1).unwrap());
        assert!(library.reorder_playlist(first, 2).unwrap());
        let entry = library.collection_history_undo.back().unwrap();
        let budget = std::mem::size_of::<CollectionHistoryCommand>()
            + (entry.before.capacity() + entry.after.capacity()) * std::mem::size_of::<PlaylistId>();
        library.trim_collection_history_to(budget);
        assert!(library.collection_history_bytes() <= budget);
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        assert_eq!(library.playlist_index(first), Some(1));
        assert_eq!(library.replay_collection_order(false).unwrap(), None);
        assert_eq!(library.replay_collection_order(true).unwrap(), Some(first));
        library.trim_collection_history_to(0);
        assert_eq!(library.collection_history_bytes(), 0);
        assert_eq!(library.playlist_index(first), Some(2));
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_history_budget_counts_owned_text() {
        let mut draft = snapshot("example.mp4", 0.);
        let before = draft.history_bytes();
        draft.custom_titles.insert(0, "x".repeat(4096));
        assert!(draft.history_bytes() >= before + 4096);
    }

    #[test]
    fn collection_playlist_reorder_history_scope_survives_workspace_switch() {
        let root = std::env::temp_dir().join(format!("mavplayer-order-scope-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        let second = library.slots[1].id;
        assert!(library.reorder_playlist(first, 1).unwrap());
        assert!(library.switch(library.playlist_index(second).unwrap()));
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        assert_eq!(library.active_playlist_id(), Some(second));
        assert_eq!(library.replay_collection_order(true).unwrap(), Some(first));
        assert_eq!(library.active_playlist_id(), Some(second));
        library.flush().unwrap();
        drop(library);
        let mut reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.active_playlist_id(), Some(second));
        assert_eq!(reopened.playlist_index(first), Some(1));
        assert_eq!(reopened.replay_collection_order(false).unwrap(), None);
        assert_eq!(reopened.replay_collection_order(true).unwrap(), None);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_playlist_reorder_history_conflict_and_redo_branch() {
        let root = std::env::temp_dir().join(format!("mavplayer-reorder-history-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let first = library.active_playlist_id().unwrap();
        library.copy_playlist("Second", false, snapshot("second.mp4", 0.)).unwrap();
        library.copy_playlist("Third", false, snapshot("third.mp4", 0.)).unwrap();
        let second = library.slots[1].id;
        assert!(library.reorder_playlist(first, 2).unwrap());
        assert!(library.reorder_playlist(second, 2).unwrap());
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(second));
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        assert_eq!(library.replay_collection_order(true).unwrap(), Some(first));
        assert!(library.reorder_playlist(first, 0).unwrap());
        assert_eq!(library.replay_collection_order(true).unwrap(), None);
        library.copy_playlist("Fourth", false, snapshot("fourth.mp4", 0.)).unwrap();
        assert!(!library.has_collection_history(false));
        assert_eq!(library.replay_collection_order(false).unwrap(), None);
        assert!(library.reorder_playlist(first, 3).unwrap());
        assert_eq!(library.replay_collection_order(false).unwrap(), Some(first));
        assert_eq!(library.replay_collection_order(false).unwrap(), None);
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn playlist_browse_uses_working_snapshot_without_activating_or_saving() {
        let mut library = Library::empty(true);
        let active = library.active_playlist_id();
        let mut other = Slot::new("Other playlist".into(), false);
        other.saved = snapshot("saved.mp4", 0.0);
        let mut draft = other.saved.clone();
        let id = PlaylistItemId::new();
        draft.sources.push(MediaSource::File("draft.mp4".into()));
        draft.ids.push(id);
        draft.custom_titles.insert(1, "Draft title".into());
        other.draft = Some(draft.clone());
        let playlist = other.id;
        library.slots.push(other);
        let dirty = library.dirty;
        assert_eq!(library.playlist_browse_name(playlist), Some("Other playlist"));
        assert_eq!(library.playlist_browse_snapshot(playlist), Some(&draft));
        assert_eq!(library.playlist_item_index(playlist, id), Some(1));
        assert_eq!(library.playlist_item_index(playlist, PlaylistItemId::new()), None);
        assert_eq!(library.active_playlist_id(), active);
        assert_eq!(library.slots[1].saved.sources.len(), 1);
        assert_eq!(library.dirty, dirty);
        library.slots.remove(1);
        assert!(library.playlist_browse_snapshot(playlist).is_none());
    }

    #[test]
    fn playlist_summary_distinguishes_saved_and_working_snapshots() {
        use super::super::collections::summary::SummaryCache;
        let root = std::env::temp_dir().join(format!("mavplayer-summary-session-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        library.set_autosave(false);
        let saved = snapshot("saved.mp4", 0.0);
        library.capture(saved.clone(), true, true);
        library.flush().unwrap();
        let cache = SummaryCache::new(&root.join("cache"));
        let request = library.playlist_summary_request(library.active, true).unwrap();
        let committed = cache.resolve(&request, false, |_| Some(10.0));
        assert_eq!(committed.item_count, 1);
        let mut draft = saved;
        draft.sources.push(MediaSource::File(root.join("draft.mp4")));
        draft.ids.push(PlaylistItemId::new());
        library.capture(draft, false, false);
        assert_eq!(library.playlist_summary_headers(false)[library.active].item_count, 2);
        assert_eq!(library.playlist_summary_headers(true)[library.active].item_count, 1);
        let request = library.playlist_summary_request(library.active, false).unwrap();
        assert_eq!(cache.resolve(&request, false, |_| Some(20.0)).known_duration_us, 40_000_000);
        let request = library.playlist_summary_request(library.active, true).unwrap();
        assert_eq!(cache.resolve(&request, false, |_| panic!("saved summary was overwritten")), committed);
        drop(library);
        let _ = fs::remove_dir_all(&root);
    }

    fn sample_artwork() -> PlaylistArtwork {
        PlaylistArtwork::from_bgra(image::RgbaImage::from_pixel(8, 8, image::Rgba([45, 70, 120, 128]))).unwrap()
    }

    #[test]
    fn playlist_thumbnail_quality_edit_preserves_inactive_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-quality-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let saved = snapshot("original.mp4", 12.0);
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        lib.change_autosave(saved.clone(), false).unwrap();
        let target = lib.active_playlist_id().unwrap();
        let mut working = saved.clone();
        working.custom_titles.insert(0, "Unsaved title".into());
        lib.capture(working.clone(), true, false);
        lib.create("Other".into());
        let active = lib.active_playlist_id();
        let playback = lib.snapshot().clone();
        let quality = ThumbnailOverrides {
            resolution: Some(crate::engine::thumbnails::ThumbnailResolution::Ultra),
            ..Default::default()
        };
        lib.set_playlist_thumbnail_overrides(target, quality).unwrap();
        working.thumbnail_quality = quality;
        assert_eq!(lib.playlist_browse_snapshot(target), Some(&working));
        assert_eq!(lib.active_playlist_id(), active);
        assert_eq!(lib.snapshot(), &playback);
        let mut disk = Library::open_selected(&root, lib.collection_id(), true).unwrap();
        let mut committed = saved.clone();
        committed.thumbnail_quality = quality;
        assert_eq!(disk.playlist_browse_snapshot(target), Some(&committed));
        assert!(disk.set_playlist_thumbnail_overrides(target, Default::default()).is_err());
        drop(disk);
        lib.set_playlist_thumbnail_overrides(target, Default::default()).unwrap();
        working.thumbnail_quality = Default::default();
        assert_eq!(lib.playlist_browse_snapshot(target), Some(&working));
        drop(lib);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.playlist_browse_snapshot(target), Some(&saved));
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn playlist_artwork_persists_without_saving_unrelated_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-artwork-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let original = snapshot("saved.mp4", 5.0);
        library.set_autosave(false);
        library.capture(original.clone(), true, true);
        library.flush().unwrap();
        let mut draft = original.clone();
        draft.sources.push(MediaSource::File(root.join("unsaved.mp4")));
        draft.ids.push(PlaylistItemId::new());
        library.capture(draft.clone(), true, false);
        let artwork = sample_artwork();
        library.set_playlist_artwork(library.active_playlist_id().unwrap(), Some(artwork.clone())).unwrap();
        draft.artwork = Some(artwork.clone());
        assert_eq!(library.snapshot(), &draft);
        let id = library.collection_id().unwrap();
        let mut reader = Library::open_selected(&root, Some(id), true).unwrap();
        let mut saved = original.clone();
        saved.artwork = Some(artwork.clone());
        assert_eq!(reader.snapshot(), &saved);
        assert!(reader.set_playlist_artwork(reader.active_playlist_id().unwrap(), None).is_err());
        drop(reader);
        library.set_playlist_artwork(library.active_playlist_id().unwrap(), None).unwrap();
        draft.artwork = None;
        assert_eq!(library.snapshot(), &draft);
        drop(library);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.snapshot(), &original);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inactive_playlist_management_artwork_preserves_draft() {
        for autosave in [false, true] {
            let root = std::env::temp_dir().join(format!("mavplayer-inactive-artwork-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            let saved = snapshot("original.mp4", 12.0);
            lib.capture(saved.clone(), true, true);
            lib.flush().unwrap();
            if !autosave {
                lib.change_autosave(saved.clone(), false).unwrap();
            }
            let target = lib.active_playlist_id().unwrap();
            let mut working = saved.clone();
            if !autosave {
                working.custom_titles.insert(0, "Unsaved title".into());
                lib.capture(working.clone(), true, false);
            }
            lib.create("Other".into());
            let active = lib.active_playlist_id();
            let playback = snapshot("playing.mp4", 24.0);
            lib.capture(playback.clone(), true, true);
            lib.flush().unwrap();
            let artwork = sample_artwork();
            lib.set_playlist_artwork(target, Some(artwork.clone())).unwrap();
            working.artwork = Some(artwork.clone());
            assert_eq!(lib.playlist_browse_snapshot(target), Some(&working));
            assert_eq!(lib.active_playlist_id(), active);
            assert_eq!(lib.snapshot(), &playback);
            assert!(lib.trash_records().unwrap().is_empty());
            let mut disk = Library::open_selected(&root, lib.collection_id(), true).unwrap();
            let mut committed = saved.clone();
            committed.artwork = Some(artwork);
            assert_eq!(disk.playlist_browse_snapshot(target), Some(&committed));
            assert!(disk.set_playlist_artwork(target, None).is_err());
            drop(disk);
            lib.set_playlist_artwork(target, None).unwrap();
            working.artwork = None;
            assert_eq!(lib.playlist_browse_snapshot(target), Some(&working));
            assert!(lib.set_playlist_artwork(PlaylistId::new(), Some(sample_artwork())).is_err());
            drop(lib);
            let restored = Library::open(&root).unwrap();
            assert_eq!(restored.playlist_browse_snapshot(target), Some(&saved));
            assert_eq!(restored.active_playlist_id(), active);
            drop(restored);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn inactive_playlist_management_duplicate_preserves_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-inactive-duplicate-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let saved = snapshot("original.mp4", 12.0);
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        lib.change_autosave(saved.clone(), false).unwrap();
        let source = lib.active_playlist_id().unwrap();
        let mut draft = saved.clone();
        draft.sources.push(saved.sources[0].clone());
        draft.ids.push(PlaylistItemId::new());
        draft.custom_titles.insert(1, "Unsaved duplicate occurrence".into());
        lib.capture(draft.clone(), true, false);
        lib.create("Other".into());
        let active = lib.active_playlist_id();
        let playback = snapshot("playing.mp4", 24.0);
        lib.capture(playback.clone(), true, true);
        lib.flush().unwrap();
        assert!(lib.duplicate_inactive(source, "Other").is_err());
        assert!(lib.duplicate_inactive(PlaylistId::new(), "Missing").is_err());
        let duplicate = lib.duplicate_inactive(source, "Copy").unwrap();
        assert_ne!(source, duplicate);
        assert_eq!(lib.active_playlist_id(), active);
        assert_eq!(lib.snapshot(), &playback);
        assert_eq!(lib.playlist_browse_snapshot(source), Some(&draft));
        let copy = lib.playlist_browse_snapshot(duplicate).unwrap().clone();
        assert!(copy.ids.iter().all(|id| !draft.ids.contains(id)));
        assert_ne!(copy.ids[0], copy.ids[1]);
        let mut expected = draft.clone();
        expected.ids = copy.ids.clone();
        assert_eq!(copy, expected);
        assert!(lib.slots[lib.playlist_index(duplicate).unwrap()].autosave);
        assert!(lib.trash_records().unwrap().is_empty());
        let sequence = lib.collection_history_sequence(false);
        assert!(sequence.is_some());
        assert!(lib.collection_history_action_label(false).unwrap().contains("Duplicate"));
        for _ in 0..2 {
            assert_eq!(lib.replay_collection_order(false).unwrap(), Some(duplicate));
            assert!(lib.playlist_index(duplicate).is_none());
            assert_eq!(lib.active_playlist_id(), active);
            assert_eq!(lib.snapshot(), &playback);
            assert_eq!(lib.playlist_browse_snapshot(source), Some(&draft));
            assert_eq!(lib.collection_history_sequence(true), sequence);
            assert_eq!(lib.replay_collection_order(true).unwrap(), Some(duplicate));
            assert_eq!(lib.playlist_browse_snapshot(duplicate), Some(&copy));
            assert!(lib.slots[lib.playlist_index(duplicate).unwrap()].autosave);
        }
        let index = lib.playlist_index(duplicate).unwrap();
        let mut changed = copy.clone();
        changed.custom_titles.insert(0, "Changed after duplication".into());
        lib.slots[index].draft = Some(changed.clone());
        assert!(lib.replay_collection_order(false).is_err());
        assert_eq!(lib.playlist_browse_snapshot(duplicate), Some(&changed));
        assert_eq!(lib.collection_history_sequence(false), sequence);
        lib.slots[index].draft = None;
        drop(lib);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.active_playlist_id(), active);
        assert_eq!(restored.playlist_browse_snapshot(source), Some(&saved));
        assert_eq!(restored.playlist_browse_snapshot(duplicate), Some(&copy));
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn playlist_artwork_survives_removal_and_duplication() {
        let root = std::env::temp_dir().join(format!("mavplayer-artwork-duplicate-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let mut original = snapshot("source.mp4", 2.0);
        original.artwork = Some(sample_artwork());
        original.thumbnail_quality.resolution = Some(crate::engine::thumbnails::ThumbnailResolution::Ultra);
        library.capture(original.clone(), true, true);
        library.flush().unwrap();
        let mut removed = original.clone();
        removed.remove_entries(&original.ids);
        assert!(removed.sources.is_empty());
        assert_eq!(removed.artwork, original.artwork);
        assert_eq!(removed.thumbnail_quality, original.thumbnail_quality);
        assert!(library.duplicate("Duplicate".into(), original.clone()));
        assert_ne!(library.snapshot().ids, original.ids);
        assert_eq!(library.snapshot().artwork, original.artwork);
        library.flush().unwrap();
        drop(library);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.snapshot().artwork, original.artwork);
        assert_eq!(restored.snapshot().thumbnail_quality, original.thumbnail_quality);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn temporary_session_recovers_even_with_autosave_disabled() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut session = Library::new_session(&root).unwrap();
        let id = session.storage.as_ref().unwrap().collection.id;
        assert!(session.is_temporary());
        assert!(!session.autosave());
        let first = snapshot("first.mp4", 12.5);
        session.capture(first.clone(), false, false);
        session.flush().unwrap();
        session.create("Second".into());
        assert!(!session.autosave());
        let second = snapshot("second.mp4", 25.0);
        session.capture(second.clone(), false, false);
        session.flush().unwrap();
        assert!(Library::list_sessions(&root).unwrap().is_empty());
        assert!(Library::recover_session(&root, id).is_err());
        // Dropping without a normal close models an interrupted process.
        drop(session);
        assert_eq!(Library::list_sessions(&root).unwrap(), id.to_string());
        let mut session = Library::recover_session(&root, id).unwrap();
        assert_eq!(session.snapshot(), &second);
        assert!(session.switch(0));
        assert_eq!(session.snapshot(), &first);
        session.close_temporary().unwrap();
        assert!(Library::list_sessions(&root).unwrap().is_empty());
        assert!(Library::recover_session(&root, id).is_err());
        assert!(!root.join("collections").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn temporary_promotion_preserves_playlist_and_item_ids() {
        let root = std::env::temp_dir().join(format!("mavplayer-promote-{}", uuid::Uuid::new_v4()));
        let mut session = Library::new_session(&root).unwrap();
        let original = snapshot("first.mp4", 12.5);
        session.capture(original.clone(), true, false);
        let playlist_id = session.slots[0].id;
        session.promote_session(&root, "Saved session").unwrap();
        assert!(!session.is_temporary());
        assert!(session.autosave());
        assert_eq!(session.snapshot(), &original);
        assert_eq!(session.slots[0].id, playlist_id);
        assert!(Library::list_sessions(&root).unwrap().is_empty());
        let id = session.collection_id().unwrap();
        drop(session);
        let saved = Library::open_selected(&root, Some(id), false).unwrap();
        assert_eq!(saved.snapshot(), &original);
        drop(saved);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn kept_session_can_be_recovered_after_normal_exit() {
        let root = std::env::temp_dir().join(format!("mavplayer-keep-{}", uuid::Uuid::new_v4()));
        let mut session = Library::new_session(&root).unwrap();
        let id = session.storage.as_ref().unwrap().collection.id;
        let original = snapshot("kept.mp4", 10.0);
        session.capture(original.clone(), true, false);
        session.keep_session = true;
        assert!(session.can_leave());
        session.finish_temporary().unwrap();
        drop(session);
        let mut recovered = Library::recover_session(&root, id).unwrap();
        assert_eq!(recovered.snapshot(), &original);
        recovered.close_temporary().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_thumbnail_quality_persists_without_changing_membership() {
        use crate::engine::thumbnails::ThumbnailFrequency;
        use crate::playlist::collections::thumbnail_quality::ThumbnailOverrides;
        let root = std::env::temp_dir().join(format!("mavplayer-quality-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let id = library.collection_id().unwrap();
        let paths = CollectionPaths::new(&root);
        let manifest = fs::read(paths.collection_manifest(id)).unwrap();
        assert_eq!(library.collection_thumbnail_overrides().unwrap(), ThumbnailOverrides::default());
        let overrides = ThumbnailOverrides { frequency: Some(ThumbnailFrequency::Ultra), resolution: None };
        library.set_collection_thumbnail_overrides(overrides).unwrap();
        assert_eq!(fs::read(paths.collection_manifest(id)).unwrap(), manifest);
        let other_id = Library::create_collection(&root, "Other quality").unwrap();
        let other = Library::open_selected(&root, Some(other_id), false).unwrap();
        assert_eq!(other.collection_thumbnail_overrides().unwrap(), ThumbnailOverrides::default());
        drop(other);
        drop(library);
        let mut reopened = Library::open_selected(&root, Some(id), false).unwrap();
        assert_eq!(reopened.collection_thumbnail_overrides().unwrap(), overrides);
        reopened.set_collection_thumbnail_overrides(ThumbnailOverrides::default()).unwrap();
        assert_eq!(reopened.collection_thumbnail_overrides().unwrap(), ThumbnailOverrides::default());
        reopened.set_collection_thumbnail_overrides(overrides).unwrap();
        drop(reopened);
        let mut read_only = Library::open_selected(&root, Some(id), true).unwrap();
        assert_eq!(read_only.collection_thumbnail_overrides().unwrap(), overrides);
        assert_eq!(
            read_only.set_collection_thumbnail_overrides(overrides).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(read_only);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_management_keeps_ids_and_removed_files() {
        let root = std::env::temp_dir().join(format!("mavplayer-manage-{}", uuid::Uuid::new_v4()));
        let mut first = Library::open(&root).unwrap();
        let id = first.collection_id().unwrap();
        let second_id = Library::create_collection(&root, "Second").unwrap();
        assert!(first.rename_collection(&root, "second").is_err());
        first.rename_collection(&root, "Renamed").unwrap();
        assert_eq!(first.collection_id(), Some(id));
        assert_eq!(first.collection_label(), "Renamed");
        first.edit_collection_index(&root, Some(1)).unwrap();
        assert_eq!(Library::collection_choices(&root).unwrap()[0].0, second_id);
        assert_eq!(first.collection_management_state(&root).unwrap(), (true, false, true, true));
        let second = Library::open_selected(&root, Some(second_id), false).unwrap();
        second.edit_collection_index(&root, None).unwrap();
        assert!(first.remove_collection(&root).is_err());
        drop(second);
        let next = first.remove_collection(&root).unwrap();
        assert_eq!(next.collection_id(), Some(second_id));
        assert_eq!(Library::collection_choices(&root).unwrap().len(), 1);
        assert!(CollectionPaths::new(&root).collection_manifest(id).exists());
        assert!(next.remove_collection(&root).is_err());
        drop(first);
        drop(next);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn playlist_history_lifecycle_create_duplicate_keep_original_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-history-create-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let original = library.active_playlist_id().unwrap();
        library.set_autosave(false);
        let draft = snapshot("draft.mp4", 0.0);
        library.capture(draft.clone(), true, false);
        library.create("New playlist".into());
        assert!(library.switch(library.playlist_index(original).unwrap()));
        assert_eq!(library.snapshot(), &draft);
        assert!(library.duplicate("Duplicate".into(), draft.clone()));
        assert_ne!(library.active_playlist_id(), Some(original));
        assert_ne!(library.snapshot().ids, draft.ids);
        assert!(library.switch(library.playlist_index(original).unwrap()));
        assert_eq!(library.snapshot(), &draft);
        assert!(!library.can_leave());
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_switch_preserves_unsaved_drafts() {
        let root = std::env::temp_dir().join(format!("mavplayer-switch-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let id = library.collection_id().unwrap();
        assert_eq!(Library::collection_choices(&root).unwrap()[0].0, id);
        assert!(Library::open_selected(&root, Some(id), false).is_err());
        library.set_autosave(false);
        let draft = snapshot("draft.mp4", 0.0);
        library.capture(draft.clone(), true, false);
        assert!(!library.can_leave());
        library.capture(draft, true, true);
        library.flush().unwrap();
        assert!(library.can_leave());
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_switch_discard_only_after_destination_opens() {
        let root = std::env::temp_dir().join(format!("mavplayer-switch-discard-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let source = library.collection_id().unwrap();
        let first = library.active_playlist_id().unwrap();
        library.set_autosave(false);
        library.flush().unwrap();
        let first_draft = snapshot("first-draft.mp4", 0.0);
        library.capture(first_draft.clone(), true, false);
        library.create("Second".into());
        let second = library.active_playlist_id().unwrap();
        library.set_autosave(false);
        library.flush().unwrap();
        let second_draft = snapshot("second-draft.mp4", 0.0);
        library.capture(second_draft.clone(), true, false);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let busy = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(library.prepare_discard_switch_at(&root, destination).is_err());
        assert_eq!(library.playlist_browse_snapshot(first), Some(&first_draft));
        assert_eq!(library.playlist_browse_snapshot(second), Some(&second_draft));
        assert!(!library.can_leave());
        drop(busy);
        let next = library.prepare_discard_switch_at(&root, destination).unwrap();
        // Preparation itself must not destroy drafts or park their history.
        assert_eq!(library.unsaved_playlist_ids(), vec![first, second]);
        assert!(library.park_collection_history().is_none());
        drop(library);
        assert_eq!(next.collection_id(), Some(destination));
        let library = Library::open_selected(&root, Some(source), false).unwrap();
        assert!(library.playlist_browse_snapshot(first).unwrap().sources.is_empty());
        assert!(library.playlist_browse_snapshot(second).unwrap().sources.is_empty());
        assert!(library.slots.iter().all(|slot| !slot.autosave));
        drop(library);
        drop(next);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_switch_save_drafts_preserves_autosave_and_active_playlist() {
        let root = std::env::temp_dir().join(format!("mavplayer-switch-save-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let collection = library.collection_id().unwrap();
        let first = library.active_playlist_id().unwrap();
        library.set_autosave(false);
        library.flush().unwrap();
        let first_draft = snapshot("first-draft.mp4", 0.0);
        library.capture(first_draft.clone(), true, false);
        library.create("Second".into());
        let second = library.active_playlist_id().unwrap();
        library.set_autosave(false);
        library.flush().unwrap();
        let second_draft = snapshot("second-draft.mp4", 0.0);
        library.capture(second_draft.clone(), true, false);
        assert_eq!(library.unsaved_playlist_ids(), vec![first, second]);
        assert!(!library.can_leave());
        for id in library.unsaved_playlist_ids() {
            assert!(library.save_switch_draft(id).unwrap().is_none());
            assert_eq!(library.active_playlist_id(), Some(second));
        }
        assert!(library.can_leave());
        assert!(library.slots.iter().all(|slot| !slot.autosave));
        drop(library);
        let library = Library::open_selected(&root, Some(collection), false).unwrap();
        assert_eq!(library.playlist_browse_snapshot(first), Some(&first_draft));
        assert_eq!(library.playlist_browse_snapshot(second), Some(&second_draft));
        assert!(library.slots.iter().all(|slot| !slot.autosave));
        drop(library);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn different_collections_can_be_opened_and_saved_independently() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut first = Library::open(&root).unwrap();
        let second_id = Library::create_collection(&root, "Second collection").unwrap();
        assert!(Library::create_collection(&root, "second collection").is_err());
        let mut second = Library::open_selected(&root, Some(second_id), false).unwrap();
        assert_eq!(second.collection_label(), "Second collection");
        assert!(Library::open(&root).is_err());
        assert!(Library::open_selected(&root, Some(second_id), false).is_err());
        let a = snapshot("first.mp4", 12.5);
        let b = snapshot("second.mp4", 25.0);
        first.capture(a.clone(), true, true);
        second.capture(b.clone(), true, true);
        first.flush().unwrap();
        second.flush().unwrap();
        assert!(
            Library::list_collections(&root)
                .unwrap()
                .iter()
                .any(|entry| { entry.id == second_id && entry.name == "Second collection" && !entry.is_default })
        );
        drop(first);
        drop(second);
        let first = Library::open(&root).unwrap();
        let second = Library::open_selected(&root, Some(second_id), false).unwrap();
        assert_eq!(first.snapshot(), &a);
        assert_eq!(second.snapshot(), &b);
        drop(first);
        drop(second);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_only_snapshot_never_writes_or_recovers_a_locked_collection() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut writer = Library::open(&root).unwrap();
        let saved = snapshot("saved.mp4", 10.0);
        writer.capture(saved.clone(), true, true);
        writer.flush().unwrap();
        let storage = writer.storage.as_ref().unwrap();
        let id = storage.collection.id;
        let json = storage.paths.playlist_manifest(id, writer.slots[0].id);
        let before = fs::read(&json).unwrap();
        let mut reader = Library::open_selected(&root, Some(id), true).unwrap();
        assert!(!reader.writable);
        assert!(reader.collection_label().starts_with("Read-only: "));
        assert!(!reader.autosave());
        assert_eq!(reader.snapshot(), &saved);
        reader.capture(snapshot("local.mp4", 20.0), true, true);
        reader.rename("Local name".into());
        reader.flush().unwrap();
        assert_eq!(fs::read(&json).unwrap(), before);
        let pending = json.with_extension("pending.json");
        fs::write(&pending, b"unfinished transaction").unwrap();
        assert!(Library::open_selected(&root, Some(id), true).is_err());
        assert_eq!(fs::read(&pending).unwrap(), b"unfinished transaction");
        drop(reader);
        drop(writer);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn thumbnail_selection_changes_are_detected_and_follow_removal() {
        let mut saved = snapshot("duplicate.mp4", 12.5);
        saved.sources.push(saved.sources[0].clone());
        saved.ids.push(PlaylistItemId::new());
        let mut draft = saved.clone();
        let first = ThumbnailSelection::frame(0, 5.0).unwrap();
        let second = ThumbnailSelection::frame(0, 35.0).unwrap();
        draft.thumbnail_selections.insert(0, first);
        draft.thumbnail_selections.insert(1, second);
        assert!(draft.needs_autosave(&saved));
        assert!(!draft.same_contents(&saved));
        draft.remove_entries(&[saved.ids[0]]);
        assert_eq!(draft.ids, vec![saved.ids[1]]);
        assert_eq!(draft.thumbnail_selections.len(), 1);
        assert_eq!(draft.thumbnail_selections.get(&0), Some(&second));
    }

    #[test]
    fn copy_items_preserves_order_titles_and_destination_position() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-items-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let mut source = snapshot("duplicate.mp4", 12.5);
        source.sources.push(source.sources[0].clone());
        source.ids.push(PlaylistItemId::new());
        source.custom_titles.insert(0, "First occurrence".into());
        source.custom_titles.insert(1, "Second occurrence".into());
        source.thumbnail_selections.insert(0, ThumbnailSelection::frame(0, 5.0).unwrap());
        source.thumbnail_selections.insert(1, ThumbnailSelection::frame(0, 35.0).unwrap());
        library.capture(source.clone(), true, true);
        library.create("Destination".into());
        let destination = snapshot("existing.mp4", 42.0);
        library.capture(destination.clone(), true, true);
        assert!(library.switch(0));
        assert_eq!(library.copy_items(1, &source, &[0, 1]).unwrap(), 2);
        assert_eq!(library.active, 0);
        assert_eq!(library.snapshot(), &source);
        assert!(library.copy_items(0, &source, &[0]).is_err());
        assert!(library.switch(1));
        let copied = library.snapshot().clone();
        assert_eq!(copied.sources, [destination.sources.clone(), source.sources.clone()].concat());
        assert_eq!(copied.ids[0], destination.ids[0]);
        assert_ne!(copied.ids[1], copied.ids[2]);
        assert!(copied.ids[1..].iter().all(|id| !source.ids.contains(id)));
        assert_eq!(copied.custom_titles.get(&1).map(String::as_str), Some("First occurrence"));
        assert_eq!(copied.custom_titles.get(&2).map(String::as_str), Some("Second occurrence"));
        assert_eq!(copied.thumbnail_selections.get(&1), source.thumbnail_selections.get(&0));
        assert_eq!(copied.thumbnail_selections.get(&2), source.thumbnail_selections.get(&1));
        assert_eq!(copied.current, destination.current);
        assert_eq!(copied.position, destination.position);
        library.flush().unwrap();
        drop(library);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.snapshot(), &copied);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_items_does_not_commit_unsaved_destination_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-draft-{}", uuid::Uuid::new_v4()));
        let mut library = Library::open(&root).unwrap();
        let source = snapshot("source.mp4", 0.0);
        library.capture(source.clone(), true, true);
        library.create("Destination".into());
        let saved = snapshot("saved.mp4", 0.0);
        library.capture(saved.clone(), true, true);
        library.set_autosave(false);
        let draft = snapshot("unsaved.mp4", 0.0);
        library.capture(draft.clone(), true, false);
        assert!(library.switch(0));
        assert!(library.copy_items(1, &source, &[0]).is_err());
        assert_eq!(library.slots[1].snapshot(), &draft);
        library.flush().unwrap();
        drop(library);
        let mut restored = Library::open(&root).unwrap();
        assert!(restored.switch(1));
        assert_eq!(restored.snapshot(), &saved);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inbox_pending_summary_is_read_only() {
        let root = std::env::temp_dir().join(format!("mavplayer-inbox-summary-{}", uuid::Uuid::new_v4()));
        let mut target = Library::open(&root).unwrap();
        let collection = target.collection_id().unwrap();
        let destination = target.slots[0].id;
        let incoming = snapshot("incoming.mp4", 0.0);
        Library::queue_item_copy(&root, collection, destination, &incoming, &[0]).unwrap();
        assert_eq!(target.inbox_pending_summary().unwrap().len(), 1);
        assert_eq!(target.inbox_pending_summary().unwrap().len(), 1);
        assert!(target.snapshot().sources.is_empty());
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
        assert!(target.inbox_pending_summary().unwrap().is_empty());
        drop(target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inbox_item_copy_appends_active_and_replays_without_duplicates() {
        let root = std::env::temp_dir().join(format!("mavplayer-item-inbox-{}", uuid::Uuid::new_v4()));
        let mut target = Library::open(&root).unwrap();
        let collection = target.collection_id().unwrap();
        let destination = target.slots[0].id;
        let mut original = snapshot("existing.mp4", 12.0);
        target.capture(original.clone(), true, true);
        target.flush().unwrap();
        let mut incoming = snapshot("incoming.mp4", 0.0);
        incoming.custom_titles.insert(0, "Incoming title".into());
        let (request_id, queued_ids) =
            Library::queue_item_copy(&root, collection, destination, &incoming, &[0]).unwrap();
        let mut added = Vec::new();
        assert_eq!(target.poll_inbox(&mut added).unwrap(), 1);
        assert_eq!(added.len(), 1);
        assert_eq!(target.snapshot().ids[1], added[0].id);
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 0);
        let copy_id = target.slots[0].saved.ids[1];
        assert_ne!(copy_id, incoming.ids[0]);
        assert_eq!(queued_ids, vec![copy_id]);
        original.sources.push(incoming.sources[0].clone());
        original.ids.push(copy_id);
        original.custom_titles.insert(1, "Incoming title".into());
        assert_eq!(target.slots[0].saved, original);
        assert_eq!(target.snapshot(), &original);
        let inbox = CollectionPaths::new(&root).collection_dir(collection).join("inbox");
        let receipt = fs::read_dir(&inbox)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|ext| ext == "items-done"))
            .unwrap();
        let result_path = inbox.join(format!("{request_id}.items-result"));
        let result_bytes = fs::read(&result_path).unwrap();
        let result: super::super::collections::inbox::ItemCopyResult = serde_json::from_slice(&result_bytes).unwrap();
        assert_eq!(result.request, request_id);
        assert_eq!(result.destination, collection);
        assert_eq!(result.playlist, destination);
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].0, 1);
        assert_eq!(result.entries[0].1.id, copy_id);
        fs::rename(&receipt, receipt.with_extension("items")).unwrap();
        let mut replayed = Vec::new();
        assert_eq!(target.poll_inbox(&mut replayed).unwrap(), 1);
        assert!(replayed.is_empty());
        assert_eq!(fs::read(result_path).unwrap(), result_bytes);
        assert_eq!(target.slots[0].saved, original);
        drop(target);
        let target = Library::open(&root).unwrap();
        assert_eq!(target.slots[0].saved, original);
        drop(target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inbox_cache_transfer_uses_published_item_ids() {
        use super::super::collections::thumbnail_cache::{Pack, Selection, TransferEntry, transfer_entries};
        let root = std::env::temp_dir().join(format!("mavplayer-inbox-cache-{}", uuid::Uuid::new_v4()));
        let mut target = Library::open(&root).unwrap();
        let collection = target.collection_id().unwrap();
        let destination = target.active_playlist_id().unwrap();
        let source = PlaylistId::new();
        let incoming = snapshot("offline-inbox.mp4", 0.0);
        let MediaSource::File(path) = &incoming.sources[0] else { panic!("expected a file") };
        let selection = Selection {
            path: path.clone(),
            stream: 0,
            count: 20,
            width: 240,
            height: 135,
            frame_sampling: crate::engine::thumbnails::FrameSampling::Fast,
            target: 5.0,
        };
        let cache = root.join("cache");
        let mut pack = Pack::open(&cache, source).unwrap();
        pack.append(incoming.ids[0], selection.clone(), 4.0, b"jpeg").unwrap();
        drop(pack);

        let (_, ids) = Library::queue_item_copy(&root, collection, destination, &incoming, &[0]).unwrap();
        let entries = [TransferEntry { source: incoming.ids[0], destination: ids[0], selection: selection.clone() }];
        assert_eq!(transfer_entries(&cache, source, destination, &entries).unwrap(), 1);
        // Prepopulation is not an authoritative playlist import.
        assert!(target.snapshot().ids.is_empty());
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
        assert_eq!(target.snapshot().ids, ids);
        assert_eq!(transfer_entries(&cache, source, destination, &entries).unwrap(), 0);
        let mut pack = Pack::open(&cache, destination).unwrap();
        assert_eq!(pack.read(ids[0], &selection).unwrap(), Some((4.0, b"jpeg".to_vec())));
        drop(pack);
        let mut pack = Pack::open(&cache, source).unwrap();
        assert_eq!(pack.read(incoming.ids[0], &selection).unwrap(), Some((4.0, b"jpeg".to_vec())));
        drop(pack);
        drop(target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inbox_item_copy_preserves_unsaved_active_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-inbox-draft-{}", uuid::Uuid::new_v4()));
        let mut target = Library::open(&root).unwrap();
        let collection = target.collection_id().unwrap();
        let destination = target.slots[0].id;
        let saved = snapshot("saved.mp4", 12.0);
        target.set_autosave(false);
        target.capture(saved.clone(), true, true);
        target.flush().unwrap();
        let mut draft = snapshot("local-unsaved.mp4", 21.0);
        draft.custom_titles.insert(0, "Local edit".into());
        target.capture(draft.clone(), false, false);
        let incoming = snapshot("incoming.mp4", 0.0);
        Library::queue_item_copy(&root, collection, destination, &incoming, &[0]).unwrap();
        let mut added = Vec::new();
        assert_eq!(target.poll_inbox(&mut added).unwrap(), 1);
        assert_eq!(added.len(), 1);
        draft.sources.push(added[0].source.clone());
        draft.ids.push(added[0].id);
        assert_eq!(target.snapshot(), &draft);
        let mut expected = saved;
        expected.sources.push(added[0].source.clone());
        expected.ids.push(added[0].id);
        assert_eq!(target.slots[0].saved, expected);
        target.flush().unwrap();
        drop(target);
        let target = Library::open(&root).unwrap();
        assert_eq!(target.snapshot(), &expected);
        drop(target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inbox_live_import_preserves_active_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-live-inbox-{}", uuid::Uuid::new_v4()));
        let mut target = Library::open(&root).unwrap();
        let id = target.collection_id().unwrap();
        target.set_autosave(false);
        target.flush().unwrap();
        let draft = snapshot("draft.mp4", 12.0);
        target.capture(draft.clone(), false, false);
        Library::queue_playlist_copy(&root, id, "Incoming", true, snapshot("incoming.mp4", 0.0)).unwrap();
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
        assert_eq!(target.active, 0);
        assert_eq!(target.snapshot(), &draft);
        assert_eq!(target.slots.len(), 2);
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 0);
        target.flush().unwrap();
        drop(target);
        let target = Library::open(&root).unwrap();
        assert_eq!(target.slots.len(), 2);
        assert!(target.snapshot().sources.is_empty());
        drop(target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_protocol_queue_preserves_source_and_rejects_duplicate() {
        use super::super::collections::transfer::{MoveRequest, MoveTarget};
        let root = std::env::temp_dir().join(format!("mavplayer-move-queue-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        let original = snapshot("source.mp4", 10.0);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let choice = MoveTarget::Playlist(target.slots[0].id);
        source.queue_move(destination, choice, &original, &[0]).unwrap();
        assert_eq!(source.snapshot(), &original);
        assert!(source.queue_move(destination, choice, &original, &[0]).is_err());
        let paths = CollectionPaths::new(&root);
        let outbox = paths.collection_dir(source_id).join("outbox");
        let path = fs::read_dir(outbox)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|ext| ext == "move"))
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        let request: MoveRequest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request.selected, original.ids);
        assert_eq!(
            fs::read(paths.collection_dir(destination).join("inbox").join(path.file_name().unwrap())).unwrap(),
            bytes
        );
        assert!(target.snapshot().sources.is_empty());
        let outgoing = source.move_pending_summary(false).unwrap();
        assert_eq!(outgoing.len(), 1);
        assert!(outgoing[0].0.contains("Destination"));
        assert!(outgoing[0].1.contains("Waiting for the destination"));
        assert_eq!(target.move_pending_summary(true).unwrap().len(), 1);
        assert_eq!(source.move_pending_summary(false).unwrap(), outgoing);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(source.snapshot(), &original);
        assert!(target.snapshot().sources.is_empty());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_protocol_live_item_transfer_preserves_drafts_and_current_item() {
        use super::super::collections::transfer::MoveTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-live-move-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut original = snapshot("playing.mp4", 10.0);
        let moving = snapshot("moving.mp4", 0.0);
        original.sources.push(moving.sources[0].clone());
        original.ids.push(moving.ids[0]);
        original.custom_titles.insert(1, "Moved title".into());
        original.thumbnail_selections.insert(1, ThumbnailSelection::frame(0, 15.0).unwrap());
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let saved = snapshot("destination.mp4", 20.0);
        target.set_autosave(false);
        target.capture(saved.clone(), true, true);
        target.flush().unwrap();
        let mut draft = snapshot("unsaved.mp4", 30.0);
        target.capture(draft.clone(), false, false);
        source.queue_move(destination, MoveTarget::Playlist(target.slots[0].id), &original, &[1]).unwrap();
        let mut before = MoveProgress::default();
        source.poll_moves(&original, &mut before).unwrap();
        assert_eq!(before.finished, 0);
        assert_eq!(source.snapshot(), &original);
        let mut received = MoveProgress::default();
        target.poll_moves(&draft, &mut received).unwrap();
        assert_eq!(received.received, 1);
        assert_eq!(received.active_added.len(), 1);
        assert_eq!(received.active_added[0].id, moving.ids[0]);
        assert_eq!(received.active_added[0].custom_title.as_deref(), Some("Moved title"));
        assert_eq!(received.active_added[0].thumbnail_selection, original.thumbnail_selections.get(&1).copied());
        draft.append_entries(&received.active_added);
        assert_eq!(target.snapshot(), &draft);
        assert_eq!(target.slots[0].saved.ids, vec![saved.ids[0], moving.ids[0]]);
        // A newly received identity cannot be moved again until the previous
        // source has finished, even when the recipient is already saved.
        assert!(target.check_move_source(target.slots[0].id, Some(&moving.ids)).is_err());
        let paths = CollectionPaths::new(&root);
        let outbox = paths.collection_dir(source_id).join("outbox");
        let request_path = fs::read_dir(&outbox)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "move"))
            .unwrap();
        assert!(request_path.with_extension("move-ack").is_file());
        assert!(!request_path.with_extension("source-done").exists());
        let mut done = MoveProgress::default();
        source.poll_moves(&original, &mut done).unwrap();
        assert_eq!(done.finished, 1);
        assert_eq!(done.active_removed, moving.ids);
        assert_eq!(source.snapshot().ids, vec![original.ids[0]]);
        assert!(source.snapshot().thumbnail_selections.is_empty());
        assert_eq!(source.snapshot().current, Some(0));
        assert_eq!(source.snapshot().position, Some(10.0));
        assert!(request_path.with_extension("source-done").is_file());
        assert!(target.check_move_source(target.slots[0].id, Some(&moving.ids)).is_ok());
        let mut replay = MoveProgress::default();
        let live = source.snapshot().clone();
        source.poll_moves(&live, &mut replay).unwrap();
        assert_eq!(replay.finished, 0);
        target.poll_moves(&draft, &mut replay).unwrap();
        assert_eq!(replay.received, 0);
        assert_eq!(target.snapshot(), &draft);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_move_reverse_owner_coordination() {
        let root = std::env::temp_dir().join(format!("mavplayer-reverse-owner-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        source.create("Transfer".into());
        let original = snapshot("transfer.mp4", 12.5);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.active_playlist_id().unwrap();
        source.create("Other".into());
        source.flush().unwrap();
        source.queue_playlist_move_recorded(id, destination, &original).unwrap();
        let mut progress = MoveProgress::default();
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        let CollectionHistoryAction::RemoteMove { receipt } = &source.collection_history_undo.back().unwrap().action
        else {
            panic!("Expected completed move");
        };
        let receipt = (**receipt).clone();
        let sequence = source.collection_history_sequence(false);
        let ticket = source.begin_remote_history_replay(false).unwrap();
        let order = source.slots.iter().map(|slot| slot.id).collect();
        let request = target.prepare_reverse_playlist_move(&receipt, order, ticket.attempt).unwrap();
        assert!(source.is_reserved_whole_move(&request));
        let mut unrelated = request.clone();
        unrelated.id = uuid::Uuid::new_v4();
        assert!(!source.is_reserved_whole_move(&unrelated));
        assert!(!source.confirm_reserved_whole_move(&unrelated).unwrap());
        assert!(!source.confirm_reserved_whole_move(&request).unwrap());
        let paths = CollectionPaths::new(&root);
        assert!(Library::confirmed_reverse_playlist_move(&paths, &receipt, &request).unwrap().is_none());
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        assert_eq!(source.playlist_index(id), Some(receipt.source_index));
        assert!(target.playlist_index(id).is_some());
        assert!(Library::confirmed_reverse_playlist_move(&paths, &receipt, &request).unwrap().is_none());
        assert!(!source.confirm_reserved_whole_move(&request).unwrap());
        assert_eq!(source.collection_history_sequence(false), sequence);
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        assert!(target.playlist_index(id).is_none());
        let reversed = Library::confirmed_reverse_playlist_move(&paths, &receipt, &request).unwrap().unwrap();
        assert_eq!(reversed.after.id, id);
        assert_eq!(reversed.destination_index, receipt.source_index);
        assert_eq!(reversed.after.name, receipt.before.name);
        assert_eq!(source.playlist_browse_snapshot(id), Some(&original));
        assert!(source.confirm_reserved_whole_move(&request).unwrap());
        assert!(!source.confirm_reserved_whole_move(&request).unwrap());
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert!(!source.has_pending_remote_history());
        let ticket = source.begin_remote_history_replay(true).unwrap();
        let order = target.slots.iter().map(|slot| slot.id).collect();
        let request = source.prepare_reverse_playlist_move(&reversed, order, ticket.attempt).unwrap();
        assert!(source.is_reserved_whole_move(&request));
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        assert!(!source.confirm_reserved_whole_move(&request).unwrap());
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        assert!(source.playlist_index(id).is_none());
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert!(source.confirm_reserved_whole_move(&request).unwrap());
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(!source.has_pending_remote_history());
        assert_eq!(target.playlist_index(id), Some(receipt.destination_index));
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_move_automatic_dispatch() {
        let root = std::env::temp_dir().join(format!("mavplayer-auto-reverse-move-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        source.create("Transfer".into());
        let original = snapshot("transfer.mp4", 12.5);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.active_playlist_id().unwrap();
        let original_index = source.playlist_index(id).unwrap();
        source.create("Other".into());
        source.flush().unwrap();
        let source_active = source.active_playlist_id();
        let target_active = target.active_playlist_id();
        source.queue_playlist_move_recorded(id, destination, &original).unwrap();
        let mut progress = MoveProgress::default();
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        let destination_index = target.playlist_index(id).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert!(source.playlist_index(id).is_none());
        assert!(matches!(
            &source.collection_history_undo.back().unwrap().action,
            CollectionHistoryAction::RemoteMove { .. }
        ));

        // An active moved playlist cannot be removed by another instance.
        assert!(target.switch(destination_index));
        target.flush().unwrap();
        assert!(source.replay_whole_move_at(&root, false).unwrap());
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        target.poll_playlist_copy_replays(None).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(!source.has_pending_remote_history());
        assert!(source.playlist_index(id).is_none());
        assert_eq!(target.playlist_index(id), Some(destination_index));
        let other_index = target.playlist_index(target_active.unwrap()).unwrap();
        assert!(target.switch(other_index));
        target.flush().unwrap();

        for round in 0..2 {
            assert!(source.replay_whole_move_at(&root, false).unwrap());
            assert!(source.has_pending_remote_history());
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert!(target.poll_playlist_copy_replays(None).unwrap().0);
            // Repeated dispatch and reopening the current owner must resume
            // the same staged request, not create another move.
            assert!(target.poll_playlist_copy_replays(None).unwrap().0);
            if round == 0 {
                drop(target);
                target = Library::open_selected(&root, Some(destination), false).unwrap();
            }
            source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
            assert_eq!(source.playlist_index(id), Some(original_index));
            assert_eq!(target.playlist_index(id), Some(destination_index));
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
            assert!(target.playlist_index(id).is_none());
            target.poll_playlist_copy_replays(None).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: false })
            ));
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert_eq!(source.playlist_browse_snapshot(id), Some(&original));
            assert_eq!(source.active_playlist_id(), source_active);
            assert_eq!(target.active_playlist_id(), target_active);

            assert!(source.replay_whole_move_at(&root, true).unwrap());
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
            assert_eq!(target.playlist_index(id), Some(destination_index));
            assert!(source.playlist_index(id).is_some());
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
            assert!(source.playlist_index(id).is_none());
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: true })
            ));
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert_eq!(target.playlist_browse_snapshot(id), Some(&original));
            assert_eq!(source.active_playlist_id(), source_active);
            assert_eq!(target.active_playlist_id(), target_active);
        }

        // A name/order conflict introduced after staging Redo must reject
        // without deleting the original or advancing history.
        assert!(source.replay_whole_move_at(&root, false).unwrap());
        target.poll_playlist_copy_replays(None).unwrap();
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        target.poll_playlist_copy_replays(None).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Committed { redo: false })
        ));
        assert!(source.replay_whole_move_at(&root, true).unwrap());
        target.create("Transfer".into());
        target.flush().unwrap();
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: true, .. })
        ));
        assert!(!source.has_pending_remote_history());
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert_eq!(source.playlist_browse_snapshot(id), Some(&original));
        assert!(target.playlist_index(id).is_none());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_move_source_reopen_write_boundaries() {
        use super::super::collections::{
            replay,
            transfer::{MoveRequest, MoveState},
        };
        for redo in [false, true] {
            for boundary in 0..4 {
                let root = std::env::temp_dir().join(format!("mavplayer-move-source-reopen-{}", uuid::Uuid::new_v4()));
                let paths = CollectionPaths::new(&root);
                let mut source = Library::open(&root).unwrap();
                let source_id = source.collection_id().unwrap();
                let destination = Library::create_collection(&root, "Destination").unwrap();
                let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
                source.create("Transfer".into());
                let original = snapshot("transfer.mp4", 12.5);
                source.capture(original.clone(), true, true);
                source.flush().unwrap();
                let id = source.active_playlist_id().unwrap();
                let original_index = source.playlist_index(id).unwrap();
                source.create("Other".into());
                source.flush().unwrap();
                let source_active = source.active_playlist_id();
                let target_active = target.active_playlist_id();
                let mut progress = MoveProgress::default();
                source.queue_playlist_move_recorded(id, destination, &original).unwrap();
                target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                let destination_index = target.playlist_index(id).unwrap();
                if redo {
                    assert!(source.replay_whole_move_at(&root, false).unwrap());
                    target.poll_playlist_copy_replays(None).unwrap();
                    source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    target.poll_playlist_copy_replays(None).unwrap();
                    assert!(matches!(
                        source.poll_remote_history_completion().unwrap(),
                        Some(RemoteHistoryCompletion::Committed { redo: false })
                    ));
                }
                assert!(source.replay_whole_move_at(&root, redo).unwrap());
                let attempt = source.pending_remote_history.unwrap().attempt;
                let owner = if redo { source_id } else { destination };
                let replay_request = replay::source_request(&paths, source_id, attempt).unwrap();
                if redo && boundary == 0 {
                    // Model a staged source intent before destination publication.
                    fs::remove_file(paths.collection_dir(destination).join("inbox").join(format!("{attempt}.move")))
                        .unwrap();
                }
                if !redo && boundary >= 1 {
                    target.poll_playlist_copy_replays(None).unwrap();
                }
                if boundary >= 2 {
                    if redo {
                        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    } else {
                        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    }
                    assert!(source.playlist_index(id).is_some());
                    assert!(target.playlist_index(id).is_some());
                }
                if boundary == 3 {
                    if redo {
                        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    } else {
                        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    }
                    assert_eq!(
                        MoveRequest::source_request(&paths, owner, attempt).unwrap().unwrap().state(&paths).unwrap(),
                        MoveState::Completed
                    );
                }
                drop(source);
                let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
                assert!(!source.has_pending_remote_history());
                assert_eq!(source.collection_history_sequence(false), None);
                assert_eq!(source.collection_history_sequence(true), None);
                for _ in 0..4 {
                    source.poll_remote_replay_transport().unwrap();
                    target.poll_remote_replay_transport().unwrap();
                    target.poll_playlist_copy_replays(None).unwrap();
                    source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    assert!(source.poll_remote_history_completion().unwrap().is_none());
                }
                let request = MoveRequest::source_request(&paths, owner, attempt).unwrap().unwrap();
                assert_eq!(request.state(&paths).unwrap(), MoveState::Completed);
                assert_eq!(source.playlist_index(id), if redo { None } else { Some(original_index) });
                assert_eq!(target.playlist_index(id), if redo { Some(destination_index) } else { None });
                assert_eq!(
                    if redo { target.playlist_browse_snapshot(id) } else { source.playlist_browse_snapshot(id) },
                    Some(&original)
                );
                assert_eq!(source.active_playlist_id(), source_active);
                assert_eq!(target.active_playlist_id(), target_active);
                assert_eq!(source.collection_history_sequence(false), None);
                assert_eq!(source.collection_history_sequence(true), None);
                source.create_recorded("New local history".into()).unwrap();
                let sequence = source.collection_history_sequence(false);
                assert!(sequence.is_some());
                for _ in 0..2 {
                    source.poll_remote_replay_transport().unwrap();
                    target.poll_remote_replay_transport().unwrap();
                    target.poll_playlist_copy_replays(None).unwrap();
                    source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    assert!(source.poll_remote_history_completion().unwrap().is_none());
                    assert_eq!(source.collection_history_sequence(false), sequence);
                    assert_eq!(source.collection_history_sequence(true), None);
                }
                if let Some(request) = replay_request {
                    assert!(matches!(request.outcome(&paths).unwrap(), Some(replay::ReplayOutcome::Committed(_))));
                }
                drop(target);
                drop(source);
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn remote_move_active_idle_workspace() {
        let root = std::env::temp_dir().join(format!("mavplayer-active-whole-move-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let fallback = target.active_playlist_id();
        source.create("Transfer".into());
        let original = snapshot("transfer.mp4", 12.5);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.active_playlist_id().unwrap();
        source.create("Other".into());
        source.flush().unwrap();
        let source_fallback = source.active_playlist_id();
        source.queue_playlist_move_recorded(id, destination, &original).unwrap();
        let mut progress = MoveProgress::default();
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert!(target.switch(target.playlist_index(id).unwrap()));
        target.flush().unwrap();
        let live = target.snapshot().clone();
        // A playing or paused owner must not stage removal of its active playlist.
        assert!(source.replay_whole_move_at(&root, false).unwrap());
        target.poll_replays_with_playback(Some(&live), false).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        let mut draft = live.clone();
        draft.custom_titles.insert(0, "Unsaved title".into());
        assert!(source.replay_whole_move_at(&root, false).unwrap());
        target.poll_replays_with_playback(Some(&draft), true).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
        ));
        assert_eq!(target.active_playlist_id(), Some(id));
        assert_eq!(source.collection_history_sequence(false), sequence);
        for _ in 0..2 {
            let live = target.snapshot().clone();
            assert!(source.replay_whole_move_at(&root, false).unwrap());
            target.poll_replays_with_playback(Some(&live), true).unwrap();
            source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
            assert!(source.playlist_index(id).is_some());
            // Playback may have started after staging. Keep the original.
            target.poll_moves_with_playback(&live, false, &mut progress).unwrap();
            assert_eq!(target.active_playlist_id(), Some(id));
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            target.poll_moves_with_playback(&live, true, &mut progress).unwrap();
            assert_eq!(target.active_playlist_id(), fallback);
            assert_eq!(target.storage.as_ref().unwrap().collection.active_playlist, fallback);
            assert!(target.playlist_index(id).is_none());
            let other = target.snapshot().clone();
            target.poll_replays_with_playback(Some(&other), true).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: false })
            ));
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert!(source.switch(source.playlist_index(id).unwrap()));
            source.flush().unwrap();
            let live = source.snapshot().clone();
            assert!(source.replay_whole_move_with_live(&root, true, Some(&live), true).unwrap());
            target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
            source.poll_moves_with_playback(&live, true, &mut progress).unwrap();
            assert_eq!(source.active_playlist_id(), source_fallback);
            assert_eq!(source.storage.as_ref().unwrap().collection.active_playlist, source_fallback);
            assert!(source.playlist_index(id).is_none());
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: true })
            ));
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert!(target.switch(target.playlist_index(id).unwrap()));
            target.flush().unwrap();
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn queued_move_history_completed_replays() {
        let root = std::env::temp_dir().join(format!("mavplayer-queued-move-completed-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        source.create("Transfer".into());
        let quality = ThumbnailOverrides {
            frequency: Some(crate::engine::thumbnails::ThumbnailFrequency::High),
            resolution: Some(crate::engine::thumbnails::ThumbnailResolution::Ultra),
        };
        let rules = ImportOverrides {
            filmstrip: Some(false),
            waveform_video: Some(true),
            average_color: Some(true),
            frame_difference: Some(false),
            ..Default::default()
        };
        let mut original = snapshot("transfer.mp4", 12.5);
        original.thumbnail_quality = quality;
        original.import_rules = rules;
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.active_playlist_id().unwrap();
        source.create("Other".into());
        source.flush().unwrap();
        let active = source.active_playlist_id();
        let previous = source.collection_history_sequence(false);
        source.queue_playlist_move_recorded(id, destination, &original).unwrap();
        let sequence = source.collection_history_sequence(false);
        let mut progress = MoveProgress::default();
        let live = target.snapshot().clone();
        target.poll_moves(&live, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        assert_eq!(target.playlist_browse_snapshot(id).unwrap().thumbnail_quality, quality);
        assert_eq!(target.playlist_browse_snapshot(id).unwrap().import_rules, rules);
        let live = source.snapshot().clone();
        source.poll_moves(&live, &mut progress).unwrap();
        assert_eq!(progress.finished, 1);
        assert!(source.playlist_index(id).is_none());
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(source.replay_direct_remote_move_at(&root, false).is_err());
        drop(target);
        for _ in 0..3 {
            source.replay_direct_remote_move_at(&root, false).unwrap();
            assert_eq!(source.playlist_index(id), Some(1));
            assert_eq!(source.playlist_browse_snapshot(id), Some(&original));
            assert_eq!(source.active_playlist_id(), active);
            assert_eq!(source.collection_history_sequence(false), previous);
            assert_eq!(source.collection_history_sequence(true), sequence);
            source.replay_direct_remote_move_at(&root, true).unwrap();
            assert!(source.playlist_index(id).is_none());
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert_eq!(target.playlist_browse_snapshot(id).unwrap().thumbnail_quality, quality);
            assert_eq!(target.playlist_browse_snapshot(id).unwrap().import_rules, rules);
            drop(target);
            assert_eq!(source.collection_history_sequence(false), sequence);
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn queued_move_history_cancels_and_requeues() {
        use super::super::collections::transfer::{MoveRequest, MoveState};
        let root = std::env::temp_dir().join(format!("mavplayer-queued-move-history-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        source.create("Movies".into());
        let snapshot = snapshot("movie.mp4", 5.0);
        source.capture(snapshot.clone(), true, true);
        source.flush().unwrap();
        let id = source.slots[source.active].id;
        assert!(source.switch(0));
        source.flush().unwrap();
        source.queue_playlist_move_recorded(id, destination, &snapshot).unwrap();
        let read_request = |library: &Library, redo: bool| {
            let history = if redo { &library.collection_history_redo } else { &library.collection_history_undo };
            let CollectionHistoryAction::QueuedMove { request, .. } = &history.back().unwrap().action else {
                panic!("Expected queued move")
            };
            serde_json::from_slice::<MoveRequest>(request).unwrap()
        };
        let paths = CollectionPaths::new(&root);
        let first = read_request(&source, false);
        assert_eq!(first.state(&paths).unwrap(), MoveState::Pending);
        source.replay_direct_remote_move_at(&root, false).unwrap();
        assert_eq!(first.state(&paths).unwrap(), MoveState::Cancelled);
        assert!(source.playlist_index(id).is_some());
        source.replay_direct_remote_move_at(&root, true).unwrap();
        let second = read_request(&source, false);
        assert_ne!(first.id, second.id);
        assert_eq!(second.state(&paths).unwrap(), MoveState::Pending);
        source.replay_direct_remote_move_at(&root, false).unwrap();
        assert_eq!(second.state(&paths).unwrap(), MoveState::Cancelled);
        assert!(source.playlist_index(id).is_some());
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_protocol_resolve_received_workspace() {
        for missing_source in [false, true] {
            let root = std::env::temp_dir().join(format!("mavplayer-resolve-received-{}", uuid::Uuid::new_v4()));
            let mut source = Library::open(&root).unwrap();
            let source_id = source.collection_id().unwrap();
            let destination = Library::create_collection(&root, "Destination").unwrap();
            let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
            source.create("Movies".into());
            let original = snapshot("movie.mp4", 5.0);
            source.capture(original.clone(), true, true);
            source.flush().unwrap();
            let old = source.active_playlist_id().unwrap();
            source.queue_playlist_move_recorded(old, destination, &original).unwrap();
            let live = target.snapshot().clone();
            let active = target.active_playlist_id();
            target.poll_moves(&live, &mut MoveProgress::default()).unwrap();
            let attempt = source.move_pending_summary(false).unwrap()[0].2;
            assert!(target.can_offer_destination_move_resolution(attempt));
            assert!(target.resolve_destination_move(attempt).is_err());
            assert!(target.writable);
            let paths = source.storage.as_ref().unwrap().paths.clone();
            drop(source);
            let moved = root.join("offline-source");
            if missing_source {
                fs::rename(paths.collection_dir(source_id), &moved).unwrap();
            }
            assert_eq!(target.resolve_destination_move(attempt).unwrap(), old);
            assert_eq!(target.active_playlist_id(), active);
            assert_eq!(target.snapshot(), &live);
            assert!(target.playlist_index(old).is_none());
            let detached = &target.slots[1];
            assert_ne!(detached.id, old);
            assert_ne!(detached.saved.ids, original.ids);
            assert_eq!(detached.saved.sources, original.sources);
            let new = detached.id;
            assert!(target.check_move_source(new, None).is_ok());
            assert!(target.move_pending_summary(true).unwrap().is_empty());
            target.flush().unwrap();
            drop(target);
            if missing_source {
                fs::rename(&moved, paths.collection_dir(source_id)).unwrap();
            }
            let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
            let live_source = source.snapshot().clone();
            source.poll_moves(&live_source, &mut MoveProgress::default()).unwrap();
            assert!(source.playlist_index(old).is_some());
            assert!(source.move_pending_summary(false).unwrap().is_empty());
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert!(target.playlist_index(new).is_some());
            assert!(target.playlist_index(old).is_none());
            drop(target);
            drop(source);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn move_protocol_keep_both_closed_destination_workspace() {
        let root = std::env::temp_dir().join(format!("mavplayer-keep-both-workspace-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        source.create("Movies".into());
        let original = snapshot("movie.mp4", 5.0);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.slots[source.active].id;
        source.queue_playlist_move_recorded(id, destination, &original).unwrap();
        let live = target.snapshot().clone();
        target.poll_moves(&live, &mut MoveProgress::default()).unwrap();
        let attempt = source.move_pending_summary(false).unwrap()[0].2;
        assert!(source.resolve_keep_both_closed_destination(attempt, &original).is_err());
        assert!(target.check_move_source(id, None).is_err());
        drop(target);
        source.resolve_keep_both_closed_destination(attempt, &original).unwrap();
        assert_eq!(source.slots[source.active].id, id);
        assert_eq!(source.snapshot(), &original);
        assert!(source.move_pending_summary(false).unwrap().is_empty());
        assert!(source.check_move_source(id, None).is_ok());
        assert!(!source.has_collection_history(false));
        // Simulate interruption before the final cleanup acknowledgement.
        let paths = source.storage.as_ref().unwrap().paths.clone();
        let cleaned = paths.collection_dir(source_id).join("outbox").join(format!("{attempt}.move-detach-cleaned"));
        fs::remove_file(cleaned).unwrap();
        let pending = source.move_pending_summary(false).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].2, attempt);
        assert!(!pending[0].3);
        assert!(pending[0].1.contains("still need cleanup"));
        assert!(source.can_offer_source_move_resolution(attempt));
        assert!(super::super::collections::transfer::requests(&paths, source_id, false).unwrap().is_empty());
        source.resolve_keep_both_closed_destination(attempt, &original).unwrap();
        assert!(source.move_pending_summary(false).unwrap().is_empty());
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.slots.len(), 2);
        let detached = &target.slots[1];
        assert_ne!(detached.id, id);
        assert_ne!(detached.saved.ids, original.ids);
        assert_eq!(detached.saved.sources, original.sources);
        assert!(target.check_move_source(detached.id, None).is_ok());
        assert!(target.move_pending_summary(true).unwrap().is_empty());
        assert_eq!(source.collection_id(), Some(source_id));
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_protocol_live_playlist_roundtrip_waits_for_source_switch() {
        use super::super::collections::transfer::MoveTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-live-playlist-move-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        source.create("Movies".into());
        let mut original = snapshot("movie.mp4", 5.0);
        original.artwork = Some(sample_artwork());
        original.thumbnail_quality.resolution = Some(crate::engine::thumbnails::ThumbnailResolution::Ultra);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.slots[source.active].id;
        source.queue_move(destination, MoveTarget::Collection, &original, &[]).unwrap();
        let mut received = MoveProgress::default();
        let live = target.snapshot().clone();
        target.poll_moves(&live, &mut received).unwrap();
        assert_eq!(received.received, 1);
        assert_eq!(target.slots[1].id, id);
        assert_eq!(target.slots[1].saved, original);
        assert!(target.check_move_source(id, None).is_err());
        let rows = target.move_pending_summary(true).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.contains("Movies"));
        assert!(!rows[0].3);
        assert!(rows[0].1.contains("switch to another playlist"));
        let outgoing = source.move_pending_summary(false).unwrap();
        assert_eq!(outgoing.len(), 1);
        assert!(outgoing[0].1.contains("switch to another playlist"));
        let paths = CollectionPaths::new(&root);
        let request =
            super::super::collections::transfer::MoveRequest::source_request(&paths, source_id, outgoing[0].2)
                .unwrap()
                .unwrap();
        assert!(request.check_keep_both_playlists(&paths).is_ok());
        let cleanup = paths.collection_dir(source_id).join("outbox").join(format!("{}.source-cleanup", request.id));
        fs::write(&cleanup, b"unfinished cleanup").unwrap();
        assert!(request.check_keep_both_playlists(&paths).is_err());
        assert!(cleanup.is_file());
        fs::remove_file(cleanup).unwrap();
        drop(target);
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.move_pending_summary(true).unwrap().len(), 1);
        assert!(target.check_move_source(id, None).is_err());
        let mut waiting = MoveProgress::default();
        source.poll_moves(&original, &mut waiting).unwrap();
        assert_eq!(waiting.finished, 0);
        assert!(waiting.retry);
        assert!(source.switch(0));
        source.flush().unwrap();
        assert!(!target.move_pending_summary(true).unwrap()[0].1.contains("switch to another playlist"));
        let mut done = MoveProgress::default();
        let live = source.snapshot().clone();
        source.poll_moves(&live, &mut done).unwrap();
        assert_eq!(done.finished, 1);
        assert!(target.move_pending_summary(true).unwrap().is_empty());
        assert!(target.check_move_source(id, None).is_ok());
        assert_eq!(source.slots.len(), 1);
        let paths = CollectionPaths::new(&root);
        assert!(!paths.playlist_manifest(source_id, id).exists());
        assert!(!paths.playlist_m3u8(source_id, id).exists());
        assert!(target.switch(1));
        target.flush().unwrap();
        target.queue_move(source_id, MoveTarget::Collection, &original, &[]).unwrap();
        let mut returned = MoveProgress::default();
        let live = source.snapshot().clone();
        source.poll_moves(&live, &mut returned).unwrap();
        assert_eq!(returned.received, 1);
        assert_eq!(source.slots[1].id, id);
        assert_eq!(source.slots[1].saved, original);
        assert!(target.switch(0));
        target.flush().unwrap();
        let mut final_cleanup = MoveProgress::default();
        let live = target.snapshot().clone();
        target.poll_moves(&live, &mut final_cleanup).unwrap();
        assert_eq!(final_cleanup.finished, 1);
        assert_eq!(target.slots.len(), 1);
        assert!(!paths.playlist_manifest(destination, id).exists());
        assert!(paths.playlist_manifest(source_id, id).is_file());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_protocol_live_changed_source_is_not_removed() {
        use super::super::collections::transfer::MoveTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-live-move-conflict-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut original = snapshot("movie.mp4", 5.0);
        original.current = None;
        original.position = None;
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        source.queue_move(destination, MoveTarget::Playlist(target.slots[0].id), &original, &[0]).unwrap();
        let mut changed = original.clone();
        changed.custom_titles.insert(0, "New title".into());
        source.capture(changed.clone(), true, true);
        source.flush().unwrap();
        let mut received = MoveProgress::default();
        let live = target.snapshot().clone();
        target.poll_moves(&live, &mut received).unwrap();
        assert_eq!(received.received, 1);
        let mut done = MoveProgress::default();
        source.poll_moves(&changed, &mut done).unwrap();
        assert_eq!(done.finished, 0);
        assert!(done.notice.as_deref().is_some_and(|notice| notice.contains("source playlist changed")));
        assert_eq!(source.snapshot(), &changed);
        assert!(source.writable);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inbox_copy_while_locked_and_replay_after_commit() {
        let root = std::env::temp_dir().join(format!("mavplayer-inbox-{}", uuid::Uuid::new_v4()));
        let source = Library::open(&root).unwrap();
        let target_id = Library::create_collection(&root, "Destination").unwrap();
        let target = Library::open_selected(&root, Some(target_id), false).unwrap();
        let mut original = snapshot("source.mp4", 10.0);
        original.custom_titles.insert(0, "Custom title".into());
        original.thumbnail_selections.insert(0, ThumbnailSelection::frame(0, 15.0).unwrap());
        original.artwork = Some(sample_artwork());
        original.thumbnail_quality.resolution = Some(crate::engine::thumbnails::ThumbnailResolution::Ultra);
        let (queued_playlist, queued_items) =
            Library::queue_playlist_copy(&root, target_id, "Default playlist", true, original.clone()).unwrap();
        assert_eq!(target.slots.len(), 1);
        let reader = Library::open_selected(&root, Some(target_id), true).unwrap();
        assert_eq!(reader.slots.len(), 1);
        drop(reader);
        drop(target);
        let mut target = Library::open_selected(&root, Some(target_id), false).unwrap();
        assert_eq!(target.slots.len(), 2);
        assert_eq!(target.active, 0);
        assert_eq!(target.slots[1].name, "Default playlist 2");
        let copied_id = target.slots[1].id;
        assert_eq!(queued_playlist, copied_id);
        assert!(target.switch(1));
        assert_eq!(target.snapshot().ids, queued_items);
        assert_eq!(target.snapshot().sources, original.sources);
        assert_eq!(target.snapshot().custom_titles, original.custom_titles);
        assert_eq!(target.snapshot().thumbnail_selections, original.thumbnail_selections);
        assert_eq!(target.snapshot().artwork, original.artwork);
        assert_eq!(target.snapshot().thumbnail_quality, original.thumbnail_quality);
        assert_ne!(target.snapshot().ids, original.ids);
        drop(target);
        let inbox = CollectionPaths::new(&root).collection_dir(target_id).join("inbox");
        let request = inbox.join(format!("{copied_id}.json"));
        let receipt = request.with_extension("done");
        // Recreate the boundary after collection commit but before receipt.
        fs::rename(&receipt, &request).unwrap();
        let target = Library::open_selected(&root, Some(target_id), false).unwrap();
        assert_eq!(target.slots.len(), 2);
        assert!(receipt.exists());
        drop(target);
        fs::copy(&receipt, &request).unwrap();
        let target = Library::open_selected(&root, Some(target_id), false).unwrap();
        assert_eq!(target.slots.len(), 2);
        assert!(!request.exists());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_copy_history_cancels_queued_copy_before_import() {
        let root = std::env::temp_dir().join(format!("mavplayer-queued-history-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let request =
            Library::queue_playlist_copy_with_result(&root, destination, "Queued", true, snapshot("queued.mp4", 0.))
                .unwrap();
        source.record_remote_copy(&request).unwrap();
        let sequence = source.collection_history_sequence(false);
        source.replay_direct_remote_copy_at(&root, false).unwrap();
        assert_eq!(source.collection_history_sequence(true), sequence);
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(target.playlist_index(request.manifest.id).is_none());
        assert_eq!(target.slots.len(), 1);
        drop(target);
        source.replay_direct_remote_copy_at(&root, true).unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.slots.len(), 2);
        assert!(target.playlist_index(request.manifest.id).is_none());
        drop(target);
        source.replay_direct_remote_copy_at(&root, false).unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.slots.len(), 1);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_playlist_copy_dispatch_executes_once() {
        use super::super::collections::replay::{ReplayKind, ReplayOutcome, ReplayRequest};
        let root = std::env::temp_dir().join(format!("mavplayer-copy-dispatch-{}", uuid::Uuid::new_v4()));
        let source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let id = result.manifest.id;
        let paths = CollectionPaths::new(&root);
        let undo = ReplayRequest::new(
            uuid::Uuid::new_v4(),
            1,
            false,
            source.collection_id().unwrap(),
            destination,
            id,
            ReplayKind::PlaylistCopy,
            serde_json::to_vec(&(&result, None::<uuid::Uuid>)).unwrap(),
        )
        .unwrap();
        undo.publish(&paths).unwrap();
        assert!(target.dispatch_playlist_copy_replay(&undo).unwrap());
        assert!(!target.dispatch_playlist_copy_replay(&undo).unwrap());
        assert!(target.playlist_index(id).is_none());
        let Some(ReplayOutcome::Committed(bytes)) = undo.outcome(&paths).unwrap() else {
            panic!("Missing Undo result")
        };
        let deletion: Option<uuid::Uuid> = serde_json::from_slice(&bytes).unwrap();
        assert!(deletion.is_some());
        let redo = ReplayRequest::new(
            uuid::Uuid::new_v4(),
            1,
            true,
            source.collection_id().unwrap(),
            destination,
            id,
            ReplayKind::PlaylistCopy,
            serde_json::to_vec(&(&result, deletion)).unwrap(),
        )
        .unwrap();
        redo.publish(&paths).unwrap();
        assert!(target.dispatch_playlist_copy_replay(&redo).unwrap());
        assert!(!target.dispatch_playlist_copy_replay(&redo).unwrap());
        assert!(target.playlist_index(id).is_some());
        let interrupted = ReplayRequest::new(
            uuid::Uuid::new_v4(),
            2,
            false,
            source.collection_id().unwrap(),
            destination,
            id,
            ReplayKind::PlaylistCopy,
            serde_json::to_vec(&(&result, None::<uuid::Uuid>)).unwrap(),
        )
        .unwrap();
        interrupted.publish(&paths).unwrap();
        assert!(interrupted.claim_execution(&paths).unwrap());
        assert!(target.dispatch_playlist_copy_replay(&interrupted).is_err());
        assert!(target.playlist_index(id).is_some());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_playlist_copy_recovers_undo_before_receipt() {
        use super::super::collections::replay::{ReplayKind, ReplayOutcome, ReplayRequest};
        let root = std::env::temp_dir().join(format!("mavplayer-copy-recovery-{}", uuid::Uuid::new_v4()));
        let source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let paths = CollectionPaths::new(&root);
        let request = ReplayRequest::new(
            uuid::Uuid::new_v4(),
            1,
            false,
            source.collection_id().unwrap(),
            destination,
            result.manifest.id,
            ReplayKind::PlaylistCopy,
            serde_json::to_vec(&(&result, None::<uuid::Uuid>)).unwrap(),
        )
        .unwrap();
        request.publish(&paths).unwrap();
        assert!(request.claim_execution(&paths).unwrap());
        assert_eq!(target.undo_remote_copy_with_id(&result, Some(request.attempt), false).unwrap(), request.attempt);
        assert!(request.outcome(&paths).unwrap().is_none());
        assert_eq!(
            request.destination_state(&paths).unwrap(),
            super::super::collections::replay::ReplayState::RecoveryRequired
        );
        assert!(target.trash_purge(request.attempt).is_err());
        assert!(target.trash_restore_playlist_as(request.attempt, None).is_err());
        drop(target);
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(target.dispatch_playlist_copy_replay(&request).unwrap());
        assert_eq!(
            request.outcome(&paths).unwrap(),
            Some(ReplayOutcome::Committed(serde_json::to_vec(&Some(request.attempt)).unwrap()))
        );
        assert_eq!(
            request.destination_state(&paths).unwrap(),
            super::super::collections::replay::ReplayState::Committed
        );
        assert!(!target.dispatch_playlist_copy_replay(&request).unwrap());
        assert!(target.playlist_index(result.manifest.id).is_none());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_playlist_copy_recovers_redo_before_receipt() {
        use super::super::collections::replay::{ReplayKind, ReplayOutcome, ReplayRequest};
        use super::super::collections::trash::{TrashState, TrashStore};
        for trash_already_removed in [false, true] {
            let root = std::env::temp_dir().join(format!("mavplayer-redo-recovery-{}", uuid::Uuid::new_v4()));
            let source = Library::open(&root).unwrap();
            let destination = Library::create_collection(&root, "Destination").unwrap();
            let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
            let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
            let id = result.manifest.id;
            let deletion = target.undo_remote_copy(&result).unwrap();
            let paths = CollectionPaths::new(&root);
            let trash = TrashStore::new(&paths, destination);
            let request = ReplayRequest::new(
                uuid::Uuid::new_v4(),
                1,
                true,
                source.collection_id().unwrap(),
                destination,
                id,
                ReplayKind::PlaylistCopy,
                serde_json::to_vec(&(&result, Some(deletion))).unwrap(),
            )
            .unwrap();
            request.publish(&paths).unwrap();
            assert!(request.claim_execution(&paths).unwrap());
            let record = trash.read(deletion, TrashState::Committed).unwrap();
            trash.prepare_playlist_restore_for_replay(&record, None, Some(&request)).unwrap();
            let mut updated = target.storage.as_ref().unwrap().collection.clone();
            updated.playlist_order.push(id);
            write_atomic(&paths.collection_manifest(destination), &serde_json::to_vec_pretty(&updated).unwrap())
                .unwrap();
            if trash_already_removed {
                let directory = paths.collection_dir(destination).join("trash-v1");
                fs::remove_file(directory.join(format!("{deletion}.json"))).unwrap();
                sync_directory(&directory).unwrap();
            }
            assert!(request.destination_outcome(&paths).unwrap().is_none());
            drop(target);
            let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert!(target.playlist_index(id).is_some());
            assert!(trash.pending_playlist_restores().unwrap().is_empty());
            assert!(request.outcome(&paths).unwrap().is_none());
            assert!(!target.dispatch_playlist_copy_replay(&request).unwrap());
            assert_eq!(
                request.outcome(&paths).unwrap(),
                Some(ReplayOutcome::Committed(serde_json::to_vec(&None::<uuid::Uuid>).unwrap()))
            );
            assert!(!target.dispatch_playlist_copy_replay(&request).unwrap());
            assert_eq!(target.slots.iter().filter(|slot| slot.id == id).count(), 1);
            drop(target);
            drop(source);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn remote_playlist_copy_conflict_is_rejected_without_claim() {
        use super::super::collections::replay::{ReplayKind, ReplayOutcome, ReplayRequest};
        let root = std::env::temp_dir().join(format!("mavplayer-copy-rejected-{}", uuid::Uuid::new_v4()));
        let source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let paths = CollectionPaths::new(&root);
        let request = ReplayRequest::new(
            uuid::Uuid::new_v4(),
            1,
            false,
            source.collection_id().unwrap(),
            destination,
            result.manifest.id,
            ReplayKind::PlaylistCopy,
            serde_json::to_vec(&(&result, None::<uuid::Uuid>)).unwrap(),
        )
        .unwrap();
        request.publish(&paths).unwrap();
        // Make the copied playlist active: removing it is now an ordinary
        // conflict, not a transaction that needs crash recovery.
        target.active = target.playlist_index(result.manifest.id).unwrap();
        assert!(target.dispatch_playlist_copy_replay(&request).unwrap());
        let Some(ReplayOutcome::Rejected(reason)) = request.outcome(&paths).unwrap() else {
            panic!("Expected a durable rejection")
        };
        assert!(reason.contains("active"));
        assert!(
            !paths
                .collection_dir(destination)
                .join("inbox")
                .join(format!("{}.history-started", request.attempt))
                .exists()
        );
        assert!(!target.dispatch_playlist_copy_replay(&request).unwrap());
        assert!(target.playlist_index(result.manifest.id).is_some());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_playlist_copy_source_confirmation() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-source-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let id = result.manifest.id;
        let paths = CollectionPaths::new(&root);
        source.record_remote_copy(&result).unwrap();
        let sequence = source.collection_history_sequence(false);
        let rejected = source.prepare_playlist_copy_replay(false).unwrap();
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        rejected.publish(&paths).unwrap();
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        rejected.finish(&paths, super::super::collections::replay::ReplayOutcome::Rejected("Conflict".into())).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: false, message }) if message == "Conflict"
        ));
        assert!(!source.has_pending_remote_history());
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        for redo in [false, true, false, true] {
            let request = source.prepare_playlist_copy_replay(redo).unwrap();
            assert!(source.prepare_playlist_copy_replay(redo).is_err());
            request.publish(&paths).unwrap();
            assert!(!source.confirm_playlist_copy_replay(&request).unwrap());
            assert_eq!(source.collection_history_sequence(redo), sequence);
            assert!(target.dispatch_playlist_copy_replay(&request).unwrap());
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: actual }) if actual == redo
            ));
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert!(!source.confirm_playlist_copy_replay(&request).unwrap());
            assert_eq!(source.collection_history_sequence(!redo), sequence);
            assert_eq!(target.playlist_index(id).is_some(), redo);
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_playlist_copy_source_reopen_write_boundaries() {
        use super::super::collections::replay::ReplayOutcome;
        for redo in [false, true] {
            for boundary in 0..3 {
                let root = std::env::temp_dir().join(format!("mavplayer-copy-source-reopen-{}", uuid::Uuid::new_v4()));
                let paths = CollectionPaths::new(&root);
                let mut source = Library::open(&root).unwrap();
                let source_id = source.collection_id().unwrap();
                let destination = Library::create_collection(&root, "Destination").unwrap();
                let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
                let active = target.active_playlist_id();
                let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
                let id = result.manifest.id;
                let copied_ids = target.playlist_browse_snapshot(id).unwrap().ids.clone();
                source.record_remote_copy(&result).unwrap();
                if redo {
                    let undo = source.prepare_playlist_copy_replay(false).unwrap();
                    undo.publish(&paths).unwrap();
                    assert!(target.dispatch_playlist_copy_replay(&undo).unwrap());
                    assert!(matches!(
                        source.poll_remote_history_completion().unwrap(),
                        Some(RemoteHistoryCompletion::Committed { redo: false })
                    ));
                }
                let request = source.prepare_playlist_copy_replay(redo).unwrap();
                request.publish(&paths).unwrap();
                let ack =
                    paths.collection_dir(source_id).join("outbox").join(format!("{}.history-ack", request.attempt));
                if boundary != 0 {
                    assert!(target.dispatch_playlist_copy_replay(&request).unwrap());
                    if boundary == 1 {
                        // Model a durable destination result without source notification.
                        fs::remove_file(&ack).unwrap();
                    }
                }
                drop(source);
                let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
                assert!(!source.has_pending_remote_history());
                assert_eq!(source.collection_history_sequence(false), None);
                assert_eq!(source.collection_history_sequence(true), None);
                source.create_recorded("New local history".into()).unwrap();
                let sequence = source.collection_history_sequence(false);
                assert!(sequence.is_some());
                let membership = source.slots.iter().map(|slot| slot.id).collect::<Vec<_>>();
                for _ in 0..2 {
                    source.poll_remote_replay_transport().unwrap();
                    target.poll_remote_replay_transport().unwrap();
                    target.poll_playlist_copy_replays(None).unwrap();
                    assert!(source.poll_remote_history_completion().unwrap().is_none());
                    assert_eq!(source.collection_history_sequence(false), sequence);
                    assert_eq!(source.collection_history_sequence(true), None);
                    assert_eq!(source.slots.iter().map(|slot| slot.id).collect::<Vec<_>>(), membership);
                    assert!(!source.has_pending_remote_history());
                    assert!(matches!(request.outcome(&paths).unwrap(), Some(ReplayOutcome::Committed(_))));
                    assert_eq!(target.playlist_index(id).is_some(), redo);
                    assert_eq!(target.active_playlist_id(), active);
                    if redo {
                        assert_eq!(target.playlist_browse_snapshot(id).unwrap().ids, copied_ids);
                    }
                }
                drop(target);
                drop(source);
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn remote_playlist_copy_queued_import_undo_redo() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-queued-auto-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.change_autosave(source.snapshot().clone(), false).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let quality = ThumbnailOverrides {
            frequency: Some(crate::engine::thumbnails::ThumbnailFrequency::High),
            resolution: Some(crate::engine::thumbnails::ThumbnailResolution::Ultra),
        };
        let rules = ImportOverrides {
            filmstrip: Some(false),
            waveform_video: Some(true),
            average_color: Some(true),
            frame_difference: Some(false),
            ..Default::default()
        };
        let mut original = snapshot("copy.mp4", 0.);
        original.thumbnail_quality = quality;
        original.import_rules = rules;
        let (queued, was_queued) =
            Library::copy_or_queue_playlist(&root, destination, "Default playlist", true, original).unwrap();
        assert_eq!(queued.manifest.thumbnail_quality, quality);
        assert_eq!(queued.manifest.import_rules, rules);
        assert!(was_queued);
        assert!(queued.manifest.autosave);
        assert!(!source.autosave());
        let id = queued.manifest.id;
        assert!(target.playlist_index(id).is_none());
        source.record_remote_copy(&queued).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
        assert_eq!(target.playlist_browse_snapshot(id).unwrap().thumbnail_quality, quality);
        assert_eq!(target.playlist_browse_snapshot(id).unwrap().import_rules, rules);
        assert!(target.slots[target.playlist_index(id).unwrap()].autosave);
        let mut active = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        let mut seen = 0;
        assert!(invalidate_global_redo(&mut seen, &mut active, &mut source, std::iter::empty()));
        for redo in [false, true, false, true] {
            assert!(source.replay_playlist_copy_at(&root, redo).unwrap());
            target.poll_playlist_copy_replays(None).unwrap();
            assert!(matches!(source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: actual }) if actual == redo));
            assert!(!invalidate_global_redo(&mut seen, &mut active, &mut source, std::iter::empty()));
            assert_eq!(source.collection_history_sequence(!redo), sequence);
            assert_eq!(target.playlist_index(id).is_some(), redo);
            if redo {
                assert!(target.slots[target.playlist_index(id).unwrap()].autosave);
                assert_eq!(target.playlist_browse_snapshot(id).unwrap().thumbnail_quality, quality);
                assert_eq!(target.playlist_browse_snapshot(id).unwrap().import_rules, rules);
            }
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_playlist_copy_automatic_dispatch() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-auto-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let id = result.manifest.id;
        let active = target.active_playlist_id();
        source.record_remote_copy(&result).unwrap();
        let sequence = source.collection_history_sequence(false);
        for redo in [false, true, false, true] {
            assert!(source.replay_playlist_copy_at(&root, redo).unwrap());
            assert!(source.has_pending_remote_history());
            assert_eq!(source.collection_history_sequence(redo), sequence);
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
            assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
            assert!(matches!(source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: actual }) if actual == redo));
            assert!(!source.has_pending_remote_history());
            assert_eq!(source.collection_history_sequence(!redo), sequence);
            assert_eq!(target.playlist_index(id).is_some(), redo);
            assert_eq!(target.active_playlist_id(), active);
        }
        // A closed destination still uses the direct path.
        drop(target);
        assert!(!source.replay_playlist_copy_at(&root, false).unwrap());
        assert!(!source.has_pending_remote_history());
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_playlist_copy_opposing_reservations_release_history() {
        for count in [2, 3] {
            let root = std::env::temp_dir().join(format!("mavplayer-copy-cycle-{}", uuid::Uuid::new_v4()));
            let mut owners = vec![Library::open(&root).unwrap()];
            for i in 1..count {
                let id = Library::create_collection(&root, &format!("Collection {i}")).unwrap();
                owners.push(Library::open_selected(&root, Some(id), false).unwrap());
            }
            // Every owner receives a copy from its predecessor. Record the
            // outgoing commands only after all initial membership edits.
            let mut receipts = Vec::new();
            for i in 0..count {
                let target = (i + 1) % count;
                receipts.push(
                    owners[target].copy_playlist_with_result("Incoming", false, snapshot("copy.mp4", 0.)).unwrap(),
                );
            }
            for (owner, receipt) in owners.iter_mut().zip(&receipts) {
                owner.record_remote_copy(receipt).unwrap();
            }
            let sequences = owners.iter().map(|owner| owner.collection_history_sequence(false)).collect::<Vec<_>>();
            let active = owners.iter().map(|owner| owner.active_playlist_id()).collect::<Vec<_>>();
            let membership = owners
                .iter()
                .map(|owner| owner.slots.iter().map(|slot| slot.id).collect::<Vec<_>>())
                .collect::<Vec<_>>();
            for owner in &mut owners {
                assert!(owner.replay_playlist_copy_at(&root, false).unwrap());
                assert!(owner.has_pending_remote_history());
            }
            // Process all destinations before delivering any confirmation:
            // every owner is still waiting for its own outgoing replay.
            for owner in &mut owners {
                assert!(!owner.poll_playlist_copy_replays(None).unwrap().0);
                assert!(!owner.poll_playlist_copy_replays(None).unwrap().0);
                assert!(owner.has_pending_remote_history());
            }
            for (i, owner) in owners.iter_mut().enumerate() {
                assert!(matches!(
                    owner.poll_remote_history_completion().unwrap(),
                    Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
                ));
                assert!(owner.poll_remote_history_completion().unwrap().is_none());
                assert!(!owner.has_pending_remote_history());
                assert_eq!(owner.collection_history_sequence(false), sequences[i]);
                assert_eq!(owner.collection_history_sequence(true), None);
                assert_eq!(owner.active_playlist_id(), active[i]);
                assert_eq!(owner.slots.iter().map(|slot| slot.id).collect::<Vec<_>>(), membership[i]);
                let incoming = &receipts[(i + count - 1) % count];
                assert!(owner.playlist_index(incoming.manifest.id).is_some());
            }
            // A fresh attempt after the cycle is resolved must work. Do not
            // require the destination's old membership history to survive an
            // actual incoming mutation: that is a separate history boundary.
            for redo in [false, true] {
                assert!(owners[0].replay_playlist_copy_at(&root, redo).unwrap());
                assert!(!owners[1].poll_playlist_copy_replays(None).unwrap().0);
                assert!(matches!(
                    owners[0].poll_remote_history_completion().unwrap(),
                    Some(RemoteHistoryCompletion::Committed { redo: actual }) if actual == redo
                ));
                assert_eq!(owners[0].collection_history_sequence(!redo), sequences[0]);
                assert_eq!(owners[1].playlist_index(receipts[0].manifest.id).is_some(), redo);
                assert_eq!(owners[1].active_playlist_id(), active[1]);
            }
            drop(owners);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn remote_playlist_copy_pending_confirmation_blocks_new_playlist_history() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-pending-create-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        source.copy_playlist("Local", true, snapshot("local.mp4", 0.)).unwrap();
        let local = source.slots[1].id;
        let active = source.active_playlist_id().unwrap();
        let active_name = source.name().to_owned();
        let active_snapshot = source.snapshot().clone();
        let local_snapshot = source.slots[1].snapshot().clone();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let copied = result.manifest.id;
        source.record_remote_copy(&result).unwrap();
        let sequence = source.collection_history_sequence(false);
        let membership = source.slots.iter().map(|slot| slot.id).collect::<Vec<_>>();

        // The target has not confirmed the replay yet. A new local command
        // must not replace the exact history entry reserved for confirmation.
        assert!(source.replay_playlist_copy_at(&root, false).unwrap());
        assert!(source.has_pending_remote_history());
        assert_eq!(source.replay_inventory().unwrap().pending, 1);
        assert_eq!(target.replay_inventory().unwrap().pending, 1);
        assert!(source.has_pending_remote_history());
        assert!(source.create_recorded("Concurrent creation".into()).is_err());
        assert!(source.delete_active().is_err());
        assert!(source.delete_inactive(local).is_err());
        assert!(source.delete_playlist_recorded(local).is_err());
        assert!(source.duplicate_inactive(local, "Concurrent duplicate").is_err());
        assert!(source.duplicate_active_recorded("Concurrent duplicate".into(), active_snapshot.clone()).is_err());
        assert!(source.rename_active_recorded(&active_name, "Concurrent rename").is_err());
        assert!(source.rename_inactive_recorded(local, "Concurrent rename", None).is_err());
        assert!(source.add_inactive_recorded(local, local_snapshot.sources.clone(), None).is_err());
        assert!(source.clear_inactive_recorded(local, None).is_err());
        assert!(source.queue_playlist_move_recorded(local, destination, &local_snapshot).is_err());
        assert!(source.queue_item_move_recorded(destination, copied, &active_snapshot, &[0]).is_err());
        assert_eq!(source.active_playlist_id(), Some(active));
        assert_eq!(source.name(), active_name.as_str());
        assert_eq!(source.slots[1].name, "Local");
        assert_eq!(source.snapshot(), &active_snapshot);
        assert_eq!(source.slots[1].snapshot(), &local_snapshot);
        assert_eq!(source.slots.iter().map(|slot| slot.id).collect::<Vec<_>>(), membership);
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(source.poll_remote_history_completion().unwrap().is_none());

        // Repeated destination polling must execute only once, and a delayed
        // source poll must confirm the same history entry exactly once.
        assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Committed { redo: false })
        ));
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        assert!(!source.has_pending_remote_history());
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert!(target.playlist_index(copied).is_none());

        // Once the reservation ends, creation is allowed. As a new command,
        // it must invalidate the old redo branch rather than replaying it.
        source.create_recorded("Concurrent creation".into()).unwrap();
        assert_eq!(source.collection_history_sequence(true), None);
        assert_eq!(source.slots.len(), membership.len() + 1);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_playlist_copy_active_idle_workspace() {
        let root = std::env::temp_dir().join(format!("mavplayer-active-whole-copy-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let fallback = target.active_playlist_id();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let id = result.manifest.id;
        source.record_remote_copy(&result).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert!(target.switch(target.playlist_index(id).unwrap()));
        target.flush().unwrap();
        let live = target.snapshot().clone();
        // A busy player must not authorize removing its workspace.
        assert!(source.replay_playlist_copy_at(&root, false).unwrap());
        target.poll_replays_with_playback(Some(&live), false).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { .. })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert_eq!(target.active_playlist_id(), Some(id));
        // Even when idle, an uncommitted content change prevents removal.
        let mut draft = live.clone();
        draft.custom_titles.insert(0, "Unsaved title".into());
        assert!(source.replay_playlist_copy_at(&root, false).unwrap());
        target.poll_replays_with_playback(Some(&draft), true).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { .. })
        ));
        assert_eq!(target.active_playlist_id(), Some(id));
        for _ in 0..2 {
            assert!(source.replay_playlist_copy_at(&root, false).unwrap());
            target.poll_replays_with_playback(Some(&live), true).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: false })
            ));
            assert_eq!(target.active_playlist_id(), fallback);
            assert!(target.playlist_index(id).is_none());
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert!(source.replay_playlist_copy_at(&root, true).unwrap());
            let other = target.snapshot().clone();
            target.poll_replays_with_playback(Some(&other), true).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: true })
            ));
            assert_eq!(target.active_playlist_id(), fallback);
            assert!(target.switch(target.playlist_index(id).unwrap()));
            target.flush().unwrap();
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_copy_history_survives_collection_reopen() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-history-switch-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let id = result.manifest.id;
        source.record_remote_copy(&result).unwrap();
        drop(target);
        source.replay_direct_remote_copy_at(&root, false).unwrap();
        let sequence = source.collection_history_sequence(true).unwrap();
        source.flush().unwrap();
        let parked = source.park_collection_history().unwrap();
        drop(source);
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(target.playlist_index(id).is_none());
        drop(target);
        let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
        assert!(source.resume_collection_history(parked));
        assert_eq!(source.collection_history_sequence(true), Some(sequence));
        source.replay_direct_remote_copy_at(&root, true).unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(target.playlist_index(id).is_some());
        drop(target);
        let parked = source.park_collection_history().unwrap();
        drop(source);
        let mut external = Library::open_selected(&root, Some(source_id), false).unwrap();
        external.create("External change".into());
        external.flush().unwrap();
        drop(external);
        let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
        assert!(!source.resume_collection_history(parked));
        assert!(!source.has_collection_history(false));
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_copy_history_replays_direct_copy() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-history-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let id = result.manifest.id;
        let fallback = target.active_playlist_id();
        assert!(target.switch(target.playlist_index(id).unwrap()));
        target.flush().unwrap();
        source.record_remote_copy(&result).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert!(source.replay_direct_remote_copy_at(&root, false).is_err());
        assert_eq!(source.collection_history_sequence(false), sequence);
        drop(target);
        for _ in 0..3 {
            source.replay_direct_remote_copy_at(&root, false).unwrap();
            assert_eq!(source.collection_history_sequence(true), sequence);
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert!(target.playlist_index(id).is_none());
            assert_eq!(target.active_playlist_id(), fallback);
            drop(target);
            source.replay_direct_remote_copy_at(&root, true).unwrap();
            assert_eq!(source.collection_history_sequence(false), sequence);
            let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert!(target.playlist_index(id).is_some());
            assert!(target.switch(target.playlist_index(id).unwrap()));
            target.flush().unwrap();
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_copy_source_confirmation() {
        use super::super::collections::replay::ReplayOutcome;
        let root = std::env::temp_dir().join(format!("mavplayer-item-confirm-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        target.create("Other".into());
        target.flush().unwrap();
        let (copy, ids) =
            Library::queue_item_copy(&root, destination, playlist, &snapshot("copy.mp4", 0.0), &[0]).unwrap();
        source.record_remote_item_copy(destination, playlist, copy);
        assert!(source.prepare_item_copy_replay(false).is_err());
        assert!(!source.has_pending_remote_history());
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
        let paths = CollectionPaths::new(&root);
        let result =
            super::super::collections::inbox::read_item_copy_result(&paths, destination, playlist, copy).unwrap();
        let sequence = source.collection_history_sequence(false);
        let rejected = source.prepare_item_copy_replay(false).unwrap();
        rejected.publish(&paths).unwrap();
        rejected.finish(&paths, ReplayOutcome::Rejected("Conflict".into())).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        let mut deletion = None;
        for redo in [false, true, false, true] {
            let request = source.prepare_item_copy_replay(redo).unwrap();
            request.publish(&paths).unwrap();
            assert!(source.prepare_item_copy_replay(redo).is_err());
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert!(request.claim_execution(&paths).unwrap());
            if redo {
                // Exercise source confirmation independently of destination dispatch.
                // The normal restore API cannot consume a protected remote record.
                let record = super::super::collections::trash::TrashStore::new(&paths, destination);
                let id = deletion.take().unwrap();
                let deleted = record.read(id, super::super::collections::trash::TrashState::Committed).unwrap();
                let store = PlaylistStore::new(&paths, destination, playlist);
                let mut loaded = store.load().unwrap();
                let next = deleted.restore_selected_into(&loaded.manifest, &ids).unwrap();
                record
                    .prepare_selected_restore_for_replay(&deleted, &loaded.manifest, &next, &ids, Some(&request))
                    .unwrap();
                loaded.manifest = next.clone();
                store.save(&mut loaded).unwrap();
                record.recover_restore(id, &next).unwrap();
                request.notify_source(&paths).unwrap();
                drop(target);
                target = Library::open_selected(&root, Some(destination), false).unwrap();
            } else {
                deletion = Some(target.undo_remote_item_copy_with_id(&result, Some(request.attempt)).unwrap());
                request.finish(&paths, ReplayOutcome::Committed(serde_json::to_vec(&deletion).unwrap())).unwrap();
            }
            assert!(
                matches!(source.poll_remote_history_completion().unwrap(), Some(RemoteHistoryCompletion::Committed { redo: actual }) if actual == redo)
            );
            assert_eq!(source.collection_history_sequence(!redo), sequence);
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert_eq!(target.slots[target.playlist_index(playlist).unwrap()].saved.ids.contains(&ids[0]), redo);
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_copy_source_reopen_write_boundaries() {
        use super::super::collections::replay::ReplayOutcome;
        for redo in [false, true] {
            for boundary in 0..3 {
                let root =
                    std::env::temp_dir().join(format!("mavplayer-item-copy-source-reopen-{}", uuid::Uuid::new_v4()));
                let paths = CollectionPaths::new(&root);
                let mut source = Library::open(&root).unwrap();
                let source_id = source.collection_id().unwrap();
                let destination = Library::create_collection(&root, "Destination").unwrap();
                let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
                let playlist = target.active_playlist_id().unwrap();
                target.create("Other".into());
                target.flush().unwrap();
                let active = target.active_playlist_id();
                let unrelated = target.snapshot().clone();
                let (copy, copied_ids) =
                    Library::queue_item_copy(&root, destination, playlist, &snapshot("copy.mp4", 0.0), &[0]).unwrap();
                source.record_remote_item_copy(destination, playlist, copy);
                assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
                assert_eq!(target.playlist_browse_snapshot(playlist).unwrap().ids, copied_ids);
                if redo {
                    let undo = source.prepare_item_copy_replay(false).unwrap();
                    undo.publish(&paths).unwrap();
                    assert!(target.dispatch_item_copy_replay(&undo, None).unwrap());
                    assert!(matches!(
                        source.poll_remote_history_completion().unwrap(),
                        Some(RemoteHistoryCompletion::Committed { redo: false })
                    ));
                }
                let request = source.prepare_item_copy_replay(redo).unwrap();
                request.publish(&paths).unwrap();
                let ack =
                    paths.collection_dir(source_id).join("outbox").join(format!("{}.history-ack", request.attempt));
                if boundary != 0 {
                    assert!(target.dispatch_item_copy_replay(&request, None).unwrap());
                    if boundary == 1 {
                        // Model a durable destination result without source notification.
                        fs::remove_file(&ack).unwrap();
                    }
                }
                drop(source);
                let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
                assert!(!source.has_pending_remote_history());
                assert_eq!(source.collection_history_sequence(false), None);
                assert_eq!(source.collection_history_sequence(true), None);
                source.create_recorded("New local history".into()).unwrap();
                let sequence = source.collection_history_sequence(false);
                assert!(sequence.is_some());
                let membership = source.slots.iter().map(|slot| slot.id).collect::<Vec<_>>();
                for _ in 0..2 {
                    source.poll_remote_replay_transport().unwrap();
                    target.poll_remote_replay_transport().unwrap();
                    target.poll_playlist_copy_replays(None).unwrap();
                    assert!(source.poll_remote_history_completion().unwrap().is_none());
                    assert_eq!(source.collection_history_sequence(false), sequence);
                    assert_eq!(source.collection_history_sequence(true), None);
                    assert_eq!(source.slots.iter().map(|slot| slot.id).collect::<Vec<_>>(), membership);
                    assert!(!source.has_pending_remote_history());
                    assert!(matches!(request.outcome(&paths).unwrap(), Some(ReplayOutcome::Committed(_))));
                    assert_eq!(target.active_playlist_id(), active);
                    assert_eq!(target.snapshot(), &unrelated);
                    let actual = &target.playlist_browse_snapshot(playlist).unwrap().ids;
                    if redo {
                        assert_eq!(actual, &copied_ids);
                    } else {
                        assert!(actual.is_empty());
                    }
                }
                drop(target);
                drop(source);
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn remote_item_copy_automatic_dispatch() {
        let root = std::env::temp_dir().join(format!("mavplayer-item-auto-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        target.create("Other".into());
        target.flush().unwrap();
        let active = target.active_playlist_id();
        let (copy, ids) =
            Library::queue_item_copy(&root, destination, playlist, &snapshot("copy.mp4", 0.0), &[0]).unwrap();
        source.record_remote_item_copy(destination, playlist, copy);
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
        let sequence = source.collection_history_sequence(false);
        for redo in [false, true, false, true] {
            assert!(source.replay_item_copy_at(&root, redo).unwrap());
            assert!(source.has_pending_remote_history());
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
            assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
            assert!(matches!(source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: actual }) if actual == redo));
            assert_eq!(source.collection_history_sequence(!redo), sequence);
            assert_eq!(target.playlist_saved_order(playlist).unwrap().contains(&ids[0]), redo);
            assert_eq!(target.active_playlist_id(), active);
        }
        drop(target);
        assert!(!source.replay_item_copy_at(&root, false).unwrap());
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_copy_active_workspace_preserves_current_and_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-active-item-copy-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        let original = snapshot("existing.mp4", 12.0);
        target.capture(original.clone(), true, true);
        target.flush().unwrap();
        let (copy, ids) =
            Library::queue_item_copy(&root, destination, playlist, &snapshot("copy.mp4", 0.0), &[0]).unwrap();
        source.record_remote_item_copy(destination, playlist, copy);
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
        let copied = target.snapshot().clone();
        let sequence = source.collection_history_sequence(false);
        // The live cursor, rather than a potentially older saved cursor,
        // determines whether removing a copied item is safe.
        let mut current_copy = copied.clone();
        current_copy.current = Some(1);
        let mut unsaved = copied.clone();
        unsaved.custom_titles.insert(0, "Unsaved title".into());
        for live in [&current_copy, &unsaved] {
            assert!(source.replay_item_copy_at(&root, false).unwrap());
            target.poll_playlist_copy_replays(Some(live)).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
            ));
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert_eq!(target.snapshot(), &copied);
        }
        for redo in [false, true, false, true] {
            let mut live = target.snapshot().clone();
            live.current = Some(0);
            live.position = Some(27.5);
            assert!(source.replay_item_copy_at(&root, redo).unwrap());
            target.poll_playlist_copy_replays(Some(&live)).unwrap();
            assert!(matches!(source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: actual }) if actual == redo));
            assert_eq!(source.collection_history_sequence(!redo), sequence);
            assert_eq!(target.active_playlist_id(), Some(playlist));
            assert_eq!(target.snapshot().ids[0], original.ids[0]);
            assert_eq!(target.snapshot().current, Some(0));
            assert_eq!(target.snapshot().position, Some(27.5));
            assert_eq!(target.snapshot().ids.contains(&ids[0]), redo);
            assert_eq!(target.snapshot().ids.len(), if redo { 2 } else { 1 });
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_copy_history_cancels_and_replays() {
        let root = std::env::temp_dir().join(format!("mavplayer-item-history-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let collection = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(collection), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        target.create("Other".into());
        target.flush().unwrap();
        let incoming = snapshot("incoming.mp4", 0.0);
        let (request, ids) = Library::queue_item_copy(&root, collection, playlist, &incoming, &[0]).unwrap();
        source.record_remote_item_copy(collection, playlist, request);
        assert!(source.replay_remote_item_copy_at(&root, false).is_err());
        drop(target);
        source.replay_remote_item_copy_at(&root, false).unwrap();
        let target = Library::open_selected(&root, Some(collection), false).unwrap();
        assert!(!target.slots[target.playlist_index(playlist).unwrap()].saved.ids.contains(&ids[0]));
        drop(target);
        source.replay_remote_item_copy_at(&root, true).unwrap();
        let target = Library::open_selected(&root, Some(collection), false).unwrap();
        assert!(target.slots[target.playlist_index(playlist).unwrap()].saved.ids.contains(&ids[0]));
        drop(target);
        for _ in 0..3 {
            source.replay_remote_item_copy_at(&root, false).unwrap();
            source.replay_remote_item_copy_at(&root, true).unwrap();
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_move_history_cancels_and_replays() {
        let root = std::env::temp_dir().join(format!("mavplayer-item-move-history-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut original = snapshot("source.mp4", 0.0);
        original.current = None;
        original.position = None;
        let existing = snapshot("existing.mp4", 0.0);
        source.capture(original.clone(), true, true);
        target.capture(existing.clone(), true, true);
        source.flush().unwrap();
        target.flush().unwrap();
        let source_id = source.active_playlist_id().unwrap();
        let target_id = target.active_playlist_id().unwrap();
        source.create("Other".into());
        source.flush().unwrap();
        assert!(source.switch(0));
        source.queue_item_move_recorded(destination, target_id, &original, &[0]).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert!(source.replay_remote_item_move_at(&root, false).is_err());
        drop(target);
        source.replay_remote_item_move_at(&root, false).unwrap();
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert!(source.switch(1));
        source.replay_remote_item_move_at(&root, true).unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut progress = MoveProgress::default();
        target.poll_moves(&existing, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        let live = source.snapshot().clone();
        source.poll_moves(&live, &mut progress).unwrap();
        assert_eq!(progress.finished, 1);
        target.create("Other".into());
        target.flush().unwrap();
        drop(target);
        for _ in 0..3 {
            source.replay_remote_item_move_at(&root, false).unwrap();
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert_eq!(source.playlist_browse_snapshot(source_id).unwrap().ids, original.ids);
            source.replay_remote_item_move_at(&root, true).unwrap();
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert!(source.playlist_browse_snapshot(source_id).unwrap().ids.is_empty());
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_move_automatic_dispatch() {
        use super::super::collections::transfer::{MoveRequest, MoveState};
        let root = std::env::temp_dir().join(format!("mavplayer-item-auto-reverse-{}", uuid::Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut original = snapshot("left.mp4", 0.0);
        for name in ["moved.mp4", "right.mp4"] {
            let item = snapshot(name, 0.0);
            original.sources.extend(item.sources);
            original.ids.extend(item.ids);
        }
        original.current = None;
        original.position = None;
        original.custom_titles.insert(1, "Moved title".into());
        let mut existing = snapshot("existing.mp4", 0.0);
        existing.current = None;
        existing.position = None;
        source.capture(original.clone(), true, true);
        target.capture(existing.clone(), true, true);
        source.flush().unwrap();
        target.flush().unwrap();
        let source_id = source.active_playlist_id().unwrap();
        let target_id = target.active_playlist_id().unwrap();
        source.create("Other".into());
        target.create("Other".into());
        source.flush().unwrap();
        target.flush().unwrap();
        assert!(source.switch(0));
        source.flush().unwrap();
        source.queue_item_move_recorded(destination, target_id, &original, &[1]).unwrap();
        let sequence = source.collection_history_sequence(false);
        let CollectionHistoryAction::RemoteItemMove { request, compensated: false } =
            &source.collection_history_undo.back().unwrap().action
        else {
            panic!("Expected recorded item move")
        };
        let previous: MoveRequest = serde_json::from_slice(request).unwrap();
        assert!(source.switch(1));
        source.flush().unwrap();
        let active = (source.active_playlist_id(), target.active_playlist_id());
        let mut progress = MoveProgress::default();
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        assert_eq!(previous.state(&paths).unwrap(), MoveState::Completed);
        let without_moved = vec![original.ids[0], original.ids[2]];
        let with_moved = vec![existing.ids[0], original.ids[1]];
        assert_eq!(source.playlist_browse_snapshot(source_id).unwrap().ids, without_moved);
        assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, with_moved);

        // An active source requires a fresh live snapshot from the UI.
        assert!(target.switch(target.playlist_index(target_id).unwrap()));
        target.flush().unwrap();
        assert!(source.replay_item_move_at(&root, false, None).unwrap());
        target.poll_playlist_copy_replays(None).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(target.switch(target.playlist_index(active.1.unwrap()).unwrap()));
        target.flush().unwrap();
        for _ in 0..2 {
            assert!(source.replay_item_move_at(&root, false, None).unwrap());
            assert!(source.has_pending_remote_history());
            assert!(target.poll_playlist_copy_replays(None).unwrap().0);
            assert!(target.poll_playlist_copy_replays(None).unwrap().0);
            source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
            assert_eq!(source.playlist_browse_snapshot(source_id), Some(&original));
            assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, with_moved);
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
            target.poll_playlist_copy_replays(None).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: false })
            ));
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert_eq!(target.playlist_browse_snapshot(target_id), Some(&existing));

            assert!(source.replay_item_move_at(&root, true, None).unwrap());
            target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: true })
            ));
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert_eq!(source.playlist_browse_snapshot(source_id).unwrap().ids, without_moved);
            assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, with_moved);
            assert_eq!((source.active_playlist_id(), target.active_playlist_id()), active);
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_move_source_reopen_write_boundaries() {
        use super::super::collections::{
            replay,
            transfer::{MoveRequest, MoveState},
        };
        for redo in [false, true] {
            for boundary in 0..4 {
                let root =
                    std::env::temp_dir().join(format!("mavplayer-item-move-source-reopen-{}", uuid::Uuid::new_v4()));
                let paths = CollectionPaths::new(&root);
                let mut source = Library::open(&root).unwrap();
                let source_id = source.collection_id().unwrap();
                let destination = Library::create_collection(&root, "Destination").unwrap();
                let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
                let mut original = snapshot("left.mp4", 0.0);
                for name in ["moved.mp4", "right.mp4"] {
                    let item = snapshot(name, 0.0);
                    original.sources.extend(item.sources);
                    original.ids.extend(item.ids);
                }
                original.current = None;
                original.position = None;
                original.custom_titles.insert(1, "Moved title".into());
                let mut existing = snapshot("existing.mp4", 0.0);
                existing.current = None;
                existing.position = None;
                source.capture(original.clone(), true, true);
                target.capture(existing.clone(), true, true);
                source.flush().unwrap();
                target.flush().unwrap();
                let source_playlist = source.active_playlist_id().unwrap();
                let target_playlist = target.active_playlist_id().unwrap();
                source.create("Other".into());
                target.create("Other".into());
                source.flush().unwrap();
                target.flush().unwrap();
                assert!(source.switch(0));
                source.flush().unwrap();
                source.queue_item_move_recorded(destination, target_playlist, &original, &[1]).unwrap();
                assert!(source.switch(1));
                source.flush().unwrap();
                let source_active = source.active_playlist_id();
                let target_active = target.active_playlist_id();
                let mut progress = MoveProgress::default();
                target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                let without_moved = vec![original.ids[0], original.ids[2]];
                let with_moved = vec![existing.ids[0], original.ids[1]];
                assert_eq!(source.playlist_browse_snapshot(source_playlist).unwrap().ids, without_moved);
                assert_eq!(target.playlist_browse_snapshot(target_playlist).unwrap().ids, with_moved);
                if redo {
                    assert!(source.replay_item_move_at(&root, false, None).unwrap());
                    target.poll_playlist_copy_replays(None).unwrap();
                    source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    target.poll_playlist_copy_replays(None).unwrap();
                    assert!(matches!(
                        source.poll_remote_history_completion().unwrap(),
                        Some(RemoteHistoryCompletion::Committed { redo: false })
                    ));
                }
                assert!(source.replay_item_move_at(&root, redo, None).unwrap());
                let attempt = source.pending_remote_history.unwrap().attempt;
                let owner = if redo { source_id } else { destination };
                let replay_request = replay::source_request(&paths, source_id, attempt).unwrap();
                if redo && boundary == 0 {
                    // Model a staged source intent before destination publication.
                    fs::remove_file(paths.collection_dir(destination).join("inbox").join(format!("{attempt}.move")))
                        .unwrap();
                }
                if !redo && boundary >= 1 {
                    target.poll_playlist_copy_replays(None).unwrap();
                }
                if boundary >= 2 {
                    if redo {
                        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    } else {
                        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    }
                    assert_eq!(source.playlist_browse_snapshot(source_playlist).unwrap().ids, original.ids);
                    assert_eq!(target.playlist_browse_snapshot(target_playlist).unwrap().ids, with_moved);
                }
                if boundary == 3 {
                    if redo {
                        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    } else {
                        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    }
                    assert_eq!(
                        MoveRequest::source_request(&paths, owner, attempt).unwrap().unwrap().state(&paths).unwrap(),
                        MoveState::Completed
                    );
                }
                drop(source);
                let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
                assert!(!source.has_pending_remote_history());
                assert_eq!(source.collection_history_sequence(false), None);
                assert_eq!(source.collection_history_sequence(true), None);
                for _ in 0..4 {
                    source.poll_remote_replay_transport().unwrap();
                    target.poll_remote_replay_transport().unwrap();
                    target.poll_playlist_copy_replays(None).unwrap();
                    source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    assert!(source.poll_remote_history_completion().unwrap().is_none());
                }
                let request = MoveRequest::source_request(&paths, owner, attempt).unwrap().unwrap();
                assert_eq!(request.state(&paths).unwrap(), MoveState::Completed);
                if redo {
                    assert_eq!(source.playlist_browse_snapshot(source_playlist).unwrap().ids, without_moved);
                    assert_eq!(target.playlist_browse_snapshot(target_playlist).unwrap().ids, with_moved);
                    assert_eq!(
                        target.playlist_browse_snapshot(target_playlist).unwrap().custom_titles.get(&1),
                        original.custom_titles.get(&1)
                    );
                } else {
                    assert_eq!(source.playlist_browse_snapshot(source_playlist), Some(&original));
                    assert_eq!(target.playlist_browse_snapshot(target_playlist), Some(&existing));
                }
                assert_eq!(source.active_playlist_id(), source_active);
                assert_eq!(target.active_playlist_id(), target_active);
                assert_eq!(source.collection_history_sequence(false), None);
                assert_eq!(source.collection_history_sequence(true), None);
                source.create_recorded("New local history".into()).unwrap();
                let sequence = source.collection_history_sequence(false);
                assert!(sequence.is_some());
                for _ in 0..2 {
                    source.poll_remote_replay_transport().unwrap();
                    target.poll_remote_replay_transport().unwrap();
                    target.poll_playlist_copy_replays(None).unwrap();
                    source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
                    target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
                    assert!(source.poll_remote_history_completion().unwrap().is_none());
                    assert_eq!(source.collection_history_sequence(false), sequence);
                    assert_eq!(source.collection_history_sequence(true), None);
                }
                if let Some(request) = replay_request {
                    assert!(matches!(request.outcome(&paths).unwrap(), Some(replay::ReplayOutcome::Committed(_))));
                }
                drop(target);
                drop(source);
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn remote_item_move_active_workspaces_preserve_playback() {
        use super::super::collections::transfer::{MoveRequest, MoveState};
        let root = std::env::temp_dir().join(format!("mavplayer-active-item-move-{}", uuid::Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut original = snapshot("left.mp4", 10.0);
        for name in ["moved.mp4", "right.mp4"] {
            let item = snapshot(name, 0.0);
            original.sources.extend(item.sources);
            original.ids.extend(item.ids);
        }
        original.current = Some(2);
        original.custom_titles.insert(1, "Moved title".into());
        let existing = snapshot("existing.mp4", 20.0);
        source.capture(original.clone(), true, true);
        target.capture(existing.clone(), true, true);
        source.flush().unwrap();
        target.flush().unwrap();
        let source_id = source.active_playlist_id().unwrap();
        let target_id = target.active_playlist_id().unwrap();
        source.queue_item_move_recorded(destination, target_id, &original, &[1]).unwrap();
        let sequence = source.collection_history_sequence(false);
        let CollectionHistoryAction::RemoteItemMove { request, compensated: false } =
            &source.collection_history_undo.back().unwrap().action
        else {
            panic!("Expected recorded item move")
        };
        let previous: MoveRequest = serde_json::from_slice(request).unwrap();
        target.poll_moves(&target.snapshot().clone(), &mut MoveProgress::default()).unwrap();
        source.poll_moves(&source.snapshot().clone(), &mut MoveProgress::default()).unwrap();
        assert_eq!(previous.state(&paths).unwrap(), MoveState::Completed);
        let without_moved = vec![original.ids[0], original.ids[2]];
        let with_moved = vec![existing.ids[0], original.ids[1]];
        assert_eq!(source.snapshot().ids, without_moved);
        assert_eq!(target.snapshot().ids, with_moved);
        assert_eq!(source.snapshot().current, Some(1));
        assert_eq!(target.snapshot().current, Some(0));

        // The initiating workspace must not have a different live draft.
        let mut draft = source.snapshot().clone();
        draft.custom_titles.insert(0, "Unsaved title".into());
        assert!(source.replay_item_move_at(&root, false, Some(&draft)).is_err());
        assert!(!source.has_pending_remote_history());
        // Reject before staging if the current owner is playing a moved row.
        assert!(source.replay_item_move_at(&root, false, Some(&source.snapshot().clone())).unwrap());
        let mut playing_moved = target.snapshot().clone();
        playing_moved.current = Some(1);
        playing_moved.position = Some(4.0);
        target.poll_playlist_copy_replays(Some(&playing_moved)).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert_eq!(target.snapshot().ids, with_moved);

        for cycle in 0..2 {
            assert!(source.replay_item_move_at(&root, false, Some(&source.snapshot().clone())).unwrap());
            let mut receiving_live = source.snapshot().clone();
            receiving_live.position = Some(30.0 + f64::from(cycle));
            let source_revision = source.slots[source.active].stored.as_ref().unwrap().manifest.revision;
            source.capture(receiving_live.clone(), true, true);
            source.flush().unwrap();
            assert_eq!(source.slots[source.active].stored.as_ref().unwrap().manifest.revision, source_revision);
            assert!(target.poll_playlist_copy_replays(Some(&target.snapshot().clone())).unwrap().0);
            let mut sending_live = target.snapshot().clone();
            let target_revision = target.slots[target.active].stored.as_ref().unwrap().manifest.revision;
            // Playback may advance or select a different item after staging.
            // The on-disk move intent must stay unchanged.
            sending_live.current = Some(1);
            sending_live.position = Some(7.0);
            target.capture(sending_live.clone(), true, true);
            target.flush().unwrap();
            assert_eq!(target.slots[target.active].stored.as_ref().unwrap().manifest.revision, target_revision);
            let mut received = MoveProgress::default();
            source.poll_moves(&receiving_live, &mut received).unwrap();
            assert!(received.active_reconciled);
            assert_eq!(source.snapshot().ids, original.ids);
            assert_eq!(source.snapshot().current, Some(2));
            assert_eq!(source.snapshot().position, receiving_live.position);
            assert_eq!(source.snapshot().custom_titles, original.custom_titles);
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            let mut waiting = MoveProgress::default();
            target.poll_moves(&sending_live, &mut waiting).unwrap();
            assert!(waiting.retry);
            assert_eq!(waiting.finished, 0);
            assert_eq!(target.snapshot().ids, with_moved);
            assert!(source.poll_remote_history_completion().unwrap().is_none());

            sending_live.current = Some(0);
            sending_live.position = Some(45.0 + f64::from(cycle));
            target.capture(sending_live.clone(), true, true);
            target.flush().unwrap();
            let mut removed = MoveProgress::default();
            target.poll_moves(&sending_live, &mut removed).unwrap();
            assert!(removed.active_reconciled);
            assert_eq!(removed.finished, 1);
            assert_eq!(target.snapshot().ids, existing.ids);
            assert_eq!(target.snapshot().current, Some(0));
            assert_eq!(target.snapshot().position, sending_live.position);
            target.poll_playlist_copy_replays(Some(&target.snapshot().clone())).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: false })
            ));
            assert_eq!(source.collection_history_sequence(true), sequence);

            assert!(source.replay_item_move_at(&root, true, Some(&source.snapshot().clone())).unwrap());
            let mut target_live = target.snapshot().clone();
            target_live.position = Some(60.0 + f64::from(cycle));
            let target_revision = target.slots[target.active].stored.as_ref().unwrap().manifest.revision;
            target.capture(target_live.clone(), true, true);
            target.flush().unwrap();
            assert_eq!(target.slots[target.active].stored.as_ref().unwrap().manifest.revision, target_revision);
            let mut progress = MoveProgress::default();
            target.poll_moves(&target_live, &mut progress).unwrap();
            assert!(progress.active_reconciled);
            assert_eq!(target.snapshot().ids, with_moved);
            assert_eq!(target.snapshot().position, target_live.position);
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            let mut source_live = source.snapshot().clone();
            source_live.position = Some(75.0 + f64::from(cycle));
            source.capture(source_live.clone(), true, true);
            source.flush().unwrap();
            let mut progress = MoveProgress::default();
            source.poll_moves(&source_live, &mut progress).unwrap();
            assert!(progress.active_reconciled);
            assert_eq!(source.snapshot().ids, without_moved);
            assert_eq!(source.snapshot().current, Some(1));
            assert_eq!(source.snapshot().position, source_live.position);
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: true })
            ));
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert_eq!(source.active_playlist_id(), Some(source_id));
            assert_eq!(target.active_playlist_id(), Some(target_id));
        }
        // Playback cursor persistence resumes when the reservation ends.
        let final_snapshot = source.snapshot().clone();
        source.capture(final_snapshot.clone(), true, true);
        source.flush().unwrap();
        assert_eq!(source.slots[source.active].saved, final_snapshot);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_move_direct_active_workspace_preserves_playback() {
        let root = std::env::temp_dir().join(format!("mavplayer-direct-active-item-move-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut original = snapshot("left.mp4", 10.0);
        for name in ["moved.mp4", "right.mp4"] {
            let item = snapshot(name, 0.0);
            original.sources.extend(item.sources);
            original.ids.extend(item.ids);
        }
        original.current = Some(2);
        original.custom_titles.insert(1, "Moved title".into());
        let existing = snapshot("existing.mp4", 20.0);
        source.capture(original.clone(), true, true);
        target.capture(existing.clone(), true, true);
        source.flush().unwrap();
        target.flush().unwrap();
        let target_id = target.active_playlist_id().unwrap();
        source.queue_item_move_recorded(destination, target_id, &original, &[1]).unwrap();
        let sequence = source.collection_history_sequence(false);
        target.poll_moves(&existing, &mut MoveProgress::default()).unwrap();
        source.poll_moves(&original, &mut MoveProgress::default()).unwrap();
        let without_moved = vec![original.ids[0], original.ids[2]];
        let with_moved = vec![existing.ids[0], original.ids[1]];
        assert_eq!(source.snapshot().ids, without_moved);
        assert_eq!(target.snapshot().ids, with_moved);
        drop(target);

        for cycle in 0..2 {
            let mut live = source.snapshot().clone();
            live.current = Some(1);
            live.position = Some(30.0 + f64::from(cycle));
            let mut unsaved = live.clone();
            unsaved.custom_titles.insert(0, "Unsaved title".into());
            assert!(source.replay_item_move_at(&root, false, Some(&unsaved)).is_err());
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert!(!source.replay_item_move_at(&root, false, Some(&live)).unwrap());
            assert_eq!(source.snapshot().ids, original.ids);
            assert_eq!(source.snapshot().current, Some(2));
            assert_eq!(source.snapshot().position, live.position);
            assert_eq!(source.snapshot().custom_titles, original.custom_titles);
            assert_eq!(source.collection_history_sequence(true), sequence);
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, existing.ids);
            drop(target);

            let mut playing_moved = source.snapshot().clone();
            playing_moved.current = Some(1);
            assert!(source.replay_item_move_at(&root, true, Some(&playing_moved)).is_err());
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert_eq!(source.snapshot().ids, original.ids);
            let mut live = source.snapshot().clone();
            live.position = Some(45.0 + f64::from(cycle));
            assert!(!source.replay_item_move_at(&root, true, Some(&live)).unwrap());
            assert_eq!(source.snapshot().ids, without_moved);
            assert_eq!(source.snapshot().current, Some(1));
            assert_eq!(source.snapshot().position, live.position);
            assert_eq!(source.collection_history_sequence(false), sequence);
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, with_moved);
            drop(target);
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_move_reverse_owner_coordination() {
        use super::super::collections::transfer::{MoveRequest, MoveState};
        let root = std::env::temp_dir().join(format!("mavplayer-item-reverse-owner-{}", uuid::Uuid::new_v4()));
        let paths = CollectionPaths::new(&root);
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut original = snapshot("left.mp4", 0.0);
        for name in ["moved.mp4", "right.mp4"] {
            let item = snapshot(name, 0.0);
            original.sources.extend(item.sources);
            original.ids.extend(item.ids);
        }
        original.current = None;
        original.position = None;
        original.custom_titles.insert(1, "Moved title".into());
        let mut existing = snapshot("existing.mp4", 0.0);
        existing.current = None;
        existing.position = None;
        source.capture(original.clone(), true, true);
        target.capture(existing.clone(), true, true);
        source.flush().unwrap();
        target.flush().unwrap();
        let source_id = source.active_playlist_id().unwrap();
        let target_id = target.active_playlist_id().unwrap();
        source.create("Other".into());
        target.create("Other".into());
        source.flush().unwrap();
        target.flush().unwrap();
        assert!(source.switch(0));
        source.flush().unwrap();
        source.queue_item_move_recorded(destination, target_id, &original, &[1]).unwrap();
        let sequence = source.collection_history_sequence(false);
        let CollectionHistoryAction::RemoteItemMove { request, compensated: false } =
            &source.collection_history_undo.back().unwrap().action
        else {
            panic!("Expected recorded item move")
        };
        let mut previous: MoveRequest = serde_json::from_slice(request).unwrap();
        assert!(source.switch(1));
        source.flush().unwrap();
        let active = (source.active_playlist_id(), target.active_playlist_id());
        let mut progress = MoveProgress::default();
        target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        assert_eq!(previous.state(&paths).unwrap(), MoveState::Completed);
        let without_moved = vec![original.ids[0], original.ids[2]];
        let with_moved = vec![existing.ids[0], original.ids[1]];
        assert_eq!(source.playlist_browse_snapshot(source_id).unwrap().ids, without_moved);
        assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, with_moved);

        for _ in 0..2 {
            let ticket = source.begin_remote_history_replay(false).unwrap();
            let destination_manifest =
                source.slots[source.playlist_index(source_id).unwrap()].stored.as_ref().unwrap().manifest.clone();
            let inverse =
                target.plan_reverse_item_move(&previous, &destination_manifest, ticket.attempt, None).unwrap();
            target.stage_reverse_playlist_move(&inverse).unwrap();
            inverse.publish(&paths).unwrap();
            assert!(source.is_reserved_item_move(&inverse));
            let mut unrelated = inverse.clone();
            unrelated.id = uuid::Uuid::new_v4();
            assert!(!source.is_reserved_item_move(&unrelated));
            assert!(!source.confirm_reserved_item_move(&unrelated).unwrap());
            assert!(!source.confirm_reserved_item_move(&inverse).unwrap());
            let mut progress = MoveProgress::default();
            source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
            assert_eq!(progress.received, 1);
            assert_eq!(progress.history_changed_playlists, vec![source_id]);
            assert_eq!(source.playlist_browse_snapshot(source_id), Some(&original));
            assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, with_moved);
            assert_eq!(inverse.state(&paths).unwrap(), MoveState::Received);
            assert!(!source.confirm_reserved_item_move(&inverse).unwrap());
            assert_eq!(source.collection_history_sequence(false), sequence);
            target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
            assert_eq!(progress.finished, 1);
            assert_eq!(target.playlist_browse_snapshot(target_id), Some(&existing));
            assert!(source.confirm_reserved_item_move(&inverse).unwrap());
            assert!(!source.confirm_reserved_item_move(&inverse).unwrap());
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert!(!source.has_pending_remote_history());

            let ticket = source.begin_remote_history_replay(true).unwrap();
            let destination_manifest =
                target.slots[target.playlist_index(target_id).unwrap()].stored.as_ref().unwrap().manifest.clone();
            let forward = source.plan_reverse_item_move(&inverse, &destination_manifest, ticket.attempt, None).unwrap();
            source.stage_reverse_playlist_move(&forward).unwrap();
            forward.publish(&paths).unwrap();
            assert!(source.is_reserved_item_move(&forward));
            let mut progress = MoveProgress::default();
            target.poll_moves(&target.snapshot().clone(), &mut progress).unwrap();
            assert!(!source.confirm_reserved_item_move(&forward).unwrap());
            source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
            assert_eq!(source.playlist_browse_snapshot(source_id).unwrap().ids, without_moved);
            assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, with_moved);
            assert!(source.confirm_reserved_item_move(&forward).unwrap());
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert!(!source.has_pending_remote_history());
            assert_eq!((source.active_playlist_id(), target.active_playlist_id()), active);
            previous = forward;
        }

        // A stale destination proposal can still describe a valid inverse,
        // but must be rejected before importing anything into the live playlist.
        let ticket = source.begin_remote_history_replay(false).unwrap();
        let mut stale =
            source.slots[source.playlist_index(source_id).unwrap()].stored.as_ref().unwrap().manifest.clone();
        stale.revision += 1;
        let inverse = target.plan_reverse_item_move(&previous, &stale, ticket.attempt, None).unwrap();
        target.stage_reverse_playlist_move(&inverse).unwrap();
        inverse.publish(&paths).unwrap();
        assert!(source.is_reserved_item_move(&inverse));
        let mut progress = MoveProgress::default();
        source.poll_moves(&source.snapshot().clone(), &mut progress).unwrap();
        assert_eq!(progress.received, 0);
        assert!(!inverse.import_started(&paths).unwrap());
        assert_eq!(inverse.state(&paths).unwrap(), MoveState::Cancelled);
        assert!(source.confirm_reserved_item_move(&inverse).is_err());
        assert!(!source.has_pending_remote_history());
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(source.collection_history_sequence(true).is_none());
        assert_eq!(source.playlist_browse_snapshot(source_id).unwrap().ids, without_moved);
        assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, with_moved);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_move_compensation_reloads_both_workspaces() {
        use super::super::collections::transfer::MoveTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-item-move-compensation-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let mut original = snapshot("source.mp4", 0.0);
        original.current = None;
        original.position = None;
        original.custom_titles.insert(0, "Moved title".into());
        let existing = snapshot("existing.mp4", 0.0);
        source.capture(original.clone(), true, true);
        target.capture(existing.clone(), true, true);
        source.flush().unwrap();
        target.flush().unwrap();
        let source_id = source.active_playlist_id().unwrap();
        let target_id = target.active_playlist_id().unwrap();
        let request =
            source.queue_move_at(source.active, destination, MoveTarget::Playlist(target_id), &original, &[0]).unwrap();
        let mut progress = MoveProgress::default();
        target.poll_moves(&existing, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        assert!(source.undo_completed_item_move(&mut target, &request).is_err());
        source.poll_moves(&original, &mut progress).unwrap();
        assert_eq!(progress.finished, 1);
        source.create("Other".into());
        target.create("Other".into());
        source.flush().unwrap();
        target.flush().unwrap();
        let active = (source.active_playlist_id(), target.active_playlist_id());
        let (transaction, mut inverse) = source.undo_completed_item_move(&mut target, &request).unwrap();
        assert!(!transaction.is_nil());
        for _ in 0..3 {
            assert_eq!(source.playlist_browse_snapshot(source_id).unwrap().ids, original.ids);
            assert_eq!(source.playlist_browse_snapshot(source_id).unwrap().custom_titles, original.custom_titles);
            assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, existing.ids);
            let (_, next) = target.reverse_item_move_plan(&mut source, &inverse).unwrap();
            assert!(source.playlist_browse_snapshot(source_id).unwrap().ids.is_empty());
            assert_eq!(target.playlist_browse_snapshot(target_id).unwrap().ids, vec![existing.ids[0], original.ids[0]]);
            let (_, next) = source.reverse_item_move_plan(&mut target, &next).unwrap();
            inverse = next;
            assert_eq!((source.active_playlist_id(), target.active_playlist_id()), active);
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_copy_compensation_preserves_other_items() {
        let root = std::env::temp_dir().join(format!("mavplayer-item-compensation-{}", uuid::Uuid::new_v4()));
        let mut target = Library::open(&root).unwrap();
        let collection = target.collection_id().unwrap();
        let destination = target.active_playlist_id().unwrap();
        let original = snapshot("existing.mp4", 0.0);
        target.capture(original.clone(), true, true);
        target.flush().unwrap();
        let incoming = snapshot("incoming.mp4", 0.0);
        let (request, ids) = Library::queue_item_copy(&root, collection, destination, &incoming, &[0]).unwrap();
        assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
        let path = CollectionPaths::new(&root)
            .collection_dir(collection)
            .join("inbox")
            .join(format!("{request}.items-result"));
        let result: super::super::collections::inbox::ItemCopyResult =
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        target.create("Other".into());
        target.flush().unwrap();
        let active = target.active_playlist_id();
        let index = target.playlist_index(destination).unwrap();
        let copied = target.slots[index].saved.clone();
        let mut changed = copied.clone();
        changed.custom_titles.insert(1, "Changed".into());
        target.slots[index].draft = Some(changed);
        assert!(target.undo_remote_item_copy(&result).is_err());
        target.slots[index].draft = None;
        for _ in 0..3 {
            let attempt = uuid::Uuid::new_v4();
            let deletion = target.undo_remote_item_copy_with_id(&result, Some(attempt)).unwrap();
            assert_eq!(deletion, attempt);
            let trash = super::super::collections::trash::TrashStore::new(&CollectionPaths::new(&root), collection);
            let record = trash.read(attempt, super::super::collections::trash::TrashState::Committed).unwrap();
            assert_eq!(record.id, attempt);
            assert!(target.check_remote_item_copy_undo(&result, None).is_err());
            assert_eq!(target.slots[index].saved.ids, original.ids);
            assert_eq!(target.active_playlist_id(), active);
            assert_eq!(target.redo_remote_item_copy(&result, deletion).unwrap(), 1);
            assert!(target.slots[index].saved.same_contents(&copied));
            assert!(target.slots[index].saved.ids.contains(&ids[0]));
            assert!(target.check_remote_item_copy_redo(&result, deletion, None).is_err());
        }
        drop(target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_item_copy_recovers_redo_before_receipt() {
        use super::super::collections::inbox::read_item_copy_result;
        use super::super::collections::replay::{ReplayKind, ReplayOutcome, ReplayRequest, ReplayState};
        use super::super::collections::trash::{TrashState, TrashStore};
        // 0: no playlist save; 1: save completed; 2: trash cleanup completed.
        for stage in 0..3 {
            let root = std::env::temp_dir().join(format!("mavplayer-item-redo-recovery-{}", uuid::Uuid::new_v4()));
            let source = Library::open(&root).unwrap();
            let destination = Library::create_collection(&root, "Destination").unwrap();
            let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
            let playlist = target.active_playlist_id().unwrap();
            let original = snapshot("existing.mp4", 0.0);
            target.capture(original.clone(), true, true);
            target.flush().unwrap();
            target.create("Other".into());
            target.flush().unwrap();
            let (copy, ids) =
                Library::queue_item_copy(&root, destination, playlist, &snapshot("copy.mp4", 0.0), &[0]).unwrap();
            assert_eq!(target.poll_inbox(&mut Vec::new()).unwrap(), 1);
            let paths = CollectionPaths::new(&root);
            let result = read_item_copy_result(&paths, destination, playlist, copy).unwrap();
            let copied = target.slots[target.playlist_index(playlist).unwrap()].saved.clone();
            let deletion = target.undo_remote_item_copy_with_id(&result, Some(uuid::Uuid::new_v4())).unwrap();
            assert!(target.recover_item_copy_undo(&result, deletion).unwrap());
            assert!(!target.recover_item_copy_undo(&result, uuid::Uuid::new_v4()).unwrap());
            assert_eq!(target.slots[target.playlist_index(playlist).unwrap()].saved.ids, original.ids);
            // Simulate interruption after the playlist save but before the
            // Undo deletion record was promoted from prepared to committed.
            let directory = paths.collection_dir(destination).join("trash-v1");
            fs::rename(directory.join(format!("{deletion}.json")), directory.join(format!("{deletion}.pending")))
                .unwrap();
            sync_directory(&directory).unwrap();
            drop(target);
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert!(target.recover_item_copy_undo(&result, deletion).unwrap());
            let trash = TrashStore::new(&paths, destination);
            let request = ReplayRequest::new(
                uuid::Uuid::new_v4(),
                1,
                true,
                source.collection_id().unwrap(),
                destination,
                playlist,
                ReplayKind::ItemCopy,
                serde_json::to_vec(&(&result, Some(deletion))).unwrap(),
            )
            .unwrap();
            request.publish(&paths).unwrap();
            assert!(request.claim_execution(&paths).unwrap());
            assert!(trash.purge(deletion).is_err());
            let record = trash.read(deletion, TrashState::Committed).unwrap();
            let store = PlaylistStore::new(&paths, destination, playlist);
            let mut loaded = store.load().unwrap();
            let next = record.restore_selected_into(&loaded.manifest, &ids).unwrap();
            assert!(trash.prepare_selected_restore(&record, &loaded.manifest, &next, &ids).is_err());
            trash.prepare_selected_restore_for_replay(&record, &loaded.manifest, &next, &ids, Some(&request)).unwrap();
            if stage > 0 {
                loaded.manifest = next.clone();
                store.save(&mut loaded).unwrap();
                assert_eq!(loaded.manifest, next);
                assert!(!target.recover_item_copy_undo(&result, deletion).unwrap());
            }
            if stage == 2 {
                let directory = paths.collection_dir(destination).join("trash-v1");
                fs::remove_file(directory.join(format!("{deletion}.json"))).unwrap();
                sync_directory(&directory).unwrap();
            }
            assert!(request.destination_outcome(&paths).unwrap().is_none());
            drop(target);
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            let saved = &target.slots[target.playlist_index(playlist).unwrap()].saved;
            assert!(trash.pending_restores().unwrap().is_empty());
            if stage == 0 {
                assert_eq!(saved.ids, original.ids);
                assert_eq!(request.destination_state(&paths).unwrap(), ReplayState::RecoveryRequired);
                assert!(trash.read(deletion, TrashState::Committed).is_ok());
            } else {
                assert!(saved.same_contents(&copied));
                assert_eq!(saved.ids.iter().filter(|id| **id == ids[0]).count(), 1);
                assert!(trash.read(deletion, TrashState::Committed).is_err());
                assert!(request.outcome(&paths).unwrap().is_none());
                request.notify_source(&paths).unwrap();
                request.notify_source(&paths).unwrap();
                assert_eq!(
                    request.outcome(&paths).unwrap(),
                    Some(ReplayOutcome::Committed(serde_json::to_vec(&None::<uuid::Uuid>).unwrap()))
                );
            }
            drop(target);
            drop(source);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn remote_copy_compensation_preserves_identity() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-compensation-{}", uuid::Uuid::new_v4()));
        let source = Library::open(&root).unwrap();
        let target_id = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(target_id), false).unwrap();
        let active = target.active_playlist_id();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let id = result.manifest.id;
        let index = target.playlist_index(id).unwrap();
        let mut draft = target.slots[index].saved.clone();
        draft.custom_titles.insert(0, "Changed".into());
        target.slots[index].draft = Some(draft);
        assert!(target.undo_remote_copy(&result).is_err());
        target.slots[index].draft = None;
        for _ in 0..3 {
            let deletion = target.undo_remote_copy(&result).unwrap();
            assert!(target.playlist_index(id).is_none());
            assert_eq!(target.active_playlist_id(), active);
            assert_eq!(target.redo_remote_copy(&result, deletion).unwrap(), id);
            let slot = &target.slots[target.playlist_index(id).unwrap()];
            assert!(slot.saved.same_contents(&Snapshot::from_manifest(&result.manifest)));
            assert_eq!(target.active_playlist_id(), active);
        }
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_playlist_to_other_collection_preserves_source_and_allocates_new_ids() {
        let root = std::env::temp_dir().join(format!("mavplayer-copy-playlist-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let mut original = snapshot("source.mp4", 10.0);
        original.custom_titles.insert(0, "Custom title".into());
        original.thumbnail_selections.insert(0, ThumbnailSelection::frame(0, 15.0).unwrap());
        original.artwork = Some(sample_artwork());
        original.thumbnail_quality.resolution = Some(crate::engine::thumbnails::ThumbnailResolution::Ultra);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        source.change_autosave(original.clone(), false).unwrap();
        let original_id = source.slots[0].id;
        let target_id = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(target_id), false).unwrap();
        assert!(Library::open_selected(&root, Some(target_id), false).is_err());
        let result = target.copy_playlist_with_result(source.name(), true, original.clone()).unwrap();
        assert_eq!(result.destination, target_id);
        assert!(result.manifest.autosave);
        assert!(!source.autosave());
        assert_eq!(result.manifest.name, "Default playlist 2");
        assert_eq!(result.manifest.id, target.slots[1].id);
        assert_eq!(&result.manifest, &target.slots[1].stored.as_ref().unwrap().manifest);
        assert_eq!(target.active, 0);
        assert_eq!(source.snapshot(), &original);
        assert_ne!(target.slots[1].id, original_id);
        let copied_id = target.slots[1].id;
        drop(target);
        let mut restored = Library::open_selected(&root, Some(target_id), false).unwrap();
        assert_eq!(restored.active, 0);
        assert_eq!(restored.slots[1].id, copied_id);
        assert!(restored.switch(1));
        assert!(restored.autosave());
        let copied = restored.snapshot();
        assert_ne!(copied.ids, original.ids);
        assert_eq!(copied.sources, original.sources);
        assert_eq!(copied.custom_titles, original.custom_titles);
        assert_eq!(copied.thumbnail_selections, original.thumbnail_selections);
        assert_eq!(copied.artwork, original.artwork);
        assert_eq!(copied.thumbnail_quality, original.thumbnail_quality);
        assert_eq!(copied.current, original.current);
        assert_eq!(copied.position, original.position);
        drop(restored);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inactive_playlist_management_move_preserves_active_workspace() {
        for queued in [false, true] {
            let root = std::env::temp_dir().join(format!("mavplayer-inactive-move-{}", uuid::Uuid::new_v4()));
            let mut source = Library::open(&root).unwrap();
            let source_collection = source.collection_id().unwrap();
            source.create("Transfer".into());
            let original = snapshot("transfer.mp4", 12.5);
            source.capture(original.clone(), true, true);
            source.flush().unwrap();
            let id = source.active_playlist_id().unwrap();
            source.create("Playing".into());
            let playing = snapshot("playing.mp4", 25.0);
            source.capture(playing.clone(), true, true);
            source.flush().unwrap();
            let active = source.active_playlist_id();
            let destination = Library::create_collection(&root, "Destination").unwrap();
            let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
            let target_active = target.active_playlist_id();
            // Refuse to transfer an unsaved draft, without saving it implicitly.
            let mut draft = original.clone();
            draft.custom_titles.insert(0, "Unsaved".into());
            source.slots[1].draft = Some(draft.clone());
            assert!(source.move_inactive_playlist_with_result(id, &mut target).is_err());
            assert!(source.queue_inactive_playlist_move(id, destination).is_err());
            assert_eq!(source.playlist_browse_snapshot(id), Some(&draft));
            source.slots[1].draft = None;
            if queued {
                source.queue_inactive_playlist_move(id, destination).unwrap();
                assert!(source.queue_inactive_playlist_move(id, destination).is_err());
                let mut progress = MoveProgress::default();
                source.poll_moves(&playing, &mut progress).unwrap();
                assert_eq!(progress.finished, 0);
                assert_eq!(source.playlist_browse_snapshot(id), Some(&original));
                let live = target.snapshot().clone();
                let mut progress = MoveProgress::default();
                target.poll_moves(&live, &mut progress).unwrap();
                assert_eq!(progress.received, 1);
                let mut progress = MoveProgress::default();
                source.poll_moves(&playing, &mut progress).unwrap();
                assert_eq!(progress.finished, 1);
            } else {
                source.move_inactive_playlist_with_result(id, &mut target).unwrap();
            }
            assert_eq!(source.active_playlist_id(), active);
            assert_eq!(source.snapshot(), &playing);
            assert!(source.playlist_index(id).is_none());
            assert_eq!(target.active_playlist_id(), target_active);
            assert_eq!(target.playlist_browse_snapshot(id), Some(&original));
            let paths = CollectionPaths::new(&root);
            assert!(!paths.playlist_manifest(source_collection, id).exists());
            assert!(!paths.playlist_m3u8(source_collection, id).exists());
            drop(source);
            drop(target);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn move_playlist_between_collections_preserves_ids_and_can_move_back() {
        use crate::engine::thumbnails::{ThumbnailFrequency as F, ThumbnailPolicy, ThumbnailResolution as R};
        let global = ThumbnailPolicy { frequency: F::Standard, resolution: R::Low, ..ThumbnailPolicy::default() };
        let root = std::env::temp_dir().join(format!("mavplayer-move-playlist-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        source
            .set_collection_thumbnail_overrides(ThumbnailOverrides { frequency: Some(F::High), ..Default::default() })
            .unwrap();
        source.create("Transfer".into());
        let mut original = snapshot("transfer.mp4", 12.5);
        original.artwork = Some(sample_artwork());
        original.thumbnail_quality.resolution = Some(crate::engine::thumbnails::ThumbnailResolution::Ultra);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let source_policy = source
            .snapshot()
            .thumbnail_quality
            .resolve(source.collection_thumbnail_overrides().unwrap().resolve(global));
        assert_eq!(
            source_policy,
            ThumbnailPolicy { frequency: F::High, resolution: R::Ultra, ..ThumbnailPolicy::default() }
        );
        let playlist_id = source.slots[source.active].id;
        let target_id = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(target_id), false).unwrap();
        target
            .set_collection_thumbnail_overrides(ThumbnailOverrides {
                frequency: Some(F::Low),
                resolution: Some(R::High),
            })
            .unwrap();
        let receipt = source.move_playlist_with_result(&mut target, &original).unwrap();
        assert_eq!(receipt.source, source_id);
        assert_eq!(receipt.destination, target_id);
        assert_eq!(receipt.source_index, 1);
        assert_eq!(receipt.destination_index, 1);
        assert!(!receipt.transaction.is_nil());
        assert_eq!(receipt.before.id, playlist_id);
        assert_eq!(receipt.after.id, playlist_id);
        assert_eq!(receipt.after.name, "Transfer");
        assert_eq!(receipt.after.revision, receipt.before.revision + 1);
        assert_eq!(&receipt.after, &target.slots[1].stored.as_ref().unwrap().manifest);
        assert_eq!(source.slots.len(), 1);
        assert_eq!(target.active, 0);
        drop(source);
        drop(target);
        let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
        let mut target = Library::open_selected(&root, Some(target_id), false).unwrap();
        assert!(target.switch(1));
        assert_eq!(target.slots[1].id, playlist_id);
        assert_eq!(target.snapshot(), &original);
        let target_policy = target
            .snapshot()
            .thumbnail_quality
            .resolve(target.collection_thumbnail_overrides().unwrap().resolve(global));
        assert_eq!(
            target_policy,
            ThumbnailPolicy { frequency: F::Low, resolution: R::Ultra, ..ThumbnailPolicy::default() }
        );
        assert_eq!(target.move_playlist_with_result(&mut source, &original).unwrap().after.name, "Transfer");
        assert_eq!(source.slots[1].id, playlist_id);
        assert_eq!(source.slots[1].snapshot(), &original);
        let returned_policy = source.slots[1]
            .snapshot()
            .thumbnail_quality
            .resolve(source.collection_thumbnail_overrides().unwrap().resolve(global));
        assert_eq!(returned_policy, source_policy);
        drop(source);
        drop(target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reverse_playlist_move_restores_name_and_position() {
        let root = std::env::temp_dir().join(format!("mavplayer-reverse-move-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Transfer".into());
        let original = snapshot("transfer.mp4", 12.5);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.active_playlist_id().unwrap();
        source.create("Other".into());
        source.flush().unwrap();
        let source_active = source.active_playlist_id();
        let target_id = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(target_id), false).unwrap();
        target.create("Transfer".into());
        target.flush().unwrap();
        let target_active = target.active_playlist_id();
        let mut receipt = source.move_inactive_playlist_with_result(id, &mut target).unwrap();
        assert_eq!(receipt.after.name, "Transfer 2");
        for _ in 0..3 {
            let back = target.reverse_playlist_move(&mut source, &receipt).unwrap();
            assert_eq!(source.playlist_index(id), Some(1));
            assert_eq!(back.after.name, "Transfer");
            assert_eq!(source.playlist_browse_snapshot(id), Some(&original));
            assert_eq!(source.active_playlist_id(), source_active);
            assert_eq!(target.active_playlist_id(), target_active);
            receipt = source.reverse_playlist_move(&mut target, &back).unwrap();
            assert_eq!(receipt.after.name, "Transfer 2");
            assert_eq!(target.playlist_index(id), Some(2));
        }
        drop(source);
        drop(target);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_move_history_replays_direct_move() {
        let root = std::env::temp_dir().join(format!("mavplayer-remote-move-history-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Transfer".into());
        let original = snapshot("transfer.mp4", 12.5);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.active_playlist_id().unwrap();
        source.create("Other".into());
        source.flush().unwrap();
        let active = source.active_playlist_id();
        let remote = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(remote), false).unwrap();
        let previous = source.collection_history_sequence(false);
        source.move_inactive_playlist_recorded(id, &mut target).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert!(source.replay_direct_remote_move_at(&root, false).is_err());
        assert_eq!(source.collection_history_sequence(false), sequence);
        drop(target);
        for _ in 0..3 {
            source.replay_direct_remote_move_at(&root, false).unwrap();
            assert_eq!(source.playlist_index(id), Some(1));
            assert_eq!(source.playlist_browse_snapshot(id), Some(&original));
            assert_eq!(source.active_playlist_id(), active);
            assert_eq!(source.collection_history_sequence(false), previous);
            assert_eq!(source.collection_history_sequence(true), sequence);
            source.replay_direct_remote_move_at(&root, true).unwrap();
            assert!(source.playlist_index(id).is_none());
            assert_eq!(source.active_playlist_id(), active);
            assert_eq!(source.collection_history_sequence(false), sequence);
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_history_mixed_copy_move_restore_chronology() {
        use crate::playlist::collections::trash::QueuedRestoreTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-mixed-history-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Deleted".into());
        source.capture(snapshot("deleted.mp4", 0.), true, true);
        source.flush().unwrap();
        let deleted = source.active_playlist_id().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        source.create("Transfer".into());
        let original = snapshot("transfer.mp4", 12.5);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let moved = source.active_playlist_id().unwrap();
        source.create("Unrelated".into());
        source.flush().unwrap();
        let active = source.active_playlist_id();
        let baseline = source.collection_history_sequence(false);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let target_active = target.active_playlist_id();
        let result = target.copy_playlist_with_result("Copy", false, snapshot("copy.mp4", 0.)).unwrap();
        let copied = result.manifest.id;
        source.record_remote_copy(&result).unwrap();
        let copy_sequence = source.collection_history_sequence(false).unwrap();
        source.move_inactive_playlist_recorded(moved, &mut target).unwrap();
        let move_sequence = source.collection_history_sequence(false).unwrap();
        drop(target);
        assert!(matches!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Playlist { name: None }
                )
                .unwrap(),
            RestoreOutcome::Playlist
        ));
        let restore_sequence = source.collection_history_sequence(false).unwrap();
        assert!(copy_sequence < move_sequence && move_sequence < restore_sequence);
        for _ in 0..2 {
            source.replay_remote_restore_at(&root, false).unwrap();
            assert_eq!(source.collection_history_sequence(true), Some(restore_sequence));
            assert_eq!(source.collection_history_sequence(false), Some(move_sequence));
            assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
            source.replay_direct_remote_move_at(&root, false).unwrap();
            assert_eq!(source.collection_history_sequence(true), Some(move_sequence));
            assert_eq!(source.collection_history_sequence(false), Some(copy_sequence));
            assert_eq!(source.playlist_browse_snapshot(moved), Some(&original));
            source.replay_direct_remote_copy_at(&root, false).unwrap();
            assert_eq!(source.collection_history_sequence(false), baseline);
            assert_eq!(source.collection_history_sequence(true), Some(copy_sequence));
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            for id in [copied, moved, deleted] {
                assert!(target.playlist_index(id).is_none());
            }
            assert_eq!(target.active_playlist_id(), target_active);
            drop(target);
            source.replay_direct_remote_copy_at(&root, true).unwrap();
            assert_eq!(source.collection_history_sequence(true), Some(move_sequence));
            source.replay_direct_remote_move_at(&root, true).unwrap();
            assert_eq!(source.collection_history_sequence(true), Some(restore_sequence));
            source.replay_remote_restore_at(&root, true).unwrap();
            assert_eq!(source.collection_history_sequence(false), Some(restore_sequence));
            assert_eq!(source.collection_history_sequence(true), None);
            assert!(source.trash_records().unwrap().is_empty());
            assert!(source.playlist_index(moved).is_none());
            assert_eq!(source.active_playlist_id(), active);
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            for id in [copied, moved, deleted] {
                assert!(target.playlist_index(id).is_some());
            }
            assert_eq!(target.active_playlist_id(), target_active);
            assert_eq!(target.playlist_browse_snapshot(moved), Some(&original));
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_move_direct_active_idle_workspace() {
        let root = std::env::temp_dir().join(format!("mavplayer-direct-active-move-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let fallback = source.active_playlist_id();
        source.create("Transfer".into());
        let original = snapshot("transfer.mp4", 12.5);
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        let id = source.active_playlist_id().unwrap();
        assert!(source.switch(0));
        source.flush().unwrap();
        let remote = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(remote), false).unwrap();
        let remote_fallback = target.active_playlist_id();
        source.move_inactive_playlist_recorded(id, &mut target).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert!(target.switch(target.playlist_index(id).unwrap()));
        target.flush().unwrap();
        drop(target);
        for _ in 0..2 {
            // A closed collection's remembered active playlist is not playing.
            assert!(!source.replay_whole_move_at(&root, false).unwrap());
            assert_eq!(source.collection_history_sequence(true), sequence);
            let target = Library::open_selected(&root, Some(remote), false).unwrap();
            assert_eq!(target.active_playlist_id(), remote_fallback);
            assert!(target.playlist_index(id).is_none());
            drop(target);
            assert!(source.switch(source.playlist_index(id).unwrap()));
            source.flush().unwrap();
            let live = source.snapshot().clone();
            assert!(source.replay_whole_move_with_live(&root, true, Some(&live), false).is_err());
            let mut draft = live.clone();
            draft.custom_titles.insert(0, "Unsaved title".into());
            assert!(source.replay_whole_move_with_live(&root, true, Some(&draft), true).is_err());
            assert_eq!(source.active_playlist_id(), Some(id));
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert!(!source.replay_whole_move_with_live(&root, true, Some(&live), true).unwrap());
            assert_eq!(source.active_playlist_id(), fallback);
            assert!(source.playlist_index(id).is_none());
            assert_eq!(source.collection_history_sequence(false), sequence);
            let mut target = Library::open_selected(&root, Some(remote), false).unwrap();
            assert!(target.playlist_browse_snapshot(id).unwrap().same_contents(&original));
            assert!(target.switch(target.playlist_index(id).unwrap()));
            target.flush().unwrap();
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collection_roundtrip_preserves_ids_and_independent_drafts() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let first = snapshot("first.mp4", 12.5);
        lib.capture(first.clone(), true, true);
        lib.create("Second".into());
        let second = snapshot("first.mp4", 70.0);
        lib.capture(second.clone(), true, true);
        lib.set_autosave(false);
        let draft = snapshot("unsaved.mp4", 23.0);
        lib.capture(draft.clone(), true, false);
        assert!(lib.switch(0));
        assert_eq!(lib.snapshot(), &first);
        assert!(lib.switch(1));
        assert_eq!(lib.snapshot(), &draft);
        lib.flush().unwrap();
        assert!(Library::open(&root).is_err());
        drop(lib);
        let mut restored = Library::open(&root).unwrap();
        assert_eq!(restored.snapshot(), &second);
        assert!(restored.switch(0));
        assert_eq!(restored.snapshot(), &first);
        assert!(restored.duplicate("Copy".into(), first.clone()));
        assert_ne!(restored.snapshot().ids, first.ids);
        assert_eq!(restored.snapshot().sources, first.sources);
        restored.flush().unwrap();
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_occurrences_keep_their_ids_on_reorder() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let mut saved = snapshot("movie.mp4", 10.0);
        saved.sources.push(saved.sources[0].clone());
        saved.ids.push(PlaylistItemId::new());
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        saved.custom_titles.insert(0, "First".into());
        saved.custom_titles.insert(1, "Second".into());
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        saved.ids.swap(0, 1);
        saved.custom_titles.insert(0, "Second".into());
        saved.custom_titles.insert(1, "First".into());
        saved.current = Some(1);
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        drop(lib);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.snapshot(), &saved);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_history_expiry_reports_only_removed_records() {
        use crate::playlist::collections::trash::{TrashContent, TrashRecord, TrashStore};
        let root = std::env::temp_dir().join(format!("mavplayer-history-expiry-{}", uuid::Uuid::new_v4()));
        let lib = Library::open(&root).unwrap();
        let collection = lib.collection_id().unwrap();
        let paths = CollectionPaths::new(&root);
        let store = TrashStore::new(&paths, collection);
        let mut original = crate::playlist::collections::PlaylistManifest::new("Expired".into());
        original.entries.push(crate::playlist::collections::PlaylistEntry::new(MediaSource::File(root.join("a.mp4"))));
        let content = TrashContent::Items { removed: vec![original.entries[0].id], before: original };
        let mut old = TrashRecord::new(collection, content.clone()).unwrap();
        old.deleted_at_unix_secs = 1;
        let fresh = TrashRecord::new(collection, content).unwrap();
        for record in [&old, &fresh] {
            store.prepare(record).unwrap();
            store.commit(record.id).unwrap();
        }
        let mut removed = Vec::new();
        lib.trash_expire(0, &mut removed).unwrap();
        assert!(removed.is_empty());
        lib.trash_expire(90, &mut removed).unwrap();
        assert_eq!(removed, vec![old.id]);
        assert_eq!(lib.trash_records().unwrap(), vec![fresh]);
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_autosaved_item_deletion_survives_reopen() {
        use crate::playlist::collections::trash::{TrashState, TrashStore};
        let root = std::env::temp_dir().join(format!("mavplayer-trash-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(true);
        let before = snapshot("first.mp4", 10.0);
        let id = before.ids[0];
        lib.capture(before.clone(), true, true);
        lib.flush().unwrap();
        let collection = lib.collection_id().unwrap();
        assert!(lib.trash_delete_items(before, &[id]).unwrap());
        assert!(lib.snapshot().ids.is_empty());
        drop(lib);
        let restored = Library::open(&root).unwrap();
        assert!(restored.snapshot().ids.is_empty());
        let records = TrashStore::new(&CollectionPaths::new(&root), collection).list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, TrashState::Committed);
        assert_eq!(records[0].1.playlist().entries[0].id, id);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_cross_collection_restore_preserves_identity_and_refuses_open_target() {
        let root = std::env::temp_dir().join(format!("mavplayer-cross-restore-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.set_autosave(true);
        let mut before = snapshot("first.mp4", 10.0);
        before.custom_titles.insert(0, "My title".into());
        let item = before.ids[0];
        source.capture(before.clone(), true, true);
        source.flush().unwrap();
        assert!(source.trash_delete_items(before, &[item]).unwrap());
        let deletion = source.trash_records().unwrap()[0].id;
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.slots[0].id;
        assert!(source.trash_restore_items_with_result(&root, deletion, None, destination, playlist).is_err());
        assert_eq!(source.trash_records().unwrap().len(), 1);
        drop(target);
        // An invalid destination is a real error, not a reason to queue.
        assert!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    deletion,
                    destination,
                    crate::playlist::collections::trash::QueuedRestoreTarget::Items {
                        playlist: PlaylistId::new(),
                        selected: vec![item]
                    }
                )
                .is_err()
        );
        assert!(source.restore_request_summary().unwrap().is_empty());
        assert_eq!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    deletion,
                    destination,
                    crate::playlist::collections::trash::QueuedRestoreTarget::Items { playlist, selected: vec![item] }
                )
                .unwrap(),
            RestoreOutcome::Items(1)
        );
        assert!(source.trash_records().unwrap().is_empty());
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.snapshot().ids, vec![item]);
        assert_eq!(target.snapshot().custom_titles.get(&0).map(String::as_str), Some("My title"));
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_remote_restore_undo_source_preparation() {
        use crate::playlist::collections::trash::TrashContent;
        let root = std::env::temp_dir().join(format!("mavplayer-remote-restore-source-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.set_autosave(true);
        let mut before = snapshot("first.mp4", 10.0);
        for name in ["second.mp4", "third.mp4"] {
            before.sources.push(MediaSource::File(root.join(name)));
            before.ids.push(PlaylistItemId::new());
        }
        let ids = before.ids.clone();
        source.capture(before.clone(), true, true);
        source.flush().unwrap();
        assert!(source.trash_delete_items(before, &ids).unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        drop(target);
        let result = source
            .trash_restore_items_with_result(&root, record.id, Some(&[ids[2], ids[0]]), destination, playlist)
            .unwrap();
        assert_eq!(result.original, record);
        assert_eq!(result.destination, destination);
        assert_eq!(result.destination_index, 0);
        assert_eq!(result.selected, vec![ids[0], ids[2]]);
        assert!(result.before.as_ref().unwrap().entries.is_empty());
        assert_eq!(result.after.entries.iter().map(|entry| entry.id).collect::<Vec<_>>(), result.selected);
        let remaining = source.trash_records().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, record.id);
        let TrashContent::Items { removed, .. } = &remaining[0].content else { panic!("Expected item deletion") };
        assert_eq!(removed, &vec![ids[1]]);
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.snapshot().ids, vec![ids[0], ids[2]]);
        assert_eq!(target.slots[0].stored.as_ref().unwrap().manifest, result.after);
        target.create("Unrelated".into());
        let unrelated = snapshot("unrelated.mp4", 0.0);
        target.capture(unrelated.clone(), true, true);
        target.flush().unwrap();
        let active = target.active_playlist_id();
        let trash = crate::playlist::collections::trash::TrashStore::new(
            &CollectionPaths::new(&root),
            source.collection_id().unwrap(),
        );
        trash.check_cross_restore_reinstatement(&result.original, &result.selected).unwrap();
        assert!(trash.check_cross_restore_reinstatement(&result.original, &[ids[1]]).is_err());
        let planned = result.plan_destination_removal(&result.after).unwrap().unwrap();
        assert!(planned.entries.is_empty());
        let mut changed = result.after.clone();
        changed.entries.pop();
        assert!(result.plan_destination_removal(&changed).is_err());
        use crate::playlist::collections::replay::{ReplayKind, ReplayRequest};
        let paths = CollectionPaths::new(&root);
        let request = ReplayRequest::new(
            uuid::Uuid::new_v4(),
            1,
            false,
            source.collection_id().unwrap(),
            destination,
            playlist,
            ReplayKind::Restore,
            serde_json::to_vec(&result).unwrap(),
        )
        .unwrap();
        request.publish(&paths).unwrap();
        assert!(trash.purge(record.id).is_err());
        assert!(trash.reinstate_remote_restore_source(&request).is_err());
        assert_eq!(source.trash_records().unwrap(), remaining);
        assert!(!target.dispatch_restore_undo_replay(&request, None).unwrap());
        assert!(request.execution_started(&paths).unwrap());
        let plan = request.restore_destination_plan(&paths).unwrap().unwrap();
        assert!(!target.dispatch_restore_undo_replay(&request, None).unwrap());
        assert!(plan.finish_destination(&paths, &request).is_err());
        assert_eq!(target.playlist_browse_snapshot(playlist).unwrap().ids, vec![ids[0], ids[2]]);
        // Simulate interruption after the source intent, before writing the record.
        request.mark_restore_source_started(&paths).unwrap();
        assert!(!request.restore_source_ready(&paths).unwrap());
        trash.reinstate_remote_restore_source(&request).unwrap();
        assert!(request.restore_source_ready(&paths).unwrap());
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        // Simulate a lost ready marker after the record became durable.
        fs::remove_file(
            paths
                .collection_dir(request.source)
                .join("outbox")
                .join(format!("{}.history-restore-ready", request.attempt)),
        )
        .unwrap();
        assert!(!request.restore_source_ready(&paths).unwrap());
        trash.reinstate_remote_restore_source(&request).unwrap();
        assert!(request.restore_source_ready(&paths).unwrap());
        assert!(trash.purge(record.id).is_err());
        assert!(!trash.expired_ids(u64::MAX, 1).unwrap().contains(&record.id));
        assert_eq!(target.playlist_browse_snapshot(playlist).unwrap().ids, vec![ids[0], ids[2]]);
        assert!(request.destination_outcome(&paths).unwrap().is_none());
        // Simulate a process exit after the destination pair was saved but
        // before any history result was published. Reopening must not remove
        // the restored entries a second time or advance the revision again.
        let committed = plan.finish_destination(&paths, &request).unwrap().unwrap().manifest;
        assert_eq!(committed, planned);
        assert!(request.destination_outcome(&paths).unwrap().is_none());
        drop(target);
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(target.dispatch_restore_undo_replay(&request, None).unwrap());
        assert_eq!(target.active_playlist_id(), active);
        assert_eq!(target.snapshot(), &unrelated);
        assert!(target.playlist_browse_snapshot(playlist).unwrap().ids.is_empty());
        assert_eq!(target.slots[0].stored.as_ref().unwrap().manifest, committed);
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        assert_eq!(
            request.outcome(&paths).unwrap(),
            Some(super::super::collections::replay::ReplayOutcome::Committed(serde_json::to_vec(&()).unwrap()))
        );
        assert!(!target.dispatch_restore_undo_replay(&request, None).unwrap());
        assert_eq!(target.slots[0].stored.as_ref().unwrap().manifest, committed);
        let redo = source.prepare_remote_restore_redo(&root, &result, uuid::Uuid::new_v4()).unwrap();
        assert!(source.remote_restore_redo_result(&result, &redo).unwrap().is_none());
        let live = target.snapshot().clone();
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        assert!(source.remote_restore_redo_result(&result, &redo).unwrap().is_none());
        target.poll_restore_confirmations(&mut progress).unwrap();
        source.poll_restore_confirmations(&mut progress).unwrap();
        let next = source.remote_restore_redo_result(&result, &redo).unwrap().unwrap();
        assert_eq!(next.selected, result.selected);
        assert_eq!(next.before.unwrap(), committed);
        assert_eq!(target.playlist_browse_snapshot(playlist).unwrap().ids, vec![ids[0], ids[2]]);
        assert_eq!(target.snapshot(), &unrelated);
        let remaining = source.trash_records().unwrap();
        assert_eq!(remaining.len(), 1);
        let TrashContent::Items { removed, .. } = &remaining[0].content else { panic!("Expected item deletion") };
        assert_eq!(removed, &vec![ids[1]]);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_remote_restore_undo_whole_playlist_recovers() {
        use crate::playlist::collections::{
            replay::{ReplayKind, ReplayOutcome, ReplayRequest},
            trash::TrashStore,
        };
        for interrupted in [false, true] {
            let root = std::env::temp_dir().join(format!("mavplayer-remote-restore-whole-{}", uuid::Uuid::new_v4()));
            let mut source = Library::open(&root).unwrap();
            source.create("Deleted".into());
            let mut saved = snapshot("film.mp4", 12.0);
            saved.artwork = Some(sample_artwork());
            source.capture(saved, true, true);
            source.flush().unwrap();
            let deleted = source.active_playlist_id().unwrap();
            assert!(source.delete_active().unwrap());
            let record = source.trash_records().unwrap().remove(0);
            let destination = Library::create_collection(&root, "Destination").unwrap();
            let result =
                source.trash_restore_playlist_with_result(&root, record.id, destination, Some("Restored")).unwrap();
            let paths = CollectionPaths::new(&root);
            let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
            let active = target.active_playlist_id();
            if interrupted {
                assert!(target.switch(target.playlist_index(deleted).unwrap()));
                target.flush().unwrap();
            }
            let request = ReplayRequest::new(
                uuid::Uuid::new_v4(),
                1,
                false,
                source.collection_id().unwrap(),
                destination,
                deleted,
                ReplayKind::Restore,
                serde_json::to_vec(&result).unwrap(),
            )
            .unwrap();
            request.publish(&paths).unwrap();
            let live = target.snapshot().clone();
            assert!(!target.dispatch_restore_undo_replay_with_playback(&request, Some(&live), true).unwrap());
            assert!(request.execution_started(&paths).unwrap());
            assert!(target.playlist_index(deleted).is_some());
            assert!(source.trash_records().unwrap().is_empty());
            let trash = TrashStore::new(&paths, request.source);
            trash.reinstate_remote_restore_source(&request).unwrap();
            assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
            assert!(request.restore_source_ready(&paths).unwrap());
            assert!(trash.purge(record.id).is_err());
            if interrupted {
                // Simulate loss of the process after the membership write
                // and removal of only one member of the JSON/M3U8 pair.
                let plan = request.restore_destination_plan(&paths).unwrap().unwrap();
                let (_, after) = plan.membership().unwrap();
                assert_eq!(after.active_playlist, active);
                write_atomic(&paths.collection_manifest(destination), &serde_json::to_vec_pretty(after).unwrap())
                    .unwrap();
                fs::remove_file(paths.playlist_manifest(destination, deleted)).unwrap();
                assert!(paths.playlist_m3u8(destination, deleted).exists());
                assert!(request.destination_outcome(&paths).unwrap().is_none());
                drop(target);
                target = Library::open_selected(&root, Some(destination), false).unwrap();
            }
            assert!(target.dispatch_restore_undo_replay(&request, None).unwrap());
            assert_eq!(target.active_playlist_id(), active);
            assert!(target.playlist_index(deleted).is_none());
            assert!(!paths.playlist_manifest(destination, deleted).exists());
            assert!(!paths.playlist_m3u8(destination, deleted).exists());
            assert!(paths.playlist_manifest(request.source, deleted).exists());
            assert!(paths.playlist_m3u8(request.source, deleted).exists());
            assert_eq!(source.trash_records().unwrap(), vec![record]);
            assert_eq!(
                request.outcome(&paths).unwrap(),
                Some(ReplayOutcome::Committed(serde_json::to_vec(&()).unwrap()))
            );
            assert!(!target.dispatch_restore_undo_replay(&request, None).unwrap());
            let redo = source.prepare_remote_restore_redo(&root, &result, uuid::Uuid::new_v4()).unwrap();
            assert_eq!(source.prepare_remote_restore_redo(&root, &result, redo.operation).unwrap(), redo);
            assert!(source.remote_restore_redo_result(&result, &redo).unwrap().is_none());
            let live = target.snapshot().clone();
            let mut progress = RestoreProgress::default();
            target.poll_queued_restores(&live, &mut progress).unwrap();
            assert_eq!(progress.received, 1);
            assert!(source.remote_restore_redo_result(&result, &redo).unwrap().is_none());
            target.poll_restore_confirmations(&mut progress).unwrap();
            source.poll_restore_confirmations(&mut progress).unwrap();
            let next = source.remote_restore_redo_result(&result, &redo).unwrap().unwrap();
            assert_eq!(next.original, result.original);
            assert_eq!(next.after, result.after);
            assert!(source.trash_records().unwrap().is_empty());
            assert_eq!(target.active_playlist_id(), active);
            assert_eq!(target.playlist_index(deleted), Some(next.destination_index));
            drop(target);
            drop(source);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn trash_cross_collection_restore_selected_subset_preserves_order() {
        use crate::playlist::collections::trash::TrashContent;
        let root = std::env::temp_dir().join(format!("mavplayer-cross-selected-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.set_autosave(true);
        let mut before = snapshot("first.mp4", 10.0);
        for name in ["second.mp4", "third.mp4"] {
            before.sources.push(MediaSource::File(root.join(name)));
            before.ids.push(PlaylistItemId::new());
        }
        let ids = before.ids.clone();
        source.capture(before.clone(), true, true);
        source.flush().unwrap();
        assert!(source.trash_delete_items(before, &ids).unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        drop(target);
        let result = source
            .trash_restore_items_with_result(&root, record.id, Some(&[ids[2], ids[0]]), destination, playlist)
            .unwrap();
        assert_eq!(result.original, record);
        assert_eq!(result.destination, destination);
        assert_eq!(result.destination_index, 0);
        assert_eq!(result.selected, vec![ids[0], ids[2]]);
        assert!(result.before.as_ref().unwrap().entries.is_empty());
        assert_eq!(result.after.entries.iter().map(|entry| entry.id).collect::<Vec<_>>(), result.selected);
        let remaining = source.trash_records().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, record.id);
        let TrashContent::Items { removed, .. } = &remaining[0].content else { panic!("Expected item deletion") };
        assert_eq!(removed, &vec![ids[1]]);
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.snapshot().ids, vec![ids[0], ids[2]]);
        assert_eq!(target.slots[0].stored.as_ref().unwrap().manifest, result.after);
        let trash = crate::playlist::collections::trash::TrashStore::new(
            &CollectionPaths::new(&root),
            source.collection_id().unwrap(),
        );
        trash.check_cross_restore_reinstatement(&result.original, &result.selected).unwrap();
        assert!(trash.check_cross_restore_reinstatement(&result.original, &[ids[1]]).is_err());
        let planned = result.plan_destination_removal(&result.after).unwrap().unwrap();
        assert!(planned.entries.is_empty());
        let mut changed = result.after.clone();
        changed.entries.pop();
        assert!(result.plan_destination_removal(&changed).is_err());
        crate::playlist::collections::trash::compensate_item_restore(
            &CollectionPaths::new(&root),
            &result.original,
            &result.selected,
            destination,
            &result.after,
            &planned,
        )
        .unwrap();
        assert_eq!(source.trash_records().unwrap(), vec![record]);
        drop(target);
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(target.snapshot().ids.is_empty());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_restore_items_preserves_identity_and_consumes_record() {
        use crate::playlist::collections::trash::TrashStore;
        let root = std::env::temp_dir().join(format!("mavplayer-restore-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(true);
        let mut before = snapshot("first.mp4", 10.0);
        before.custom_titles.insert(0, "My title".into());
        let id = before.ids[0];
        lib.capture(before.clone(), true, true);
        lib.flush().unwrap();
        let collection = lib.collection_id().unwrap();
        assert!(lib.trash_delete_items(before, &[id]).unwrap());
        let trash = TrashStore::new(&CollectionPaths::new(&root), collection);
        let deletion = trash.list().unwrap()[0].1.id;
        assert_eq!(lib.trash_restore_items(deletion).unwrap(), 1);
        assert_eq!(lib.snapshot().ids, vec![id]);
        assert_eq!(lib.snapshot().custom_titles.get(&0).map(String::as_str), Some("My title"));
        assert!(trash.list().unwrap().is_empty());
        assert!(lib.trash_restore_items(deletion).is_err());
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.snapshot().ids, vec![id]);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_inactive_restore_history_preserves_partial_record_and_active_draft() {
        check_inactive_restore_history(true);
        check_inactive_restore_history(false);
    }

    fn check_inactive_restore_history(autosave: bool) {
        use crate::playlist::collections::trash::RestoreOrigin;
        let root = std::env::temp_dir().join(format!("mavplayer-inactive-restore-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(true);
        let source = lib.active_playlist_id().unwrap();
        let mut original = snapshot("first.mp4", 10.0);
        let first = original.ids[0];
        let second = PlaylistItemId::new();
        original.ids.push(second);
        original.sources.push(MediaSource::File(root.join("second.mp4")));
        original.custom_titles.insert(0, "Restored title".into());
        lib.capture(original.clone(), true, true);
        lib.flush().unwrap();
        let deletion = lib.trash_delete_items_tracked(original, &[first, second]).unwrap().unwrap();
        lib.copy_playlist("Destination", autosave, snapshot("existing.mp4", 4.0)).unwrap();
        let destination = lib.slots[1].id;
        let existing = lib.slots[1].saved.ids[0];
        lib.set_autosave(false);
        lib.flush().unwrap();
        let draft = snapshot("unsaved.mp4", 7.0);
        lib.capture(draft.clone(), false, false);
        if !autosave {
            let mut working = lib.slots[1].snapshot().clone();
            working.ids.push(PlaylistItemId::new());
            working.sources.push(MediaSource::File(root.join("draft-only.mp4")));
            lib.slots[1].draft = Some(working);
        }
        assert_eq!(lib.trash_restore_selected_items(deletion, Some(&[first]), Some(destination)).unwrap(), 1);
        let mut history = crate::playlist::InactiveRestoreHistory {
            destination,
            origin: RestoreOrigin { playlist: source, deletion },
            ids: vec![first],
            after: vec![existing, first],
            deletion: None,
        };
        if !autosave {
            let clean = lib.slots[1].snapshot().clone();
            let mut dirty = clean.clone();
            dirty.custom_titles.insert(1, "Conflicting restored title".into());
            lib.slots[1].draft = Some(dirty.clone());
            assert!(lib.replay_inactive_restore(&history, false).is_err());
            assert_eq!(lib.slots[1].snapshot(), &dirty);
            assert_eq!(lib.slots[1].saved.ids, vec![existing, first]);
            assert_eq!(lib.snapshot(), &draft);
            let mut unrelated = clean;
            unrelated.custom_titles.insert(0, "Unsaved title".into());
            lib.slots[1].draft = Some(unrelated);
        }
        for _ in 0..2 {
            history.deletion = lib.replay_inactive_restore(&history, false).unwrap();
            assert!(history.deletion.is_some());
            assert_eq!(lib.slots[1].saved.ids, vec![existing]);
            assert_eq!(lib.snapshot(), &draft);
            let records = lib.trash_records().unwrap();
            let compensation = records.iter().find(|r| Some(r.id) == history.deletion).unwrap();
            assert_eq!(compensation.restore_origin, Some(history.origin));
            assert_eq!(compensation.playlist().id, destination);
            assert_eq!(records.len(), 2);
            assert!(lib.replay_inactive_restore(&history, false).is_err());
            assert_eq!(lib.replay_inactive_restore(&history, true).unwrap(), None);
            history.deletion = None;
            assert_eq!(lib.slots[1].saved.ids, vec![existing, first]);
            assert_eq!(lib.slots[1].saved.custom_titles.get(&1).map(String::as_str), Some("Restored title"));
            if !autosave {
                let working = lib.slots[1].snapshot();
                assert_eq!(working.ids.len(), 3);
                assert_eq!(working.ids[..2], [existing, first]);
                assert_eq!(working.custom_titles.get(&0).map(String::as_str), Some("Unsaved title"));
                assert!(!lib.slots[1].saved.custom_titles.contains_key(&0));
            }
            assert_eq!(lib.snapshot(), &draft);
        }
        let records = lib.trash_records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, deletion);
        let crate::playlist::collections::trash::TrashContent::Items { removed, .. } = &records[0].content else {
            panic!("Expected remaining item deletion");
        };
        assert_eq!(removed, &vec![second]);
        history.deletion = lib.replay_inactive_restore(&history, false).unwrap();
        lib.trash_purge(history.deletion.unwrap()).unwrap();
        assert!(lib.replay_inactive_restore(&history, true).is_err());
        assert_eq!(lib.slots[1].saved.ids, vec![existing]);
        assert_eq!(lib.slots[1].autosave, autosave);
        assert_eq!(lib.active_playlist_id(), Some(source));
        assert_eq!(lib.snapshot(), &draft);
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.playlist_browse_snapshot(destination).unwrap().ids, vec![existing]);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_structural_draft_restore_preserves_saved_and_working_order() {
        use crate::playlist::collections::trash::RestoreOrigin;
        let root = std::env::temp_dir().join(format!("mavplayer-structural-restore-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(true);
        let destination = lib.active_playlist_id().unwrap();
        let mut original = snapshot("a.mp4", 10.0);
        for name in ["b.mp4", "c.mp4", "d.mp4"] {
            original.sources.push(MediaSource::File(root.join(name)));
            original.ids.push(PlaylistItemId::new());
        }
        let (a, b, c, d) = (original.ids[0], original.ids[1], original.ids[2], original.ids[3]);
        lib.capture(original.clone(), true, true);
        lib.flush().unwrap();
        let deletion = lib.trash_delete_items_tracked(original, &[b]).unwrap().unwrap();
        lib.set_autosave(false);
        lib.flush().unwrap();
        let saved = lib.snapshot().clone();
        assert_eq!(lib.trash_delete_items_tracked(saved.clone(), &[c]).unwrap(), None);
        let mut draft = Snapshot { artwork: saved.artwork.clone(), ..Snapshot::default() };
        draft.append_entries(&[saved.entry_at(2), saved.entry_at(0)]);
        let extra = PlaylistItemId::new();
        draft.ids.push(extra);
        draft.sources.push(MediaSource::File(root.join("extra.mp4")));
        draft.custom_titles.insert(0, "Unsaved D".into());
        draft.current = Some(2);
        draft.position = Some(17.0);
        lib.capture(draft.clone(), true, false);
        assert_eq!(lib.trash_restore_items(deletion).unwrap(), 1);
        assert_eq!(lib.playlist_saved_order(destination), Some(&[a, b, c, d][..]));
        assert_eq!(lib.snapshot().ids, vec![d, a, b, extra]);
        assert_eq!(lib.snapshot().current, Some(3));
        assert_eq!(lib.snapshot().position, Some(17.0));
        assert_eq!(lib.slots[lib.active].draft_deleted, vec![c]);
        let mut history = crate::playlist::InactiveRestoreHistory {
            destination,
            origin: RestoreOrigin { playlist: destination, deletion },
            ids: vec![b],
            after: lib.playlist_saved_order(destination).unwrap().to_vec(),
            deletion: None,
        };
        for _ in 0..2 {
            let working = lib.snapshot().clone();
            history.deletion = lib.replay_active_restore(working, &history, false).unwrap();
            assert!(history.deletion.is_some());
            assert_eq!(lib.snapshot(), &draft);
            assert_eq!(lib.playlist_saved_order(destination), Some(&[a, c, d][..]));
            assert_eq!(lib.slots[lib.active].draft_deleted, vec![c]);
            let working = lib.snapshot().clone();
            assert_eq!(lib.replay_active_restore(working, &history, true).unwrap(), None);
            history.deletion = None;
            assert_eq!(lib.snapshot().ids, vec![d, a, b, extra]);
            assert_eq!(lib.snapshot().custom_titles.get(&0).map(String::as_str), Some("Unsaved D"));
            assert_eq!(lib.snapshot().current, Some(3));
            assert_eq!(lib.playlist_saved_order(destination), Some(&[a, b, c, d][..]));
            assert_eq!(lib.slots[lib.active].draft_deleted, vec![c]);
            assert!(lib.trash_records().unwrap().is_empty());
        }
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.snapshot().ids, vec![a, b, c, d]);
        assert!(reopened.snapshot().custom_titles.is_empty());
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_manual_restore_history_is_durable_without_saving_draft() {
        use crate::playlist::collections::trash::RestoreOrigin;
        let root = std::env::temp_dir().join(format!("mavplayer-manual-restore-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(true);
        let destination = lib.active_playlist_id().unwrap();
        let mut original = snapshot("restored.mp4", 10.0);
        let id = original.ids[0];
        let survivor = PlaylistItemId::new();
        original.ids.push(survivor);
        original.sources.push(MediaSource::File(root.join("survivor.mp4")));
        original.custom_titles.insert(0, "Restored title".into());
        original.current = Some(1);
        lib.capture(original.clone(), true, true);
        lib.flush().unwrap();
        let deletion = lib.trash_delete_items_tracked(original, &[id]).unwrap().unwrap();
        lib.set_autosave(false);
        lib.flush().unwrap();
        let mut initial_draft = lib.snapshot().clone();
        initial_draft.custom_titles.insert(0, "Unsaved survivor".into());
        lib.capture(initial_draft, true, false);
        assert_eq!(lib.trash_restore_items(deletion).unwrap(), 1);
        assert_eq!(lib.snapshot().custom_titles.get(&1).map(String::as_str), Some("Unsaved survivor"));
        assert!(!lib.slots[lib.active].saved.custom_titles.contains_key(&1));
        let mut history = crate::playlist::InactiveRestoreHistory {
            destination,
            origin: RestoreOrigin { playlist: destination, deletion },
            ids: vec![id],
            after: vec![id, survivor],
            deletion: None,
        };
        let mut live = lib.snapshot().clone();
        live.current = Some(1);
        live.position = Some(23.0);
        let mut dirty = live.clone();
        dirty.custom_titles.insert(0, "Conflicting restored title".into());
        assert!(lib.replay_active_restore(dirty.clone(), &history, false).is_err());
        assert_eq!(lib.snapshot(), &dirty);
        assert_eq!(lib.slots[lib.active].saved.ids, vec![id, survivor]);
        assert!(lib.trash_records().unwrap().is_empty());
        live.custom_titles.insert(1, "Unsaved survivor".into());
        for _ in 0..2 {
            history.deletion = lib.replay_active_restore(live.clone(), &history, false).unwrap();
            assert!(history.deletion.is_some());
            assert_eq!(lib.snapshot().ids, vec![survivor]);
            assert_eq!(lib.snapshot().current, Some(0));
            assert_eq!(lib.snapshot().position, Some(23.0));
            assert_eq!(lib.slots[lib.active].saved.ids, vec![survivor]);
            assert!(lib.slots[lib.active].draft_deleted.is_empty());
            let records = lib.trash_records().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].restore_origin, Some(history.origin));
            let working = lib.snapshot().clone();
            assert_eq!(working.custom_titles.get(&0).map(String::as_str), Some("Unsaved survivor"));
            assert!(!lib.slots[lib.active].saved.custom_titles.contains_key(&0));
            assert_eq!(lib.replay_active_restore(working, &history, true).unwrap(), None);
            history.deletion = None;
            assert_eq!(lib.snapshot().ids, vec![id, survivor]);
            assert_eq!(lib.snapshot().current, Some(1));
            assert_eq!(lib.snapshot().position, Some(23.0));
            assert_eq!(lib.snapshot().custom_titles.get(&0).map(String::as_str), Some("Restored title"));
            assert_eq!(lib.snapshot().custom_titles.get(&1).map(String::as_str), Some("Unsaved survivor"));
            assert!(!lib.slots[lib.active].saved.custom_titles.contains_key(&1));
            assert!(lib.trash_records().unwrap().is_empty());
            live = lib.snapshot().clone();
        }
        assert!(!lib.autosave());
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert!(!reopened.autosave());
        assert_eq!(reopened.snapshot().ids, vec![id, survivor]);
        assert_eq!(reopened.snapshot().custom_titles.get(&0).map(String::as_str), Some("Restored title"));
        assert!(!reopened.snapshot().custom_titles.contains_key(&1));
        assert_ne!(reopened.snapshot().position, Some(23.0));
        assert!(reopened.trash_records().unwrap().is_empty());
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_history_integration_restore_across_autosave_modes() {
        use crate::playlist::collections::trash::RestoreOrigin;
        let root = std::env::temp_dir().join(format!("mavplayer-restore-mode-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(true);
        let destination = lib.active_playlist_id().unwrap();
        let original = snapshot("restored.mp4", 10.0);
        let id = original.ids[0];
        lib.capture(original.clone(), true, true);
        lib.flush().unwrap();
        let deletion = lib.trash_delete_items_tracked(original, &[id]).unwrap().unwrap();
        lib.trash_restore_items(deletion).unwrap();
        let mut history = crate::playlist::InactiveRestoreHistory {
            destination,
            origin: RestoreOrigin { playlist: destination, deletion },
            ids: vec![id],
            after: vec![id],
            deletion: None,
        };
        let live = lib.snapshot().clone();
        history.deletion = lib.replay_active_restore(live, &history, false).unwrap();
        assert_eq!(lib.trash_records().unwrap()[0].restore_origin, Some(history.origin));
        let live = lib.snapshot().clone();
        lib.change_autosave(live, false).unwrap();
        let live = lib.snapshot().clone();
        assert_eq!(lib.replay_active_restore(live, &history, true).unwrap(), None);
        assert_eq!(lib.snapshot().ids, vec![id]);
        assert!(lib.trash_records().unwrap().is_empty());
        // Undo Restore again, then undo and redo the linked ordinary Delete.
        let live = lib.snapshot().clone();
        history.deletion = lib.replay_active_restore(live, &history, false).unwrap();
        let live = lib.snapshot().clone();
        lib.undo_saved_deletion(live, history.deletion.unwrap(), &[id]).unwrap();
        let live = lib.snapshot().clone();
        history.deletion = lib.redo_manual_saved_deletion(live, &[id]).unwrap();
        assert_eq!(lib.trash_records().unwrap()[0].restore_origin, None);
        let live = lib.snapshot().clone();
        lib.change_autosave(live, true).unwrap();
        let live = lib.snapshot().clone();
        assert_eq!(lib.replay_active_restore(live, &history, true).unwrap(), None);
        assert_eq!(lib.snapshot().ids, vec![id]);
        assert!(lib.trash_records().unwrap().is_empty());
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.snapshot().ids, vec![id]);
        assert!(reopened.trash_records().unwrap().is_empty());
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_saved_delete_undo_redo_tracks_exact_record() {
        let root = std::env::temp_dir().join(format!("mavplayer-saved-undo-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(true);
        let mut before = snapshot("first.mp4", 10.0);
        let id = before.ids[0];
        let survivor = PlaylistItemId::new();
        before.ids.push(survivor);
        before.sources.push(MediaSource::File(root.join("second.mp4")));
        before.custom_titles.insert(0, "Original title".into());
        lib.capture(before.clone(), true, true);
        lib.flush().unwrap();
        let deletion = lib.trash_delete_items_tracked(before, &[id]).unwrap().unwrap();
        let mut after = lib.snapshot().clone();
        after.custom_titles.insert(0, "Edited survivor".into());
        lib.undo_saved_deletion(after, deletion, &[id]).unwrap();
        assert_eq!(lib.snapshot().ids, vec![id, survivor]);
        assert_eq!(lib.snapshot().custom_titles.get(&0).map(String::as_str), Some("Original title"));
        assert_eq!(lib.snapshot().custom_titles.get(&1).map(String::as_str), Some("Edited survivor"));
        assert!(lib.trash_records().unwrap().is_empty());
        let mut restored = lib.snapshot().clone();
        restored.custom_titles.insert(0, "Edited restored item".into());
        let second = lib.trash_delete_items_tracked(restored, &[id]).unwrap().unwrap();
        assert_ne!(deletion, second);
        let after = lib.snapshot().clone();
        assert!(lib.undo_saved_deletion(after.clone(), deletion, &[id]).is_err());
        assert_eq!(lib.snapshot().ids, vec![survivor]);
        lib.undo_saved_deletion(after, second, &[id]).unwrap();
        assert_eq!(lib.snapshot().custom_titles.get(&0).map(String::as_str), Some("Edited restored item"));
        assert!(lib.trash_records().unwrap().is_empty());
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.snapshot().ids, vec![id, survivor]);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_saved_draft_delete_history_replays_with_autosave_off() {
        let root = std::env::temp_dir().join(format!("mavplayer-saved-draft-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(false);
        let mut before = snapshot("first.mp4", 10.0);
        let id = before.ids[0];
        let survivor = PlaylistItemId::new();
        before.ids.push(survivor);
        before.sources.push(MediaSource::File(root.join("second.mp4")));
        lib.capture(before.clone(), true, true);
        lib.flush().unwrap();
        assert_eq!(lib.trash_delete_items_tracked(before.clone(), &[id]).unwrap(), None);
        let mut after = before;
        after.remove_entries(&[id]);
        lib.capture(after.clone(), true, true);
        let receipt = lib.flush_with_draft_deletion().unwrap().unwrap();
        let mut dirty = after.clone();
        dirty.custom_titles.insert(0, "Unsaved title".into());
        lib.undo_saved_deletion(dirty, receipt.id, &[id]).unwrap();
        assert_eq!(lib.snapshot().custom_titles.get(&1).map(String::as_str), Some("Unsaved title"));
        assert!(lib.slots[lib.active].saved.custom_titles.is_empty());
        assert_eq!(lib.snapshot().ids, vec![id, survivor]);
        assert!(lib.trash_records().unwrap().is_empty());
        let restored = lib.snapshot().clone();
        let mut conflict = restored.clone();
        conflict.custom_titles.insert(0, "Unsaved removed title".into());
        assert!(lib.redo_manual_saved_deletion(conflict, &[id]).is_err());
        assert_eq!(lib.snapshot(), &restored);
        let second = lib.redo_manual_saved_deletion(restored, &[id]).unwrap().unwrap();
        assert_eq!(lib.snapshot().custom_titles.get(&0).map(String::as_str), Some("Unsaved title"));
        assert_ne!(receipt.id, second);
        assert_eq!(lib.snapshot().ids, vec![survivor]);
        assert_eq!(lib.trash_records().unwrap()[0].id, second);
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert!(!reopened.autosave());
        assert_eq!(reopened.snapshot().ids, vec![survivor]);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_autosave_history_boundary_returns_committed_deletion() {
        let root = std::env::temp_dir().join(format!("mavplayer-autosave-history-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(false);
        let mut before = snapshot("first.mp4", 10.0);
        let a = before.ids[0];
        let b = PlaylistItemId::new();
        let c = PlaylistItemId::new();
        before.ids.extend([b, c]);
        before.sources.extend([MediaSource::File(root.join("second.mp4")), MediaSource::File(root.join("third.mp4"))]);
        lib.capture(before.clone(), true, true);
        lib.flush().unwrap();
        lib.trash_delete_items_tracked(before.clone(), &[a]).unwrap();
        let mut after = before;
        after.remove_entries(&[a]);
        lib.trash_delete_items_tracked(after.clone(), &[b]).unwrap();
        after.remove_entries(&[b]);
        let receipt = lib.change_autosave(after.clone(), true).unwrap().unwrap();
        assert!(lib.autosave());
        assert_eq!(lib.snapshot().ids, vec![c]);
        assert_eq!(lib.trash_records().unwrap()[0].id, receipt.id);
        assert!(lib.change_autosave(after.clone(), false).unwrap().is_none());
        assert!(!lib.autosave());
        lib.undo_saved_deletion(after, receipt.id, &[b]).unwrap();
        let working = lib.snapshot().clone();
        lib.undo_saved_deletion(working, receipt.id, &[a]).unwrap();
        assert_eq!(lib.snapshot().ids, vec![a, b, c]);
        assert!(lib.trash_records().unwrap().is_empty());
        let working = lib.snapshot().clone();
        lib.change_autosave(working.clone(), true).unwrap();
        let replacement = lib.trash_delete_items_tracked(working, &[a]).unwrap().unwrap();
        assert_ne!(replacement, receipt.id);
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert!(reopened.autosave());
        assert_eq!(reopened.snapshot().ids, vec![b, c]);
        assert_eq!(reopened.trash_records().unwrap()[0].id, replacement);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_multiple_saved_draft_deletes_replay_separately() {
        let root = std::env::temp_dir().join(format!("mavplayer-multiple-draft-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(false);
        let mut before = snapshot("first.mp4", 10.0);
        let a = before.ids[0];
        let b = PlaylistItemId::new();
        let c = PlaylistItemId::new();
        before.ids.extend([b, c]);
        before.sources.extend([MediaSource::File(root.join("second.mp4")), MediaSource::File(root.join("third.mp4"))]);
        lib.capture(before.clone(), true, true);
        lib.flush().unwrap();
        lib.trash_delete_items_tracked(before.clone(), &[a]).unwrap();
        let mut after = before;
        after.remove_entries(&[a]);
        lib.trash_delete_items_tracked(after.clone(), &[b]).unwrap();
        after.remove_entries(&[b]);
        lib.capture(after.clone(), true, true);
        let receipt = lib.flush_with_draft_deletion().unwrap().unwrap();
        lib.undo_saved_deletion(after, receipt.id, &[b]).unwrap();
        assert_eq!(lib.snapshot().ids, vec![b, c]);
        let working = lib.snapshot().clone();
        lib.undo_saved_deletion(working, receipt.id, &[a]).unwrap();
        assert_eq!(lib.snapshot().ids, vec![a, b, c]);
        assert!(lib.trash_records().unwrap().is_empty());
        let working = lib.snapshot().clone();
        let first = lib.redo_manual_saved_deletion(working, &[a]).unwrap().unwrap();
        let working = lib.snapshot().clone();
        let second = lib.redo_manual_saved_deletion(working, &[b]).unwrap().unwrap();
        assert_ne!(first, second);
        assert_eq!(lib.snapshot().ids, vec![c]);
        let working = lib.snapshot().clone();
        lib.undo_saved_deletion(working, second, &[b]).unwrap();
        let working = lib.snapshot().clone();
        lib.undo_saved_deletion(working, first, &[a]).unwrap();
        assert_eq!(lib.snapshot().ids, vec![a, b, c]);
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.snapshot().ids, vec![a, b, c]);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_saved_delete_structural_draft_replay() {
        let root = std::env::temp_dir().join(format!("mavplayer-saved-delete-draft-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(true);
        let mut original = snapshot("a.mp4", 10.0);
        for name in ["b.mp4", "c.mp4", "d.mp4"] {
            original.ids.push(PlaylistItemId::new());
            original.sources.push(MediaSource::File(root.join(name)));
        }
        let (a, b, c, d) = (original.ids[0], original.ids[1], original.ids[2], original.ids[3]);
        lib.capture(original.clone(), true, true);
        lib.flush().unwrap();
        let mut deletion = lib.trash_delete_items_tracked(original, &[b]).unwrap().unwrap();
        lib.set_autosave(false);
        lib.flush().unwrap();
        let saved = lib.snapshot().clone();
        assert_eq!(lib.trash_delete_items_tracked(saved.clone(), &[c]).unwrap(), None);
        let mut draft = Snapshot::default();
        draft.append_entries(&[saved.entry_at(2), saved.entry_at(0)]);
        let extra = PlaylistItemId::new();
        draft.ids.push(extra);
        draft.sources.push(MediaSource::File(root.join("extra.mp4")));
        draft.custom_titles.insert(0, "Unsaved D".into());
        draft.current = Some(2);
        draft.position = Some(17.0);
        for _ in 0..2 {
            lib.undo_saved_deletion(draft.clone(), deletion, &[b]).unwrap();
            assert_eq!(lib.slots[lib.active].saved.ids, vec![a, b, c, d]);
            assert_eq!(lib.snapshot().ids, vec![d, a, b, extra]);
            assert_eq!(lib.snapshot().current, Some(3));
            assert_eq!(lib.snapshot().position, Some(17.0));
            assert_eq!(lib.slots[lib.active].draft_deleted, vec![c]);
            assert!(lib.trash_records().unwrap().is_empty());
            let restored = lib.snapshot().clone();
            deletion = lib.redo_manual_saved_deletion(restored, &[b]).unwrap().unwrap();
            assert_eq!(lib.snapshot(), &draft);
            assert_eq!(lib.slots[lib.active].saved.ids, vec![a, c, d]);
            assert_eq!(lib.slots[lib.active].draft_deleted, vec![c]);
            let records = lib.trash_records().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].id, deletion);
            assert!(records[0].restore_origin.is_none());
        }
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.snapshot().ids, vec![a, c, d]);
        assert!(reopened.snapshot().custom_titles.is_empty());
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_draft_delete_undo_redo_does_not_create_spurious_trash() {
        let root = std::env::temp_dir().join(format!("mavplayer-draft-undo-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(false);
        let saved = snapshot("saved.mp4", 10.0);
        let saved_id = saved.ids[0];
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        let mut before = saved;
        let added = PlaylistItemId::new();
        before.ids.push(added);
        before.sources.push(MediaSource::File(root.join("added.mp4")));
        let ids = [saved_id, added];
        assert!(!lib.trash_delete_items(before.clone(), &ids).unwrap());
        let mut after = before.clone();
        after.remove_entries(&ids);
        lib.capture(after.clone(), true, false);
        lib.undo_draft_deletion(&ids).unwrap();
        lib.capture(before.clone(), true, false);
        assert!(lib.slots[lib.active].draft_deleted.is_empty());
        assert!(lib.trash_records().unwrap().is_empty());
        assert!(!lib.trash_delete_items(before, &ids).unwrap());
        lib.capture(after, true, false);
        assert_eq!(lib.slots[lib.active].draft_deleted, vec![saved_id]);
        assert!(lib.trash_records().unwrap().is_empty());
        lib.capture(lib.snapshot().clone(), true, true);
        lib.flush().unwrap();
        let records = lib.trash_records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].playlist().entries[0].id, saved_id);
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_draft_delete_history_context_survives_switch() {
        let root = std::env::temp_dir().join(format!("mavplayer-draft-history-switch-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let original = lib.active_playlist_id().unwrap();
        lib.set_autosave(false);
        let saved = snapshot("saved.mp4", 0.0);
        let id = saved.ids[0];
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        assert!(!lib.trash_delete_items(saved.clone(), &[id]).unwrap());
        let mut after = saved.clone();
        after.remove_entries(&[id]);
        lib.capture(after.clone(), true, false);
        lib.create("Other".into());
        assert!(lib.switch(lib.playlist_index(original).unwrap()));
        assert_eq!(lib.snapshot(), &after);
        assert_eq!(lib.draft_history_context(), Some([id].as_slice()));
        lib.undo_draft_deletion(&[id]).unwrap();
        lib.capture(saved, true, false);
        assert_eq!(lib.draft_history_context(), Some([].as_slice()));
        assert!(lib.trash_records().unwrap().is_empty());
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_manual_save_commits_only_explicit_saved_item_deletions() {
        use crate::playlist::collections::trash::{TrashState, TrashStore};
        let root = std::env::temp_dir().join(format!("mavplayer-draft-trash-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.set_autosave(false);
        let before = snapshot("first.mp4", 10.0);
        let id = before.ids[0];
        lib.capture(before.clone(), true, true);
        lib.flush().unwrap();
        let collection = lib.collection_id().unwrap();
        let paths = CollectionPaths::new(&root);
        let trash = TrashStore::new(&paths, collection);
        assert!(!lib.trash_delete_items(before.clone(), &[id]).unwrap());
        let mut draft = before;
        draft.remove_entries(&[id]);
        draft.sources.push(MediaSource::File(root.join("added.mp4")));
        draft.ids.push(PlaylistItemId::new());
        lib.capture(draft.clone(), true, false);
        lib.flush().unwrap();
        assert!(trash.list().unwrap().is_empty());
        assert!(lib.slots[lib.active].saved.ids.contains(&id));
        lib.capture(draft.clone(), true, true);
        lib.flush().unwrap();
        let records = trash.list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, TrashState::Committed);
        assert_eq!(records[0].1.playlist().entries[0].id, id);
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.snapshot(), &draft);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_restore_playlist_name_conflict_and_recovery() {
        let root = std::env::temp_dir().join(format!("mavplayer-restore-name-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        lib.create("Second".into());
        lib.capture(snapshot("second.mp4", 20.0), true, true);
        lib.flush().unwrap();
        let deleted = lib.active_playlist_id().unwrap();
        let collection = lib.collection_id().unwrap();
        assert!(lib.delete_active().unwrap());
        lib.create("Second".into());
        lib.capture(snapshot("replacement.mp4", 10.0), true, true);
        lib.flush().unwrap();
        let active = lib.active_playlist_id().unwrap();
        let paths = CollectionPaths::new(&root);
        let trash = crate::playlist::collections::trash::TrashStore::new(&paths, collection);
        let record = trash.list().unwrap().remove(0).1;
        assert!(lib.trash_restore_playlist(record.id).is_err());
        let name = lib.suggested_name("Second");
        assert_eq!(name, "Second 2");
        // Simulate interruption after the renamed playlist pair is committed,
        // but before its UUID has been added to the collection manifest.
        let intent = trash.prepare_playlist_restore(&record, Some(name.clone())).unwrap();
        let store = PlaylistStore::new(&paths, collection, deleted);
        let mut loaded = store.load().unwrap();
        loaded.manifest = intent.expected_manifest().unwrap();
        store.save(&mut loaded).unwrap();
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.active_playlist_id(), Some(active));
        let slot = &reopened.slots[reopened.playlist_index(deleted).unwrap()];
        assert_eq!(slot.name, name);
        assert_eq!(slot.saved.ids[0], record.playlist().entries[0].id);
        assert!(trash.list().unwrap().is_empty());
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_playlist_restore_protects_source_and_reuses_operation() {
        use crate::playlist::collections::trash::{QueuedRestoreRequest, QueuedRestoreTarget, TrashStore};
        let root = std::env::temp_dir().join(format!("mavplayer-queued-playlist-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        source.create("Deleted".into());
        let mut saved = snapshot("film.mp4", 12.0);
        saved.artwork = Some(sample_artwork());
        source.capture(saved.clone(), true, true);
        source.flush().unwrap();
        let deleted = source.active_playlist_id().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        let active = target.active_playlist_id();
        let kind = QueuedRestoreTarget::Playlist { name: Some("Restored".into()) };
        let operation = source.trash_enqueue_restore(&root, record.id, destination, kind.clone()).unwrap();
        let paths = CollectionPaths::new(&root);
        let outbox = paths.collection_dir(source_id).join("outbox").join(format!("{}.restore-request", record.id));
        let request: QueuedRestoreRequest = serde_json::from_slice(&fs::read(&outbox).unwrap()).unwrap();
        assert_eq!(request.operation, operation);
        assert_eq!(request.record, record);
        assert_eq!(request.record.playlist().id, deleted);
        assert_eq!(request.record.playlist().artwork, saved.artwork);
        assert_eq!(request.outbox_path(&paths), outbox);
        let inbox = request.inbox_path(&paths);
        assert_eq!(fs::read(&inbox).unwrap(), fs::read(&outbox).unwrap());
        assert_eq!(target.active_playlist_id(), active);
        assert_eq!(target.slots.len(), 1);
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        assert!(source.trash_purge(record.id).is_err());
        assert!(source.trash_restore_playlist(record.id).is_err());
        assert!(source.remove_collection(&root).is_err());
        assert!(target.remove_collection(&root).is_err());
        let trash = TrashStore::new(&paths, source_id);
        assert!(trash.expired_ids(u64::MAX, 1).unwrap().is_empty());
        assert_eq!(source.trash_enqueue_restore(&root, record.id, destination, kind.clone()).unwrap(), operation);
        assert!(
            source
                .trash_enqueue_restore(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Playlist { name: Some("Other".into()) },
                )
                .is_err()
        );
        // Simulate interruption after the durable source write, before inbox
        // publication. Retry after reopening must preserve the operation ID.
        fs::remove_file(&inbox).unwrap();
        let error = target.remove_collection(&root).err().unwrap();
        assert!(error.to_string().contains("Finish incoming restorations"));
        drop(source);
        let source = Library::open_selected(&root, Some(source_id), false).unwrap();
        assert!(source.trash_purge(record.id).is_err());
        assert!(!inbox.exists());
        source.poll_restore_confirmations(&mut RestoreProgress::default()).unwrap();
        assert_eq!(source.trash_enqueue_restore(&root, record.id, destination, kind).unwrap(), operation);
        assert_eq!(fs::read(&inbox).unwrap(), fs::read(&outbox).unwrap());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_item_restore_validates_selection_without_modifying_destination() {
        use crate::playlist::collections::trash::{QueuedRestoreRequest, QueuedRestoreTarget};
        let root = std::env::temp_dir().join(format!("mavplayer-queued-items-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.set_autosave(true);
        let source_id = source.collection_id().unwrap();
        let mut before = snapshot("first.mp4", 10.0);
        before.custom_titles.insert(0, "My title".into());
        before.sources.push(MediaSource::File(root.join("second.mp4")));
        before.ids.push(PlaylistItemId::new());
        let selected = before.ids.clone();
        source.capture(before.clone(), true, true);
        source.flush().unwrap();
        assert!(source.trash_delete_items(before, &selected).unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        let paths = CollectionPaths::new(&root);
        let outbox = paths.collection_dir(source_id).join("outbox").join(format!("{}.restore-request", record.id));
        let invalid = QueuedRestoreTarget::Items { playlist, selected: vec![selected[0], selected[0]] };
        assert!(source.trash_enqueue_restore(&root, record.id, destination, invalid).is_err());
        assert!(!outbox.exists());
        let kind = QueuedRestoreTarget::Items { playlist, selected: vec![selected[1], selected[0]] };
        let operation = source.trash_enqueue_restore(&root, record.id, destination, kind).unwrap();
        let request: QueuedRestoreRequest = serde_json::from_slice(&fs::read(&outbox).unwrap()).unwrap();
        let ordered = QueuedRestoreTarget::Items { playlist, selected: selected.clone() };
        assert_eq!(request.target, ordered);
        assert_eq!(source.trash_enqueue_restore(&root, record.id, destination, ordered).unwrap(), operation);
        assert_eq!(request.record.playlist().entries[0].custom_title.as_deref(), Some("My title"));
        assert!(source.trash_restore_items(record.id).is_err());
        assert!(target.snapshot().ids.is_empty());
        assert_eq!(source.trash_records().unwrap(), vec![record]);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_destination_playlist_preserves_identity_and_committed_receipt() {
        use crate::playlist::collections::trash::{QueuedRestoreRequest, QueuedRestoreTarget};
        let root = std::env::temp_dir().join(format!("mavplayer-queued-destination-playlist-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        source.create("Deleted".into());
        let mut saved = snapshot("film.mp4", 12.0);
        saved.artwork = Some(sample_artwork());
        source.capture(saved.clone(), true, true);
        source.flush().unwrap();
        let deleted = source.active_playlist_id().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        // This scenario requires a draft that is not automatically saved.
        target.set_autosave(false);
        target.flush().unwrap();
        let active = target.active_playlist_id();
        let draft = snapshot("unsaved.mp4", 2.0);
        target.capture(draft.clone(), false, false);
        let RestoreOutcome::Queued(operation) = source
            .trash_restore_to_collection_auto(
                &root,
                record.id,
                destination,
                QueuedRestoreTarget::Playlist { name: Some("Restored".into()) },
            )
            .unwrap()
        else {
            panic!("An open destination must queue the restoration")
        };
        let paths = CollectionPaths::new(&root);
        let outbox = paths.collection_dir(source_id).join("outbox").join(format!("{}.restore-request", record.id));
        let request: QueuedRestoreRequest = serde_json::from_slice(&fs::read(&outbox).unwrap()).unwrap();
        assert_eq!(request.operation, operation);
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&draft, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        assert!(progress.active_added.is_empty());
        assert_eq!(target.active_playlist_id(), active);
        assert_eq!(target.snapshot(), &draft);
        assert_eq!(target.slots.len(), 2);
        assert_eq!(target.slots[1].id, deleted);
        assert_eq!(target.slots[1].name, "Restored");
        assert_eq!(target.slots[1].saved, saved);
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        assert!(source.trash_purge(record.id).is_err());
        assert!(request.inbox_path(&paths).with_extension("restore-receipt").is_file());
        for rows in [source.restore_request_summary().unwrap(), target.restore_request_summary().unwrap()] {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].operation, operation);
            assert!(!rows[0].can_cancel);
            assert!(rows[0].status.starts_with("Restored"));
        }
        assert!(!source.cancel_pending_restore(false, operation).unwrap());
        assert!(!target.cancel_pending_restore(true, operation).unwrap());
        assert_eq!(
            source
                .trash_enqueue_restore(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Playlist { name: Some("Restored".into()) }
                )
                .unwrap(),
            operation
        );
        let mut loaded = PlaylistStore::new(&paths, destination, deleted).load().unwrap();
        loaded.manifest.name = "Edited later".into();
        PlaylistStore::new(&paths, destination, deleted).save(&mut loaded).unwrap();
        drop(target);
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let live = target.snapshot().clone();
        let mut repeated = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut repeated).unwrap();
        assert_eq!(repeated.received, 0);
        assert_eq!(target.slots[1].name, "Edited later");
        assert_eq!(target.slots.len(), 2);
        target.poll_restore_confirmations(&mut repeated).unwrap();
        let mut source_progress = RestoreProgress::default();
        source.poll_restore_confirmations(&mut source_progress).unwrap();
        assert_eq!(source_progress.finished, 1);
        assert!(source.trash_records().unwrap().is_empty());
        assert!(!outbox.exists());
        assert!(paths.playlist_manifest(source_id, deleted).exists());
        target.poll_restore_confirmations(&mut repeated).unwrap();
        assert!(!request.inbox_path(&paths).exists());
        assert!(!request.inbox_path(&paths).with_extension("restore-receipt").exists());
        assert!(source.restore_request_summary().unwrap().is_empty());
        assert!(target.restore_request_summary().unwrap().is_empty());
        source.poll_restore_confirmations(&mut source_progress).unwrap();
        assert_eq!(source_progress.finished, 1);
        assert_eq!(target.slots[1].name, "Edited later");
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_destination_items_preserve_active_draft_and_playback() {
        use crate::playlist::collections::trash::QueuedRestoreTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-queued-destination-items-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        let source_id = source.collection_id().unwrap();
        source.set_autosave(true);
        let mut original = snapshot("deleted.mp4", 10.0);
        original.custom_titles.insert(0, "My title".into());
        for name in ["keep-in-trash.mp4", "third.mp4"] {
            original.sources.push(MediaSource::File(root.join(name)));
            original.ids.push(PlaylistItemId::new());
        }
        let deleted = original.ids.clone();
        let selected = vec![deleted[2], deleted[0]];
        source.capture(original.clone(), true, true);
        source.flush().unwrap();
        assert!(source.trash_delete_items(original, &deleted).unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        // This scenario requires a draft that is not automatically saved.
        target.set_autosave(false);
        target.flush().unwrap();
        let playlist = target.active_playlist_id().unwrap();
        let saved = snapshot("saved.mp4", 6.0);
        target.capture(saved.clone(), true, true);
        target.flush().unwrap();
        let mut draft = saved.clone();
        draft.sources.push(MediaSource::File(root.join("draft.mp4")));
        draft.ids.push(PlaylistItemId::new());
        draft.position = Some(8.0);
        target.capture(draft.clone(), false, false);
        assert!(matches!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Items { playlist, selected: selected.clone() },
                )
                .unwrap(),
            RestoreOutcome::Queued(_)
        ));
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&draft, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        assert_eq!(progress.active_added.len(), 2);
        assert_eq!(progress.active_added[0].id, deleted[0]);
        assert_eq!(progress.active_added[1].id, deleted[2]);
        assert_eq!(progress.active_added[0].custom_title.as_deref(), Some("My title"));
        assert_eq!(progress.cache_transfers.len(), 1);
        let transfer = &progress.cache_transfers[0];
        assert_eq!(transfer.source, record.playlist().id);
        assert_eq!(transfer.destination, playlist);
        assert_eq!(transfer.entries.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![deleted[0], deleted[2]]);

        let mut expected = draft.clone();
        expected.append_entries(&progress.active_added);
        assert_eq!(target.snapshot(), &expected);
        let mut expected_saved = saved.clone();
        expected_saved.append_entries(&progress.active_added);
        assert_eq!(target.slots[0].saved, expected_saved);
        assert_eq!(target.active_playlist_id(), Some(playlist));
        assert_eq!(source.trash_records().unwrap(), vec![record]);
        let mut repeated = RestoreProgress::default();
        target.poll_queued_restores(&expected, &mut repeated).unwrap();
        assert_eq!(repeated.received, 0);
        assert!(repeated.active_added.is_empty());
        assert!(repeated.cache_transfers.is_empty());
        // The destination committed but has not yet delivered its ack.
        // Reopening the source must recover from the durable receipt itself.
        drop(source);
        let source = Library::open_selected(&root, Some(source_id), false).unwrap();
        let remaining = source.trash_records().unwrap();
        assert_eq!(remaining.len(), 1);
        let crate::playlist::collections::trash::TrashContent::Items { removed, .. } = &remaining[0].content else {
            panic!("Expected item deletion")
        };
        assert_eq!(removed, &vec![deleted[1]]);
        target.poll_restore_confirmations(&mut repeated).unwrap();
        assert_eq!(target.snapshot(), &expected);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_remote_restore_undo_automatic_dispatch() {
        use crate::playlist::collections::trash::QueuedRestoreTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-restore-undo-auto-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Deleted".into());
        source.capture(snapshot("film.mp4", 12.0), true, true);
        source.flush().unwrap();
        let deleted = source.active_playlist_id().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let active = target.active_playlist_id().unwrap();
        assert!(matches!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Playlist { name: None },
                )
                .unwrap(),
            RestoreOutcome::Queued(_)
        ));
        let sequence = source.collection_history_sequence(false);
        let live = target.snapshot().clone();
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        target.poll_restore_confirmations(&mut progress).unwrap();
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert!(source.trash_records().unwrap().is_empty());
        // An active restored playlist is rejected before source preparation.
        assert!(target.switch(target.playlist_index(deleted).unwrap()));
        target.flush().unwrap();
        assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
        target.poll_playlist_copy_replays(None).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(source.collection_history_sequence(true).is_none());
        assert!(source.trash_records().unwrap().is_empty());
        assert!(target.playlist_index(deleted).is_some());
        assert!(target.switch(target.playlist_index(active).unwrap()));
        target.flush().unwrap();
        // Normal owner-side ticks must drive the entire Undo, without another
        // user command or closing the destination.
        assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
        assert!(source.has_pending_remote_history());
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        assert!(target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(source.trash_records().unwrap().is_empty());
        assert!(source.poll_remote_replay_transport().unwrap());
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(target.playlist_index(deleted).is_some());
        // Reopening the destination after source preparation is safe.
        drop(target);
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(target.playlist_index(deleted).is_none());
        assert_eq!(target.active_playlist_id(), Some(active));
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Committed { redo: false })
        ));
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert!(!source.has_pending_remote_history());
        assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        // Redo now works while the destination is still open. Simulate a
        // lost initial publication; source recovery must reuse the operation.
        assert!(source.replay_remote_restore_auto_at(&root, true).unwrap());
        let request = source.pending_restore_redo_request().unwrap().unwrap();
        let paths = CollectionPaths::new(&root);
        assert!(request.history_redo);
        assert_eq!(request.operation, source.pending_remote_history.unwrap().attempt);
        fs::remove_file(request.inbox_path(&paths)).unwrap();
        source.poll_restore_confirmations(&mut RestoreProgress::default()).unwrap();
        let delivered: crate::playlist::collections::trash::QueuedRestoreRequest =
            serde_json::from_slice(&fs::read(request.inbox_path(&paths)).unwrap()).unwrap();
        assert_eq!(delivered, request);
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        let live = target.snapshot().clone();
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        assert_eq!(progress.history_changed_playlists, vec![deleted]);
        assert_eq!(target.active_playlist_id(), Some(active));
        assert!(target.playlist_index(deleted).is_some());
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        target.poll_restore_confirmations(&mut progress).unwrap();
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        assert_eq!(source.collection_history_sequence(true), sequence);
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert_eq!(progress.finished, 1);
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Committed { redo: true })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(source.trash_records().unwrap().is_empty());
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        target.poll_restore_confirmations(&mut progress).unwrap();
        // A second Undo uses the new receipt, then closed collections still
        // use the existing direct Redo path.
        assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
        assert!(target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(source.poll_remote_replay_transport().unwrap());
        assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Committed { redo: false })
        ));
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        drop(target);
        assert!(!source.replay_remote_restore_auto_at(&root, true).unwrap());
        assert!(source.trash_records().unwrap().is_empty());
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(target.playlist_index(deleted).is_some());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_remote_restore_active_idle_workspace() {
        use crate::playlist::collections::trash::QueuedRestoreTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-restore-active-whole-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Deleted".into());
        source.capture(snapshot("film.mp4", 12.0), true, true);
        source.flush().unwrap();
        let deleted = source.active_playlist_id().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let first = target.active_playlist_id().unwrap();
        target.create("Neighbour".into());
        target.flush().unwrap();
        let fallback = target.active_playlist_id().unwrap();
        assert_ne!(first, fallback);
        assert!(matches!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Playlist { name: None },
                )
                .unwrap(),
            RestoreOutcome::Queued(_)
        ));
        let sequence = source.collection_history_sequence(false);
        let mut progress = RestoreProgress::default();
        let live = target.snapshot().clone();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        target.poll_restore_confirmations(&mut progress).unwrap();
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert!(source.trash_records().unwrap().is_empty());
        assert!(target.switch(target.playlist_index(deleted).unwrap()));
        target.flush().unwrap();
        // A cursor saved after Restore is not a content edit.
        let mut live = target.snapshot().clone();
        live.position = Some(25.0);
        target.capture(live.clone(), true, true);
        target.flush().unwrap();
        let mut draft = live.clone();
        draft.custom_titles.insert(0, "Unsaved title".into());
        for (workspace, idle) in [(&live, false), (&draft, true)] {
            assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
            target.poll_replays_with_playback(Some(workspace), idle).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
            ));
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert_eq!(target.active_playlist_id(), Some(deleted));
            assert!(source.trash_records().unwrap().is_empty());
        }
        for cycle in 0..2 {
            let mut live = target.snapshot().clone();
            assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
            assert!(target.poll_replays_with_playback(Some(&live), true).unwrap().0);
            assert!(source.poll_remote_replay_transport().unwrap());
            assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
            let revision = target.slots[target.active].stored.as_ref().unwrap().manifest.revision;
            live.position = Some(40.0 + f64::from(cycle));
            target.capture(live.clone(), true, true);
            target.flush().unwrap();
            assert_eq!(target.slots[target.active].stored.as_ref().unwrap().manifest.revision, revision);
            // Playback started after the claim: keep both sides intact.
            assert!(target.poll_replays_with_playback(Some(&live), false).unwrap().0);
            assert_eq!(target.active_playlist_id(), Some(deleted));
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            let expected_active = if cycle == 0 {
                fallback
            } else {
                // Switching to an unrelated playlist is not a membership edit.
                assert!(target.switch(target.playlist_index(first).unwrap()));
                target.flush().unwrap();
                live = target.snapshot().clone();
                first
            };
            target.poll_replays_with_playback(Some(&live), cycle == 0).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: false })
            ));
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert_eq!(target.active_playlist_id(), Some(expected_active));
            assert!(target.playlist_index(deleted).is_none());
            assert_eq!(
                Library::read_collection(&CollectionPaths::new(&root), destination).unwrap().active_playlist,
                Some(expected_active)
            );
            assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
            assert!(source.replay_remote_restore_auto_at(&root, true).unwrap());
            let other = target.snapshot().clone();
            let mut progress = RestoreProgress::default();
            target.poll_queued_restores(&other, &mut progress).unwrap();
            target.poll_restore_confirmations(&mut progress).unwrap();
            source.poll_restore_confirmations(&mut progress).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: true })
            ));
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert_eq!(target.active_playlist_id(), Some(expected_active));
            assert!(source.trash_records().unwrap().is_empty());
            target.poll_restore_confirmations(&mut progress).unwrap();
            assert!(target.switch(target.playlist_index(deleted).unwrap()));
            target.flush().unwrap();
        }
        // The remembered active playlist of a closed collection is idle.
        // Direct compensation must also replace that selection atomically.
        drop(target);
        assert!(!source.replay_remote_restore_auto_at(&root, false).unwrap());
        assert_eq!(source.collection_history_sequence(true), sequence);
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.active_playlist_id(), Some(fallback));
        assert!(target.playlist_index(deleted).is_none());
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        drop(target);
        assert!(!source.replay_remote_restore_auto_at(&root, true).unwrap());
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.active_playlist_id(), Some(fallback));
        assert!(target.playlist_index(deleted).is_some());
        assert!(source.trash_records().unwrap().is_empty());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_remote_restore_source_reopen_write_boundaries() {
        use crate::playlist::collections::trash::{QueuedRestoreTarget, TrashContent};
        for redo in [false, true] {
            let root = std::env::temp_dir().join(format!("mavplayer-restore-source-reopen-{}", uuid::Uuid::new_v4()));
            let mut source = Library::open(&root).unwrap();
            source.set_autosave(true);
            let mut before = snapshot("first.mp4", 10.0);
            for name in ["second.mp4", "third.mp4"] {
                before.sources.push(MediaSource::File(root.join(name)));
                before.ids.push(PlaylistItemId::new());
            }
            let ids = before.ids.clone();
            source.capture(before.clone(), true, true);
            source.flush().unwrap();
            assert!(source.trash_delete_items(before, &ids).unwrap());
            let record = source.trash_records().unwrap().remove(0);
            let destination = Library::create_collection(&root, "Destination").unwrap();
            let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
            let playlist = target.active_playlist_id().unwrap();
            target.create("Unrelated".into());
            let unrelated = snapshot("unrelated.mp4", 0.0);
            target.capture(unrelated.clone(), true, true);
            target.flush().unwrap();
            let active = target.active_playlist_id().unwrap();
            assert!(matches!(
                source
                    .trash_restore_to_collection_auto(
                        &root,
                        record.id,
                        destination,
                        QueuedRestoreTarget::Items { playlist, selected: vec![ids[2], ids[0]] },
                    )
                    .unwrap(),
                RestoreOutcome::Queued(_)
            ));
            let mut progress = RestoreProgress::default();
            target.poll_queued_restores(&unrelated, &mut progress).unwrap();
            assert_eq!(progress.received, 1);
            target.poll_restore_confirmations(&mut progress).unwrap();
            source.poll_restore_confirmations(&mut progress).unwrap();
            assert_eq!(target.playlist_browse_snapshot(playlist).unwrap().ids, vec![ids[0], ids[2]]);
            assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
            assert!(target.poll_playlist_copy_replays(None).unwrap().0);
            if !redo {
                let source_id = source.collection_id().unwrap();
                drop(source);
                let mut source = Library::open_selected(&root, Some(source_id), false).unwrap();
                assert!(!source.has_pending_remote_history());
                assert!(source.poll_remote_replay_transport().unwrap());
                assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
                target.poll_playlist_copy_replays(None).unwrap();
                assert!(target.playlist_browse_snapshot(playlist).unwrap().ids.is_empty());
                assert_eq!(target.active_playlist_id(), Some(active));
                assert_eq!(target.snapshot(), &unrelated);
                assert!(source.poll_remote_history_completion().unwrap().is_none());
                target.poll_playlist_copy_replays(None).unwrap();
                assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
                assert!(target.playlist_browse_snapshot(playlist).unwrap().ids.is_empty());
                drop(target);
                drop(source);
                fs::remove_dir_all(root).unwrap();
                continue;
            }
            assert!(source.poll_remote_replay_transport().unwrap());
            assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: false })
            ));
            assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
            assert!(target.playlist_browse_snapshot(playlist).unwrap().ids.is_empty());

            assert!(source.replay_remote_restore_auto_at(&root, true).unwrap());
            let mut progress = RestoreProgress::default();
            target.poll_queued_restores(&unrelated, &mut progress).unwrap();
            assert_eq!(progress.received, 1);
            target.poll_restore_confirmations(&mut progress).unwrap();
            let source_id = source.collection_id().unwrap();
            drop(source);
            let source = Library::open_selected(&root, Some(source_id), false).unwrap();
            assert!(!source.has_pending_remote_history());
            source.poll_restore_confirmations(&mut RestoreProgress::default()).unwrap();
            target.poll_restore_confirmations(&mut RestoreProgress::default()).unwrap();
            target.poll_queued_restores(&unrelated, &mut RestoreProgress::default()).unwrap();
            assert_eq!(target.playlist_browse_snapshot(playlist).unwrap().ids, vec![ids[0], ids[2]]);
            assert_eq!(target.active_playlist_id(), Some(active));
            assert_eq!(target.snapshot(), &unrelated);
            let remaining = source.trash_records().unwrap();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].id, record.id);
            let TrashContent::Items { removed, .. } = &remaining[0].content else { panic!("Expected item deletion") };
            assert_eq!(removed, &vec![ids[1]]);
            drop(target);
            drop(source);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn trash_remote_restore_redo_partial_automatic_dispatch() {
        use crate::playlist::collections::trash::{QueuedRestoreTarget, TrashContent};
        let root = std::env::temp_dir().join(format!("mavplayer-restore-redo-partial-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.set_autosave(true);
        let mut before = snapshot("first.mp4", 10.0);
        for name in ["second.mp4", "third.mp4"] {
            before.sources.push(MediaSource::File(root.join(name)));
            before.ids.push(PlaylistItemId::new());
        }
        let ids = before.ids.clone();
        source.capture(before.clone(), true, true);
        source.flush().unwrap();
        assert!(source.trash_delete_items(before, &ids).unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        target.create("Unrelated".into());
        let unrelated = snapshot("unrelated.mp4", 0.0);
        target.capture(unrelated.clone(), true, true);
        target.flush().unwrap();
        let active = target.active_playlist_id().unwrap();
        assert!(matches!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Items { playlist, selected: vec![ids[2], ids[0]] },
                )
                .unwrap(),
            RestoreOutcome::Queued(_)
        ));
        let sequence = source.collection_history_sequence(false);
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&unrelated, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        target.poll_restore_confirmations(&mut progress).unwrap();
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert_eq!(target.playlist_browse_snapshot(playlist).unwrap().ids, vec![ids[0], ids[2]]);
        assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
        assert!(target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(source.poll_remote_replay_transport().unwrap());
        assert!(!target.poll_playlist_copy_replays(None).unwrap().0);
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Committed { redo: false })
        ));
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert!(target.playlist_browse_snapshot(playlist).unwrap().ids.is_empty());

        // An active destination with unsaved changes must still be rejected.
        assert!(target.switch(target.playlist_index(playlist).unwrap()));
        target.flush().unwrap();
        assert!(source.replay_remote_restore_auto_at(&root, true).unwrap());
        let rejected = source.pending_restore_redo_request().unwrap().unwrap();
        let live = snapshot("unsaved.mp4", 0.0);
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        assert_eq!(progress.received, 0);
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert_eq!(progress.rejected, 1);
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Rejected { redo: true, .. })
        ));
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        assert!(target.playlist_browse_snapshot(playlist).unwrap().ids.is_empty());
        target.poll_restore_confirmations(&mut progress).unwrap();

        // The rejected attempt does not consume history; a new request can
        // succeed against the unchanged saved destination, preserving the subset.
        assert!(target.switch(target.playlist_index(active).unwrap()));
        target.flush().unwrap();
        assert!(source.replay_remote_restore_auto_at(&root, true).unwrap());
        let request = source.pending_restore_redo_request().unwrap().unwrap();
        assert_ne!(request.operation, rejected.operation);
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&unrelated, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        assert_eq!(progress.history_changed_playlists, vec![playlist]);
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        // Reopening the target after a durable receipt but before confirmation
        // must not apply the restored items a second time.
        drop(target);
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        target.poll_restore_confirmations(&mut progress).unwrap();
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert!(matches!(
            source.poll_remote_history_completion().unwrap(),
            Some(RemoteHistoryCompletion::Committed { redo: true })
        ));
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(!source.has_pending_remote_history());
        assert_eq!(target.playlist_browse_snapshot(playlist).unwrap().ids, vec![ids[0], ids[2]]);
        assert_eq!(target.active_playlist_id(), Some(active));
        assert_eq!(target.snapshot(), &unrelated);
        let remaining = source.trash_records().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, record.id);
        let TrashContent::Items { removed, .. } = &remaining[0].content else { panic!("Expected item deletion") };
        assert_eq!(removed, &vec![ids[1]]);
        target.poll_queued_restores(&unrelated, &mut RestoreProgress::default()).unwrap();
        assert!(source.poll_remote_history_completion().unwrap().is_none());
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_remote_restore_active_workspace_preserves_playback() {
        use crate::playlist::collections::trash::{QueuedRestoreTarget, TrashContent};
        let root = std::env::temp_dir().join(format!("mavplayer-active-restore-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.set_autosave(true);
        let mut before = snapshot("first.mp4", 10.0);
        for name in ["second.mp4", "third.mp4"] {
            let item = snapshot(name, 0.0);
            before.sources.extend(item.sources);
            before.ids.extend(item.ids);
        }
        before.custom_titles.insert(2, "Restored title".into());
        let ids = before.ids.clone();
        source.capture(before.clone(), true, true);
        source.flush().unwrap();
        assert!(source.trash_delete_items(before, &ids).unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let playlist = target.active_playlist_id().unwrap();
        let existing = snapshot("existing.mp4", 20.0);
        target.capture(existing.clone(), true, true);
        target.flush().unwrap();
        assert!(matches!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Items { playlist, selected: vec![ids[2], ids[0]] },
                )
                .unwrap(),
            RestoreOutcome::Queued(_)
        ));
        let sequence = source.collection_history_sequence(false);
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&existing, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        assert_eq!(progress.active_added.len(), 2);
        target.poll_restore_confirmations(&mut progress).unwrap();
        source.poll_restore_confirmations(&mut progress).unwrap();
        let expected = vec![existing.ids[0], ids[0], ids[2]];
        assert_eq!(target.snapshot().ids, expected);
        let remaining = source.trash_records().unwrap();
        assert_eq!(remaining.len(), 1);
        let TrashContent::Items { removed, .. } = &remaining[0].content else { panic!("Expected item deletion") };
        assert_eq!(removed, &vec![ids[1]]);

        // Neither the current restored item nor a conflicting live draft may
        // be removed. Rejection must occur before source Trash is changed.
        let mut current = target.snapshot().clone();
        current.current = Some(1);
        let mut draft = target.snapshot().clone();
        draft.custom_titles.insert(0, "Unsaved title".into());
        for live in [&current, &draft] {
            assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
            target.poll_playlist_copy_replays(Some(live)).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Rejected { redo: false, .. })
            ));
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert_eq!(source.trash_records().unwrap(), remaining);
            assert_eq!(target.snapshot().ids, expected);
        }

        for cycle in 0..2 {
            assert!(source.replay_remote_restore_auto_at(&root, false).unwrap());
            let live = target.snapshot().clone();
            assert!(target.poll_playlist_copy_replays(Some(&live)).unwrap().0);
            let revision = target.slots[target.active].stored.as_ref().unwrap().manifest.revision;
            assert!(source.poll_remote_replay_transport().unwrap());
            assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
            assert!(source.poll_remote_history_completion().unwrap().is_none());

            // The plan is already durable. A newer playback cursor must not
            // change its saved revision, and removal must wait if unsafe.
            let mut live = target.snapshot().clone();
            live.current = Some(1);
            live.position = Some(5.0);
            target.capture(live.clone(), true, true);
            target.flush().unwrap();
            assert_eq!(target.slots[target.active].stored.as_ref().unwrap().manifest.revision, revision);
            assert!(target.poll_playlist_copy_replays(Some(&live)).unwrap().0);
            assert_eq!(target.snapshot().ids, expected);
            assert!(source.poll_remote_history_completion().unwrap().is_none());

            live.current = Some(0);
            live.position = Some(40.0 + f64::from(cycle));
            target.capture(live.clone(), true, true);
            target.flush().unwrap();
            target.poll_playlist_copy_replays(Some(&live)).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: false })
            ));
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert_eq!(target.active_playlist_id(), Some(playlist));
            assert_eq!(target.snapshot().ids, existing.ids);
            assert_eq!(target.snapshot().current, Some(0));
            assert_eq!(target.snapshot().position, live.position);
            assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);

            assert!(source.replay_remote_restore_auto_at(&root, true).unwrap());
            let mut live = target.snapshot().clone();
            live.position = Some(60.0 + f64::from(cycle));
            let mut progress = RestoreProgress::default();
            target.poll_queued_restores(&live, &mut progress).unwrap();
            assert_eq!(progress.received, 1);
            assert_eq!(progress.active_added.len(), 2);
            assert!(progress.active_reconciled);
            assert_eq!(progress.history_changed_playlists, vec![playlist]);
            assert!(source.poll_remote_history_completion().unwrap().is_none());
            target.poll_restore_confirmations(&mut progress).unwrap();
            source.poll_restore_confirmations(&mut progress).unwrap();
            assert!(matches!(
                source.poll_remote_history_completion().unwrap(),
                Some(RemoteHistoryCompletion::Committed { redo: true })
            ));
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert_eq!(source.trash_records().unwrap(), remaining);
            assert_eq!(target.snapshot().ids, expected);
            assert_eq!(target.snapshot().current, Some(0));
            assert_eq!(target.snapshot().position, live.position);
            assert_eq!(target.snapshot().custom_titles.get(&2).map(String::as_str), Some("Restored title"));
            target.poll_restore_confirmations(&mut progress).unwrap();
        }

        // Playback cursor saving resumes after completion. A remembered active
        // playlist in an exclusively opened collection is not live playback.
        let final_snapshot = target.snapshot().clone();
        target.capture(final_snapshot.clone(), true, true);
        target.flush().unwrap();
        assert_eq!(target.slots[target.active].saved, final_snapshot);
        drop(target);
        assert!(!source.replay_remote_restore_auto_at(&root, false).unwrap());
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        assert!(!source.replay_remote_restore_auto_at(&root, true).unwrap());
        let target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(target.snapshot().ids, expected);
        assert_eq!(target.snapshot().position, final_snapshot.position);
        assert_eq!(source.trash_records().unwrap(), remaining);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_restore_history_completed_replays() {
        use crate::playlist::collections::trash::QueuedRestoreTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-completed-restore-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Deleted".into());
        source.flush().unwrap();
        let quality = ThumbnailOverrides {
            frequency: Some(crate::engine::thumbnails::ThumbnailFrequency::High),
            resolution: Some(crate::engine::thumbnails::ThumbnailResolution::Ultra),
        };
        let rules = ImportOverrides {
            filmstrip: Some(false),
            waveform_video: Some(true),
            average_color: Some(true),
            frame_difference: Some(false),
            ..Default::default()
        };
        let deleted = source.active_playlist_id().unwrap();
        source.set_playlist_thumbnail_overrides(deleted, quality).unwrap();
        source.set_playlist_import_overrides(deleted, rules).unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(matches!(
            source
                .trash_restore_to_collection_auto(
                    &root,
                    record.id,
                    destination,
                    QueuedRestoreTarget::Playlist { name: None }
                )
                .unwrap(),
            RestoreOutcome::Queued(_)
        ));
        let sequence = source.collection_history_sequence(false);
        let live = target.snapshot().clone();
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        assert_eq!(progress.received, 1);
        target.poll_restore_confirmations(&mut progress).unwrap();
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert!(source.trash_records().unwrap().is_empty());
        let err = source.replay_remote_restore_at(&root, false).unwrap_err();
        assert!(
            err.get_ref()
                .and_then(|cause| cause.downcast_ref::<CollectionAlreadyOpen>())
                .is_some_and(|busy| busy.id == destination)
        );
        assert_eq!(source.collection_history_sequence(false), sequence);
        assert!(source.collection_history_sequence(true).is_none());
        let Some(CollectionHistoryAction::RemoteRestore { receipt, .. }) =
            source.collection_history_undo.back().map(|entry| &entry.action)
        else {
            panic!("Completed restore must be promoted while the destination is open");
        };
        let promoted: CrossRestoreResult = serde_json::from_slice(receipt).unwrap();
        assert_eq!(promoted.original, record);
        assert_eq!(promoted.destination, destination);
        assert_eq!(promoted.after.id, deleted);
        assert_eq!(promoted.after.thumbnail_quality, quality);
        assert_eq!(promoted.after.import_rules, rules);
        assert_eq!(target.playlist_browse_snapshot(deleted).unwrap().thumbnail_quality, quality);
        assert_eq!(target.playlist_browse_snapshot(deleted).unwrap().import_rules, rules);
        assert_eq!(target.playlist_index(deleted), Some(promoted.destination_index));
        assert!(source.trash_records().unwrap().is_empty());
        drop(target);
        for _ in 0..3 {
            source.replay_remote_restore_at(&root, false).unwrap();
            assert_eq!(source.collection_history_sequence(true), sequence);
            assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert!(target.playlist_index(deleted).is_none());
            drop(target);
            source.replay_remote_restore_at(&root, true).unwrap();
            let target = Library::open_selected(&root, Some(destination), false).unwrap();
            assert_eq!(target.playlist_browse_snapshot(deleted).unwrap().thumbnail_quality, quality);
            assert_eq!(target.playlist_browse_snapshot(deleted).unwrap().import_rules, rules);
            drop(target);
            assert_eq!(source.collection_history_sequence(false), sequence);
            assert!(source.trash_records().unwrap().is_empty());
        }
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_restore_history_cancels_and_requeues() {
        use crate::playlist::collections::trash::QueuedRestoreTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-restore-history-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Deleted".into());
        source.flush().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let outcome = source
            .trash_restore_to_collection_auto(
                &root,
                record.id,
                destination,
                QueuedRestoreTarget::Playlist { name: None },
            )
            .unwrap();
        let RestoreOutcome::Queued(operation) = outcome else { panic!("Expected queued restoration") };
        assert!(source.collection_history_is_remote_restore(false));
        assert!(source.replay_remote_restore_at(&root, false).is_err());
        assert!(source.collection_history_is_remote_restore(false));
        let sequence = source.collection_history_sequence(false).unwrap();
        assert!(!source.poll_deferred_restore_undo(Some(sequence + 1)).unwrap());
        assert!(source.has_deferred_restore_undo());
        let live = target.snapshot().clone();
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        assert_eq!(progress.received, 0);
        assert_eq!(target.slots.len(), 1);
        // Import skips cancelled requests; the separate destination confirmation
        // phase publishes the durable cancellation decision.
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert!(!source.poll_deferred_restore_undo(Some(sequence)).unwrap());
        assert!(source.has_deferred_restore_undo());
        target.poll_restore_confirmations(&mut progress).unwrap();
        source.poll_restore_confirmations(&mut progress).unwrap();
        assert_eq!(progress.cancelled, 1);
        assert_eq!(progress.finished, 0);
        assert_eq!(progress.rejected, 0);
        assert!(source.has_deferred_restore_undo());
        let sequence = source.collection_history_sequence(false);
        assert!(source.poll_deferred_restore_undo(sequence).unwrap());
        assert!(!source.has_deferred_restore_undo());
        assert!(!source.poll_deferred_restore_undo(sequence).unwrap());
        assert!(source.collection_history_is_remote_restore(true));
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        source.replay_remote_restore_at(&root, true).unwrap();
        let next = source.restore_request_summary().unwrap();
        assert_eq!(next.len(), 1);
        assert_ne!(next[0].operation, operation);
        assert!(source.collection_history_is_remote_restore(false));
        drop(target);
        drop(source);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_cancellation_and_rejection_keep_deleted_playlist() {
        use crate::playlist::collections::trash::QueuedRestoreTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-queued-cancel-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Deleted".into());
        source.flush().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let paths = CollectionPaths::new(&root);
        let kind = QueuedRestoreTarget::Playlist { name: None };
        let operation = source.trash_enqueue_restore(&root, record.id, destination, kind.clone()).unwrap();
        let outgoing = source.restore_request_summary().unwrap();
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].operation, operation);
        assert_eq!(outgoing[0].deletion, record.id);
        assert!(!outgoing[0].inbound && outgoing[0].can_cancel);
        assert!(outgoing[0].label.contains("Destination"));
        let incoming = target.restore_request_summary().unwrap();
        assert_eq!(incoming.len(), 1);
        assert!(incoming[0].inbound && incoming[0].can_cancel);
        let inbox = paths.collection_dir(destination).join("inbox").join(format!("{operation}.restore-request"));
        // Simulate a crash before initial publication; cancellation must still
        // reach the destination with the original operation ID.
        fs::remove_file(&inbox).unwrap();
        assert!(source.restore_request_summary().unwrap()[0].status.contains("deliver"));
        assert!(source.cancel_pending_restore(false, operation).unwrap());
        assert!(inbox.exists());
        let outgoing = source.restore_request_summary().unwrap();
        assert!(!outgoing[0].can_cancel);
        assert!(outgoing[0].status.contains("Cancellation requested"));
        assert!(source.cancel_pending_restore(false, operation).unwrap());
        let live = target.snapshot().clone();
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        assert_eq!(progress.received, 0);
        assert_eq!(target.slots.len(), 1);
        target.poll_restore_confirmations(&mut progress).unwrap();
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        let mut source_progress = RestoreProgress::default();
        source.poll_restore_confirmations(&mut source_progress).unwrap();
        assert_eq!(source_progress.cancelled, 1);
        assert_eq!(source_progress.rejected, 0);
        assert_eq!(source_progress.finished, 0);
        target.poll_restore_confirmations(&mut progress).unwrap();
        assert!(!inbox.exists());
        assert!(!inbox.with_extension("restore-cancel").exists());
        assert!(!source.cancel_pending_restore(false, operation).unwrap());
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        assert!(source.restore_request_summary().unwrap().is_empty());
        assert!(target.restore_request_summary().unwrap().is_empty());
        // Retry the same deletion with a fresh operation, then reject at the destination.
        let next = source.trash_enqueue_restore(&root, record.id, destination, kind).unwrap();
        assert_ne!(operation, next);
        assert!(target.cancel_pending_restore(true, next).unwrap());
        source.poll_restore_confirmations(&mut source_progress).unwrap();
        assert_eq!(source_progress.cancelled, 1);
        assert_eq!(source_progress.rejected, 1);
        target.poll_restore_confirmations(&mut progress).unwrap();
        assert_eq!(source.trash_records().unwrap(), vec![record]);
        assert_eq!(target.slots.len(), 1);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_queued_destination_name_conflict_leaves_request_uncommitted() {
        use crate::playlist::collections::trash::QueuedRestoreTarget;
        let root = std::env::temp_dir().join(format!("mavplayer-queued-destination-conflict-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Deleted".into());
        source.flush().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let mut target = Library::open_selected(&root, Some(destination), false).unwrap();
        let operation = source
            .trash_enqueue_restore(
                &root,
                record.id,
                destination,
                QueuedRestoreTarget::Playlist { name: Some("default playlist".into()) },
            )
            .unwrap();
        let paths = CollectionPaths::new(&root);
        let inbox = paths.collection_dir(destination).join("inbox").join(format!("{operation}.restore-request"));
        let live = target.snapshot().clone();
        let mut progress = RestoreProgress::default();
        target.poll_queued_restores(&live, &mut progress).unwrap();
        assert_eq!(progress.received, 0);
        assert!(progress.notice.is_some());
        assert!(target.writable);
        assert_eq!(target.slots.len(), 1);
        assert!(inbox.is_file());
        assert!(!inbox.with_extension("restore-receipt").exists());
        let incoming = target.restore_request_summary().unwrap();
        assert_eq!(incoming.len(), 1);
        assert!(incoming[0].can_cancel);
        assert!(incoming[0].status.contains("already in use"));
        assert_eq!(source.trash_records().unwrap(), vec![record]);
        drop(target);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_cross_collection_playlist_restores_identity_and_artwork() {
        let root = std::env::temp_dir().join(format!("mavplayer-cross-playlist-{}", uuid::Uuid::new_v4()));
        let mut source = Library::open(&root).unwrap();
        source.create("Deleted".into());
        let mut saved = snapshot("film.mp4", 12.0);
        saved.artwork = Some(sample_artwork());
        saved.thumbnail_quality.resolution = Some(crate::engine::thumbnails::ThumbnailResolution::Ultra);
        source.capture(saved.clone(), true, true);
        source.flush().unwrap();
        let deleted = source.active_playlist_id().unwrap();
        assert!(source.delete_active().unwrap());
        let record = source.trash_records().unwrap().remove(0);
        let destination = Library::create_collection(&root, "Destination").unwrap();
        let opened = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(source.trash_restore_playlist_with_result(&root, record.id, destination, None).is_err());
        assert_eq!(source.trash_records().unwrap().len(), 1);
        drop(opened);
        let result =
            source.trash_restore_playlist_with_result(&root, record.id, destination, Some("Restored")).unwrap();
        source.record_remote_restore(&result).unwrap();
        let sequence = source.collection_history_sequence(false);
        assert_eq!(result.original, record);
        assert_eq!(result.destination, destination);
        assert_eq!(result.destination_index, 1);
        assert!(result.before.is_none());
        assert_eq!(result.after.id, deleted);
        assert_eq!(result.after.name, "Restored");
        assert_eq!(result.after.thumbnail_quality, saved.thumbnail_quality);
        assert!(source.trash_records().unwrap().is_empty());
        assert!(source.trash_restore_playlist_with_result(&root, record.id, destination, None).is_err());
        let opened = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(opened.active, 0);
        assert_eq!(opened.slots[1].id, deleted);
        assert_eq!(opened.slots[1].name, "Restored");
        assert_eq!(opened.slots[1].stored.as_ref().unwrap().manifest, result.after);
        let paths = CollectionPaths::new(&root);
        let active = opened.active_playlist_id();
        let live = opened.slots[1].stored.as_ref().unwrap().manifest.clone();
        assert!(result.plan_destination_removal(&live).unwrap().is_none());
        assert!(source.replay_remote_restore_at(&root, false).is_err());
        assert_eq!(source.collection_history_sequence(false), sequence);
        drop(opened);
        source.replay_remote_restore_at(&root, false).unwrap();
        assert_eq!(source.collection_history_sequence(true), sequence);
        assert_eq!(source.trash_records().unwrap(), vec![record.clone()]);
        let opened = Library::open_selected(&root, Some(destination), false).unwrap();
        assert_eq!(opened.active_playlist_id(), active);
        assert!(opened.playlist_index(deleted).is_none());
        assert!(!paths.playlist_manifest(destination, deleted).exists());
        assert!(!paths.playlist_m3u8(destination, deleted).exists());
        drop(opened);
        source.replay_remote_restore_at(&root, true).unwrap();
        assert_eq!(source.collection_history_sequence(false), sequence);
        for _ in 0..2 {
            source.replay_remote_restore_at(&root, false).unwrap();
            source.replay_remote_restore_at(&root, true).unwrap();
        }
        let mut opened = Library::open_selected(&root, Some(destination), false).unwrap();
        assert!(opened.switch(1));
        assert_eq!(opened.snapshot(), &saved);
        drop(opened);
        drop(source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inactive_playlist_management_delete_and_restore() {
        let root = std::env::temp_dir().join(format!("mavplayer-inactive-delete-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let id = lib.active_playlist_id().unwrap();
        let mut saved = snapshot("deleted.mp4", 12.0);
        saved.artwork = Some(sample_artwork());
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        lib.create("Playing".into());
        lib.capture(snapshot("playing.mp4", 20.0), true, true);
        lib.flush().unwrap();
        let active = lib.active_playlist_id();
        lib.set_autosave(false);
        lib.flush().unwrap();
        let playing = snapshot("unsaved.mp4", 25.0);
        lib.capture(playing.clone(), true, false);
        let mut draft = saved.clone();
        draft.custom_titles.insert(0, "Unsaved".into());
        lib.slots[0].draft = Some(draft.clone());
        assert!(lib.delete_inactive(id).is_err());
        assert_eq!(lib.playlist_browse_snapshot(id), Some(&draft));
        assert!(lib.trash_records().unwrap().is_empty());
        lib.slots[0].draft = None;
        assert!(lib.delete_inactive(active.unwrap()).is_err());
        assert!(lib.delete_inactive(id).unwrap());
        assert_eq!(lib.active_playlist_id(), active);
        assert_eq!(lib.snapshot(), &playing);
        assert!(lib.playlist_index(id).is_none());
        let records = lib.trash_records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(lib.trash_restore_playlist(records[0].id).unwrap(), id);
        assert_eq!(lib.playlist_index(id), Some(0));
        assert_eq!(lib.playlist_browse_snapshot(id), Some(&saved));
        assert_eq!(lib.active_playlist_id(), active);
        assert_eq!(lib.snapshot(), &playing);
        drop(lib);
        let reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.active_playlist_id(), active);
        assert_eq!(reopened.playlist_browse_snapshot(id), Some(&saved));
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_restore_playlist_preserves_active_and_identity() {
        let root = std::env::temp_dir().join(format!("mavplayer-restore-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let first = lib.active_playlist_id().unwrap();
        lib.create("Second".into());
        lib.capture(snapshot("second.mp4", 20.0), true, true);
        lib.flush().unwrap();
        let deleted = lib.active_playlist_id().unwrap();
        let collection = lib.collection_id().unwrap();
        let saved = lib.snapshot().clone();
        assert!(lib.delete_active().unwrap());
        let paths = CollectionPaths::new(&root);
        let trash = crate::playlist::collections::trash::TrashStore::new(&paths, collection);
        let record = trash.list().unwrap().remove(0).1;
        assert_eq!(lib.trash_restore_playlist(record.id).unwrap(), deleted);
        assert_eq!(lib.active_playlist_id(), Some(first));
        assert_eq!(lib.slots[1].snapshot(), &saved);
        assert!(trash.list().unwrap().is_empty());
        assert!(lib.trash_restore_playlist(record.id).is_err());
        drop(lib);
        let mut reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.active_playlist_id(), Some(first));
        assert!(reopened.switch(1));
        assert_eq!(reopened.active_playlist_id(), Some(deleted));
        assert_eq!(reopened.snapshot(), &saved);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trash_whole_restore_history_preserves_identity_and_active_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-whole-undo-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let first = lib.active_playlist_id().unwrap();
        lib.create("Second".into());
        lib.capture(snapshot("second.mp4", 20.0), true, true);
        lib.flush().unwrap();
        let id = lib.active_playlist_id().unwrap();
        let saved = lib.snapshot().clone();
        assert!(lib.delete_active().unwrap());
        lib.set_autosave(false);
        lib.flush().unwrap();
        let draft = snapshot("unsaved.mp4", 12.0);
        lib.capture(draft.clone(), true, false);
        let original = lib.trash_records().unwrap().remove(0);
        assert_eq!(lib.trash_restore_playlist_as(original.id, Some("Renamed")).unwrap(), id);
        let mut history = lib.whole_restore_history(id, original.id).unwrap();
        for _ in 0..2 {
            history.deletion = lib.replay_whole_restore(&history, false).unwrap();
            assert!(lib.playlist_index(id).is_none());
            let records = lib.trash_records().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].id, history.deletion.unwrap());
            assert_eq!(records[0].restore_origin, Some(history.origin));
            assert_eq!(lib.active_playlist_id(), Some(first));
            assert_eq!(lib.snapshot(), &draft);
            history.deletion = lib.replay_whole_restore(&history, true).unwrap();
            assert!(history.deletion.is_none());
            assert_eq!(lib.playlist_index(id), Some(history.index));
            assert_eq!(lib.playlist_browse_name(id), Some("Renamed"));
            assert_eq!(lib.playlist_browse_snapshot(id), Some(&saved));
            assert_eq!(lib.snapshot(), &draft);
        }
        // A modified restored playlist must not be removed by stale history.
        lib.slots[history.index].draft = Some(snapshot("modified.mp4", 0.0));
        assert!(lib.replay_whole_restore(&history, false).is_err());
        lib.slots[history.index].draft = None;
        history.deletion = lib.replay_whole_restore(&history, false).unwrap();
        drop(lib);
        let mut reopened = Library::open(&root).unwrap();
        assert_eq!(reopened.active_playlist_id(), Some(first));
        assert!(reopened.playlist_index(id).is_none());
        assert!(reopened.trash_records().unwrap().iter().any(|r| Some(r.id) == history.deletion));
        assert_eq!(reopened.replay_whole_restore(&history, true).unwrap(), None);
        assert_eq!(reopened.playlist_browse_snapshot(id), Some(&saved));
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleted_playlist_is_not_reopened() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let first = snapshot("first.mp4", 10.0);
        lib.capture(first.clone(), true, true);
        lib.create("Second".into());
        lib.capture(snapshot("second.mp4", 20.0), true, true);
        lib.flush().unwrap();
        let deleted = lib.active_playlist_id().unwrap();
        let collection = lib.collection_id().unwrap();
        assert!(lib.delete_active().unwrap());
        lib.flush().unwrap();
        let paths = CollectionPaths::new(&root);
        let records = crate::playlist::collections::trash::TrashStore::new(&paths, collection).list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, crate::playlist::collections::trash::TrashState::Committed);
        assert_eq!(records[0].1.playlist().id, deleted);
        assert!(paths.playlist_manifest(collection, deleted).exists());
        drop(lib);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.slots.len(), 1);
        assert_eq!(restored.snapshot(), &first);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn playlist_add_history_does_not_create_trash() {
        for autosave in [true, false] {
            let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            let base = snapshot("first.mp4", 10.0);
            lib.capture(base.clone(), true, true);
            lib.flush().unwrap();
            lib.set_autosave(autosave);
            lib.flush().unwrap();
            let mut added = base.clone();
            let entry = snapshot("second.mp4", 0.0).entry_at(0);
            let ids = [entry.id];
            added.append_entries(&[entry]);
            lib.replay_addition(added.clone(), base.clone(), &ids).unwrap();
            assert_eq!(lib.snapshot(), &base);
            lib.replay_addition(base.clone(), added.clone(), &ids).unwrap();
            assert_eq!(lib.snapshot(), &added);
            assert!(lib.trash_records().unwrap().is_empty());
            drop(lib);
            let lib = Library::open(&root).unwrap();
            assert_eq!(lib.snapshot(), if autosave { &added } else { &base });
            assert!(lib.trash_records().unwrap().is_empty());
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn playlist_rename_history_preserves_manual_draft() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let saved = snapshot("first.mp4", 10.0);
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        lib.set_autosave(false);
        lib.flush().unwrap();
        let old = lib.name().to_owned();
        let id = lib.active_playlist_id();
        let mut draft = saved.clone();
        draft.custom_titles.insert(0, "Unsaved".into());
        lib.capture(draft.clone(), true, false);
        assert!(lib.rename_active_recorded(&old, "Renamed").unwrap());
        assert!(!lib.rename_active_recorded("Renamed", "Renamed").unwrap());
        assert!(lib.rename_active_recorded(&old, "Wrong").is_err());
        assert!(lib.rename_active_recorded("Renamed", &old).unwrap());
        assert!(lib.rename_active_recorded(&old, "Renamed").unwrap());
        assert_eq!(lib.snapshot(), &draft);
        assert_eq!(lib.active_playlist_id(), id);
        drop(lib);
        let lib = Library::open(&root).unwrap();
        assert_eq!(lib.name(), "Renamed");
        assert_eq!(lib.snapshot(), &saved);
        assert_eq!(lib.active_playlist_id(), id);
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inactive_playlist_management_rename_preserves_draft_and_global_history() {
        let root = std::env::temp_dir().join(format!("mavplayer-inactive-management-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let saved = snapshot("first.mp4", 10.0);
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        lib.change_autosave(saved.clone(), false).unwrap();
        let owner = lib.active_playlist_id().unwrap();
        let original = lib.name().to_owned();
        let mut draft = saved.clone();
        draft.custom_titles.insert(0, "Unsaved".into());
        lib.capture(draft.clone(), true, false);
        lib.create("Active".into());
        lib.flush().unwrap();
        let active = lib.active_playlist_id();
        let active_snapshot = lib.snapshot().clone();
        let mut runtime = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        runtime.insert_recorded(0, vec![MediaSource::File(PathBuf::from("active.mp4"))]);
        let mut parked = Vec::new();
        let mut seen = 0;
        assert!(invalidate_global_redo(&mut seen, &mut runtime, &mut lib, &mut parked));
        assert!(runtime.undo_reorder());
        assert!(runtime.history_sequence(true).is_some());
        assert!(lib.rename_inactive_recorded(owner, "Active", None).is_err());
        assert!(!invalidate_global_redo(&mut seen, &mut runtime, &mut lib, &mut parked));
        assert!(runtime.history_sequence(true).is_some());
        let (first, working, history) = lib.rename_inactive_recorded(owner, "First rename", None).unwrap().unwrap();
        assert_eq!(working, draft);
        assert!(invalidate_global_redo(&mut seen, &mut runtime, &mut lib, &mut parked));
        assert!(runtime.history_sequence(true).is_none());
        let seq = history.history_sequence(false).unwrap();
        let (second, working, history) =
            lib.rename_inactive_recorded(owner, "Second rename", Some((&first, &working, &history))).unwrap().unwrap();
        assert!(history.history_sequence(false).unwrap() > seq);
        assert!(lib.rename_inactive_recorded(owner, &second, Some((&second, &working, &history))).unwrap().is_none());
        let (name, history) = lib.replay_parked_rename(owner, &second, &working, &history, false).unwrap();
        assert_eq!(name, first);
        let (name, history) = lib.replay_parked_rename(owner, &name, &working, &history, false).unwrap();
        assert_eq!(name, original);
        let (name, history) = lib.replay_parked_rename(owner, &name, &working, &history, true).unwrap();
        let (name, _) = lib.replay_parked_rename(owner, &name, &working, &history, true).unwrap();
        assert_eq!(name, second);
        assert_eq!(lib.active_playlist_id(), active);
        assert_eq!(lib.snapshot(), &active_snapshot);
        let slot = &lib.slots[lib.playlist_index(owner).unwrap()];
        assert_eq!(slot.snapshot(), &draft);
        assert_eq!(slot.saved, saved);
        drop(lib);
        let lib = Library::open(&root).unwrap();
        assert_eq!(lib.playlist_browse_name(owner), Some(second.as_str()));
        assert_eq!(lib.playlist_browse_snapshot(owner), Some(&saved));
        assert_eq!(lib.active_playlist_id(), active);
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inactive_parked_rename_preserves_draft_and_history() {
        let root = std::env::temp_dir().join(format!("mavplayer-parked-rename-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let saved = snapshot("first.mp4", 10.0);
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        lib.change_autosave(saved.clone(), false).unwrap();
        let owner = lib.active_playlist_id().unwrap();
        let old = lib.name().to_owned();
        let mut draft = saved.clone();
        draft.custom_titles.insert(0, "Unsaved".into());
        lib.capture(draft.clone(), true, false);
        assert!(lib.rename_active_recorded(&old, "Renamed").unwrap());
        let mut queue = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        queue.add(draft.sources.clone());
        queue.items[0].persistent_id = draft.ids[0];
        queue.record_playlist_rename(super::super::PlaylistRenameHistory {
            playlist: owner,
            before: old.clone(),
            after: "Renamed".into(),
        });
        let history = queue.park_history(lib.draft_history_context()).unwrap();
        lib.create(old.clone());
        let active = lib.active_playlist_id();
        lib.flush().unwrap();
        assert!(lib.replay_parked_rename(owner, "Renamed", &draft, &history, false).is_err());
        assert!(lib.rename_active_recorded(&old, "Other").unwrap());
        let (name, history) = lib.replay_parked_rename(owner, "Renamed", &draft, &history, false).unwrap();
        assert_eq!(name, old);
        let (name, _) = lib.replay_parked_rename(owner, &old, &draft, &history, true).unwrap();
        assert_eq!(name, "Renamed");
        let slot = &lib.slots[lib.playlist_index(owner).unwrap()];
        assert_eq!(slot.snapshot(), &draft);
        assert_eq!(slot.saved, saved);
        assert_eq!(lib.active_playlist_id(), active);
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inactive_parked_restore_rebinds_linked_delete() {
        use crate::playlist::collections::trash::RestoreOrigin;
        for autosave in [true, false] {
            let root = std::env::temp_dir().join(format!("mavplayer-parked-restore-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            lib.set_autosave(true);
            let mut saved = snapshot("first.mp4", 10.0);
            saved.sources.push(MediaSource::File(root.join("second.mp4")));
            saved.ids.push(PlaylistItemId::new());
            saved.custom_titles.insert(1, "Restored title".into());
            saved.thumbnail_selections.insert(1, ThumbnailSelection::frame(0, 3.0).unwrap());
            lib.capture(saved.clone(), true, true);
            lib.flush().unwrap();
            let owner = lib.active_playlist_id().unwrap();
            let name = lib.name().to_owned();
            let mut queue = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
            queue.add(saved.sources.clone());
            for (i, item) in queue.items.iter_mut().enumerate() {
                item.persistent_id = saved.ids[i];
                item.custom_title = saved.custom_titles.get(&i).cloned();
                item.thumbnail_selection = saved.thumbnail_selections.get(&i).copied();
            }
            let item = queue.items[1].clone();
            let id = item.persistent_id;
            queue.remove_ids_recorded(&std::collections::HashSet::from([item.id]));
            let original = lib.trash_delete_items_tracked(saved.clone(), &[id]).unwrap().unwrap();
            queue.set_latest_history_deletion(Some(original));
            let before = queue.runtime_item_order();
            lib.trash_restore_items(original).unwrap();
            let at = queue.insert_restored(1, vec![item.source.clone()]).start;
            queue.items[at].persistent_id = id;
            queue.items[at].custom_title = item.custom_title;
            queue.items[at].thumbnail_selection = item.thumbnail_selection;
            queue.record_restoration(before, RestoreOrigin { playlist: owner, deletion: original });
            queue.record_restoration_saved_order(saved.ids.clone());
            let mut expected = lib.snapshot().clone();
            if !autosave {
                lib.change_autosave(expected.clone(), false).unwrap();
            }
            let mut history = queue.park_history(lib.draft_history_context()).unwrap();
            lib.create("Other".into());
            let active = snapshot("playing.mp4", 25.0);
            lib.capture(active.clone(), true, true);
            lib.flush().unwrap();
            let active_id = lib.active_playlist_id();
            for _ in 0..2 {
                for (redo, present) in [(false, false), (false, true), (true, false), (true, true)] {
                    let (next, parked) =
                        lib.replay_parked_local_history(owner, &name, &expected, &history, redo).unwrap();
                    assert_eq!(next.ids.contains(&id), present);
                    if present {
                        assert!(next.same_contents(&saved));
                        assert!(lib.trash_records().unwrap().is_empty());
                    } else {
                        let records = lib.trash_records().unwrap();
                        assert_eq!(records.len(), 1);
                        assert_ne!(records[0].id, original);
                    }
                    assert_eq!(lib.active_playlist_id(), active_id);
                    assert_eq!(lib.snapshot(), &active);
                    expected = next;
                    history = parked.unwrap();
                }
            }
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn inactive_parked_saved_delete_replays_with_replacement_record() {
        for autosave in [true, false] {
            let root = std::env::temp_dir().join(format!("mavplayer-parked-saved-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            lib.set_autosave(true);
            let mut saved = snapshot("first.mp4", 10.0);
            saved.sources.push(MediaSource::File(root.join("second.mp4")));
            saved.ids.push(PlaylistItemId::new());
            saved.custom_titles.insert(1, "Saved title".into());
            saved.thumbnail_selections.insert(1, ThumbnailSelection::frame(0, 3.0).unwrap());
            lib.capture(saved.clone(), true, true);
            lib.flush().unwrap();
            let owner = lib.active_playlist_id().unwrap();
            let name = lib.name().to_owned();
            let mut queue = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
            queue.add(saved.sources.clone());
            for (i, item) in queue.items.iter_mut().enumerate() {
                item.persistent_id = saved.ids[i];
                item.custom_title = saved.custom_titles.get(&i).cloned();
                item.thumbnail_selection = saved.thumbnail_selections.get(&i).copied();
            }
            let deleted = saved.ids[1];
            let runtime_id = queue.items[1].id;
            queue.remove_ids_recorded(&std::collections::HashSet::from([runtime_id]));
            let mut receipt = lib.trash_delete_items_tracked(saved.clone(), &[deleted]).unwrap().unwrap();
            queue.set_latest_history_deletion(Some(receipt));
            let mut expected = lib.snapshot().clone();
            if !autosave {
                lib.change_autosave(expected.clone(), false).unwrap();
            }
            let mut history = queue.park_history(lib.draft_history_context()).unwrap();
            lib.create("Other".into());
            let active = snapshot("playing.mp4", 25.0);
            lib.capture(active.clone(), true, true);
            lib.flush().unwrap();
            let active_id = lib.active_playlist_id();
            let index = lib.playlist_index(owner).unwrap();
            for redo in [false, true, false, true] {
                let (next, parked) = lib.replay_parked_local_history(owner, &name, &expected, &history, redo).unwrap();
                assert_eq!(next.ids.contains(&deleted), !redo);
                assert!(next.same_contents(&lib.slots[index].saved));
                history = parked.unwrap();
                expected = next;
                let records = lib.trash_records().unwrap();
                if redo {
                    assert_eq!(records.len(), 1);
                    assert_ne!(records[0].id, receipt);
                    receipt = records[0].id;
                } else {
                    assert!(records.is_empty());
                    assert_eq!(expected.custom_titles.get(&1).map(String::as_str), Some("Saved title"));
                    assert_eq!(expected.thumbnail_selections.get(&1), saved.thumbnail_selections.get(&1));
                }
                assert_eq!(lib.active_playlist_id(), active_id);
                assert_eq!(lib.snapshot(), &active);
            }
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn inactive_playlist_management_save_reconciles_draft_delete() {
        for enable in [false, true] {
            let root = std::env::temp_dir().join(format!("mavplayer-parked-delete-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            let mut saved = snapshot("first.mp4", 10.0);
            saved.sources.push(MediaSource::File(root.join("second.mp4")));
            saved.ids.push(PlaylistItemId::new());
            saved.custom_titles.insert(1, "Saved title".into());
            saved.thumbnail_selections.insert(1, ThumbnailSelection::frame(0, 3.0).unwrap());
            lib.capture(saved.clone(), true, true);
            lib.flush().unwrap();
            lib.change_autosave(saved.clone(), false).unwrap();
            let owner = lib.active_playlist_id().unwrap();
            let name = lib.name().to_owned();
            let mut queue = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
            queue.add(saved.sources.clone());
            for (i, item) in queue.items.iter_mut().enumerate() {
                item.persistent_id = saved.ids[i];
                item.custom_title = saved.custom_titles.get(&i).cloned();
                item.thumbnail_selection = saved.thumbnail_selections.get(&i).copied();
            }
            let deleted = saved.ids[1];
            let runtime_id = queue.items[1].id;
            queue.remove_ids_recorded(&std::collections::HashSet::from([runtime_id]));
            assert_eq!(lib.trash_delete_items_tracked(saved.clone(), &[deleted]).unwrap(), None);
            let mut draft = saved.clone();
            draft.sources.pop();
            draft.ids.pop();
            draft.custom_titles.clear();
            draft.thumbnail_selections.clear();
            lib.capture(draft.clone(), true, false);
            let mut history = queue.park_history(lib.draft_history_context()).unwrap();
            lib.create("Other".into());
            let active = snapshot("playing.mp4", 25.0);
            lib.capture(active.clone(), true, true);
            lib.flush().unwrap();
            let active_id = lib.active_playlist_id();
            let index = lib.playlist_index(owner).unwrap();
            let receipt = lib.save_inactive_workspace(owner, enable.then_some(true)).unwrap().unwrap();
            history.reconcile_saved_draft_deletion(Some(&receipt));
            assert_eq!(lib.slots[index].saved, draft);
            assert_eq!(lib.slots[index].autosave, enable);
            assert!(lib.slots[index].draft_deleted.is_empty());
            assert!(history.history_sequence(false).is_some());
            assert_eq!(lib.trash_records().unwrap().len(), 1);
            let (restored, next) = lib.replay_parked_local_history(owner, &name, &draft, &history, false).unwrap();
            assert_eq!(restored, saved);
            let (removed, _) = lib.replay_parked_local_history(owner, &name, &restored, &next.unwrap(), true).unwrap();
            assert_eq!(removed, draft);
            assert_eq!(lib.active_playlist_id(), active_id);
            assert_eq!(lib.snapshot(), &active);
            if enable {
                assert!(lib.save_inactive_workspace(owner, Some(false)).unwrap().is_none());
                assert!(!lib.slots[index].autosave);
            }
            drop(lib);
            let lib = Library::open(&root).unwrap();
            assert_eq!(lib.playlist_browse_snapshot(owner), Some(&draft));
            assert_eq!(lib.active_playlist_id(), active_id);
            assert!(!lib.slots[lib.playlist_index(owner).unwrap()].autosave);
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn inactive_parked_draft_delete_replays_without_trash() {
        let root = std::env::temp_dir().join(format!("mavplayer-parked-delete-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let mut saved = snapshot("first.mp4", 10.0);
        saved.sources.push(MediaSource::File(root.join("second.mp4")));
        saved.ids.push(PlaylistItemId::new());
        saved.custom_titles.insert(1, "Saved title".into());
        saved.thumbnail_selections.insert(1, ThumbnailSelection::frame(0, 3.0).unwrap());
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        lib.change_autosave(saved.clone(), false).unwrap();
        let owner = lib.active_playlist_id().unwrap();
        let name = lib.name().to_owned();
        let mut queue = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
        queue.add(saved.sources.clone());
        for (i, item) in queue.items.iter_mut().enumerate() {
            item.persistent_id = saved.ids[i];
            item.custom_title = saved.custom_titles.get(&i).cloned();
            item.thumbnail_selection = saved.thumbnail_selections.get(&i).copied();
        }
        let deleted = saved.ids[1];
        let runtime_id = queue.items[1].id;
        queue.remove_ids_recorded(&std::collections::HashSet::from([runtime_id]));
        assert_eq!(lib.trash_delete_items_tracked(saved.clone(), &[deleted]).unwrap(), None);
        let mut draft = saved.clone();
        draft.sources.pop();
        draft.ids.pop();
        draft.custom_titles.clear();
        draft.thumbnail_selections.clear();
        lib.capture(draft.clone(), true, false);
        let mut history = queue.park_history(lib.draft_history_context()).unwrap();
        lib.create("Other".into());
        let active = snapshot("playing.mp4", 25.0);
        lib.capture(active.clone(), true, true);
        lib.flush().unwrap();
        let active_id = lib.active_playlist_id();
        let index = lib.playlist_index(owner).unwrap();
        let mut expected = draft.clone();
        for redo in [false, true, false, true] {
            let (next, parked) = lib.replay_parked_local_history(owner, &name, &expected, &history, redo).unwrap();
            assert_eq!(&next, if redo { &draft } else { &saved });
            history = parked.unwrap();
            expected = next;
            assert_eq!(lib.slots[index].saved, saved);
            let markers = if redo { vec![deleted] } else { Vec::new() };
            assert_eq!(lib.slots[index].draft_deleted, markers);
            assert!(history.matches_draft_context(Some(&markers)));
            assert_eq!(lib.active_playlist_id(), active_id);
            assert_eq!(lib.snapshot(), &active);
            assert!(lib.trash_records().unwrap().is_empty());
        }
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inactive_parked_history_replays_and_keeps_failed_step() {
        for autosave in [true, false] {
            let root = std::env::temp_dir().join(format!("mavplayer-parked-replay-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            let base = snapshot("first.mp4", 10.0);
            let mut queue = super::super::Playlist::new(crate::settings::RepeatMode::Off, false);
            queue.add(base.sources.clone());
            queue.items[0].persistent_id = base.ids[0];
            queue.items[0].thumbnail_selection = base.thumbnail_selections.get(&0).copied();
            queue.insert_recorded(1, snapshot("second.mp4", 0.0).sources);
            let mut added = base.clone();
            added.sources.push(queue.items[1].source.clone());
            added.ids.push(queue.items[1].persistent_id);
            added.thumbnail_selections.insert(1, ThumbnailSelection::Automatic);
            let id = queue.items[1].id;
            assert!(queue.set_item_title_recorded(id, "Edited"));
            let mut edited = added.clone();
            edited.custom_titles.insert(1, "Edited".into());
            queue.move_selected(&[id], true);
            let mut reordered = edited.clone();
            reordered.sources.swap(0, 1);
            reordered.ids.swap(0, 1);
            reordered.thumbnail_selections.clear();
            reordered.thumbnail_selections.insert(0, ThumbnailSelection::Automatic);
            reordered.custom_titles.clear();
            reordered.custom_titles.insert(0, "Edited".into());
            reordered.current = Some(1);
            lib.capture(reordered.clone(), true, true);
            lib.flush().unwrap();
            lib.change_autosave(reordered.clone(), autosave).unwrap();
            let owner = lib.active_playlist_id().unwrap();
            let name = lib.name().to_owned();
            let mut history = queue.park_history(lib.draft_history_context()).unwrap();
            lib.create("Other".into());
            let active = snapshot("playing.mp4", 25.0);
            lib.capture(active.clone(), true, true);
            lib.flush().unwrap();
            let active_id = lib.active_playlist_id();
            assert!(lib.replay_parked_local_history(owner, "Wrong name", &reordered, &history, false).is_err());
            let mut expected = reordered.clone();
            for (redo, target) in
                [(false, &edited), (false, &added), (false, &base), (true, &added), (true, &edited), (true, &reordered)]
            {
                let (next, parked) = lib.replay_parked_local_history(owner, &name, &expected, &history, redo).unwrap();
                assert_eq!(&next, target);
                history = parked.unwrap();
                expected = next;
                assert_eq!(lib.active_playlist_id(), active_id);
                assert_eq!(lib.snapshot(), &active);
                assert!(lib.trash_records().unwrap().is_empty());
            }
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn inactive_playlist_management_clear_undo_redo() {
        for autosave in [true, false] {
            let root = std::env::temp_dir().join(format!("mavplayer-inactive-clear-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            lib.set_autosave(true);
            let mut base = snapshot("first.mp4", 10.0);
            base.sources.push(base.sources[0].clone());
            base.ids.push(PlaylistItemId::new());
            base.custom_titles.insert(1, "Custom title".into());
            base.thumbnail_selections.insert(1, ThumbnailSelection::frame(0, 3.0).unwrap());
            lib.capture(base.clone(), true, true);
            lib.flush().unwrap();
            lib.change_autosave(base.clone(), autosave).unwrap();
            let owner = lib.active_playlist_id().unwrap();
            lib.create("Other".into());
            let active = snapshot("playing.mp4", 25.0);
            lib.capture(active.clone(), true, true);
            lib.flush().unwrap();
            let active_id = lib.active_playlist_id();
            let (name, mut expected, mut history) = lib.clear_inactive_recorded(owner, None).unwrap().unwrap();
            assert!(expected.ids.is_empty());
            assert!(lib.clear_inactive_recorded(owner, None).unwrap().is_none());
            assert_eq!(lib.trash_records().unwrap().len(), usize::from(autosave));
            for redo in [false, true, false, true] {
                let (next, parked) = lib.replay_parked_local_history(owner, &name, &expected, &history, redo).unwrap();
                if redo {
                    assert!(next.ids.is_empty());
                } else {
                    assert!(next.same_contents(&base));
                }
                assert_eq!(lib.trash_records().unwrap().len(), usize::from(autosave && redo));
                assert_eq!(lib.active_playlist_id(), active_id);
                assert_eq!(lib.snapshot(), &active);
                expected = next;
                history = parked.unwrap();
            }
            drop(lib);
            let lib = Library::open(&root).unwrap();
            let saved = lib.playlist_browse_snapshot(owner).unwrap();
            assert!(if autosave { saved.ids.is_empty() } else { saved.same_contents(&base) });
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn inactive_playlist_management_add_undo_redo() {
        for autosave in [true, false] {
            let root = std::env::temp_dir().join(format!("mavplayer-inactive-add-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            let base = snapshot("first.mp4", 10.0);
            lib.capture(base.clone(), true, true);
            lib.flush().unwrap();
            lib.change_autosave(base.clone(), autosave).unwrap();
            let owner = lib.active_playlist_id().unwrap();
            lib.create("Other".into());
            let active = snapshot("playing.mp4", 25.0);
            lib.capture(active.clone(), true, true);
            lib.flush().unwrap();
            let active_id = lib.active_playlist_id();
            let source = base.sources[0].clone();
            let (name, added, history) =
                lib.add_inactive_recorded(owner, vec![source.clone(), source], None).unwrap().unwrap();
            assert_eq!(added.sources.len(), 3);
            assert_eq!(added.ids[0], base.ids[0]);
            assert_ne!(added.ids[1], added.ids[2]);
            assert_ne!(added.ids[0], added.ids[1]);
            assert_eq!(added.current, base.current);
            assert_eq!(added.position, base.position);
            let (undone, history) = lib.replay_parked_local_history(owner, &name, &added, &history, false).unwrap();
            assert_eq!(undone, base);
            let (redone, _) = lib.replay_parked_local_history(owner, &name, &undone, &history.unwrap(), true).unwrap();
            assert_eq!(redone, added);
            assert_eq!(lib.active_playlist_id(), active_id);
            assert_eq!(lib.snapshot(), &active);
            assert_eq!(&lib.slots[lib.playlist_index(owner).unwrap()].saved, if autosave { &added } else { &base });
            assert!(lib.trash_records().unwrap().is_empty());
            drop(lib);
            let lib = Library::open(&root).unwrap();
            assert_eq!(lib.playlist_browse_snapshot(owner), Some(if autosave { &added } else { &base }));
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn inactive_local_history_preserves_active_and_manual_draft() {
        for autosave in [true, false] {
            let root = std::env::temp_dir().join(format!("mavplayer-inactive-history-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            let base = snapshot("first.mp4", 10.0);
            lib.capture(base.clone(), true, true);
            lib.flush().unwrap();
            lib.change_autosave(base.clone(), autosave).unwrap();
            let owner = lib.active_playlist_id().unwrap();
            lib.create("Other".into());
            let active = snapshot("playing.mp4", 25.0);
            lib.capture(active.clone(), true, true);
            lib.flush().unwrap();
            let active_id = lib.active_playlist_id();
            let mut added = base.clone();
            added.append_entries(&[snapshot("second.mp4", 0.0).entry_at(0)]);
            lib.replay_inactive_local_edit(owner, &base, added.clone(), None).unwrap();
            let mut titled = added.clone();
            titled.custom_titles.insert(1, "Edited".into());
            lib.replay_inactive_local_edit(owner, &added, titled.clone(), None).unwrap();
            assert!(lib.replay_inactive_local_edit(owner, &base, added.clone(), None).is_err());
            lib.replay_inactive_local_edit(owner, &titled, added.clone(), None).unwrap();
            lib.replay_inactive_local_edit(owner, &added, base.clone(), None).unwrap();
            lib.replay_inactive_local_edit(owner, &base, added.clone(), None).unwrap();
            assert_eq!(lib.active_playlist_id(), active_id);
            assert_eq!(lib.snapshot(), &active);
            assert_eq!(lib.playlist_browse_snapshot(owner), Some(&added));
            assert_eq!(&lib.slots[lib.playlist_index(owner).unwrap()].saved, if autosave { &added } else { &base });
            assert!(lib.trash_records().unwrap().is_empty());
            drop(lib);
            let lib = Library::open(&root).unwrap();
            assert_eq!(lib.active_playlist_id(), active_id);
            assert_eq!(lib.playlist_browse_snapshot(owner), Some(if autosave { &added } else { &base }));
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn history_integration_local_edit_respects_autosave() {
        for autosave in [true, false] {
            let root = std::env::temp_dir().join(format!("mavplayer-local-history-{}", uuid::Uuid::new_v4()));
            let mut lib = Library::open(&root).unwrap();
            let base = snapshot("first.mp4", 10.0);
            lib.capture(base.clone(), true, true);
            lib.flush().unwrap();
            lib.change_autosave(base.clone(), autosave).unwrap();
            let mut titled = base.clone();
            titled.custom_titles.insert(0, "Edited".into());
            lib.replay_local_edit(base.clone(), titled.clone(), Some(&base.ids)).unwrap();
            assert_eq!(lib.snapshot(), &titled);
            assert_eq!(&lib.slots[lib.active].saved, if autosave { &titled } else { &base });
            lib.replay_local_edit(titled, base.clone(), Some(&base.ids)).unwrap();
            assert_eq!(lib.snapshot(), &base);
            assert!(lib.trash_records().unwrap().is_empty());
            drop(lib);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn history_integration_local_edit_rejects_external_change() {
        let root = std::env::temp_dir().join(format!("mavplayer-local-conflict-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let base = snapshot("first.mp4", 10.0);
        lib.capture(base.clone(), true, true);
        lib.flush().unwrap();
        lib.change_autosave(base.clone(), true).unwrap();
        let storage = lib.storage.as_ref().unwrap();
        let path = storage.paths.playlist_m3u8(storage.collection.id, lib.slots[lib.active].id);
        let external = b"#EXTM3U\n# external edit\n";
        fs::write(&path, external).unwrap();
        let mut titled = base.clone();
        titled.custom_titles.insert(0, "Edited".into());
        assert!(lib.replay_local_edit(base.clone(), titled, Some(&base.ids)).is_err());
        assert!(!lib.writable);
        assert_eq!(lib.snapshot(), &base);
        assert_eq!(fs::read(&path).unwrap().as_slice(), external);
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn external_change_keeps_failed_save_dirty() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let saved = snapshot("first.mp4", 10.0);
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        let storage = lib.storage.as_ref().unwrap();
        let path = storage.paths.playlist_m3u8(storage.collection.id, lib.slots[0].id);
        let original = fs::read(&path).unwrap();
        fs::write(&path, b"#EXTM3U\n# external edit\n").unwrap();
        lib.rename("Renamed".into());
        assert!(lib.flush().is_err());
        assert!(lib.dirty && lib.slots[0].dirty);
        assert!(lib.flush().is_err());
        fs::write(&path, original).unwrap();
        lib.flush().unwrap();
        drop(lib);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.name(), "Renamed");
        assert_eq!(restored.snapshot(), &saved);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn persistent_playlist_autosave_defaults_and_explicit_disable() {
        let root = std::env::temp_dir().join(format!("mavplayer-autosave-default-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        assert!(lib.autosave());
        let saved = snapshot("automatic.mp4", 10.0);
        lib.capture(saved.clone(), true, false);
        lib.flush().unwrap();
        assert!(lib.can_leave());
        lib.change_autosave(saved.clone(), false).unwrap();
        drop(lib);
        let mut lib = Library::open(&root).unwrap();
        assert!(!lib.autosave());
        assert_eq!(lib.snapshot(), &saved);
        lib.create_recorded("New playlist".into()).unwrap();
        assert!(lib.autosave());
        let id = Library::create_collection(&root, "Other collection").unwrap();
        let other = Library::open_selected(&root, Some(id), false).unwrap();
        assert!(other.autosave());
        drop(other);
        drop(lib);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launch_playlist_does_not_replace_saved_playlist() {
        let root = std::env::temp_dir().join(format!("mavplayer-session-{}", uuid::Uuid::new_v4()));
        let mut lib = Library::open(&root).unwrap();
        let saved = snapshot("saved.mp4", 10.0);
        lib.capture(saved.clone(), true, true);
        lib.flush().unwrap();
        lib.start_launch_playlist();
        assert!(!lib.autosave());
        lib.capture(snapshot("launch.mp4", 0.0), true, false);
        lib.flush().unwrap();
        drop(lib);
        let restored = Library::open(&root).unwrap();
        assert_eq!(restored.slots.len(), 1);
        assert_eq!(restored.snapshot(), &saved);
        drop(restored);
        fs::remove_dir_all(root).unwrap();
    }
}
