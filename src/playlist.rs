//! The play queue: ordering, shuffle/repeat, folder expansion and
//! M3U / PLS import & export.

pub(crate) mod collections;
pub(crate) mod session;

use crate::engine::MediaSource;
use crate::engine::disc;
use crate::fuzzy::{SearchField, SearchQuery};
use crate::settings::{PlaylistItemSort, PlaylistLabels, RepeatMode};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::mem::size_of;
use std::path::{Path, PathBuf};

pub const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "webm", "wmv", "flv", "mpg", "mpeg", "m2v", "ts", "m2ts", "mts", "vob", "ogv",
    "3gp", "3g2", "asf", "divx", "f4v", "rm", "rmvb", "mxf", "y4m", "dv", "nut", "ivf", "hevc", "h264", "264", "265",
    "av1", "obu", "evo", "mk3d", "bik", "gif", "wtv", "dvr-ms",
];
pub const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "aac", "wav", "wma", "ape", "wv", "mka", "ac3", "eac3", "dts", "aiff",
    "aif", "alac", "mpc", "tta", "amr", "au", "caf", "spx", "mid", "midi", "mod", "xm", "it", "s3m", "dsf", "dff",
    "w64", "voc", "mp2", "m4b", "thd", "mlp", "tak", "shn",
];
pub const PLAYLIST_EXTS: &[&str] = &["m3u", "m3u8", "pls"];

pub fn is_media_path(p: &Path) -> bool {
    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    VIDEO_EXTS.contains(&ext.as_str()) || AUDIO_EXTS.contains(&ext.as_str()) || ext == "iso"
}

#[derive(Clone, Debug)]
pub struct PlaylistItem {
    pub id: u64,
    pub(crate) persistent_id: collections::PlaylistItemId,
    pub source: MediaSource,
    pub title: Option<String>,
    pub custom_title: Option<String>,
    pub(crate) thumbnail_selection: Option<collections::ThumbnailSelection>,
    pub artist: Option<String>,
    pub duration: Option<f64>,
    pub video_stream: Option<usize>,
    pub audio_stream: Option<usize>,
    pub has_subtitles: bool,
    pub probed: bool,
    pub failed: bool,
}

impl PlaylistItem {
    pub fn display_title(&self) -> String {
        self.custom_title.clone().unwrap_or_else(|| self.metadata_title())
    }

    fn metadata_title(&self) -> String {
        match (
            self.title.as_deref().filter(|title| !title.trim().is_empty()),
            self.artist.as_deref().filter(|artist| !artist.trim().is_empty()),
        ) {
            (Some(t), Some(a)) => format!("{a} – {t}"),
            (Some(t), None) => t.to_owned(),
            _ => self.source.display_name(),
        }
    }

    pub fn labels(&self, mode: PlaylistLabels) -> (String, Option<String>) {
        match mode {
            PlaylistLabels::Title => (self.display_title(), None),
            PlaylistLabels::FileName => (self.source.display_name(), None),
            PlaylistLabels::Both => {
                let title = self.display_title();
                let name = self.source.display_name();
                let secondary = (title != name).then_some(name);
                (title, secondary)
            }
        }
    }
}

/// Cached searchable metadata and matching indices for the playlist filter.
#[derive(Default)]
pub(crate) struct FilterCache {
    entries: Vec<FilterEntry>,
    query: String,
    visible: Vec<usize>,
    sort: PlaylistItemSort,
    descending: bool,
}

struct FilterEntry {
    id: u64,
    source: MediaSource,
    title: Option<String>,
    custom_title: Option<String>,
    artist: Option<String>,
    fields: Vec<SearchField>,
    duration: Option<f64>,
}

impl FilterEntry {
    fn new(item: &PlaylistItem) -> Self {
        let mut fields = vec![
            SearchField::new(&item.metadata_title()),
            SearchField::new(&item.source.display_name()),
            SearchField::new(&item.source.key()),
        ];
        if let Some(artist) = &item.artist {
            fields.push(SearchField::new(artist));
        }
        if let Some(title) = &item.custom_title {
            fields.push(SearchField::new(title));
        }
        Self {
            id: item.id,
            source: item.source.clone(),
            title: item.title.clone(),
            custom_title: item.custom_title.clone(),
            artist: item.artist.clone(),
            fields,
            duration: valid_duration(item.duration),
        }
    }

    fn matches_item(&self, item: &PlaylistItem) -> bool {
        self.id == item.id
            && self.source == item.source
            && self.title == item.title
            && self.custom_title == item.custom_title
            && self.artist == item.artist
    }
}

impl FilterCache {
    pub(crate) fn visible_indices(&mut self, items: &[PlaylistItem], text: &str) -> Vec<usize> {
        self.sorted_visible_indices(items, text, PlaylistItemSort::Manual, false)
    }

    pub(crate) fn sorted_visible_indices(
        &mut self,
        items: &[PlaylistItem],
        text: &str,
        sort: PlaylistItemSort,
        descending: bool,
    ) -> Vec<usize> {
        let text = text.trim();
        if text.is_empty() && sort == PlaylistItemSort::Manual {
            *self = Self::default();
            return (0..items.len()).collect();
        }

        // Items can be reordered, replaced or updated by asynchronous metadata probes.
        // Compare searchable data and, for duration sorting, cached durations.
        let changed = self.entries.len() != items.len()
            || !self.entries.iter().zip(items).all(|(entry, item)| {
                entry.matches_item(item)
                    && (sort != PlaylistItemSort::Duration || entry.duration == valid_duration(item.duration))
            });
        if changed {
            self.entries = items.iter().map(FilterEntry::new).collect();
        }
        if changed || self.query != text || self.sort != sort || self.descending != descending {
            let query = SearchQuery::new(text);
            self.query = text.to_owned();
            self.sort = sort;
            self.descending = descending;
            self.visible = self
                .entries
                .iter()
                .enumerate()
                .filter_map(|(i, entry)| (query.is_empty() || query.score(&entry.fields).is_some()).then_some(i))
                .collect();
            let direction = |order: Ordering| if descending { order.reverse() } else { order };
            match sort {
                PlaylistItemSort::Manual => {}
                PlaylistItemSort::Title | PlaylistItemSort::FileName => {
                    let key = |i: usize| {
                        if sort == PlaylistItemSort::Title {
                            items[i].display_title().to_lowercase()
                        } else {
                            items[i].source.display_name().to_lowercase()
                        }
                    };
                    if descending {
                        self.visible.sort_by_cached_key(|&i| std::cmp::Reverse(key(i)));
                    } else {
                        self.visible.sort_by_cached_key(|&i| key(i));
                    }
                }
                PlaylistItemSort::Duration => self.visible.sort_by(|&a, &b| {
                    match (valid_duration(items[a].duration), valid_duration(items[b].duration)) {
                        (Some(a), Some(b)) => direction(a.total_cmp(&b)),
                        (Some(_), None) => Ordering::Less,
                        (None, Some(_)) => Ordering::Greater,
                        (None, None) => Ordering::Equal,
                    }
                }),
            }
        }
        self.visible.clone()
    }
}

fn valid_duration(duration: Option<f64>) -> Option<f64> {
    duration.filter(|d| d.is_finite() && *d >= 0.)
}

#[derive(Default)]
pub struct Selection {
    ids: HashSet<u64>,
    anchor: Option<u64>,
    lead: Option<u64>,
}

impl Selection {
    pub fn clear(&mut self) {
        self.ids.clear();
        self.anchor = None;
        self.lead = None;
    }
    pub fn lead(&self) -> Option<u64> {
        self.lead
    }
    pub fn contains(&self, id: u64) -> bool {
        self.ids.contains(&id)
    }
    pub fn ids(&self, items: &[PlaylistItem]) -> Vec<u64> {
        items.iter().filter(|it| self.contains(it.id)).map(|it| it.id).collect()
    }
    pub fn single(&mut self, id: u64) {
        self.ids.clear();
        self.ids.insert(id);
        self.anchor = Some(id);
        self.lead = Some(id);
    }
    pub fn select_if_empty(&mut self, items: &[PlaylistItem], index: usize) {
        if !items.iter().any(|it| self.contains(it.id))
            && let Some(it) = items.get(index)
        {
            self.single(it.id);
        }
    }
    pub fn click(&mut self, items: &[PlaylistItem], index: usize, control: bool, shift: bool) {
        let Some(item) = items.get(index) else {
            return;
        };
        if shift {
            let anchor = self.anchor.and_then(|id| items.iter().position(|it| it.id == id)).unwrap_or(index);
            if !control {
                self.ids.clear();
            }
            self.ids.extend(items[anchor.min(index)..=anchor.max(index)].iter().map(|it| it.id));
            self.anchor = Some(items[anchor].id);
        } else if control {
            if !self.ids.remove(&item.id) {
                self.ids.insert(item.id);
            }
            self.anchor = Some(item.id);
        } else {
            self.single(item.id);
        }
        self.lead = Some(item.id);
    }
    /// A range follows the displayed order, including filtered or sorted rows.
    pub fn click_visible(
        &mut self,
        items: &[PlaylistItem],
        visible: &[usize],
        index: usize,
        control: bool,
        shift: bool,
    ) {
        if !shift {
            self.click(items, index, control, shift);
            return;
        }
        let Some(end) = visible.iter().position(|&i| i == index) else {
            return;
        };
        let start = self.anchor.and_then(|id| visible.iter().position(|&i| items[i].id == id)).unwrap_or(end);
        if !control {
            self.ids.clear();
        }
        self.ids.extend(visible[start.min(end)..=start.max(end)].iter().map(|&i| items[i].id));
        self.anchor = Some(items[visible[start]].id);
        self.lead = Some(items[index].id);
    }
    pub fn remove(&mut self, ids: &HashSet<u64>) {
        self.ids.retain(|id| !ids.contains(id));
        if self.anchor.is_some_and(|id| ids.contains(&id)) {
            self.anchor = None;
        }
        if self.lead.is_some_and(|id| ids.contains(&id)) {
            self.lead = None;
        }
    }
}

// One process-local sequence for all recorded history commands. Replaying or
// parking a command preserves its sequence; only a new edit allocates one.
pub(crate) fn next_history_sequence() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The latest original command is undone first; the earliest undone command
/// is redone first when all commands are replayed in global order.
#[allow(dead_code)] // Used by global UI routing in the next step.
pub(crate) fn select_history_target<T>(candidates: impl IntoIterator<Item = (T, u64)>, redo: bool) -> Option<(T, u64)> {
    if redo {
        candidates.into_iter().min_by_key(|(_, sequence)| *sequence)
    } else {
        candidates.into_iter().max_by_key(|(_, sequence)| *sequence)
    }
}

#[derive(Clone)]
pub(crate) struct InactiveRestoreHistory {
    pub destination: collections::PlaylistId,
    pub origin: collections::trash::RestoreOrigin,
    pub ids: Vec<collections::PlaylistItemId>,
    pub after: Vec<collections::PlaylistItemId>,
    pub deletion: Option<uuid::Uuid>,
}

#[derive(Clone)]
pub(crate) struct WholeRestoreHistory {
    pub playlist: collections::PlaylistId,
    pub name: String,
    pub revision: u64,
    pub index: usize,
    pub origin: collections::trash::RestoreOrigin,
    pub deletion: Option<uuid::Uuid>,
}

#[derive(Clone)]
struct TitleHistory {
    id: u64,
    persistent_id: collections::PlaylistItemId,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Clone)]
pub(crate) struct PlaylistRenameHistory {
    pub playlist: collections::PlaylistId,
    pub before: String,
    pub after: String,
}

#[derive(Clone)]
struct ReorderCommand {
    sequence: u64,
    addition: bool,
    rename: Option<PlaylistRenameHistory>,
    title: Option<TitleHistory>,
    whole_restore: Option<WholeRestoreHistory>,
    inactive_restore: Option<InactiveRestoreHistory>,
    before: Vec<u64>,
    after: Vec<u64>,
    removed: Vec<PlaylistItem>,
    deletion: Option<uuid::Uuid>,
    restoration: bool,
    source_deletion: Option<uuid::Uuid>,
    restoration_origin: Option<collections::trash::RestoreOrigin>,
    restoration_saved_order: Option<Vec<collections::PlaylistItemId>>,
}

impl ReorderCommand {
    fn is_reorder(&self) -> bool {
        !self.addition
            && !self.restoration
            && self.removed.is_empty()
            && self.rename.is_none()
            && self.title.is_none()
            && self.whole_restore.is_none()
            && self.inactive_restore.is_none()
    }
}

/// Parked history contains no live playback or probe state.
#[derive(Clone)]
pub(crate) struct ParkedPlaylistHistory {
    ids: Vec<(u64, collections::PlaylistItemId)>,
    draft_deleted: Option<Vec<collections::PlaylistItemId>>,
    undo: std::collections::VecDeque<ReorderCommand>,
    redo: Vec<ReorderCommand>,
}

// Estimate retained heap payloads, not allocator bookkeeping or process RSS.
// Capacity is used for owned buffers; shared artwork is charged conservatively.
pub(crate) const HISTORY_BUDGET_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn history_source_bytes(source: &MediaSource) -> usize {
    match source {
        MediaSource::File(path) => path.capacity(),
        MediaSource::Url(url) => url.capacity(),
        MediaSource::Dvd { path, .. } => path.capacity(),
        MediaSource::Cd { device, .. } => device.capacity(),
    }
}

fn history_string_bytes(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::capacity)
}

impl ReorderCommand {
    fn heap_bytes(&self) -> usize {
        (self.before.capacity() + self.after.capacity()) * size_of::<u64>()
            + self
                .restoration_saved_order
                .as_ref()
                .map_or(0, |order| order.capacity() * size_of::<collections::PlaylistItemId>())
            + self.removed.capacity() * size_of::<PlaylistItem>()
            + self
                .removed
                .iter()
                .map(|item| {
                    history_source_bytes(&item.source)
                        + history_string_bytes(&item.title)
                        + history_string_bytes(&item.custom_title)
                        + history_string_bytes(&item.artist)
                })
                .sum::<usize>()
            + self
                .title
                .as_ref()
                .map_or(0, |title| history_string_bytes(&title.before) + history_string_bytes(&title.after))
            + self.rename.as_ref().map_or(0, |rename| rename.before.capacity() + rename.after.capacity())
            + self.whole_restore.as_ref().map_or(0, |restore| restore.name.capacity())
            + self.inactive_restore.as_ref().map_or(0, |restore| {
                (restore.ids.capacity() + restore.after.capacity()) * size_of::<collections::PlaylistItemId>()
            })
    }
}

fn command_history_bytes(undo: &std::collections::VecDeque<ReorderCommand>, redo: &Vec<ReorderCommand>) -> usize {
    (undo.capacity() + redo.capacity()) * size_of::<ReorderCommand>()
        + undo.iter().chain(redo.iter()).map(ReorderCommand::heap_bytes).sum::<usize>()
}

/// A point-in-time set of cache references retained by undo and redo.
/// Whole playlists protect their complete packed cache and retained manifests.
/// This is only one input to future compaction, not a complete liveness scan.
#[derive(Default)]
#[allow(dead_code)] // Consumed by the compaction phase.
pub(crate) struct HistoryCacheProtection {
    pub(crate) playlists: HashSet<collections::PlaylistId>,
    pub(crate) items: HashSet<(collections::PlaylistId, collections::PlaylistItemId)>,
}

impl ReorderCommand {
    fn collect_cache_protection(&self, owner: collections::PlaylistId, protection: &mut HistoryCacheProtection) {
        for item in &self.removed {
            protection.items.insert((owner, item.persistent_id));
            if let Some(origin) = self.restoration_origin {
                protection.items.insert((origin.playlist, item.persistent_id));
            }
        }
        if let Some(restore) = &self.inactive_restore {
            for &id in &restore.ids {
                protection.items.insert((restore.destination, id));
                protection.items.insert((restore.origin.playlist, id));
            }
        }
        if let Some(restore) = &self.whole_restore {
            protection.playlists.insert(restore.playlist);
            protection.playlists.insert(restore.origin.playlist);
        }
    }
}

/// A missing command forms a boundary in the global chronology. Keep only
/// commands reachable from the current state without crossing that boundary.
#[derive(Clone, Copy, Default)]
pub(crate) struct HistoryBoundary {
    undo: Option<u64>,
    redo: Option<u64>,
}

impl HistoryBoundary {
    pub(crate) fn evict_distant(undo: Option<u64>, redo: Option<u64>) -> Option<Self> {
        // Prefer dropping the oldest Undo before sacrificing a future Redo.
        if let Some(sequence) = undo {
            Some(Self { undo: Some(sequence), redo: None })
        } else {
            redo.map(|sequence| Self { undo: None, redo: Some(sequence) })
        }
    }

    /// Losing an entire owner makes its nearest commands the global limits.
    pub(crate) fn lost_owner(undo: Option<u64>, redo: Option<u64>) -> Self {
        Self { undo, redo }
    }

    /// Losing one side of an owner's history must not discard the other side.
    pub(crate) fn lost_branch(sequence: Option<u64>, redo: bool) -> Self {
        if redo { Self::lost_owner(None, sequence) } else { Self::lost_owner(sequence, None) }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.undo = self.undo.into_iter().chain(other.undo).max();
        self.redo = self.redo.into_iter().chain(other.redo).min();
    }

    pub(crate) fn keeps(self, sequence: u64, redo: bool) -> bool {
        if redo {
            self.redo.is_none_or(|limit| sequence < limit)
        } else {
            self.undo.is_none_or(|limit| sequence > limit)
        }
    }
}

fn expired_history_boundary(
    undo: &std::collections::VecDeque<ReorderCommand>,
    redo: &[ReorderCommand],
    deletion: uuid::Uuid,
) -> HistoryBoundary {
    let affected = |command: &&ReorderCommand| {
        command.deletion == Some(deletion)
            || command.source_deletion == Some(deletion)
            || command.inactive_restore.as_ref().is_some_and(|r| r.deletion == Some(deletion))
            || command.whole_restore.as_ref().is_some_and(|r| r.deletion == Some(deletion))
    };
    HistoryBoundary {
        undo: undo.iter().filter(affected).map(|c| c.sequence).max(),
        redo: redo.iter().filter(affected).map(|c| c.sequence).min(),
    }
}

fn reconcile_draft_history(
    undo: &mut std::collections::VecDeque<ReorderCommand>,
    redo: &mut Vec<ReorderCommand>,
    current: &[(u64, collections::PlaylistItemId)],
    record: Option<&collections::trash::TrashRecord>,
) -> HistoryBoundary {
    let is_draft = |c: &ReorderCommand| !c.addition && !c.restoration && !c.removed.is_empty() && c.deletion.is_none();
    let count = undo.iter().filter(|c| is_draft(c)).count();
    if count == 0 && !redo.iter().any(is_draft) {
        return HistoryBoundary::default();
    }
    let matched = record.and_then(|record| {
        if count == 0 || !redo.is_empty() {
            return None;
        }
        let commands: Vec<_> = undo.iter().skip(undo.len() - count).collect();
        if !commands.iter().all(|c| is_draft(c)) {
            return None;
        }
        let collections::trash::TrashContent::Items { before, removed } = &record.content else {
            return None;
        };
        let ids: std::collections::HashMap<_, _> = current
            .iter()
            .copied()
            .chain(commands.iter().flat_map(|c| c.removed.iter().map(|item| (item.id, item.persistent_id))))
            .collect();
        if !commands.first()?.before.iter().map(|id| ids.get(id).copied()).eq(before.entries.iter().map(|e| Some(e.id)))
            || !commands.last()?.after.iter().copied().eq(current.iter().map(|(id, _)| *id))
            || commands.windows(2).any(|pair| pair[0].after != pair[1].before)
        {
            return None;
        }
        let mut seen = HashSet::new();
        for command in commands {
            let runtime: HashSet<_> = command.removed.iter().map(|item| item.id).collect();
            if !command.before.iter().filter(|id| !runtime.contains(id)).copied().eq(command.after.iter().copied()) {
                return None;
            }
            for item in &command.removed {
                if !seen.insert(item.persistent_id)
                    || !removed.contains(&item.persistent_id)
                    || !before.entries.iter().any(|e| {
                        e.id == item.persistent_id
                            && e.source == item.source
                            && e.custom_title == item.custom_title
                            && e.thumbnail_selection == item.thumbnail_selection
                    })
                {
                    return None;
                }
            }
        }
        if seen.len() != removed.len() {
            return None;
        }
        Some(record.id)
    });
    if let Some(id) = matched {
        for command in undo.iter_mut().rev().take(count) {
            command.deletion = Some(id);
        }
        HistoryBoundary::default()
    } else {
        let boundary = HistoryBoundary {
            undo: undo.back().map(|command| command.sequence),
            redo: redo.last().map(|command| command.sequence),
        };
        *undo = Default::default();
        *redo = Vec::new();
        boundary
    }
}

impl ParkedPlaylistHistory {
    pub(crate) fn reconcile_saved_draft_deletion(
        &mut self,
        record: Option<&collections::trash::TrashRecord>,
    ) -> HistoryBoundary {
        let boundary = reconcile_draft_history(&mut self.undo, &mut self.redo, &self.ids, record);
        self.draft_deleted = None;
        boundary
    }

    /// Append a name-only edit without constructing a live playlist or remapping its runtime IDs.
    pub(crate) fn with_recorded_rename(
        history: Option<&Self>,
        ids: &[collections::PlaylistItemId],
        draft_context: Option<&[collections::PlaylistItemId]>,
        change: PlaylistRenameHistory,
    ) -> Option<(Self, u64)> {
        let mut next = match history {
            Some(history) => {
                if !history.ids.iter().map(|(_, id)| *id).eq(ids.iter().copied())
                    || !history.matches_draft_context(draft_context)
                {
                    return None;
                }
                history.clone()
            }
            None => Self {
                ids: ids.iter().enumerate().map(|(i, id)| (i as u64 + 1, *id)).collect(),
                draft_deleted: None,
                undo: Default::default(),
                redo: Vec::new(),
            },
        };
        let order: Vec<_> = next.ids.iter().map(|(id, _)| *id).collect();
        let sequence = next_history_sequence();
        next.undo.push_back(ReorderCommand {
            sequence,
            addition: false,
            rename: Some(change),
            title: None,
            whole_restore: None,
            inactive_restore: None,
            before: order.clone(),
            after: order,
            removed: Vec::new(),
            deletion: None,
            restoration: false,
            source_deletion: None,
            restoration_origin: None,
            restoration_saved_order: None,
        });
        next.clear_redo_history();
        Some((next, sequence))
    }

    pub(crate) fn clear_redo_history(&mut self) {
        self.redo = Vec::new();
        if !self.undo.iter().any(|c| !c.addition && !c.restoration && !c.removed.is_empty() && c.deletion.is_none()) {
            self.draft_deleted = None;
        }
    }

    #[allow(dead_code)] // Global UI routing.
    pub(crate) fn history_sequence(&self, redo: bool) -> Option<u64> {
        let command = if redo { self.redo.last()? } else { self.undo.back()? };
        Some(command.sequence)
    }

    pub(crate) fn history_is_reorder(&self, redo: bool) -> bool {
        let command = if redo { self.redo.last() } else { self.undo.back() };
        command.is_some_and(ReorderCommand::is_reorder)
    }

    pub(crate) fn history_action_label(
        &self,
        redo: bool,
        playlist_name: impl Fn(collections::PlaylistId) -> Option<String>,
    ) -> Option<String> {
        let command = if redo { self.redo.last()? } else { self.undo.back()? };
        Some(Playlist::history_command_label(command, redo, playlist_name))
    }

    pub(crate) fn preview_rename(&self, redo: bool) -> Option<(PlaylistRenameHistory, Self)> {
        let mut next = self.clone();
        let command = if redo { next.redo.pop()? } else { next.undo.pop_back()? };
        let change = command.rename.clone()?;
        if redo {
            next.undo.push_back(command);
        } else {
            next.redo.push(command);
        }
        Some((change, next))
    }

    /// Prepare a local replay without mutating the parked chronology.
    /// Runtime IDs belong only to this scratch playlist, never to the player.
    pub(crate) fn preview_replay(
        &self,
        destination: collections::PlaylistId,
        snapshot: &session::Snapshot,
        redo: bool,
        draft_context: Option<&[collections::PlaylistItemId]>,
    ) -> Option<(
        session::Snapshot,
        Option<Self>,
        Option<(Vec<collections::PlaylistItemId>, Option<uuid::Uuid>)>,
        Option<(InactiveRestoreHistory, uuid::Uuid)>,
    )> {
        if snapshot.sources.len() != snapshot.ids.len() || !self.matches_draft_context(draft_context) {
            return None;
        }
        let mut scratch = Playlist::new(RepeatMode::Off, false);
        scratch.add(snapshot.sources.clone());
        for (i, item) in scratch.items.iter_mut().enumerate() {
            item.persistent_id = snapshot.ids[i];
            item.custom_title = snapshot.custom_titles.get(&i).cloned();
            item.thumbnail_selection = snapshot.thumbnail_selections.get(&i).copied();
        }
        scratch.current = snapshot.current;
        if !scratch.resume_history(self.clone()) {
            return None;
        }
        let restoration = if scratch.history_is_restoration(redo) {
            if !scratch.history_matches(redo) {
                return None;
            }
            Some((scratch.manual_restore_history(destination, redo)?, scratch.history_source_deletion(redo)?))
        } else {
            None
        };
        let draft_deletion = if restoration.is_some() {
            None
        } else if scratch.history_is_deletion(redo) {
            let command = if redo { scratch.redo_order.last()? } else { scratch.undo_order.back()? };
            if (draft_context.is_none() && command.deletion.is_none())
                || !scratch.history_matches(redo)
                || command.source_deletion.is_some()
                || command.restoration_origin.is_some()
                || command.rename.is_some()
                || command.title.is_some()
                || command.inactive_restore.is_some()
                || command.whole_restore.is_some()
            {
                return None;
            }
            Some((command.removed.iter().map(|item| item.persistent_id).collect(), command.deletion))
        } else {
            scratch.preview_local_history(redo)?;
            None
        };
        let changed = if scratch.history_title_item(redo).is_some() {
            scratch.replay_title_history(redo)
        } else if redo {
            scratch.redo_reorder()
        } else {
            scratch.undo_reorder()
        };
        if !changed {
            return None;
        }
        let mut after = snapshot.clone();
        after.sources = scratch.items.iter().map(|item| item.source.clone()).collect();
        after.ids = scratch.items.iter().map(|item| item.persistent_id).collect();
        after.custom_titles = scratch
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.custom_title.clone().map(|title| (i, title)))
            .collect();
        after.thumbnail_selections = scratch
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.thumbnail_selection.map(|selection| (i, selection)))
            .collect();
        after.current = scratch.current;
        after.position = after.current.and(snapshot.position);
        Some((after, scratch.park_history(draft_context), draft_deletion, restoration))
    }

    pub(crate) fn replace_replayed_restoration(
        &mut self,
        old: uuid::Uuid,
        new: uuid::Uuid,
        ids: &[collections::PlaylistItemId],
    ) {
        if let Some(command) = self.redo.last_mut().filter(|command| command.restoration) {
            command.deletion = Some(new);
        }
        self.rebind_deletion(old, new, ids);
    }

    pub(crate) fn replace_replayed_deletion(
        &mut self,
        old: uuid::Uuid,
        new: uuid::Uuid,
        ids: &[collections::PlaylistItemId],
    ) {
        if let Some(command) = self.undo.back_mut() {
            command.deletion = Some(new);
        }
        self.rebind_deletion(old, new, ids);
    }

    fn rebind_deletion(&mut self, old: uuid::Uuid, new: uuid::Uuid, ids: &[collections::PlaylistItemId]) {
        let expected: HashSet<_> = ids.iter().copied().collect();
        for command in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            if (command.deletion == Some(old) || command.restoration && command.source_deletion == Some(old))
                && command.removed.iter().map(|item| item.persistent_id).collect::<HashSet<_>>() == expected
            {
                command.deletion = Some(new);
                if command.restoration {
                    command.source_deletion = Some(new);
                }
            }
        }
    }

    pub(crate) fn expired_deletion_boundary(&self, deletion: uuid::Uuid) -> HistoryBoundary {
        expired_history_boundary(&self.undo, &self.redo, deletion)
    }

    pub(crate) fn prune_history_boundary(&mut self, boundary: HistoryBoundary) {
        self.undo.retain(|command| boundary.keeps(command.sequence, false));
        self.redo.retain(|command| boundary.keeps(command.sequence, true));
    }

    #[cfg(test)]
    pub(crate) fn prune_expired_deletion(&mut self, deletion: uuid::Uuid) {
        self.prune_history_boundary(self.expired_deletion_boundary(deletion));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.undo.is_empty() && self.redo.is_empty()
    }

    pub(crate) fn collect_cache_protection(
        &self,
        owner: collections::PlaylistId,
        protection: &mut HistoryCacheProtection,
    ) {
        for command in self.undo.iter().chain(self.redo.iter()) {
            command.collect_cache_protection(owner, protection);
        }
    }

    pub(crate) fn matches_draft_context(&self, current: Option<&[collections::PlaylistItemId]>) -> bool {
        self.draft_deleted.as_deref().is_none_or(|expected| current == Some(expected))
    }

    pub(crate) fn distant_history_sequence(&self, redo: bool) -> Option<u64> {
        if redo { self.redo.first() } else { self.undo.front() }.map(|command| command.sequence)
    }

    pub(crate) fn shrink_history_storage(&mut self) {
        self.undo.shrink_to_fit();
        self.redo.shrink_to_fit();
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.draft_deleted.as_ref().map_or(0, |ids| ids.capacity() * size_of::<collections::PlaylistItemId>())
            + self.ids.capacity() * size_of::<(u64, collections::PlaylistItemId)>()
            + command_history_bytes(&self.undo, &self.redo)
    }

    pub(crate) fn references_restore_destination(&self, playlist: collections::PlaylistId) -> bool {
        self.undo.iter().chain(self.redo.iter()).any(|command| {
            command.inactive_restore.as_ref().is_some_and(|r| r.destination == playlist)
                || command.whole_restore.as_ref().is_some_and(|r| r.playlist == playlist)
        })
    }

    /// A successful external mutation of a referenced Trash record invalidates
    /// the entire parked chronology, even if only part of the record was used.
    pub(crate) fn references_deletion(&self, deletion: uuid::Uuid) -> bool {
        self.undo.iter().chain(self.redo.iter()).any(|command| {
            command.deletion == Some(deletion)
                || command.source_deletion == Some(deletion)
                || command.inactive_restore.as_ref().is_some_and(|r| r.deletion == Some(deletion))
                || command.whole_restore.as_ref().is_some_and(|r| r.deletion == Some(deletion))
        })
    }
}

pub struct Playlist {
    pub items: Vec<PlaylistItem>,
    pub current: Option<usize>,
    pub repeat: RepeatMode,
    shuffle: bool,
    order: Vec<usize>,
    next_id: u64,
    rng: u64,
    undo_order: std::collections::VecDeque<ReorderCommand>,
    redo_order: Vec<ReorderCommand>,
    last_history_edit: u64,
}

impl Playlist {
    pub fn new(repeat: RepeatMode, shuffle: bool) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(42);
        Self {
            items: vec![],
            current: None,
            repeat,
            shuffle,
            order: vec![],
            next_id: 1,
            rng: seed | 1,
            undo_order: Default::default(),
            redo_order: Vec::new(),
            last_history_edit: 0,
        }
    }

    fn rand(&mut self) -> u64 {
        // xorshift64*
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545F4914F6CDD1D)
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.shuffle = on;
        self.rebuild_order();
    }

    fn rebuild_order(&mut self) {
        let n = self.items.len();
        self.order = (0..n).collect();
        if self.shuffle {
            for i in (1..n).rev() {
                let j = (self.rand() % (i as u64 + 1)) as usize;
                self.order.swap(i, j);
            }
            // Keep the current item first so "next" continues through the rest.
            if let Some(c) = self.current
                && let Some(pos) = self.order.iter().position(|&x| x == c)
            {
                self.order.remove(pos);
                self.order.insert(0, c);
            }
        }
    }

    pub fn add(&mut self, sources: Vec<MediaSource>) -> std::ops::Range<usize> {
        self.insert(self.items.len(), sources)
    }

    /// Inserts `sources` before index `at` (clamped to the end) and returns
    /// the indices they now occupy.
    pub fn insert(&mut self, at: usize, sources: Vec<MediaSource>) -> std::ops::Range<usize> {
        self.insert_impl(at, sources, false)
    }

    /// Record only explicit user additions, not imports or runtime hydration.
    pub(crate) fn insert_recorded(&mut self, at: usize, sources: Vec<MediaSource>) -> std::ops::Range<usize> {
        let before = self.item_order();
        let range = self.insert_impl(at, sources, true);
        if !range.is_empty() {
            self.push_history(ReorderCommand {
                sequence: 0,
                addition: true,
                rename: None,
                title: None,
                whole_restore: None,
                inactive_restore: None,
                before,
                after: self.item_order(),
                removed: self.items[range.clone()].to_vec(),
                deletion: None,
                restoration: false,
                source_deletion: None,
                restoration_origin: None,
                restoration_saved_order: None,
            });
        }
        range
    }

    pub(crate) fn history_is_addition(&self, redo: bool) -> bool {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.is_some_and(|command| command.addition)
    }

    /// Preview only the top command, without cloning the remaining history.
    pub(crate) fn preview_addition(&self, redo: bool) -> Option<Self> {
        if !self.history_is_addition(redo) {
            return None;
        }
        self.preview_local_history(redo)
    }

    /// Preview an addition, title edit or pure reorder before persisting it.
    /// Deletions and restorations need their own Trash transactions.
    pub(crate) fn preview_local_history(&self, redo: bool) -> Option<Self> {
        if !self.history_matches(redo) {
            return None;
        }
        let command = if redo { self.redo_order.last()? } else { self.undo_order.back()? };
        if command.rename.is_some()
            || command.inactive_restore.is_some()
            || command.whole_restore.is_some()
            || command.restoration
            || (!command.addition && !command.removed.is_empty())
        {
            return None;
        }
        let title = command.title.is_some();
        let mut next = Self {
            items: self.items.clone(),
            current: self.current,
            repeat: self.repeat,
            shuffle: self.shuffle,
            order: self.order.clone(),
            next_id: self.next_id,
            rng: self.rng,
            undo_order: Default::default(),
            redo_order: Vec::new(),
            last_history_edit: 0,
        };
        if redo {
            next.redo_order.push(command.clone());
        } else {
            next.undo_order.push_back(command.clone());
        }
        let changed = if title {
            next.replay_title_history(redo)
        } else if redo {
            next.redo_reorder()
        } else {
            next.undo_reorder()
        };
        changed.then_some(next)
    }

    pub(crate) fn insert_restored(&mut self, at: usize, sources: Vec<MediaSource>) -> std::ops::Range<usize> {
        self.insert_impl(at, sources, true)
    }

    fn insert_impl(&mut self, at: usize, sources: Vec<MediaSource>, preserve_history: bool) -> std::ops::Range<usize> {
        let start = at.min(self.items.len());
        let new: Vec<PlaylistItem> = sources
            .into_iter()
            .map(|s| {
                let id = self.next_id;
                self.next_id += 1;
                PlaylistItem {
                    id,
                    persistent_id: collections::PlaylistItemId::new(),
                    source: s,
                    title: None,
                    custom_title: None,
                    thumbnail_selection: Some(collections::ThumbnailSelection::Automatic),
                    artist: None,
                    duration: None,
                    video_stream: None,
                    audio_stream: None,
                    has_subtitles: false,
                    probed: false,
                    failed: false,
                }
            })
            .collect();
        let n = new.len();
        if n != 0 && !preserve_history {
            self.clear_reorder_history();
        }
        let end = start + n;
        self.items.splice(start..start, new);
        let shift = |i: usize| if i >= start { i + n } else { i };
        self.current = self.current.map(shift);
        if self.shuffle {
            for x in self.order.iter_mut() {
                *x = shift(*x);
            }
            // Insert the new items at random positions after the current one.
            let cur_pos =
                self.current.and_then(|c| self.order.iter().position(|&x| x == c)).map(|p| p + 1).unwrap_or(0);
            for i in start..end {
                let span = (self.order.len() - cur_pos + 1) as u64;
                let at = cur_pos + (self.rand() % span) as usize;
                self.order.insert(at.min(self.order.len()), i);
            }
        } else {
            self.order = (0..self.items.len()).collect();
        }
        start..end
    }

    pub fn clear(&mut self) {
        self.clear_reorder_history();
        self.items.clear();
        self.order.clear();
        self.current = None;
    }

    pub fn remove(&mut self, idx: usize) {
        if idx >= self.items.len() {
            return;
        }
        self.clear_reorder_history();
        self.items.remove(idx);
        self.current = match self.current {
            Some(c) if c == idx => None,
            Some(c) if c > idx => Some(c - 1),
            c => c,
        };
        self.order.retain(|&x| x != idx);
        for x in self.order.iter_mut() {
            if *x > idx {
                *x -= 1;
            }
        }
    }

    /// Removes every item whose id is in `ids` in one pass (removing them one
    /// by one is quadratic on long playlists). Same rules as `remove`.
    pub fn remove_ids(&mut self, ids: &HashSet<u64>) {
        if self.items.iter().any(|item| ids.contains(&item.id)) {
            self.clear_reorder_history();
        }
        self.remove_ids_inner(ids);
    }

    fn remove_ids_inner(&mut self, ids: &HashSet<u64>) {
        let mut next = 0;
        let map: Vec<Option<usize>> = self
            .items
            .iter()
            .map(|it| {
                if ids.contains(&it.id) {
                    None
                } else {
                    next += 1;
                    Some(next - 1)
                }
            })
            .collect();
        if next == self.items.len() {
            return;
        }
        self.items.retain(|it| !ids.contains(&it.id));
        self.current = self.current.and_then(|c| map.get(c).copied().flatten());
        self.order = self.order.iter().filter_map(|&x| map.get(x).copied().flatten()).collect();
    }

    pub(crate) fn collect_cache_protection(
        &self,
        owner: collections::PlaylistId,
        protection: &mut HistoryCacheProtection,
    ) {
        for command in self.undo_order.iter().chain(self.redo_order.iter()) {
            command.collect_cache_protection(owner, protection);
        }
    }

    pub(crate) fn history_bytes(&self) -> usize {
        command_history_bytes(&self.undo_order, &self.redo_order)
    }

    pub(crate) fn distant_history_sequence(&self, redo: bool) -> Option<u64> {
        if redo { self.redo_order.first() } else { self.undo_order.front() }.map(|command| command.sequence)
    }

    pub(crate) fn shrink_history_storage(&mut self) {
        self.undo_order.shrink_to_fit();
        self.redo_order.shrink_to_fit();
    }

    /// Drop the most distant steps first, keeping a contiguous chronology.
    #[cfg(test)]
    pub(crate) fn trim_history_to(&mut self, budget: usize) {
        if self.history_bytes() <= budget {
            return;
        }
        self.undo_order.shrink_to_fit();
        self.redo_order.shrink_to_fit();
        while self.history_bytes() > budget {
            if self.redo_order.len() > self.undo_order.len() || self.undo_order.is_empty() {
                if self.redo_order.is_empty() {
                    break;
                }
                self.redo_order.remove(0);
                self.redo_order.shrink_to_fit();
            } else {
                self.undo_order.pop_front();
                self.undo_order.shrink_to_fit();
            }
        }
    }

    pub(crate) fn last_history_edit(&self) -> u64 {
        self.last_history_edit
    }

    pub(crate) fn clear_redo_history(&mut self) {
        self.redo_order = Vec::new();
    }

    /// A content edit outside the replayable command set invalidates this
    /// owner's history and branches the window's global redo history.
    pub(crate) fn record_untracked_content_edit(&mut self) -> HistoryBoundary {
        let boundary = HistoryBoundary::lost_owner(self.history_sequence(false), self.history_sequence(true));
        self.clear_reorder_history();
        self.last_history_edit = next_history_sequence();
        boundary
    }

    pub(crate) fn clear_reorder_history(&mut self) {
        self.undo_order = Default::default();
        self.redo_order = Vec::new();
    }

    #[allow(dead_code)] // Global UI routing.
    pub(crate) fn history_sequence(&self, redo: bool) -> Option<u64> {
        let command = if redo { self.redo_order.last()? } else { self.undo_order.back()? };
        Some(command.sequence)
    }

    pub(crate) fn has_history(&self, redo: bool) -> bool {
        if redo { !self.redo_order.is_empty() } else { !self.undo_order.is_empty() }
    }

    /// Only actual reorder commands require unlocked order.
    pub(crate) fn history_is_reorder(&self, redo: bool) -> bool {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.is_some_and(ReorderCommand::is_reorder)
    }

    pub(crate) fn history_is_deletion(&self, redo: bool) -> bool {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.is_some_and(|c| !c.addition && !c.restoration && !c.removed.is_empty())
    }

    pub(crate) fn history_external_restore_target(&self, redo: bool) -> Option<(collections::PlaylistId, bool)> {
        let command = if redo { self.redo_order.last()? } else { self.undo_order.back()? };
        if let Some(restore) = &command.whole_restore {
            Some((restore.playlist, true))
        } else {
            command.inactive_restore.as_ref().map(|restore| (restore.destination, false))
        }
    }

    /// Describe the next command without cloning its snapshots or validating storage.
    /// A description is not an availability check.
    pub(crate) fn history_action_label(
        &self,
        redo: bool,
        playlist_name: impl Fn(collections::PlaylistId) -> Option<String>,
    ) -> Option<String> {
        let command = if redo { self.redo_order.last()? } else { self.undo_order.back()? };
        Some(Self::history_command_label(command, redo, playlist_name))
    }

    fn history_command_label(
        command: &ReorderCommand,
        redo: bool,
        playlist_name: impl Fn(collections::PlaylistId) -> Option<String>,
    ) -> String {
        let verb = if redo { "Redo" } else { "Undo" };
        let items = |count: usize| format!("{count} {}", if count == 1 { "Item" } else { "Items" });
        let action = if let Some(restore) = &command.whole_restore {
            format!("Restore Playlist \"{}\"", restore.name)
        } else if let Some(restore) = &command.inactive_restore {
            let name = playlist_name(restore.destination).unwrap_or_else(|| "Unknown playlist".into());
            format!("Restore {} to \"{name}\"", items(restore.ids.len()))
        } else if command.rename.is_some() {
            "Rename Playlist".into()
        } else if let Some(title) = &command.title {
            if title.after.is_none() { "Reset Item Title".into() } else { "Change Item Title".into() }
        } else if command.addition {
            format!("Add {}", items(command.removed.len()))
        } else if command.restoration {
            format!("Restore {}", items(command.removed.len()))
        } else if !command.removed.is_empty() {
            format!("Delete {}", items(command.removed.len()))
        } else {
            "Reorder Items".into()
        };
        format!("{verb} {action}")
    }

    /// The nearest command is incompatible with the current state. Older
    /// commands on that side cannot be reached without crossing this gap.
    #[cfg(test)]
    pub(crate) fn discard_history_branch(&mut self, redo: bool) {
        if redo {
            self.redo_order = Vec::new();
        } else {
            self.undo_order = Default::default();
        }
    }

    /// Park local edits and durable restoration commands, including other
    /// destinations. Draft deletions require a matching manual-save context.
    /// Never retain a partial chronology.
    pub(crate) fn park_history(
        &mut self,
        draft_context: Option<&[collections::PlaylistItemId]>,
    ) -> Option<ParkedPlaylistHistory> {
        if self.undo_order.is_empty() && self.redo_order.is_empty() {
            return None;
        }
        let has_draft_delete = self
            .undo_order
            .iter()
            .chain(self.redo_order.iter())
            .any(|c| !c.addition && !c.restoration && !c.removed.is_empty() && c.deletion.is_none());
        if has_draft_delete && draft_context.is_none() {
            self.clear_reorder_history();
            return None;
        }
        Some(ParkedPlaylistHistory {
            ids: self.items.iter().map(|item| (item.id, item.persistent_id)).collect(),
            draft_deleted: if has_draft_delete { draft_context.map(|ids| ids.to_vec()) } else { None },
            undo: std::mem::take(&mut self.undo_order),
            redo: std::mem::take(&mut self.redo_order),
        })
    }

    /// Remap history to newly allocated runtime IDs. Absent items also get
    /// fresh IDs, so a delayed probe from a previous activation cannot alias them.
    pub(crate) fn resume_history(&mut self, mut history: ParkedPlaylistHistory) -> bool {
        use std::collections::HashMap;
        if !self.items.iter().map(|item| item.persistent_id).eq(history.ids.iter().map(|(_, id)| *id)) {
            return false;
        }
        let mut identities: HashMap<u64, collections::PlaylistItemId> = history.ids.iter().copied().collect();
        let mut runtime: HashMap<_, _> = self.items.iter().map(|item| (item.persistent_id, item.id)).collect();
        if runtime.len() != self.items.len() || identities.len() != history.ids.len() {
            return false;
        }
        for c in history.undo.iter().chain(history.redo.iter()) {
            for (old, persistent) in c
                .removed
                .iter()
                .map(|item| (item.id, item.persistent_id))
                .chain(c.title.iter().map(|title| (title.id, title.persistent_id)))
            {
                if identities.insert(old, persistent).is_some_and(|previous| previous != persistent) {
                    return false;
                }
                if let std::collections::hash_map::Entry::Vacant(entry) = runtime.entry(persistent) {
                    entry.insert(self.next_id);
                    self.next_id += 1;
                }
            }
        }
        let remap = |old: u64| identities.get(&old).and_then(|id| runtime.get(id)).copied();
        for c in history.undo.iter_mut().chain(history.redo.iter_mut()) {
            for id in c.before.iter_mut().chain(c.after.iter_mut()) {
                let Some(new) = remap(*id) else { return false };
                *id = new;
            }
            for item in &mut c.removed {
                let Some(new) = remap(item.id) else { return false };
                item.id = new;
                item.probed = false;
            }
            if let Some(title) = &mut c.title {
                let Some(new) = remap(title.id) else { return false };
                title.id = new;
            }
        }
        let order = self.item_order();
        if history.undo.back().is_some_and(|c| c.after != order)
            || history.redo.last().is_some_and(|c| c.before != order)
        {
            return false;
        }
        self.undo_order = history.undo;
        self.redo_order = history.redo;
        true
    }

    fn item_order(&self) -> Vec<u64> {
        self.items.iter().map(|item| item.id).collect()
    }

    fn record_reorder(&mut self, order: &[u64]) {
        let before = self.item_order();
        if before.as_slice() == order {
            return;
        }
        self.reorder(order);
        if !self.items.iter().map(|item| item.id).eq(order.iter().copied()) {
            return;
        }
        self.push_history(ReorderCommand {
            sequence: 0,
            addition: false,
            rename: None,
            title: None,
            whole_restore: None,
            inactive_restore: None,
            before,
            after: order.to_vec(),
            removed: Vec::new(),
            deletion: None,
            restoration: false,
            source_deletion: None,
            restoration_origin: None,
            restoration_saved_order: None,
        });
    }

    // The window-wide memory budget evicts chronological endpoints. Do not
    // trim individual histories here, as that would create global gaps.
    fn push_history(&mut self, mut command: ReorderCommand) {
        command.sequence = next_history_sequence();
        self.last_history_edit = command.sequence;
        self.redo_order.clear();
        self.undo_order.push_back(command);
    }

    pub(crate) fn remove_ids_recorded(&mut self, ids: &HashSet<u64>) {
        let removed: Vec<_> = self.items.iter().filter(|item| ids.contains(&item.id)).cloned().collect();
        if removed.is_empty() {
            return;
        }
        let before = self.item_order();
        self.remove_ids_inner(ids);
        self.push_history(ReorderCommand {
            sequence: 0,
            addition: false,
            rename: None,
            title: None,
            whole_restore: None,
            inactive_restore: None,
            before,
            after: self.item_order(),
            removed,
            deletion: None,
            restoration: false,
            source_deletion: None,
            restoration_origin: None,
            restoration_saved_order: None,
        });
    }

    /// Bind a contiguous suffix of pure draft deletions to the committed
    /// record. Each command consumes only its own subset during replay.
    pub(crate) fn reconcile_saved_draft_deletion(
        &mut self,
        record: Option<&collections::trash::TrashRecord>,
    ) -> HistoryBoundary {
        let current: Vec<_> = self.items.iter().map(|item| (item.id, item.persistent_id)).collect();
        reconcile_draft_history(&mut self.undo_order, &mut self.redo_order, &current, record)
    }

    // Saving can consolidate draft deletions into a new Trash record. Keep
    // durable commands intact unless a draft deletion makes the chain unsafe.
    #[cfg(test)]
    pub(crate) fn clear_draft_delete_history(&mut self) {
        if self.undo_order.iter().chain(self.redo_order.iter()).any(|command| {
            !command.addition && !command.restoration && !command.removed.is_empty() && command.deletion.is_none()
        }) {
            self.clear_reorder_history();
        }
    }

    pub(crate) fn expired_deletion_boundary(&self, deletion: uuid::Uuid) -> HistoryBoundary {
        expired_history_boundary(&self.undo_order, &self.redo_order, deletion)
    }

    pub(crate) fn prune_history_boundary(&mut self, boundary: HistoryBoundary) {
        self.undo_order.retain(|command| boundary.keeps(command.sequence, false));
        self.redo_order.retain(|command| boundary.keeps(command.sequence, true));
    }

    #[cfg(test)]
    pub(crate) fn prune_expired_deletion(&mut self, deletion: uuid::Uuid) {
        self.prune_history_boundary(self.expired_deletion_boundary(deletion));
    }

    /// A restore outside the active playlist may consume an earlier deletion.
    /// A compensating record belongs to the destination and cannot safely be
    /// substituted into an older deletion command for the source playlist.
    pub(crate) fn invalidate_consumed_deletion_history(&mut self, deletion: uuid::Uuid) -> HistoryBoundary {
        if self.undo_order.iter().chain(self.redo_order.iter()).any(|command| {
            command.deletion == Some(deletion)
                || command.inactive_restore.as_ref().is_some_and(|r| r.deletion == Some(deletion))
                || command.whole_restore.as_ref().is_some_and(|r| r.deletion == Some(deletion))
        }) {
            let boundary = HistoryBoundary::lost_owner(self.history_sequence(false), self.history_sequence(true));
            self.clear_reorder_history();
            boundary
        } else {
            HistoryBoundary::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn record_whole_restore(&mut self, restore: WholeRestoreHistory) {
        let order = self.item_order();
        self.push_history(ReorderCommand {
            sequence: 0,
            addition: false,
            rename: None,
            title: None,
            whole_restore: Some(restore),
            inactive_restore: None,
            before: order.clone(),
            after: order,
            removed: Vec::new(),
            deletion: None,
            restoration: false,
            source_deletion: None,
            restoration_origin: None,
            restoration_saved_order: None,
        });
    }

    pub(crate) fn whole_restore_history(&self, redo: bool) -> Option<WholeRestoreHistory> {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.and_then(|command| command.whole_restore.clone())
    }

    pub(crate) fn finish_whole_restore_history(&mut self, redo: bool, deletion: Option<uuid::Uuid>) {
        if redo {
            if let Some(mut command) = self.redo_order.pop() {
                if let Some(restore) = &mut command.whole_restore {
                    restore.deletion = deletion;
                }
                self.undo_order.push_back(command);
            }
        } else if let Some(mut command) = self.undo_order.pop_back() {
            if let Some(restore) = &mut command.whole_restore {
                restore.deletion = deletion;
            }
            self.redo_order.push(command);
        }
    }

    pub(crate) fn record_inactive_restore(&mut self, restore: InactiveRestoreHistory) {
        let order = self.item_order();
        self.push_history(ReorderCommand {
            sequence: 0,
            addition: false,
            rename: None,
            title: None,
            whole_restore: None,
            inactive_restore: Some(restore),
            before: order.clone(),
            after: order,
            removed: Vec::new(),
            deletion: None,
            restoration: false,
            source_deletion: None,
            restoration_origin: None,
            restoration_saved_order: None,
        });
    }

    pub(crate) fn inactive_restore_history(&self, redo: bool) -> Option<InactiveRestoreHistory> {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.and_then(|command| command.inactive_restore.clone())
    }

    pub(crate) fn finish_inactive_restore_history(&mut self, redo: bool, deletion: Option<uuid::Uuid>) {
        // The caller has validated the top command and committed the disk operation.
        if redo {
            if let Some(mut command) = self.redo_order.pop() {
                if let Some(restore) = &mut command.inactive_restore {
                    restore.deletion = deletion;
                }
                self.undo_order.push_back(command);
            }
        } else if let Some(mut command) = self.undo_order.pop_back() {
            if let Some(restore) = &mut command.inactive_restore {
                restore.deletion = deletion;
            }
            self.redo_order.push(command);
        }
    }

    pub(crate) fn record_playlist_rename(&mut self, change: PlaylistRenameHistory) {
        if change.before == change.after {
            return;
        }
        let order = self.item_order();
        self.push_history(ReorderCommand {
            sequence: 0,
            addition: false,
            rename: Some(change),
            title: None,
            whole_restore: None,
            inactive_restore: None,
            before: order.clone(),
            after: order,
            removed: Vec::new(),
            deletion: None,
            restoration: false,
            source_deletion: None,
            restoration_origin: None,
            restoration_saved_order: None,
        });
    }

    pub(crate) fn playlist_rename_history(&self, redo: bool) -> Option<PlaylistRenameHistory> {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.and_then(|command| command.rename.clone())
    }

    pub(crate) fn finish_playlist_rename_history(&mut self, redo: bool) {
        if redo {
            if let Some(command) = self.redo_order.pop() {
                self.undo_order.push_back(command);
            }
        } else if let Some(command) = self.undo_order.pop_back() {
            self.redo_order.push(command);
        }
    }

    pub(crate) fn set_item_title_recorded(&mut self, id: u64, title: &str) -> bool {
        let Some(item) = self.items.iter_mut().find(|item| item.id == id) else { return false };
        let title = title.trim();
        if item.custom_title.is_none() && title == item.display_title() {
            return false;
        }
        let after = (!title.is_empty()).then(|| title.to_owned());
        if item.custom_title == after {
            return false;
        }
        let change = TitleHistory {
            id,
            persistent_id: item.persistent_id,
            before: item.custom_title.clone(),
            after: after.clone(),
        };
        item.custom_title = after;
        let order = self.item_order();
        self.push_history(ReorderCommand {
            sequence: 0,
            addition: false,
            rename: None,
            title: Some(change),
            whole_restore: None,
            inactive_restore: None,
            before: order.clone(),
            after: order,
            removed: Vec::new(),
            deletion: None,
            restoration: false,
            source_deletion: None,
            restoration_origin: None,
            restoration_saved_order: None,
        });
        true
    }

    pub(crate) fn history_title_item(&self, redo: bool) -> Option<collections::PlaylistItemId> {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.and_then(|command| command.title.as_ref().map(|title| title.persistent_id))
    }

    pub(crate) fn replay_title_history(&mut self, redo: bool) -> bool {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        let Some(change) = command.and_then(|command| command.title.clone()) else { return false };
        if !self.history_matches(redo) {
            return false;
        }
        let Some(item) =
            self.items.iter_mut().find(|item| item.id == change.id && item.persistent_id == change.persistent_id)
        else {
            return false;
        };
        let (expected, replacement) = if redo { (change.before, change.after) } else { (change.after, change.before) };
        if item.custom_title != expected {
            return false;
        }
        item.custom_title = replacement;
        if redo {
            if let Some(command) = self.redo_order.pop() {
                self.undo_order.push_back(command);
            }
        } else if let Some(command) = self.undo_order.pop_back() {
            self.redo_order.push(command);
        }
        true
    }

    pub(crate) fn runtime_item_order(&self) -> Vec<u64> {
        self.item_order()
    }

    pub(crate) fn record_restoration(&mut self, before: Vec<u64>, origin: collections::trash::RestoreOrigin) {
        let source_deletion = origin.deletion;
        let after = self.item_order();
        if before == after {
            return;
        }
        let old: HashSet<_> = before.iter().copied().collect();
        if !after.iter().copied().filter(|id| old.contains(id)).eq(before.iter().copied()) {
            self.last_history_edit = next_history_sequence();
            self.clear_reorder_history();
            return;
        }
        let removed: Vec<_> = self.items.iter().filter(|item| !old.contains(&item.id)).cloned().collect();
        // An older deletion can only be replayed if this restore used its entire
        // record. A partial restore consumes the same Trash UUID but changes
        // its contents, making the old undo command unsafe.
        if self.undo_order.iter().any(|command| {
            command.deletion == Some(source_deletion)
                && !command.restoration
                && command.removed.iter().map(|item| item.persistent_id).collect::<HashSet<_>>()
                    != removed.iter().map(|item| item.persistent_id).collect::<HashSet<_>>()
        }) {
            self.clear_reorder_history();
        }
        self.push_history(ReorderCommand {
            sequence: 0,
            addition: false,
            rename: None,
            title: None,
            whole_restore: None,
            inactive_restore: None,
            before,
            after,
            removed,
            deletion: None,
            restoration: true,
            source_deletion: Some(source_deletion),
            restoration_origin: Some(origin),
            restoration_saved_order: None,
        });
    }

    pub(crate) fn record_restoration_saved_order(&mut self, order: Vec<collections::PlaylistItemId>) {
        if let Some(command) = self.undo_order.back_mut().filter(|command| command.restoration) {
            command.restoration_saved_order = Some(order);
        }
    }

    /// Once the compensating deletion is durable, keep an earlier Delete and
    /// its corresponding Restore pointing at the replacement Trash record.
    /// A replayed Redo Delete must likewise update a pending Redo Restore.
    pub(crate) fn rebind_history_deletion(
        &mut self,
        old: uuid::Uuid,
        new: uuid::Uuid,
        ids: &[collections::PlaylistItemId],
    ) {
        let expected: HashSet<_> = ids.iter().copied().collect();
        for command in self.undo_order.iter_mut().chain(self.redo_order.iter_mut()) {
            if (command.deletion == Some(old) || command.restoration && command.source_deletion == Some(old))
                && command.removed.iter().map(|item| item.persistent_id).collect::<HashSet<_>>() == expected
            {
                command.deletion = Some(new);
                if command.restoration {
                    command.source_deletion = Some(new);
                }
            }
        }
    }

    pub(crate) fn history_source_deletion(&self, redo: bool) -> Option<uuid::Uuid> {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.filter(|command| command.restoration).and_then(|command| command.source_deletion)
    }

    /// Reconstruct the persistent order for an active restoration. Runtime IDs
    /// remain in the existing command history; removed entries supply IDs on Redo.
    pub(crate) fn manual_restore_history(
        &self,
        destination: collections::PlaylistId,
        redo: bool,
    ) -> Option<InactiveRestoreHistory> {
        let command = if redo { self.redo_order.last()? } else { self.undo_order.back()? };
        let origin = command.restoration_origin?;
        let persistent: std::collections::HashMap<_, _> =
            command.removed.iter().chain(self.items.iter()).map(|item| (item.id, item.persistent_id)).collect();
        let after = match &command.restoration_saved_order {
            Some(order) => order.clone(),
            None => command.after.iter().map(|id| persistent.get(id).copied()).collect::<Option<Vec<_>>>()?,
        };
        Some(InactiveRestoreHistory {
            destination,
            origin,
            ids: command.removed.iter().map(|item| item.persistent_id).collect(),
            after,
            deletion: command.deletion,
        })
    }

    pub(crate) fn history_is_restoration(&self, redo: bool) -> bool {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.is_some_and(|command| command.restoration)
    }

    pub(crate) fn set_redo_restoration_deletion(&mut self, deletion: uuid::Uuid) {
        if let Some(command) = self.redo_order.last_mut().filter(|command| command.restoration) {
            command.deletion = Some(deletion);
        }
    }

    pub(crate) fn history_deletion(&self, redo: bool) -> Option<uuid::Uuid> {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command.and_then(|command| command.deletion)
    }

    pub(crate) fn set_latest_history_deletion(&mut self, deletion: Option<uuid::Uuid>) {
        if let Some(command) = self.undo_order.back_mut().filter(|command| !command.removed.is_empty()) {
            command.deletion = deletion;
        }
    }

    pub(crate) fn history_matches(&self, redo: bool) -> bool {
        let expected =
            if redo { self.redo_order.last().map(|c| &c.before) } else { self.undo_order.back().map(|c| &c.after) };
        expected.is_some_and(|ids| self.items.iter().map(|item| item.id).eq(ids.iter().copied()))
    }

    pub(crate) fn history_deleted_items(&self, redo: bool) -> Vec<(u64, collections::PlaylistItemId)> {
        let command = if redo { self.redo_order.last() } else { self.undo_order.back() };
        command
            .map(|command| command.removed.iter().map(|item| (item.id, item.persistent_id)).collect())
            .unwrap_or_default()
    }

    /// Replay against the expected membership/order, without replacing surviving items.
    pub(crate) fn undo_reorder(&mut self) -> bool {
        if self.undo_order.back().is_some_and(|c| {
            c.inactive_restore.is_some() || c.whole_restore.is_some() || c.title.is_some() || c.rename.is_some()
        }) {
            return false;
        }
        let Some(mut command) = self.undo_order.pop_back() else { return false };
        if !self.items.iter().map(|item| item.id).eq(command.after.iter().copied()) {
            self.clear_reorder_history();
            return false;
        }
        if command.restoration || command.addition {
            let ids: HashSet<_> = command.removed.iter().map(|item| item.id).collect();
            command.removed = self.items.iter().filter(|item| ids.contains(&item.id)).cloned().collect();
            self.remove_ids_inner(&ids);
        } else {
            let start = self.items.len();
            self.items.extend(command.removed.iter().cloned().map(|mut item| {
                // A probe may have completed while this item was absent.
                item.probed = false;
                item
            }));
            self.order.extend(start..self.items.len());
        }
        self.reorder(&command.before);
        self.redo_order.push(command);
        true
    }

    pub(crate) fn redo_reorder(&mut self) -> bool {
        if self.redo_order.last().is_some_and(|c| {
            c.inactive_restore.is_some() || c.whole_restore.is_some() || c.title.is_some() || c.rename.is_some()
        }) {
            return false;
        }
        let Some(mut command) = self.redo_order.pop() else { return false };
        if !self.items.iter().map(|item| item.id).eq(command.before.iter().copied()) {
            self.clear_reorder_history();
            return false;
        }
        if command.restoration || command.addition {
            let start = self.items.len();
            self.items.extend(command.removed.iter().cloned().map(|mut item| {
                item.probed = false;
                item
            }));
            self.order.extend(start..self.items.len());
        } else if !command.removed.is_empty() {
            let ids: HashSet<_> = command.removed.iter().map(|item| item.id).collect();
            // Keep edits made after Undo if the deletion is redone.
            command.removed = self.items.iter().filter(|item| ids.contains(&item.id)).cloned().collect();
            self.remove_ids_inner(&ids);
        }
        self.reorder(&command.after);
        self.undo_order.push_back(command);
        true
    }

    /// Puts the items in the order of `ids`, which must hold every item's id
    /// once, keeping `current` and the shuffle order on the same items.
    fn reorder(&mut self, ids: &[u64]) {
        let n = self.items.len();
        if ids.len() != n {
            return;
        }
        let from: std::collections::HashMap<u64, usize> =
            self.items.iter().enumerate().map(|(i, it)| (it.id, i)).collect();
        let mut map = vec![usize::MAX; n];
        for (to, id) in ids.iter().enumerate() {
            match from.get(id) {
                Some(&i) if map[i] == usize::MAX => map[i] = to,
                _ => return,
            }
        }
        let mut old: Vec<Option<PlaylistItem>> = std::mem::take(&mut self.items).into_iter().map(Some).collect();
        self.items = ids.iter().filter_map(|id| old[from[id]].take()).collect();
        self.current = self.current.map(|c| map[c]);
        if self.shuffle {
            for x in &mut self.order {
                *x = map[*x];
            }
        } else {
            self.order = (0..n).collect();
        }
    }

    /// Translate the complete selection without compressing gaps between rows.
    pub fn can_move_selected(&self, ids: &[u64], up: bool) -> bool {
        let ids: HashSet<u64> = ids.iter().copied().collect();
        if up {
            self.items.iter().position(|it| ids.contains(&it.id)).is_some_and(|i| i > 0)
        } else {
            self.items.iter().rposition(|it| ids.contains(&it.id)).is_some_and(|i| i + 1 < self.items.len())
        }
    }

    pub fn move_selected(&mut self, ids: &[u64], up: bool) {
        self.translate_selected(ids, if up { -1 } else { 1 });
    }

    fn translate_selected(&mut self, ids: &[u64], delta: isize) {
        let ids: HashSet<u64> = ids.iter().copied().collect();
        let Some(first) = self.items.iter().position(|it| ids.contains(&it.id)) else {
            return;
        };
        let last = self.items.iter().rposition(|it| ids.contains(&it.id)).unwrap();
        let delta = delta.clamp(-(first as isize), (self.items.len() - 1 - last) as isize);
        if delta == 0 {
            return;
        }
        let mut order = vec![None; self.items.len()];
        for (i, item) in self.items.iter().enumerate() {
            if ids.contains(&item.id) {
                order[(i as isize + delta) as usize] = Some(item.id);
            }
        }
        let mut others = self.items.iter().filter(|it| !ids.contains(&it.id)).map(|it| it.id);
        let order: Vec<_> = order.into_iter().map(|id| id.unwrap_or_else(|| others.next().unwrap())).collect();
        self.record_reorder(&order);
    }

    /// Drop a selected group at an insertion point in the original list.
    /// Translate the grabbed row's displacement to the leading edge of the group.
    pub fn group_drop_gap(&self, ids: &[u64], anchor: u64, target_row: usize) -> Option<usize> {
        let ids: HashSet<u64> = ids.iter().copied().collect();
        let from = self.items.iter().position(|it| it.id == anchor)?;
        let first = self.items.iter().position(|it| ids.contains(&it.id))?;
        let last = self.items.iter().rposition(|it| ids.contains(&it.id))?;
        let target_row = target_row.min(self.items.len().saturating_sub(1));
        match target_row.cmp(&from) {
            std::cmp::Ordering::Less if first > 0 => Some(first.saturating_sub(from - target_row)),
            std::cmp::Ordering::Greater if last + 1 < self.items.len() => {
                Some((last + 1).saturating_add(target_row - from).min(self.items.len()))
            }
            _ => None,
        }
    }

    pub fn drop_selected(&mut self, ids: &[u64], at: usize) {
        let ids_slice = ids;
        let ids: HashSet<u64> = ids.iter().copied().collect();
        if ids.len() > 1 {
            let Some(first) = self.items.iter().position(|it| ids.contains(&it.id)) else {
                return;
            };
            let last = self.items.iter().rposition(|it| ids.contains(&it.id)).unwrap();
            let delta = if at < first {
                at as isize - first as isize
            } else if at > last + 1 {
                (at - last - 1) as isize
            } else {
                0
            };
            self.translate_selected(ids_slice, delta);
            return;
        }
        let at = at.min(self.items.len());
        let before = self.items[..at].iter().filter(|it| !ids.contains(&it.id)).count();
        let mut order: Vec<_> = self.items.iter().filter(|it| !ids.contains(&it.id)).map(|it| it.id).collect();
        order.splice(before..before, self.items.iter().filter(|it| ids.contains(&it.id)).map(|it| it.id));
        self.record_reorder(&order);
    }

    #[cfg(test)]
    pub fn move_item(&mut self, from: usize, to: usize) {
        if from >= self.items.len() || to >= self.items.len() || from == to {
            return;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        let map = |i: usize| -> usize {
            if i == from {
                to
            } else if from < to && i > from && i <= to {
                i - 1
            } else if from > to && i >= to && i < from {
                i + 1
            } else {
                i
            }
        };
        self.current = self.current.map(map);
        if self.shuffle {
            for x in self.order.iter_mut() {
                *x = map(*x);
            }
        } else {
            self.order = (0..self.items.len()).collect();
        }
    }

    /// Index of the item after the current one. `user` = explicit "next".
    pub fn next_index(&self, user: bool) -> Option<usize> {
        if self.items.is_empty() {
            return None;
        }
        if self.repeat == RepeatMode::One && !user {
            return self.current;
        }
        let pos = self.current.and_then(|c| self.order.iter().position(|&x| x == c));
        match pos {
            None => self.order.first().copied(),
            Some(p) if p + 1 < self.order.len() => Some(self.order[p + 1]),
            Some(_) if self.repeat != RepeatMode::Off => self.order.first().copied(),
            Some(_) => None,
        }
    }

    pub fn prev_index(&self) -> Option<usize> {
        let pos = self.current.and_then(|c| self.order.iter().position(|&x| x == c))?;
        if pos > 0 {
            Some(self.order[pos - 1])
        } else if self.repeat != RepeatMode::Off {
            self.order.last().copied()
        } else {
            Some(self.order[0])
        }
    }

    pub fn save_m3u(&self, path: &Path) -> std::io::Result<()> {
        // Titles come from file metadata: a line break in one would start
        // a bogus entry when the playlist is read back.
        let one_line = |t: &str| t.replace(['\r', '\n'], " ");
        let mut s = String::from("#EXTM3U\n");
        for it in &self.items {
            let entry = match &it.source {
                MediaSource::File(p) => p.display().to_string(),
                MediaSource::Url(u) => u.clone(),
                MediaSource::Dvd { path, title, .. } => format!("dvd://{title}/{path}"),
                MediaSource::Cd { device, track } => format!("cdda://{track}/{device}"),
            };
            if entry.contains(['\r', '\n']) {
                continue; // can't be represented in M3U
            }
            let dur = it.duration.map(|d| d.round() as i64).unwrap_or(-1);
            s.push_str(&format!("#EXTINF:{dur},{}\n{entry}\n", one_line(&it.display_title())));
        }
        std::fs::write(path, s)
    }
}

fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb.push(c);
                    bi.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

fn scan_dir(dir: &Path, out: &mut Vec<MediaSource>, depth: u32, seen: &mut HashSet<PathBuf>) {
    // A symlink back up the tree would otherwise add everything again at
    // every level down to the depth limit.
    if !seen.insert(std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())) {
        return;
    }
    if let Some(dvd) = disc::is_disc_source(dir) {
        out.push(dvd);
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    for p in entries {
        if p.file_name().map(|n| n.to_string_lossy().starts_with('.')).unwrap_or(false) {
            continue;
        }
        if p.is_dir() {
            if depth < 8 {
                scan_dir(&p, out, depth + 1, seen);
            }
        } else if is_media_path(&p) {
            out.push(source_for_path(&p));
        } else if crate::engine::cdda::is_cue(&p)
            && let Some(cd) = disc::is_disc_source(&p)
        {
            out.push(cd);
        }
    }
}

pub fn source_for_path(p: &Path) -> MediaSource {
    disc::is_disc_source(p).unwrap_or_else(|| MediaSource::File(p.to_path_buf()))
}

/// Parses a string the user typed or passed on the command line.
pub fn source_for_arg(arg: &str) -> MediaSource {
    let lower = arg.to_ascii_lowercase();
    if lower.starts_with("dvd://") {
        let rest = &arg[6..];
        let (title, path) = match rest.split_once('/') {
            Some((t, p)) if t.chars().all(|c| c.is_ascii_digit()) => (t.parse().unwrap_or(0), p.to_string()),
            _ if rest.chars().all(|c| c.is_ascii_digit()) => (rest.parse().unwrap_or(0), default_dvd_device()),
            _ => (0, rest.to_string()),
        };
        let path = if path.is_empty() {
            default_dvd_device()
        } else if cfg!(unix) && !path.starts_with('/') {
            format!("/{path}")
        } else {
            path
        };
        return MediaSource::Dvd { path, title, angle: 1 };
    }
    if lower.starts_with("cdda://") {
        return cdda_source(&arg[7..]);
    }
    if let Some(p) = file_uri_path(arg) {
        return source_for_path(&p);
    }
    if lower.contains("://") {
        return MediaSource::Url(arg.to_string());
    }
    source_for_path(Path::new(arg))
}

/// `cdda://[TRACK][/DEVICE]` (track 0 or none: the whole disc), plus the
/// desktop's `cdda://sr0/…` form (GIO), which names the drive first.
fn cdda_source(rest: &str) -> MediaSource {
    let rest = crate::engine::percent_decode(rest);
    let (head, tail) = rest.split_once('/').unwrap_or((&rest, ""));
    let is_drive_name = |h: &str| h.starts_with("sr") && h.len() > 2 && h[2..].chars().all(|c| c.is_ascii_digit());
    let (track, device) = if head.chars().all(|c| c.is_ascii_digit()) {
        (head.parse().unwrap_or(0), tail.to_string())
    } else if is_drive_name(head) {
        // "Track 3.wav" → 3
        let n: String = tail.chars().filter(|c| c.is_ascii_digit()).collect();
        (n.parse().unwrap_or(0), format!("/dev/{head}"))
    } else {
        (0, rest.to_string())
    };
    let device = if device.is_empty() {
        default_dvd_device()
    } else if cfg!(unix) && !device.starts_with('/') {
        format!("/{device}")
    } else {
        device
    };
    MediaSource::Cd { device, track }
}

pub fn default_dvd_device() -> String {
    disc::optical_drives().first().map(|d| d.path.clone()).unwrap_or_else(|| {
        if cfg!(windows) {
            "D:".into()
        } else if cfg!(target_os = "macos") {
            "/dev/rdisk1".into()
        } else {
            "/dev/sr0".into()
        }
    })
}

/// The local path in a `file://` URI (`file:///x`, `file://localhost/x`),
/// percent-decoded and without any query or fragment.
fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.get(..7).filter(|p| p.eq_ignore_ascii_case("file://")).map(|_| &uri[7..])?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let rest = match rest.get(..9) {
        Some(h) if h.eq_ignore_ascii_case("localhost") => &rest[9..],
        _ => rest,
    };
    let path = crate::engine::types::percent_decode(rest);
    // file:///C:/Videos/x.mkv on Windows.
    #[cfg(windows)]
    let path = match path.as_bytes() {
        [b'/', d, b':', ..] if d.is_ascii_alphabetic() => path[1..].to_string(),
        _ => path,
    };
    Some(PathBuf::from(path))
}

fn is_hls(path: &Path) -> bool {
    std::fs::read_to_string(path).map(|s| s.contains("#EXT-X-")).unwrap_or(false)
}

fn parse_playlist_file(path: &Path) -> Vec<MediaSource> {
    let Ok(text) = std::fs::read_to_string(path) else { return vec![] };
    let base = path.parent().unwrap_or(Path::new("."));
    let resolve = |entry: &str| -> MediaSource {
        let e = entry.trim();
        if e.contains("://") {
            source_for_arg(e)
        } else {
            let p = Path::new(e);
            source_for_path(&if p.is_absolute() { p.to_path_buf() } else { base.join(p) })
        }
    };
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if ext == "pls" {
        text.lines()
            .filter_map(|l| l.trim().split_once('='))
            .filter(|(k, _)| k.to_ascii_lowercase().starts_with("file"))
            .map(|(_, v)| resolve(v))
            .collect()
    } else {
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(resolve).collect()
    }
}

/// Expands files, folders and playlist files into playable sources.
pub fn expand_paths(paths: &[PathBuf]) -> Vec<MediaSource> {
    let mut out = Vec::new();
    for p in paths {
        let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if p.is_dir() {
            scan_dir(p, &mut out, 0, &mut HashSet::new());
        } else if PLAYLIST_EXTS.contains(&ext.as_str()) && !(ext == "m3u8" && is_hls(p)) {
            out.extend(parse_playlist_file(p));
        } else {
            out.push(source_for_path(p));
        }
    }
    out
}

/// Playlist additions accept media, folders and playlist files, but not subtitles
/// or unrelated documents. Opening a subtitle on the video remains separate.
pub fn expand_playlist_paths(paths: &[PathBuf]) -> Vec<MediaSource> {
    expand_paths(paths)
        .into_iter()
        .filter(|source| match source {
            MediaSource::File(path) => {
                is_media_path(path) || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u8"))
            }
            _ => true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(names: &[&str]) -> Playlist {
        let mut p = Playlist::new(RepeatMode::Off, false);
        p.add(names.iter().map(|n| MediaSource::File(PathBuf::from(n))).collect());
        p
    }

    fn names(p: &Playlist) -> Vec<String> {
        p.items.iter().map(|i| i.source.display_name()).collect()
    }

    #[test]
    fn global_history_sequence_preserves_parked_and_replayed_commands() {
        let mut a = pl(&["a", "b"]);
        let mut b = pl(&["c", "d"]);
        a.insert_recorded(2, vec![MediaSource::File(PathBuf::from("e"))]);
        let first = a.history_sequence(false).unwrap();
        b.insert_recorded(2, vec![MediaSource::File(PathBuf::from("f"))]);
        let second = b.history_sequence(false).unwrap();
        assert!(first < second);
        assert_eq!(select_history_target([("a", first), ("b", second)], false), Some(("b", second)));
        assert_eq!(select_history_target([("a", first), ("b", second)], true), Some(("a", first)));
        assert!(select_history_target::<&str>([], false).is_none());
        assert!(b.undo_reorder());
        assert_eq!(b.history_sequence(true), Some(second));
        let parked = b.park_history(None).unwrap();
        assert_eq!(parked.history_sequence(true), Some(second));
        assert_eq!(parked.history_action_label(true, |_| None).as_deref(), Some("Redo Add 1 Item"));
        assert!(b.resume_history(parked));
        assert!(b.redo_reorder());
        assert_eq!(b.history_sequence(false), Some(second));
        b.insert_recorded(3, vec![MediaSource::File(PathBuf::from("g"))]);
        assert!(b.history_sequence(false).unwrap() > second);
    }

    #[test]
    fn history_availability_classifies_mixed_operations() {
        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[1].id;
        assert!(p.set_item_title_recorded(id, "Edited"));
        assert!(!p.history_is_reorder(false));
        assert!(!p.history_is_deletion(false));
        p.move_selected(&[id], true);
        assert!(p.history_is_reorder(false));
        assert!(p.undo_reorder());
        assert!(p.history_is_reorder(true));
        assert!(!p.history_is_reorder(false));
        p.insert_recorded(3, vec![MediaSource::File(PathBuf::from("d"))]);
        assert!(!p.history_is_reorder(false));
        assert!(!p.history_is_deletion(false));
        p.remove_ids_recorded(&HashSet::from([id]));
        assert!(p.history_is_deletion(false));
    }

    #[test]
    fn global_history_parked_reorder_classification_matches_active() {
        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[1].id;
        assert!(p.set_item_title_recorded(id, "Edited"));
        p.move_selected(&[id], true);
        assert!(p.history_is_reorder(false));
        let parked = p.park_history(None).unwrap();
        assert!(parked.history_is_reorder(false));
        assert!(!parked.history_is_reorder(true));
        assert!(p.resume_history(parked));
        assert!(p.undo_reorder());
        let parked = p.park_history(None).unwrap();
        assert!(!parked.history_is_reorder(false));
        assert!(parked.history_is_reorder(true));
    }

    #[test]
    fn history_action_labels_follow_both_branches() {
        let mut p = pl(&["a", "b"]);
        assert_eq!(p.history_action_label(false, |_| None), None);
        assert!(!p.history_is_reorder(false));
        assert!(!p.history_is_deletion(false));
        let id = p.items[0].id;
        assert!(p.set_item_title_recorded(id, "Edited"));
        assert_eq!(p.history_action_label(false, |_| None).as_deref(), Some("Undo Change Item Title"));
        assert!(p.set_item_title_recorded(id, ""));
        assert_eq!(p.history_action_label(false, |_| None).as_deref(), Some("Undo Reset Item Title"));
        assert!(p.replay_title_history(false));
        assert_eq!(p.history_action_label(true, |_| None).as_deref(), Some("Redo Reset Item Title"));
        p.insert_recorded(2, vec![MediaSource::File(PathBuf::from("c"))]);
        assert_eq!(p.history_action_label(false, |_| None).as_deref(), Some("Undo Add 1 Item"));
        assert_eq!(p.history_action_label(true, |_| None), None);
        p.remove_ids_recorded(&HashSet::from([id]));
        assert_eq!(p.history_action_label(false, |_| None).as_deref(), Some("Undo Delete 1 Item"));
        assert!(p.history_is_deletion(false));
        assert!(!p.history_is_reorder(false));
    }

    #[test]
    fn history_action_labels_describe_external_restore() {
        let mut p = pl(&["a"]);
        let destination = collections::PlaylistId::new();
        let ids = vec![collections::PlaylistItemId::new(), collections::PlaylistItemId::new()];
        p.record_inactive_restore(InactiveRestoreHistory {
            destination,
            origin: collections::trash::RestoreOrigin { playlist: destination, deletion: uuid::Uuid::new_v4() },
            ids: ids.clone(),
            after: ids,
            deletion: None,
        });
        assert_eq!(
            p.history_action_label(false, |id| (id == destination).then(|| "Movies".into())).as_deref(),
            Some("Undo Restore 2 Items to \"Movies\"")
        );
        p.finish_inactive_restore_history(false, Some(uuid::Uuid::new_v4()));
        assert_eq!(
            p.history_action_label(true, |_| None).as_deref(),
            Some("Redo Restore 2 Items to \"Unknown playlist\"")
        );
    }

    #[test]
    fn playlist_add_history_preserves_identity_and_order() {
        let mut p = pl(&["a", "c"]);
        p.current = Some(1);
        let current = p.items[1].id;
        let range = p.insert_recorded(1, vec![MediaSource::File(PathBuf::from("b"))]);
        let id = p.items[range.start].persistent_id;
        assert!(p.history_is_addition(false));
        assert_eq!(names(&p.preview_addition(false).unwrap()), ["a", "c"]);
        assert_eq!(names(&p), ["a", "b", "c"]);
        assert!(p.undo_reorder());
        assert_eq!(p.items[p.current.unwrap()].id, current);
        assert!(p.redo_reorder());
        assert_eq!(names(&p), ["a", "b", "c"]);
        assert_eq!(p.items[1].persistent_id, id);
        assert_eq!(p.items[p.current.unwrap()].id, current);
        assert!(p.undo_reorder());
        p.insert_recorded(0, vec![MediaSource::File(PathBuf::from("d"))]);
        assert!(!p.redo_reorder());
    }

    #[test]
    fn moving_duplicate_sources_preserves_persistent_item_ids() {
        let mut p = pl(&["first.mp4", "first.mp4"]);
        let first = p.items[0].persistent_id;
        let second = p.items[1].persistent_id;
        assert_ne!(first, second);
        p.move_item(0, 1);
        assert_eq!(p.items[0].persistent_id, second);
        assert_eq!(p.items[1].persistent_id, first);
    }

    #[test]
    fn playlist_fuzzy_filter_preserves_order_and_searches_metadata() {
        let mut p = pl(&["/films/Mountain Landscape.mp4", "other.mp4", "mtn lnd.mp4"]);
        p.items[1].title = Some("Landscape".into());
        p.items[1].artist = Some("Mountain".into());
        let mut cache = FilterCache::default();
        assert_eq!(cache.visible_indices(&p.items, "MTN LND"), [0, 1, 2]);
        assert_eq!(cache.visible_indices(&p.items, "films mtn"), [0]);
        assert_eq!(cache.visible_indices(&p.items, "other mountain"), [1]);
        assert!(cache.visible_indices(&p.items, "xyz").is_empty());
        assert_eq!(cache.visible_indices(&p.items, "  "), [0, 1, 2]);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn playlist_fuzzy_filter_refreshes_when_searchable_data_changes() {
        let mut p = pl(&["alpha.mp4", "beta.mp4"]);
        let mut cache = FilterCache::default();
        assert_eq!(cache.visible_indices(&p.items, "alpha"), [0]);
        assert_eq!(cache.visible_indices(&p.items, "alpha"), [0]);
        p.items.swap(0, 1);
        assert_eq!(cache.visible_indices(&p.items, "alpha"), [1]);
        p.items[0].title = Some("Alpha".into());
        assert_eq!(cache.visible_indices(&p.items, "alpha"), [0, 1]);
        p.items[0].title = None;
        p.items[1].source = MediaSource::File("gamma.mp4".into());
        assert!(cache.visible_indices(&p.items, "alpha").is_empty());
        p.add(vec![MediaSource::File("alpha.mp4".into())]);
        assert_eq!(cache.visible_indices(&p.items, "alpha"), [2]);
        p.remove(2);
        assert!(cache.visible_indices(&p.items, "alpha").is_empty());
    }

    #[test]
    fn playlist_sort_preserves_manual_order_and_filters() {
        let mut p = pl(&["z.mp4", "b.mp4", "a.mp4", "other.flac"]);
        p.items[0].custom_title = Some("Alpha".into());
        p.items[2].custom_title = Some("Zulu".into());
        let ids: Vec<_> = p.items.iter().map(|item| item.persistent_id).collect();
        let mut cache = FilterCache::default();
        assert_eq!(cache.sorted_visible_indices(&p.items, "mp4", PlaylistItemSort::FileName, false), [2, 1, 0]);
        assert_eq!(cache.sorted_visible_indices(&p.items, "mp4", PlaylistItemSort::Title, false), [0, 1, 2]);
        assert_eq!(cache.sorted_visible_indices(&p.items, "mp4", PlaylistItemSort::Title, true), [2, 1, 0]);
        p.items[2].custom_title = Some("Aardvark".into());
        assert_eq!(cache.sorted_visible_indices(&p.items, "mp4", PlaylistItemSort::Title, false), [2, 0, 1]);
        assert_eq!(cache.visible_indices(&p.items, ""), [0, 1, 2, 3]);
        assert_eq!(p.items.iter().map(|item| item.persistent_id).collect::<Vec<_>>(), ids);
    }

    #[test]
    fn playlist_sort_duration_keeps_unknown_last_and_refreshes() {
        let mut p = pl(&["a", "b", "c", "d", "e"]);
        p.items[0].duration = Some(10.);
        p.items[1].duration = Some(20.);
        p.items[2].duration = Some(10.);
        p.items[4].duration = Some(f64::NAN);
        let mut cache = FilterCache::default();
        assert_eq!(cache.sorted_visible_indices(&p.items, "", PlaylistItemSort::Duration, false), [0, 2, 1, 3, 4]);
        assert_eq!(cache.sorted_visible_indices(&p.items, "", PlaylistItemSort::Duration, true), [1, 0, 2, 3, 4]);
        p.items[3].duration = Some(30.);
        assert_eq!(cache.sorted_visible_indices(&p.items, "", PlaylistItemSort::Duration, true), [3, 1, 0, 2, 4]);
    }

    #[test]
    fn playlist_sort_shift_selection_uses_display_order() {
        let p = pl(&["a", "b", "c", "d"]);
        let visible = [3, 0, 2, 1];
        let mut selection = Selection::default();
        selection.click_visible(&p.items, &visible, 3, false, false);
        selection.click_visible(&p.items, &visible, 0, false, true);
        assert!(selection.contains(p.items[0].id));
        assert!(selection.contains(p.items[3].id));
        assert!(!selection.contains(p.items[1].id));
        assert!(!selection.contains(p.items[2].id));
    }

    #[test]
    fn playlist_custom_title_and_labels() {
        let mut p = pl(&["first.mp4", "first.mp4"]);
        p.items[0].title = Some("English".into());
        p.items[0].custom_title = Some("Mountain footage".into());
        assert_eq!(p.items[0].labels(PlaylistLabels::Title), ("Mountain footage".to_owned(), None));
        assert_eq!(p.items[0].labels(PlaylistLabels::FileName), ("first.mp4".to_owned(), None));
        assert_eq!(
            p.items[0].labels(PlaylistLabels::Both),
            ("Mountain footage".to_owned(), Some("first.mp4".to_owned()))
        );
        assert_eq!(p.items[1].labels(PlaylistLabels::Both), ("first.mp4".to_owned(), None));
        let mut cache = FilterCache::default();
        assert_eq!(cache.visible_indices(&p.items, "mountain"), [0]);
        assert_eq!(cache.visible_indices(&p.items, "English"), [0]);
        p.items[0].custom_title = None;
        assert!(cache.visible_indices(&p.items, "mountain").is_empty());
        assert_eq!(p.items[0].display_title(), "English");
    }

    #[test]
    fn playlist_filtered_range_tracks_lead_without_selecting_hidden_rows() {
        let p = pl(&["a", "b", "c", "d", "e"]);
        let visible = [0, 2, 4];
        let mut selection = Selection::default();
        selection.click_visible(&p.items, &visible, 0, false, false);
        selection.click_visible(&p.items, &visible, 4, false, true);
        assert_eq!(selection.ids(&p.items), vec![p.items[0].id, p.items[2].id, p.items[4].id]);
        assert_eq!(selection.lead(), Some(p.items[4].id));
        selection.click_visible(&p.items, &visible, 2, false, true);
        assert_eq!(selection.ids(&p.items), vec![p.items[0].id, p.items[2].id]);
        assert_eq!(selection.lead(), Some(p.items[2].id));
        selection.remove(&HashSet::from([p.items[2].id]));
        assert_eq!(selection.lead(), None);
    }

    #[test]
    fn playlist_rename_history_chronology() {
        let mut p = pl(&["a", "b"]);
        let playlist = collections::PlaylistId::new();
        let id = p.items[0].id;
        assert!(p.set_item_title_recorded(id, "Edited"));
        p.record_playlist_rename(PlaylistRenameHistory { playlist, before: "Old".into(), after: "New".into() });
        assert_eq!(p.playlist_rename_history(false).unwrap().playlist, playlist);
        assert!(!p.undo_reorder());
        p.finish_playlist_rename_history(false);
        assert!(p.replay_title_history(false));
        assert!(p.replay_title_history(true));
        assert_eq!(p.playlist_rename_history(true).unwrap().after, "New");
        p.finish_playlist_rename_history(true);
        assert_eq!(p.playlist_rename_history(false).unwrap().before, "Old");
    }

    #[test]
    fn playlist_title_history_rename_reset_and_reorder() {
        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[1].id;
        let persistent = p.items[1].persistent_id;
        p.current = Some(1);
        assert!(p.set_item_title_recorded(id, "Edited"));
        p.move_selected(&[id], true);
        assert!(p.set_item_title_recorded(id, ""));
        assert_eq!(p.history_title_item(false), Some(persistent));
        assert!(p.replay_title_history(false));
        assert_eq!(p.items[0].custom_title.as_deref(), Some("Edited"));
        assert!(p.undo_reorder());
        assert!(p.replay_title_history(false));
        assert_eq!(p.items[1].custom_title, None);
        assert_eq!(p.current, Some(1));
        assert!(p.replay_title_history(true));
        assert!(p.redo_reorder());
        assert!(p.replay_title_history(true));
        assert_eq!(p.items[0].persistent_id, persistent);
        assert_eq!(p.items[0].custom_title, None);
        assert_eq!(p.current, Some(0));
    }

    #[test]
    fn history_integration_preview_preserves_mixed_chronology() {
        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[1].id;
        let persistent = p.items[1].persistent_id;
        p.current = Some(1);
        assert!(p.set_item_title_recorded(id, "Edited"));
        p.move_selected(&[id], true);
        let preview = p.preview_local_history(false).unwrap();
        assert_eq!(names(&preview), ["a", "b", "c"]);
        assert_eq!(names(&p), ["b", "a", "c"]);
        assert_eq!(preview.items[preview.current.unwrap()].persistent_id, persistent);
        assert!(p.undo_reorder());
        let preview = p.preview_local_history(false).unwrap();
        assert_eq!(preview.items[1].custom_title, None);
        assert_eq!(p.items[1].custom_title.as_deref(), Some("Edited"));
        assert!(p.replay_title_history(false));
        assert_eq!(p.preview_local_history(true).unwrap().items[1].custom_title.as_deref(), Some("Edited"));
        assert!(p.replay_title_history(true));
        assert_eq!(names(&p.preview_local_history(true).unwrap()), ["b", "a", "c"]);
        assert!(p.redo_reorder());
        p.remove_ids_recorded(&HashSet::from([id]));
        assert!(p.preview_local_history(false).is_none());
    }

    #[test]
    fn playlist_title_history_conflict_and_redo_branch() {
        let mut p = pl(&["a", "b"]);
        let id = p.items[0].id;
        assert!(p.set_item_title_recorded(id, "One"));
        p.items[0].custom_title = Some("External".into());
        assert!(!p.replay_title_history(false));
        assert_eq!(p.items[0].custom_title.as_deref(), Some("External"));
        p.items[0].custom_title = Some("One".into());
        assert!(p.replay_title_history(false));
        assert!(!p.set_item_title_recorded(id, ""));
        assert!(p.history_title_item(true).is_some());
        assert!(p.set_item_title_recorded(id, "Two"));
        assert!(p.history_title_item(true).is_none());
    }

    #[test]
    fn playlist_reorder_undo_redo_preserves_current_metadata_and_shuffle() {
        let mut p = pl(&["a", "b", "c"]);
        p.current = Some(1);
        p.set_shuffle(true);
        let playback_order: Vec<_> = p.order.iter().map(|&i| p.items[i].id).collect();
        let id = p.items[1].id;
        p.move_selected(&[id], true);
        p.items[0].custom_title = Some("Edited".into());
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["a", "b", "c"]);
        assert_eq!(p.current, Some(1));
        assert_eq!(p.items[1].custom_title.as_deref(), Some("Edited"));
        assert!(p.redo_reorder());
        assert_eq!(names(&p), ["b", "a", "c"]);
        assert_eq!(p.current, Some(0));
        assert_eq!(p.order.iter().map(|&i| p.items[i].id).collect::<Vec<_>>(), playback_order);
    }

    #[test]
    fn playlist_draft_delete_undo_redo_preserves_identity_and_order() {
        let mut p = pl(&["a", "b", "c", "d"]);
        let id = p.items[1].id;
        let persistent = p.items[1].persistent_id;
        p.move_selected(&[id], true);
        p.current = Some(2);
        p.set_shuffle(true);
        p.remove_ids_recorded(&HashSet::from([id]));
        assert_eq!(names(&p), ["a", "c", "d"]);
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["b", "a", "c", "d"]);
        assert_eq!(p.items[0].persistent_id, persistent);
        assert_eq!(p.current, Some(2));
        p.items[0].custom_title = Some("Edited".into());
        assert!(p.redo_reorder());
        assert!(p.undo_reorder());
        assert_eq!(p.items[0].custom_title.as_deref(), Some("Edited"));
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["a", "b", "c", "d"]);
        p.clear_draft_delete_history();
        assert!(!p.redo_reorder());
    }

    #[test]
    fn playlist_inactive_restore_history_shares_reorder_chronology() {
        let mut p = pl(&["a", "b"]);
        let id = p.items[1].id;
        p.move_selected(&[id], true);
        let restored = collections::PlaylistItemId::new();
        p.record_inactive_restore(InactiveRestoreHistory {
            destination: collections::PlaylistId::new(),
            origin: collections::trash::RestoreOrigin {
                playlist: collections::PlaylistId::new(),
                deletion: uuid::Uuid::new_v4(),
            },
            ids: vec![restored],
            after: vec![restored],
            deletion: None,
        });
        assert!(p.history_matches(false));
        assert!(!p.undo_reorder()); // Disk operation must commit first.
        let deletion = uuid::Uuid::new_v4();
        p.finish_inactive_restore_history(false, Some(deletion));
        assert_eq!(names(&p), ["b", "a"]);
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["a", "b"]);
        assert!(p.redo_reorder());
        assert_eq!(p.inactive_restore_history(true).unwrap().deletion, Some(deletion));
        p.finish_inactive_restore_history(true, None);
        assert_eq!(names(&p), ["b", "a"]);
        assert!(p.inactive_restore_history(false).unwrap().deletion.is_none());
    }

    #[test]
    fn playlist_whole_restore_history_shares_reorder_chronology() {
        let mut p = pl(&["a", "b"]);
        let id = p.items[1].id;
        p.move_selected(&[id], true);
        let playlist = collections::PlaylistId::new();
        p.record_whole_restore(WholeRestoreHistory {
            playlist,
            name: "Restored".into(),
            revision: 1,
            index: 1,
            origin: collections::trash::RestoreOrigin { playlist, deletion: uuid::Uuid::new_v4() },
            deletion: None,
        });
        assert!(p.history_matches(false));
        assert!(!p.undo_reorder());
        let deletion = uuid::Uuid::new_v4();
        p.finish_whole_restore_history(false, Some(deletion));
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["a", "b"]);
        assert!(p.redo_reorder());
        assert!(!p.redo_reorder());
        assert_eq!(p.whole_restore_history(true).unwrap().deletion, Some(deletion));
        p.finish_whole_restore_history(true, None);
        assert_eq!(names(&p), ["b", "a"]);
        assert!(p.whole_restore_history(false).unwrap().deletion.is_none());
    }

    #[test]
    fn playlist_structural_draft_restore_history_uses_saved_order() {
        let mut p = pl(&["d", "a", "draft-only"]);
        let destination = collections::PlaylistId::new();
        let origin = collections::trash::RestoreOrigin { playlist: destination, deletion: uuid::Uuid::new_v4() };
        let before = p.runtime_item_order();
        let at = p.insert_restored(2, vec![MediaSource::File(PathBuf::from("b"))]).start;
        let b = p.items[at].persistent_id;
        let c = collections::PlaylistItemId::new();
        let saved = vec![p.items[1].persistent_id, b, c, p.items[0].persistent_id];
        p.record_restoration(before, origin);
        p.record_restoration_saved_order(saved.clone());
        assert_eq!(p.manual_restore_history(destination, false).unwrap().after, saved);
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["d", "a", "draft-only"]);
        assert_eq!(p.manual_restore_history(destination, true).unwrap().after, saved);
        assert!(p.redo_reorder());
        assert_eq!(names(&p), ["d", "a", "b", "draft-only"]);
    }

    #[test]
    fn playlist_manual_restore_history_preserves_persistent_order() {
        let mut p = pl(&["a", "c"]);
        let destination = collections::PlaylistId::new();
        let origin = collections::trash::RestoreOrigin { playlist: destination, deletion: uuid::Uuid::new_v4() };
        let before = p.runtime_item_order();
        let at = p.insert_restored(1, vec![MediaSource::File(PathBuf::from("b"))]).start;
        let id = p.items[at].persistent_id;
        let order: Vec<_> = p.items.iter().map(|item| item.persistent_id).collect();
        p.record_restoration(before, origin);
        let undo = p.manual_restore_history(destination, false).unwrap();
        assert_eq!(undo.after, order);
        assert_eq!(undo.ids, vec![id]);
        assert_eq!(undo.origin, origin);
        assert!(p.undo_reorder());
        let deletion = uuid::Uuid::new_v4();
        p.set_redo_restoration_deletion(deletion);
        let redo = p.manual_restore_history(destination, true).unwrap();
        assert_eq!(redo.after, order);
        assert_eq!(redo.ids, vec![id]);
        assert_eq!(redo.origin, origin);
        assert_eq!(redo.deletion, Some(deletion));
        assert!(p.redo_reorder());
    }

    #[test]
    fn playlist_restore_history_preserves_prior_reorder_and_identity() {
        let mut p = pl(&["a", "c"]);
        let id = p.items[1].id;
        p.move_selected(&[id], true);
        let before = p.runtime_item_order();
        let at = p.insert_restored(1, vec![MediaSource::File(PathBuf::from("b"))]).start;
        let persistent = p.items[at].persistent_id;
        p.record_restoration(
            before,
            collections::trash::RestoreOrigin {
                playlist: collections::PlaylistId::new(),
                deletion: uuid::Uuid::new_v4(),
            },
        );
        assert!(p.history_is_restoration(false));
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["c", "a"]);
        let deletion = uuid::Uuid::new_v4();
        p.set_redo_restoration_deletion(deletion);
        assert_eq!(p.history_deletion(true), Some(deletion));
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["a", "c"]);
        assert!(p.redo_reorder());
        assert!(p.redo_reorder());
        assert_eq!(names(&p), ["c", "b", "a"]);
        assert_eq!(p.items[1].persistent_id, persistent);
    }

    #[test]
    fn playlist_delete_restore_history_rebinds_consumed_trash_ids() {
        let mut p = pl(&["a", "b", "c"]);
        let deleted = p.items[1].clone();
        let original = uuid::Uuid::new_v4();
        let after_undo_restore = uuid::Uuid::new_v4();
        let after_redo_delete = uuid::Uuid::new_v4();
        p.remove_ids_recorded(&HashSet::from([deleted.id]));
        p.set_latest_history_deletion(Some(original));
        let before = p.runtime_item_order();
        // A successful persistent Restore inserts the item with its original ID.
        p.items.insert(1, deleted.clone());
        p.rebuild_order();
        p.record_restoration(
            before,
            collections::trash::RestoreOrigin { playlist: collections::PlaylistId::new(), deletion: original },
        );
        assert!(p.undo_reorder()); // Undo Restore: durable delete created B.
        p.set_redo_restoration_deletion(after_undo_restore);
        p.rebind_history_deletion(original, after_undo_restore, &[deleted.persistent_id]);
        assert_eq!(p.history_deletion(false), Some(after_undo_restore));
        assert!(p.undo_reorder()); // Undo original Delete: restore B.
        assert_eq!(names(&p), ["a", "b", "c"]);
        assert!(p.redo_reorder()); // Redo Delete: durable delete created C.
        p.set_latest_history_deletion(Some(after_redo_delete));
        p.rebind_history_deletion(after_undo_restore, after_redo_delete, &[deleted.persistent_id]);
        assert_eq!(p.history_deletion(true), Some(after_redo_delete));
        assert!(p.redo_reorder()); // Redo Restore: restore C.
        assert_eq!(names(&p), ["a", "b", "c"]);
        assert_eq!(p.items[1].persistent_id, deleted.persistent_id);
    }

    #[test]
    fn playlist_partial_restore_invalidates_incompatible_delete_history() {
        let mut p = pl(&["a", "b", "c"]);
        let removed = [p.items[1].clone(), p.items[2].clone()];
        let deletion = uuid::Uuid::new_v4();
        p.remove_ids_recorded(&HashSet::from([removed[0].id, removed[1].id]));
        p.set_latest_history_deletion(Some(deletion));
        let before = p.runtime_item_order();
        p.items.push(removed[0].clone());
        p.rebuild_order();
        p.record_restoration(
            before,
            collections::trash::RestoreOrigin { playlist: collections::PlaylistId::new(), deletion },
        );
        assert_eq!(p.undo_order.len(), 1);
        assert!(p.history_is_restoration(false));
    }

    #[test]
    fn playlist_history_lifecycle_converts_exact_draft_delete() {
        let paths = ["a.mp4", "b.mp4", "c.mp4"].map(|name| std::env::temp_dir().join(name));
        let mut p = Playlist::new(RepeatMode::Off, false);
        p.add(paths.into_iter().map(MediaSource::File).collect());
        let mut before = collections::PlaylistManifest::new("Test".into());
        before.entries = p
            .items
            .iter()
            .map(|item| collections::PlaylistEntry {
                id: item.persistent_id,
                source: item.source.clone(),
                custom_title: item.custom_title.clone(),
                thumbnail_selection: item.thumbnail_selection,
            })
            .collect();
        let id = p.items[1].id;
        let removed = vec![p.items[1].persistent_id];
        let record = collections::trash::TrashRecord::new(
            collections::CollectionId::new(),
            collections::trash::TrashContent::Items { before, removed },
        )
        .unwrap();
        p.remove_ids_recorded(&HashSet::from([id]));
        p.reconcile_saved_draft_deletion(Some(&record));
        assert_eq!(p.history_deletion(false), Some(record.id));
        assert!(p.undo_reorder());
        assert_eq!(p.history_deletion(true), Some(record.id));
        assert!(p.redo_reorder());
    }

    #[test]
    fn playlist_history_lifecycle_multiple_draft_deletes() {
        let paths = ["a.mp4", "b.mp4", "c.mp4"].map(|name| std::env::temp_dir().join(name));
        let mut p = Playlist::new(RepeatMode::Off, false);
        p.add(paths.into_iter().map(MediaSource::File).collect());
        let mut before = collections::PlaylistManifest::new("Test".into());
        before.entries = p
            .items
            .iter()
            .map(|item| collections::PlaylistEntry {
                id: item.persistent_id,
                source: item.source.clone(),
                custom_title: item.custom_title.clone(),
                thumbnail_selection: item.thumbnail_selection,
            })
            .collect();
        let first = p.items[0].id;
        let second = p.items[1].id;
        let removed = vec![p.items[0].persistent_id, p.items[1].persistent_id];
        let record = collections::trash::TrashRecord::new(
            collections::CollectionId::new(),
            collections::trash::TrashContent::Items { before, removed },
        )
        .unwrap();
        p.remove_ids_recorded(&HashSet::from([first]));
        p.remove_ids_recorded(&HashSet::from([second]));
        p.reconcile_saved_draft_deletion(Some(&record));
        assert_eq!(p.history_deletion(false), Some(record.id));
        assert!(p.undo_reorder());
        assert_eq!(p.history_deletion(false), Some(record.id));
        assert!(p.undo_reorder());
        assert_eq!(p.items.len(), 3);
        assert!(p.redo_reorder());
        let replacement = uuid::Uuid::new_v4();
        p.set_latest_history_deletion(Some(replacement));
        assert_eq!(p.history_deletion(false), Some(replacement));
        assert_eq!(p.history_deletion(true), Some(record.id));
    }

    #[test]
    fn playlist_history_lifecycle_rejects_consolidated_draft_deletes() {
        let mut p = pl(&["a", "b", "c"]);
        let first = p.items[0].id;
        let second = p.items[1].id;
        p.remove_ids_recorded(&HashSet::from([first]));
        p.remove_ids_recorded(&HashSet::from([second]));
        p.reconcile_saved_draft_deletion(None);
        assert!(!p.undo_reorder());
    }

    #[test]
    fn playlist_history_lifecycle_save_reports_global_boundary() {
        let mut p = pl(&["a", "b", "c"]);
        let first = p.items[0].id;
        let second = p.items[1].id;
        p.remove_ids_recorded(&HashSet::from([first]));
        let older = p.history_sequence(false).unwrap();
        p.remove_ids_recorded(&HashSet::from([second]));
        let newer = p.history_sequence(false).unwrap();
        assert!(p.undo_reorder());
        let boundary = p.reconcile_saved_draft_deletion(None);
        assert!(!boundary.keeps(older, false));
        assert!(boundary.keeps(newer, false));
        assert!(!boundary.keeps(newer, true));
        assert!(boundary.keeps(older, true));
        assert!(!p.has_history(false));
        assert!(!p.has_history(true));
    }

    #[test]
    fn playlist_history_lifecycle_manual_save_preserves_durable_delete() {
        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[1].id;
        let deletion = uuid::Uuid::new_v4();
        p.remove_ids_recorded(&HashSet::from([id]));
        p.set_latest_history_deletion(Some(deletion));
        p.clear_draft_delete_history();
        assert_eq!(p.history_deletion(false), Some(deletion));
        assert!(p.undo_reorder());
        p.clear_draft_delete_history();
        assert_eq!(p.history_deletion(true), Some(deletion));
        p.reconcile_saved_draft_deletion(None);
        assert_eq!(p.history_deletion(true), Some(deletion));
        assert!(p.redo_reorder());
    }

    #[test]
    fn playlist_history_lifecycle_restore_survives_boundaries() {
        let mut p = pl(&["a", "c"]);
        let before = p.runtime_item_order();
        p.insert_restored(1, vec![MediaSource::File(PathBuf::from("b"))]);
        p.record_restoration(
            before,
            collections::trash::RestoreOrigin {
                playlist: collections::PlaylistId::new(),
                deletion: uuid::Uuid::new_v4(),
            },
        );
        p.clear_draft_delete_history();
        p.reconcile_saved_draft_deletion(None);
        assert!(p.history_is_restoration(false));
        assert!(p.undo_reorder());
        let deletion = uuid::Uuid::new_v4();
        p.set_redo_restoration_deletion(deletion);
        p.clear_draft_delete_history();
        p.reconcile_saved_draft_deletion(None);
        assert_eq!(p.history_deletion(true), Some(deletion));
        assert!(p.redo_reorder());
    }

    #[test]
    fn playlist_saved_delete_history_tracks_replacement_record() {
        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[1].id;
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        p.remove_ids_recorded(&HashSet::from([id]));
        p.set_latest_history_deletion(Some(first));
        assert_eq!(p.history_deletion(false), Some(first));
        assert!(p.undo_reorder());
        assert_eq!(p.history_deletion(true), Some(first));
        assert!(p.redo_reorder());
        p.set_latest_history_deletion(Some(second));
        assert_eq!(p.history_deletion(false), Some(second));
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["a", "b", "c"]);
    }

    #[test]
    fn playlist_reorder_history_invalidates_redo_and_membership_changes() {
        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[1].id;
        p.move_selected(&[id], true);
        assert!(p.undo_reorder());
        p.move_selected(&[id], false);
        assert!(!p.redo_reorder());
        p.add(vec![MediaSource::File(PathBuf::from("d"))]);
        assert!(!p.undo_reorder());
        p.move_selected(&[id], true);
        p.remove(0);
        assert!(!p.undo_reorder());
        p.clear();
        assert!(!p.redo_reorder());
    }

    #[test]
    fn history_cache_protection_redo_and_parked_addition() {
        let owner = collections::PlaylistId::new();
        let mut p = pl(&["a"]);
        p.insert_recorded(1, vec![MediaSource::File(PathBuf::from("b"))]);
        let added = p.items[1].persistent_id;
        assert!(p.undo_reorder());
        let mut protection = HistoryCacheProtection::default();
        p.collect_cache_protection(owner, &mut protection);
        assert_eq!(protection.items, HashSet::from([(owner, added)]));
        let parked = p.park_history(None).unwrap();
        let mut protection = HistoryCacheProtection::default();
        parked.collect_cache_protection(owner, &mut protection);
        assert_eq!(protection.items, HashSet::from([(owner, added)]));
        assert!(p.resume_history(parked));
        p.clear_reorder_history();
        let mut protection = HistoryCacheProtection::default();
        p.collect_cache_protection(owner, &mut protection);
        assert!(protection.items.is_empty());
    }

    #[test]
    fn history_cache_protection_restore_destinations_and_origins() {
        let owner = collections::PlaylistId::new();
        let source = collections::PlaylistId::new();
        let destination = collections::PlaylistId::new();
        let whole = collections::PlaylistId::new();
        let origin = collections::trash::RestoreOrigin { playlist: source, deletion: uuid::Uuid::new_v4() };
        let mut p = pl(&["a"]);
        let before = p.runtime_item_order();
        let at = p.insert_restored(1, vec![MediaSource::File(PathBuf::from("b"))]).start;
        let local = p.items[at].persistent_id;
        p.record_restoration(before, origin);
        let remote = collections::PlaylistItemId::new();
        p.record_inactive_restore(InactiveRestoreHistory {
            destination,
            origin,
            ids: vec![remote],
            after: vec![remote],
            deletion: None,
        });
        p.record_whole_restore(WholeRestoreHistory {
            playlist: whole,
            name: "Restored".into(),
            revision: 1,
            index: 1,
            origin: collections::trash::RestoreOrigin { playlist: whole, deletion: uuid::Uuid::new_v4() },
            deletion: None,
        });
        p.finish_whole_restore_history(false, Some(uuid::Uuid::new_v4()));
        let mut protection = HistoryCacheProtection::default();
        p.collect_cache_protection(owner, &mut protection);
        assert_eq!(
            protection.items,
            HashSet::from([(owner, local), (source, local), (destination, remote), (source, remote)])
        );
        assert_eq!(protection.playlists, HashSet::from([whole]));
    }

    #[test]
    fn playlist_history_scope_park_and_remap_addition_and_reorder() {
        let mut p = pl(&["a", "c"]);
        p.insert_recorded(1, vec![MediaSource::File(PathBuf::from("b"))]);
        let added = p.items[1].persistent_id;
        let runtime_id = p.items[1].id;
        p.move_selected(&[runtime_id], true);
        assert!(p.undo_reorder());
        assert!(p.undo_reorder());
        let ids: Vec<_> = p.items.iter().map(|item| item.persistent_id).collect();
        let old_max = p.next_id;
        let history = p.park_history(None).unwrap();
        p.clear();
        p.add(vec![MediaSource::File(PathBuf::from("other"))]);
        p.clear();
        p.add(["a", "c"].into_iter().map(|n| MediaSource::File(PathBuf::from(n))).collect());
        for (item, id) in p.items.iter_mut().zip(ids) {
            item.persistent_id = id;
        }
        assert!(p.resume_history(history));
        assert!(p.redo_reorder());
        assert_eq!(p.items[1].persistent_id, added);
        assert!(p.items[1].id >= old_max);
        assert!(p.redo_reorder());
        assert_eq!(names(&p), ["b", "a", "c"]);
        assert!(p.undo_reorder());
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["a", "c"]);
    }

    #[test]
    fn playlist_history_expiry_preserves_nearest_commands() {
        let mut p = pl(&["a", "b", "c"]);
        let a = p.items[0].id;
        let b = p.items[1].id;
        assert!(p.set_item_title_recorded(a, "Old edit"));
        p.remove_ids_recorded(&HashSet::from([b]));
        let deletion = uuid::Uuid::new_v4();
        p.set_latest_history_deletion(Some(deletion));
        assert!(p.set_item_title_recorded(a, "New edit"));
        p.prune_expired_deletion(uuid::Uuid::new_v4());
        assert_eq!(p.undo_order.len(), 3);
        p.prune_expired_deletion(deletion);
        assert_eq!(p.undo_order.len(), 1);
        assert!(p.replay_title_history(false));
        assert!(p.undo_order.is_empty());
        assert!(p.replay_title_history(true));
    }

    #[test]
    fn playlist_history_conflict_discards_only_unreachable_branch() {
        let mut p = pl(&["a", "b"]);
        let a = p.items[0].id;
        let b = p.items[1].id;
        assert!(p.set_item_title_recorded(a, "First"));
        assert!(p.set_item_title_recorded(b, "Second"));
        assert!(p.replay_title_history(false));
        p.items[0].custom_title = Some("External".into());
        assert!(!p.replay_title_history(false));
        p.discard_history_branch(false);
        assert!(!p.has_history(false));
        assert!(p.has_history(true));
        assert!(p.replay_title_history(true));
        assert_eq!(p.items[0].custom_title.as_deref(), Some("External"));
        assert_eq!(p.items[1].custom_title.as_deref(), Some("Second"));
    }

    #[test]
    fn playlist_history_purge_partial_preserves_newer_edits() {
        let mut p = pl(&["a", "b", "c", "d"]);
        let a = p.items[0].id;
        let b = p.items[1].id;
        let c = p.items[2].id;
        assert!(p.set_item_title_recorded(a, "Old edit"));
        p.remove_ids_recorded(&HashSet::from([b, c]));
        let deletion = uuid::Uuid::new_v4();
        p.set_latest_history_deletion(Some(deletion));
        assert!(p.set_item_title_recorded(a, "New edit"));
        // Purging only one member still makes exact deletion replay unsafe.
        p.prune_expired_deletion(deletion);
        assert_eq!(p.undo_order.len(), 1);
        assert!(p.replay_title_history(false));
        assert!(p.undo_order.is_empty());
        assert_eq!(names(&p), ["a", "d"]);
    }

    #[test]
    fn playlist_history_expiry_prunes_parked_redo_without_crossing_gap() {
        let mut p = pl(&["a", "b", "c"]);
        let a = p.items[0].id;
        let b = p.items[1].id;
        assert!(p.set_item_title_recorded(a, "Old edit"));
        p.remove_ids_recorded(&HashSet::from([b]));
        let deletion = uuid::Uuid::new_v4();
        p.set_latest_history_deletion(Some(deletion));
        assert!(p.set_item_title_recorded(a, "New edit"));
        assert!(p.replay_title_history(false));
        assert!(p.undo_reorder());
        assert!(p.replay_title_history(false));
        let mut history = p.park_history(None).unwrap();
        history.prune_expired_deletion(deletion);
        assert_eq!(history.redo.len(), 1);
        assert!(!history.is_empty());
        assert!(p.resume_history(history));
        assert!(p.replay_title_history(true));
        assert!(p.redo_order.is_empty());
    }

    #[test]
    fn playlist_history_scope_park_durable_delete_and_restore() {
        let mut p = pl(&["a", "b", "c"]);
        let item = p.items[1].clone();
        let deletion = uuid::Uuid::new_v4();
        p.remove_ids_recorded(&HashSet::from([item.id]));
        p.set_latest_history_deletion(Some(deletion));
        let ids: Vec<_> = p.items.iter().map(|item| item.persistent_id).collect();
        let history = p.park_history(None).unwrap();
        assert!(history.references_deletion(deletion));
        assert!(!history.references_deletion(uuid::Uuid::new_v4()));
        p.clear();
        p.add(["a", "c"].into_iter().map(|n| MediaSource::File(PathBuf::from(n))).collect());
        for (item, id) in p.items.iter_mut().zip(ids) {
            item.persistent_id = id;
        }
        assert!(p.resume_history(history));
        assert_eq!(p.history_deletion(false), Some(deletion));
        assert!(p.undo_reorder());
        assert_eq!(p.items[1].persistent_id, item.persistent_id);
        assert_ne!(p.items[1].id, item.id);
        let history = p.park_history(None).unwrap();
        assert!(history.references_deletion(deletion));
        assert!(p.resume_history(history));
        assert!(p.redo_reorder());
        assert_eq!(names(&p), ["a", "c"]);
    }

    #[test]
    fn playlist_history_scope_park_restoration_redo_and_reject_draft_delete() {
        let mut p = pl(&["a", "c"]);
        let before = p.runtime_item_order();
        let at = p.insert_restored(1, vec![MediaSource::File(PathBuf::from("b"))]).start;
        let item = p.items[at].persistent_id;
        let source = uuid::Uuid::new_v4();
        let deletion = uuid::Uuid::new_v4();
        p.record_restoration(
            before,
            collections::trash::RestoreOrigin { playlist: collections::PlaylistId::new(), deletion: source },
        );
        assert!(p.undo_reorder());
        p.set_redo_restoration_deletion(deletion);
        let history = p.park_history(None).unwrap();
        assert!(history.references_deletion(source));
        assert!(history.references_deletion(deletion));
        assert!(p.resume_history(history));
        assert!(p.redo_reorder());
        assert_eq!(p.items[1].persistent_id, item);
        let id = p.items[1].id;
        p.remove_ids_recorded(&HashSet::from([id]));
        assert!(p.park_history(None).is_none());
        assert!(!p.undo_reorder());
    }

    #[test]
    fn playlist_history_scope_park_draft_delete_with_context() {
        let mut p = pl(&["a", "b", "c"]);
        let deleted = p.items[1].persistent_id;
        let runtime = p.items[1].id;
        p.remove_ids_recorded(&HashSet::from([runtime]));
        let ids: Vec<_> = p.items.iter().map(|item| item.persistent_id).collect();
        let history = p.park_history(Some(&[deleted])).unwrap();
        assert!(history.matches_draft_context(Some(&[deleted])));
        assert!(!history.matches_draft_context(Some(&[])));
        assert!(!history.matches_draft_context(None));
        p.clear();
        p.add(["a", "c"].into_iter().map(|n| MediaSource::File(PathBuf::from(n))).collect());
        for (item, id) in p.items.iter_mut().zip(ids) {
            item.persistent_id = id;
        }
        assert!(p.resume_history(history));
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["a", "b", "c"]);
        assert_eq!(p.items[1].persistent_id, deleted);
        assert_ne!(p.items[1].id, runtime);
        let history = p.park_history(Some(&[])).unwrap();
        assert!(history.matches_draft_context(Some(&[])));
        assert!(p.resume_history(history));
        assert!(p.redo_reorder());
        assert_eq!(names(&p), ["a", "c"]);
    }

    #[test]
    fn playlist_history_scope_park_external_restore_commands() {
        let mut p = pl(&["a", "b"]);
        let destination = collections::PlaylistId::new();
        let origin = collections::trash::RestoreOrigin { playlist: destination, deletion: uuid::Uuid::new_v4() };
        let item = collections::PlaylistItemId::new();
        p.record_inactive_restore(InactiveRestoreHistory {
            destination,
            origin,
            ids: vec![item],
            after: vec![item],
            deletion: None,
        });
        p.record_whole_restore(WholeRestoreHistory {
            playlist: destination,
            name: "Restored".into(),
            revision: 1,
            index: 1,
            origin,
            deletion: None,
        });
        let whole_deletion = uuid::Uuid::new_v4();
        p.finish_whole_restore_history(false, Some(whole_deletion));
        let ids: Vec<_> = p.items.iter().map(|item| item.persistent_id).collect();
        let history = p.park_history(None).unwrap();
        assert!(history.references_deletion(whole_deletion));
        assert!(history.references_restore_destination(destination));
        assert!(!history.references_restore_destination(collections::PlaylistId::new()));
        p.clear();
        p.add(["a", "b"].into_iter().map(|n| MediaSource::File(PathBuf::from(n))).collect());
        for (item, id) in p.items.iter_mut().zip(ids) {
            item.persistent_id = id;
        }
        assert!(p.resume_history(history));
        assert!(p.history_matches(false));
        assert_eq!(p.inactive_restore_history(false).unwrap().destination, destination);
        assert_eq!(p.whole_restore_history(true).unwrap().deletion, Some(whole_deletion));
        let item_deletion = uuid::Uuid::new_v4();
        p.finish_inactive_restore_history(false, Some(item_deletion));
        let history = p.park_history(None).unwrap();
        assert!(history.references_deletion(item_deletion));
        assert!(history.references_deletion(whole_deletion));
        assert!(!history.references_deletion(uuid::Uuid::new_v4()));
        assert!(p.resume_history(history));
        assert_eq!(p.inactive_restore_history(true).unwrap().deletion, Some(item_deletion));
    }

    #[test]
    fn playlist_history_scope_park_rejects_changed_identity() {
        let mut p = pl(&["a", "b"]);
        let runtime_id = p.items[0].id;
        p.move_selected(&[runtime_id], false);
        let history = p.park_history(None).unwrap();
        p.items[0].persistent_id = collections::PlaylistItemId::new();
        assert!(!p.resume_history(history));
        assert!(!p.undo_reorder());
    }

    #[test]
    fn playlist_history_scope_workspace_reload_does_not_reuse_runtime_ids() {
        let mut p = pl(&["a", "b"]);
        let id = p.items[0].id;
        p.move_selected(&[id], false);
        assert!(p.undo_reorder());
        let previous_max = p.items.iter().map(|item| item.id).max().unwrap();
        p.clear();
        p.add(vec![MediaSource::File(PathBuf::from("c"))]);
        assert!(p.items[0].id > previous_max);
        assert!(!p.undo_reorder());
        assert!(!p.redo_reorder());
        assert_eq!(names(&p), ["c"]);
    }

    #[test]
    fn playlist_history_budget_preserves_nearest_steps() {
        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[0].id;
        assert!(p.set_item_title_recorded(id, &"x".repeat(4096)));
        assert!(p.set_item_title_recorded(id, "short"));
        assert!(p.replay_title_history(false));
        let bytes = p.history_bytes();
        assert!(bytes >= 8192);
        p.trim_history_to(0);
        assert_eq!(p.history_bytes(), 0);
        assert_eq!(p.items[0].custom_title.as_deref(), Some("x".repeat(4096).as_str()));

        let mut p = pl(&["a", "b", "c"]);
        let id = p.items[0].id;
        p.move_selected(&[id], false);
        p.move_selected(&[id], false);
        p.undo_order.shrink_to_fit();
        let budget = size_of::<ReorderCommand>() + p.undo_order.back().unwrap().heap_bytes();
        p.trim_history_to(budget);
        assert_eq!(p.undo_order.len(), 1);
        assert!(p.undo_reorder());
        assert_eq!(names(&p), ["b", "a", "c"]);
        assert!(!p.undo_reorder());
        assert!(p.redo_reorder());
        assert_eq!(names(&p), ["b", "c", "a"]);
    }

    #[test]
    fn playlist_reorder_history_ignores_noop_without_local_step_limit() {
        let mut p = pl(&["a", "b"]);
        let id = p.items[0].id;
        p.move_selected(&[id], true);
        assert!(!p.undo_reorder());
        for i in 0..40 {
            p.move_selected(&[id], i % 2 != 0);
        }
        assert_eq!(p.undo_order.len(), 40);
        for _ in 0..40 {
            assert!(p.undo_reorder());
        }
        assert!(!p.undo_reorder());
    }

    #[test]
    fn playlist_history_large_playlist_uses_shared_budget() {
        let mut p = Playlist::new(RepeatMode::Off, false);
        p.add((0..16_385).map(|i| MediaSource::File(PathBuf::from(format!("{i}.mp4")))).collect());
        let id = p.items[0].id;
        assert!(p.set_item_title_recorded(id, "Edited"));
        p.move_selected(&[id], false);
        assert_eq!(p.undo_order.len(), 2);
        assert!(p.history_bytes() < HISTORY_BUDGET_BYTES);
        assert!(p.undo_reorder());
        assert!(p.replay_title_history(false));
        assert_eq!(p.items[0].id, id);
        assert!(p.items[0].custom_title.is_none());
        assert!(p.replay_title_history(true));
        assert!(p.redo_reorder());
    }

    #[test]
    fn playlist_multi_selection_survives_group_move() {
        let mut p = pl(&["a", "b", "c", "d", "e"]);
        let mut selection = Selection::default();
        selection.click(&p.items, 1, false, false);
        selection.click(&p.items, 2, false, true);
        selection.click(&p.items, 4, true, false);
        let ids = selection.ids(&p.items);
        assert_eq!(ids, vec![p.items[1].id, p.items[2].id, p.items[4].id]);
        p.current = Some(2);
        p.move_selected(&ids, true);
        assert_eq!(names(&p), ["b", "c", "a", "e", "d"]);
        assert_eq!(p.current, Some(1));
        assert_eq!(selection.ids(&p.items), ids);
        p.move_selected(&ids, false);
        assert_eq!(names(&p), ["a", "b", "c", "d", "e"]);
        assert_eq!(p.current, Some(2));
        selection.click(&p.items, 1, true, false);
        assert!(!selection.contains(p.items[1].id));
    }

    #[test]
    fn playlist_group_drag_moves_relative_to_grabbed_row() {
        for grabbed in 4..8 {
            let mut p = pl(&["a", "b", "c", "d", "e", "f", "g", "h"]);
            p.current = Some(7);
            let ids: Vec<_> = p.items[4..].iter().map(|it| it.id).collect();
            let anchor = p.items[grabbed].id;
            assert_eq!(p.group_drop_gap(&ids, anchor, grabbed), None);
            let at = p.group_drop_gap(&ids, anchor, grabbed - 1).unwrap();
            p.drop_selected(&ids, at);
            assert_eq!(names(&p), ["a", "b", "c", "e", "f", "g", "h", "d"]);
            assert_eq!(p.current, Some(6));
            let at = p.group_drop_gap(&ids, anchor, grabbed).unwrap();
            p.drop_selected(&ids, at);
            assert_eq!(names(&p), ["a", "b", "c", "d", "e", "f", "g", "h"]);
            assert_eq!(p.current, Some(7));
        }
    }

    #[test]
    fn removing_many_ids_matches_removing_one_by_one() {
        for shuffle in [false, true] {
            for current in [None, Some(0), Some(3), Some(5)] {
                let mut a = pl(&["a", "b", "c", "d", "e", "f", "g"]);
                a.set_shuffle(shuffle);
                a.current = current;
                let mut b = Playlist {
                    items: a.items.clone(),
                    current: a.current,
                    repeat: a.repeat,
                    shuffle,
                    order: a.order.clone(),
                    next_id: a.next_id,
                    rng: a.rng,
                    undo_order: Default::default(),
                    redo_order: Vec::new(),
                    last_history_edit: 0,
                };
                let gone: HashSet<u64> = [1, 3, 5].iter().map(|&i| a.items[i].id).collect();
                a.remove_ids(&gone);
                for i in (0..b.items.len()).rev() {
                    if gone.contains(&b.items[i].id) {
                        b.remove(i);
                    }
                }
                assert_eq!(names(&a), names(&b));
                assert_eq!(a.current, b.current);
                assert_eq!(a.order, b.order);
            }
        }
    }

    #[test]
    fn playlist_noncontiguous_selection_preserves_gaps() {
        let mut p = pl(&["a", "b", "c", "d", "e"]);
        let ids = [p.items[0].id, p.items[2].id, p.items[3].id];
        p.current = Some(3);
        let at = p.group_drop_gap(&ids, ids[2], 4).unwrap();
        p.drop_selected(&ids, at);
        assert_eq!(names(&p), ["b", "a", "e", "c", "d"]);
        assert_eq!(p.current, Some(4));
        p.move_selected(&ids, true);
        assert_eq!(names(&p), ["a", "b", "c", "d", "e"]);
        assert_eq!(p.current, Some(3));
    }

    #[test]
    fn playlist_group_drop_keeps_relative_order_and_current() {
        let mut p = pl(&["a", "b", "c", "d", "e"]);
        p.set_shuffle(true);
        p.current = Some(3);
        let ids = [p.items[1].id, p.items[3].id];
        let play_order: Vec<_> = p.order.iter().map(|&i| p.items[i].id).collect();
        p.drop_selected(&ids, 5);
        assert_eq!(names(&p), ["a", "c", "b", "e", "d"]);
        assert_eq!(p.current, Some(4));
        assert_eq!(p.order.iter().map(|&i| p.items[i].id).collect::<Vec<_>>(), play_order);
    }

    #[test]
    fn playlist_additions_reject_subtitle_and_document_files() {
        let paths = ["movie.mp4", "subtitle.SRT", "notes.txt", "audio.flac", "subtitle.ass"].map(PathBuf::from);
        let sources = expand_playlist_paths(&paths);
        assert_eq!(sources, vec![MediaSource::File("movie.mp4".into()), MediaSource::File("audio.flac".into())]);
    }

    #[test]
    fn cdda_urls() {
        let cd = |a: &str| match source_for_arg(a) {
            MediaSource::Cd { device, track } => (device, track),
            other => panic!("{other:?}"),
        };
        #[cfg(unix)]
        {
            assert_eq!(cd("cdda://3/dev/sr1"), ("/dev/sr1".into(), 3));
            assert_eq!(cd("cdda:///dev/sr1"), ("/dev/sr1".into(), 0));
        }
        #[cfg(windows)]
        {
            assert_eq!(cd("cdda://3/D:"), ("D:".into(), 3));
            assert_eq!(cd("cdda:///D:"), ("D:".into(), 0));
        }
        assert_eq!(cd("cdda://sr0/"), ("/dev/sr0".into(), 0));
        assert_eq!(cd("cdda://sr0/Track%207.wav"), ("/dev/sr0".into(), 7));
        assert_eq!(cd("cdda://2").1, 2);
    }

    #[test]
    fn insert_in_the_middle_keeps_current() {
        let mut p = pl(&["a", "b", "c"]);
        p.current = Some(2);
        let r = p.insert(1, vec![MediaSource::File("x".into()), MediaSource::File("y".into())]);
        assert_eq!(r, 1..3);
        assert_eq!(names(&p), ["a", "x", "y", "b", "c"]);
        assert_eq!(p.current, Some(4));
        assert_eq!(p.next_index(true), None);
        p.current = Some(0);
        assert_eq!(p.next_index(true), Some(1));
    }

    #[test]
    fn insert_past_the_end_appends() {
        let mut p = pl(&["a"]);
        assert_eq!(p.insert(9, vec![MediaSource::File("b".into())]), 1..2);
        assert_eq!(names(&p), ["a", "b"]);
    }

    #[test]
    fn shuffled_insert_keeps_order_consistent() {
        let mut p = pl(&["a", "b", "c", "d"]);
        p.set_shuffle(true);
        p.current = Some(3);
        p.insert(0, vec![MediaSource::File("x".into()), MediaSource::File("y".into())]);
        assert_eq!(p.current, Some(5));
        let mut order = p.order.clone();
        order.sort();
        assert_eq!(order, (0..6).collect::<Vec<_>>());
    }

    #[test]
    fn file_uris() {
        let path = |s: &str| match source_for_arg(s) {
            MediaSource::File(p) => p,
            other => panic!("{other:?}"),
        };
        assert_eq!(path("file:///tmp/a%20b.mkv"), PathBuf::from("/tmp/a b.mkv"));
        assert_eq!(path("FILE:///tmp/x.mkv"), PathBuf::from("/tmp/x.mkv"));
        assert_eq!(path("file://localhost/tmp/x.mkv"), PathBuf::from("/tmp/x.mkv"));
        assert_eq!(path("file:///tmp/%E2%9C%93.mkv"), PathBuf::from("/tmp/✓.mkv"));
        // A stray % before a multi-byte character used to panic.
        assert_eq!(path("file:///tmp/%aé%"), PathBuf::from("/tmp/%aé%"));
        assert_eq!(MediaSource::Url("http://h/%zé%4".into()).display_name(), "%zé%4");
    }

    #[test]
    fn m3u_export_keeps_one_entry_per_line() {
        let media = std::env::temp_dir().join("a.mkv");
        let mut p = Playlist::new(RepeatMode::Off, false);
        p.add(vec![MediaSource::File(media.clone())]);
        p.items[0].title = Some("evil\n/etc/passwd".into());
        let f = std::env::temp_dir().join(format!("mavplayer-test-{}.m3u", std::process::id()));
        p.save_m3u(&f).unwrap();
        let back = parse_playlist_file(&f);
        let _ = std::fs::remove_file(&f);
        assert_eq!(back, vec![MediaSource::File(media)]);
    }

    #[cfg(unix)]
    #[test]
    fn folder_scan_survives_symlink_loops() {
        let d = std::env::temp_dir().join(format!("mavplayer-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/x.mkv"), b"").unwrap();
        std::os::unix::fs::symlink(&d, d.join("sub/loop")).unwrap();
        let found = expand_paths(std::slice::from_ref(&d));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn move_item_follows_current() {
        let mut p = pl(&["a", "b", "c", "d"]);
        p.current = Some(1);
        p.move_item(1, 3);
        assert_eq!(names(&p), ["a", "c", "d", "b"]);
        assert_eq!(p.current, Some(3));
        p.move_item(3, 0);
        assert_eq!(names(&p), ["b", "a", "c", "d"]);
        assert_eq!(p.current, Some(0));
    }
}
