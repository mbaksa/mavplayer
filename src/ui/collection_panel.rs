//! Full-height collection browser. Playback and browsing state are deliberately separate.

use super::collection_browse::{RowKey, first_cached_thumbnail, media_cached_thumbnail, packed_thumbnail};
use super::player::{Drag, PlayerView};
use super::thumbnails::Preview;
use super::widgets::{format_time, icon, scrollbar, tooltip};
use crate::engine::MediaSource;
use crate::engine::thumbnails::{Thumbnail, ThumbnailPolicy};
use crate::fuzzy::{SearchField, SearchQuery};
use crate::icons::Icon;
use crate::playlist::collections::summary::{DurationLookup, PlaylistSummary, SummaryCache};
use crate::playlist::collections::{PlaylistId, artwork::PlaylistArtwork, thumbnail_cache::Pack};
use crate::settings::{CollectionPlaylistSort, PlaylistThumbnails, Settings};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, DragMoveEvent, ExternalPaths, FocusHandle, Focusable,
    Hsla, ImageId, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, SharedString, UniformListScrollHandle, Window,
    canvas, deferred, div, point, prelude::*, px, relative, size,
};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const ROW_HEIGHT: f32 = 44.;
const ARTWORK_ROW_HEIGHT: f32 = 52.;
const SUMMARY_BATCH: usize = 8;
const ARTWORK_BATCH: usize = 4;
const ARTWORK_CACHE_LIMIT: usize = 64;
const AUTOMATIC_ARTWORK_CANDIDATES: usize = 8;

struct CollectionPlaylistDrag {
    id: PlaylistId,
    title: SharedString,
}

struct CollectionDragPreview {
    title: SharedString,
    theme: super::theme::Theme,
}

impl gpui::Render for CollectionDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
        let t = self.theme;
        div()
            .max_w(px(280.))
            .px_3()
            .py_1()
            .rounded(px(6.))
            .bg(t.surface)
            .border_1()
            .border_color(t.accent)
            .shadow_md()
            .text_size(px(13.))
            .text_color(t.text)
            .truncate()
            .child(self.title.clone())
    }
}

// Translate a gap in the original order to the final index after removal.
fn playlist_drop_index(from: usize, gap: usize, count: usize) -> Option<usize> {
    if from >= count || gap > count {
        return None;
    }
    Some(if gap > from { gap - 1 } else { gap })
}

fn row_height(show_artwork: bool) -> f32 {
    if show_artwork { ARTWORK_ROW_HEIGHT } else { ROW_HEIGHT }
}

#[derive(Clone, PartialEq)]
enum ArtworkKey {
    Custom(PlaylistArtwork),
    Automatic { rows: Vec<RowKey>, directory: PathBuf, color: Hsla, policy: ThumbnailPolicy },
}

impl ArtworkKey {
    fn load(&self, playlist: PlaylistId, settings: &Settings, cancel: &AtomicBool) -> Option<Thumbnail> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let thumbnail = match self {
            Self::Custom(artwork) => match artwork.decode_bgra() {
                Ok(image) => Thumbnail { time: 0., image },
                Err(err) => {
                    log::warn!("Could not decode playlist artwork for {playlist}: {err}");
                    return None;
                }
            },
            Self::Automatic { rows, color, policy, .. } => {
                let settings = settings.with_thumbnail_policy(*policy);
                first_cached_thumbnail(playlist, rows, &settings, *color, cancel)?
            }
        };
        // Keep the decoded row image small while preserving the original aspect
        // ratio and enough pixels for high-DPI displays. Stored artwork is not changed.
        let Thumbnail { time, image } = thumbnail;
        let image = if image.width() > 216 || image.height() > 132 {
            image::DynamicImage::ImageRgba8(image).thumbnail(216, 132).into_rgba8()
        } else {
            image
        };
        Some(Thumbnail { time, image })
    }
}

// Only one scrub target is active. The worker never changes playback or selection.
#[derive(Clone, PartialEq)]
struct ScrubTarget {
    playlist: PlaylistId,
    index: usize,
    count: usize,
    row: RowKey,
    custom_title: Option<String>,
    runtime_title: Option<String>,
    runtime_duration: Option<String>,
    policy: ThumbnailPolicy,
    directory: PathBuf,
    color: Hsla,
}

struct ScrubCaption {
    title: String,
    file_name: Option<String>,
    duration: Option<String>,
}

impl ScrubCaption {
    fn new(target: &ScrubTarget, metadata: Option<&crate::engine::probe::ProbeResult>) -> Self {
        let item = target.row.item(target.custom_title.clone(), metadata);
        let title = target.runtime_title.clone().unwrap_or_else(|| item.display_title());
        let file_name = item.source.display_name();
        Self {
            file_name: (file_name != title).then_some(file_name),
            title,
            duration: target.runtime_duration.clone().or_else(|| item.duration.map(format_time)),
        }
    }
}

#[derive(Default)]
struct CollectionScrub {
    target: Option<ScrubTarget>,
    bounds: Bounds<Pixels>,
    scroll_offset: Option<gpui::Point<Pixels>>,
    loaded: Option<(ScrubTarget, Option<Preview>, ScrubCaption)>,
    pack: Option<(PlaylistId, PathBuf, Option<Pack>)>,
    pending: Option<Arc<AtomicBool>>,
}

fn scrub_index(fraction: f32, count: usize) -> Option<usize> {
    if count == 0 || !fraction.is_finite() {
        return None;
    }
    Some(((fraction.clamp(0., 1.) * count as f32) as usize).min(count - 1))
}

struct CachedArtwork {
    key: ArtworkKey,
    preview: Option<Preview>,
    stale: bool,
}

#[derive(Default)]
struct CollectionArtwork {
    entries: HashMap<PlaylistId, CachedArtwork>,
    order: VecDeque<PlaylistId>,
    visible: HashSet<PlaylistId>,
    pending: Option<Arc<AtomicBool>>,
    generation: u64,
    retired: Vec<ImageId>,
}

impl CollectionArtwork {
    fn evict(&mut self, id: PlaylistId) {
        if let Some(entry) = self.entries.remove(&id)
            && let Some(preview) = entry.preview
        {
            self.retired.push(preview.image.id);
        }
        self.order.retain(|&old| old != id);
    }

    fn trim(&mut self) {
        let limit = ARTWORK_CACHE_LIMIT.max(self.visible.len());
        while self.entries.len() > limit {
            let Some(id) = self.order.iter().find(|id| !self.visible.contains(*id)).copied() else {
                break;
            };
            self.evict(id);
        }
    }

    fn clear(&mut self) {
        if self.entries.is_empty()
            && self.visible.is_empty()
            && self.pending.as_ref().is_none_or(|cancel| cancel.load(Ordering::Relaxed))
        {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        if let Some(cancel) = &self.pending {
            cancel.store(true, Ordering::Relaxed);
        }
        self.retired.extend(self.entries.drain().filter_map(|(_, entry)| entry.preview.map(|p| p.image.id)));
        self.order.clear();
        self.visible.clear();
    }
}

pub(super) struct CollectionPanel {
    pub open: bool,
    pub browse: super::collection_browse::BrowsePanel,
    artwork: CollectionArtwork,
    scrub: CollectionScrub,
    pub replace_media: bool,
    pub filter_open: bool,
    pub focus: FocusHandle,
    pub selected: Option<PlaylistId>,
    pub dragging: bool,
    drop_gap: Option<usize>,
    pub scroll: UniformListScrollHandle,
    pub region_bounds: Rc<Cell<Bounds<Pixels>>>,
    headers: Vec<PlaylistSummary>,
    last_active: Option<PlaylistId>,
    summaries: HashMap<PlaylistId, PlaylistSummary>,
    epoch: u64,
    busy: bool,
    refresh: bool,
}

impl CollectionPanel {
    pub fn new(focus: FocusHandle, browse_focus: FocusHandle) -> Self {
        Self {
            open: false,
            browse: super::collection_browse::BrowsePanel::new(browse_focus),
            artwork: CollectionArtwork::default(),
            scrub: CollectionScrub::default(),
            replace_media: false,
            filter_open: false,
            focus,
            selected: None,
            dragging: false,
            drop_gap: None,
            scroll: UniformListScrollHandle::new(),
            region_bounds: Default::default(),
            headers: Vec::new(),
            last_active: None,
            summaries: HashMap::new(),
            epoch: 0,
            busy: false,
            refresh: false,
        }
    }

    pub(super) fn clear_artwork_cache(&mut self) {
        self.artwork.clear();
        self.clear_scrub();
    }

    /// Drop bounded read caches, but keep the current scrub target and selection.
    pub(super) fn invalidate_media_previews(&mut self) {
        self.artwork.clear();
        self.browse.clear_cache();
        self.invalidate_scrub_image();
    }

    pub(super) fn refresh_media_previews(&mut self, path: &Path) {
        let matches = |row: &RowKey| matches!(&row.source, MediaSource::File(file) if file == path);
        for entry in self.artwork.entries.values_mut() {
            if let ArtworkKey::Automatic { rows, .. } = &entry.key
                && rows.iter().any(matches)
            {
                entry.stale = true;
            }
        }
        if self.artwork.pending.is_some() {
            self.artwork.generation = self.artwork.generation.wrapping_add(1);
        }
        self.browse.refresh_media_previews(path);
        if self.scrub.target.as_ref().is_some_and(|target| matches(&target.row)) {
            self.invalidate_scrub_image();
        }
    }

    pub(super) fn clear_order_drag(&mut self) {
        self.dragging = false;
        self.drop_gap = None;
    }

    pub(super) fn clear_scrub(&mut self) {
        self.scrub.target = None;
        self.invalidate_scrub_image();
    }

    fn invalidate_scrub_image(&mut self) {
        self.scrub.pack = None;
        if let Some(cancel) = &self.scrub.pending {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some((_, Some(preview), _)) = self.scrub.loaded.take() {
            self.artwork.retired.push(preview.image.id);
        }
    }

    pub(super) fn take_retired_artwork_images(&mut self) -> Vec<ImageId> {
        std::mem::take(&mut self.artwork.retired)
    }

    pub(super) fn browse_summary(&self, id: PlaylistId) -> Option<&PlaylistSummary> {
        self.summaries.get(&id).or_else(|| self.headers.iter().find(|h| h.id == id))
    }

    fn invalidate(&mut self, refresh: bool) {
        self.epoch = self.epoch.wrapping_add(1);
        self.summaries.clear();
        self.refresh = refresh;
        if refresh {
            self.artwork.clear();
            self.clear_scrub();
        }
    }

    pub(super) fn refresh_incomplete(&mut self) -> bool {
        if !self.open {
            return false;
        }
        let count = self.summaries.len();
        self.summaries.retain(|_, summary| summary.unknown_duration_count == 0);
        if count == self.summaries.len() && !self.busy {
            return false;
        }
        self.epoch = self.epoch.wrapping_add(1);
        true
    }
}

fn duration_rank(summary: &PlaylistSummary) -> u8 {
    if summary.unknown_duration_count == 0 {
        0
    } else if summary.unknown_duration_count < summary.item_count {
        1
    } else {
        2
    }
}

fn visible_indices(headers: &[PlaylistSummary], filter: &str) -> Vec<usize> {
    let query = SearchQuery::new(filter);
    headers
        .iter()
        .enumerate()
        .filter_map(|(i, header)| {
            (query.is_empty() || query.score(&[SearchField::new(&header.name)]).is_some()).then_some(i)
        })
        .collect()
}

// Keep at least 120 logical pixels for video and for each visible list.
// A narrow viewport automatically falls back to the single-panel layout.
fn panel_width(viewport: f32, playlist: f32, collection: f32, replace: bool) -> (f32, f32) {
    let available = (viewport - 120.).max(120.);
    let max = if replace { available } else { (available - 120.).max(120.) };
    let playlist = playlist.clamp(120., max);
    if replace {
        return (playlist, available);
    }
    let collection_max = (available - playlist).max(120.);
    (collection.clamp(120., collection_max), collection_max)
}

impl PlayerView {
    pub(super) fn collection_region_width(&self, viewport: f32) -> f32 {
        let replace = self.collection_panel.replace_media;
        let (width, _) =
            panel_width(viewport, self.settings.playlist_width, self.settings.collection_panel_width, replace);
        if replace { width } else { width + self.settings.playlist_width.clamp(120., (viewport - 240.).max(120.)) }
    }

    pub(super) fn collection_filter_focused(&self, window: &Window, cx: &App) -> bool {
        self.collection_panel.filter_open
            && self.inputs.get("collection_filter").is_some_and(|input| input.focus_handle(cx).is_focused(window))
    }

    pub(super) fn collection_keyboard_focused(&self, window: &Window, _cx: &App) -> bool {
        self.collection_panel.open
            && self.playlist_region_shown()
            && self.menu.is_none()
            && self.dialog.is_none()
            && self.collection_panel.focus.is_focused(window)
    }

    fn collection_filter_text(&self, cx: &App) -> String {
        if self.collection_panel.filter_open {
            self.inputs.get("collection_filter").map(|input| input.read(cx).text()).unwrap_or_default()
        } else {
            String::new()
        }
    }

    fn collection_durations_pending(&self, indices: &[usize]) -> bool {
        self.settings.collection_playlist_sort == CollectionPlaylistSort::Duration
            && indices.iter().any(|&i| {
                i != self.playlist_library.active
                    && !self.collection_panel.summaries.contains_key(&self.collection_panel.headers[i].id)
            })
    }

    fn collection_indices(&self, cx: &App) -> Vec<usize> {
        let headers = &self.collection_panel.headers;
        let mut indices = visible_indices(headers, &self.collection_filter_text(cx));
        let sort = self.settings.collection_playlist_sort;
        let descending = self.settings.collection_sort_descending;
        let direction = |order: std::cmp::Ordering| if descending { order.reverse() } else { order };
        match sort {
            CollectionPlaylistSort::Manual => {}
            CollectionPlaylistSort::Name => {
                if descending {
                    indices.sort_by_cached_key(|&i| std::cmp::Reverse(headers[i].name.to_lowercase()));
                } else {
                    indices.sort_by_cached_key(|&i| headers[i].name.to_lowercase());
                }
            }
            CollectionPlaylistSort::ItemCount => {
                let count = |i: usize| {
                    if i == self.playlist_library.active { self.playlist.items.len() } else { headers[i].item_count }
                };
                indices.sort_by(|&a, &b| direction(count(a).cmp(&count(b))));
            }
            CollectionPlaylistSort::Duration if !self.collection_durations_pending(&indices) => {
                // Missing metadata is not a duration of zero. Partial totals
                // and wholly unknown durations stay after complete totals.
                let active = headers.get(self.playlist_library.active).map(|h| self.active_collection_summary(h));
                let summary = |i: usize| {
                    let header = &headers[i];
                    if i == self.playlist_library.active {
                        active.as_ref().unwrap_or(header)
                    } else {
                        self.collection_panel.summaries.get(&header.id).unwrap_or(header)
                    }
                };
                indices.sort_by(|&a, &b| {
                    let a = summary(a);
                    let b = summary(b);
                    duration_rank(a)
                        .cmp(&duration_rank(b))
                        .then_with(|| direction(a.known_duration_us.cmp(&b.known_duration_us)))
                });
            }
            CollectionPlaylistSort::Duration => {}
        }
        indices
    }

    pub(super) fn collection_view_order_changed(&mut self, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        self.collection_panel.clear_scrub();
        self.collection_panel.clear_order_drag();
        let indices = self.collection_indices(cx);
        if let Some(row) =
            indices.iter().position(|&i| Some(self.collection_panel.headers[i].id) == self.collection_panel.selected)
        {
            self.collection_panel.scroll.scroll_to_item(row, gpui::ScrollStrategy::Top);
        }
        self.settings.save();
        cx.notify();
    }

    pub(super) fn set_collection_thumbnail_mode(&mut self, mode: PlaylistThumbnails, cx: &mut Context<Self>) {
        if self.settings.collection_panel_thumbnails == mode {
            return;
        }
        self.settings.collection_panel_thumbnails = mode;
        self.collection_panel.clear_artwork_cache();
        self.collection_view_order_changed(cx);
    }

    pub(super) fn collection_can_reorder(&self, cx: &App) -> bool {
        self.playlist_library.writable
            && !self.settings.collection_order_locked
            && self.settings.collection_playlist_sort == CollectionPlaylistSort::Manual
            && self.collection_filter_text(cx).trim().is_empty()
    }

    fn reorder_collection_playlist(&mut self, id: PlaylistId, to: usize, cx: &mut Context<Self>) {
        if !self.collection_can_reorder(cx) {
            return;
        }
        let name = self.playlist_library.playlist_browse_name(id).unwrap_or("this playlist").to_owned();
        match self.playlist_library.reorder_playlist(id, to) {
            Ok(true) => {
                self.enforce_history_budget();
                // All summary and artwork entries are keyed by persistent ID.
                // Preserve them and the selected/browsed playlist on reorder.
                self.collection_panel.headers = self.playlist_library.playlist_summary_headers(false);
                self.collection_panel.clear_scrub();
                self.collection_panel.selected = Some(id);
                self.collection_panel.scroll.scroll_to_item(to, gpui::ScrollStrategy::Bottom);
            }
            Ok(false) => {}
            Err(err) => {
                log::warn!("Could not reorder playlist {id}: {err}");
                self.osd(format!("Could not change the order of \"{name}\" - {err}."), cx);
            }
        }
        cx.notify();
    }

    pub(super) fn replay_collection_order(
        &mut self,
        redo: bool,
        playback_origin: Option<PlaylistId>,
        cx: &mut Context<Self>,
    ) {
        if self.settings.collection_order_locked && self.playlist_library.collection_history_is_reorder(redo) {
            self.osd("Unlock playlist order to undo or redo reordering", cx);
            return;
        }
        let action_label = self.playlist_library.collection_history_action_label(redo);
        let sequence = self.playlist_library.collection_history_sequence(redo);
        let result = if playback_origin.is_some() {
            self.playlist_library.replay_collection_order_with_origin(redo, playback_origin)
        } else {
            self.playlist_library.replay_collection_order(redo)
        };
        match result {
            Ok(Some(id)) => {
                if !self.playlist_library.collection_history_is_reorder(!redo) {
                    self.collection_panel.invalidate_media_previews();
                    self.playlist_previews.invalidate_read_cache();
                    if self.playlist_library.playlist_index(id).is_none() && self.collection_panel.selected == Some(id)
                    {
                        self.collection_panel.selected = None;
                    }
                }
                self.enforce_history_budget();
                self.stop_playlist_pan();
                self.collection_panel.clear_scrub();
                self.collection_panel.clear_order_drag();
                self.collection_panel.headers = self.playlist_library.playlist_summary_headers(false);
                if let Some(selected) = self.collection_panel.selected
                    && let Some(index) = self
                        .collection_indices(cx)
                        .iter()
                        .position(|&i| self.collection_panel.headers[i].id == selected)
                {
                    self.collection_panel.scroll.scroll_to_item(index, gpui::ScrollStrategy::Bottom);
                }
                let label = action_label
                    .unwrap_or_else(|| if redo { "Redo Move Playlist".into() } else { "Undo Move Playlist".into() });
                self.osd(super::player::history_confirmation(&label, redo), cx);
            }
            Ok(None) => self.osd(
                if redo { "Nothing to redo in collection order" } else { "Nothing to undo in collection order" },
                cx,
            ),
            Err(err) => {
                // A failed write keeps its command; an incompatible order discards the branch.
                if sequence.is_some() && self.playlist_library.collection_history_sequence(redo).is_none() {
                    self.apply_history_boundary(crate::playlist::HistoryBoundary::lost_branch(sequence, redo));
                }
                self.osd(format!("Could not {} collection change - {err}", if redo { "redo" } else { "undo" }), cx)
            }
        }
        cx.notify();
    }

    fn open_collection_playlist_actions(&mut self, id: PlaylistId, window: &mut Window, cx: &mut Context<Self>) {
        use super::menu::MenuItem;
        let Some(index) = self.playlist_library.playlist_index(id) else {
            return;
        };
        let last = self.playlist_library.slots.len() - 1;
        let enabled = self.collection_can_reorder(cx);
        self.stop_playlist_pan();
        self.collection_panel.clear_scrub();
        self.collection_panel.selected = Some(id);
        window.focus(&self.collection_panel.focus);
        let active = self.playlist_library.active_playlist_id() == Some(id);
        let mut items = vec![
            MenuItem::action("Activate playlist", move |this, w, cx| this.activate_collection_playlist(id, w, cx))
                .enabled(!active),
            MenuItem::Header("ORDER IN COLLECTION".into()),
            MenuItem::action("Move up", move |this, _, cx| {
                if let Some(i) = this.playlist_library.playlist_index(id) {
                    this.reorder_collection_playlist(id, i.saturating_sub(1), cx);
                }
            })
            .icon(Icon::Up)
            .enabled(enabled && index > 0),
            MenuItem::action("Move down", move |this, _, cx| {
                if let Some(i) = this.playlist_library.playlist_index(id) {
                    this.reorder_collection_playlist(id, i + 1, cx);
                }
            })
            .icon(Icon::Down)
            .enabled(enabled && index < last),
            MenuItem::action("Move to top", move |this, _, cx| this.reorder_collection_playlist(id, 0, cx))
                .enabled(enabled && index > 0),
            MenuItem::action("Move to bottom", move |this, _, cx| {
                let last = this.playlist_library.slots.len().saturating_sub(1);
                this.reorder_collection_playlist(id, last, cx);
            })
            .enabled(enabled && index < last),
        ];
        if active {
            items.extend(self.playlist_panel_menu(cx));
        } else {
            let collection = self.playlist_library.collection_id();
            items.push(MenuItem::Header("PLAYLIST".into()));
            items.push(
                MenuItem::action("Duplicate playlist…", move |this, w, cx| {
                    this.show_dialog(super::dialogs::Dialog::DuplicateInactivePlaylist(collection, id), w, cx);
                })
                .enabled(self.playlist_library.writable),
            );
            items.push(self.recycle_bin_menu_item());
            items.push(
                MenuItem::action("New playlist…", |this, w, cx| {
                    this.show_dialog(super::dialogs::Dialog::NamePlaylist(false), w, cx);
                })
                .enabled(self.playlist_library.writable),
            );
            items.push(
                MenuItem::action("Delete playlist…", move |this, w, cx| {
                    this.show_dialog(super::dialogs::Dialog::DeleteInactivePlaylist(collection, id), w, cx);
                })
                .icon(Icon::Delete)
                .enabled(collection.is_some() && self.playlist_library.can_delete()),
            );
            items.push(MenuItem::Header("TRANSFER".into()));
            items.push(MenuItem::action("Copy playlist to collection…", move |this, w, cx| {
                this.open_copy_playlist(
                    super::menu::CopyChoice::InactivePlaylistTransfer(collection, id, false, false),
                    w,
                    cx,
                );
            }));
            items.push(
                MenuItem::action("Move playlist to collection…", move |this, w, cx| {
                    this.open_copy_playlist(
                        super::menu::CopyChoice::InactivePlaylistTransfer(collection, id, true, false),
                        w,
                        cx,
                    );
                })
                .enabled(
                    self.playlist_library.writable && collection.is_some() && self.playlist_library.slots.len() > 1,
                ),
            );
            items.push(MenuItem::action("Queue playlist copy…", move |this, w, cx| {
                this.open_copy_playlist(
                    super::menu::CopyChoice::InactivePlaylistTransfer(collection, id, false, true),
                    w,
                    cx,
                );
            }));
            items.push(MenuItem::Header("SAVE".into()));
            items.push(
                MenuItem::action("Save current playlist state", move |this, _, cx| {
                    this.save_inactive_playlist_workspace(id, None, cx);
                })
                .icon(Icon::Save)
                .enabled(self.playlist_library.writable),
            );
        }
        if !active {
            items.push(MenuItem::Header("CONTENTS".into()));
            let collection = self.playlist_library.collection_id();
            for (label, dirs_mode, playlists_only) in
                [("Add files", false, false), ("Add folder", true, false), ("Import playlist from file", false, true)]
            {
                items.push(
                    MenuItem::action(label, move |this, w, cx| {
                        this.prompt_inactive_playlist_add(collection, id, dirs_mode, playlists_only, w, cx);
                    })
                    .enabled(self.playlist_library.writable && collection.is_some()),
                );
            }
            items.push(
                MenuItem::action("Export playlist (M3U)", move |this, _, cx| {
                    this.export_inactive_playlist(id, cx);
                })
                .icon(Icon::Export)
                .enabled(
                    self.playlist_library
                        .playlist_browse_snapshot(id)
                        .is_some_and(|snapshot| !snapshot.sources.is_empty()),
                ),
            );
            items.push(
                MenuItem::action("Clear playlist", move |this, _, cx| {
                    this.clear_inactive_playlist_contents(collection, id, cx);
                })
                .icon(Icon::Clear)
                .enabled(
                    self.playlist_library.writable
                        && collection.is_some()
                        && self
                            .playlist_library
                            .playlist_browse_snapshot(id)
                            .is_some_and(|snapshot| !snapshot.sources.is_empty()),
                ),
            );
        }
        if !active {
            let collection = self.playlist_library.collection_id();
            let has_files = self.playlist_library.playlist_browse_snapshot(id).is_some_and(|snapshot| {
                snapshot.sources.iter().any(|source| matches!(source, crate::engine::MediaSource::File(_)))
            });
            items.push(MenuItem::Header("GENERATE".into()));
            for force in [false, true] {
                items.push(
                    MenuItem::action(
                        if force { "Regenerate visualizations…" } else { "Generate missing visualizations…" },
                        move |this, window, cx| {
                            this.open_inactive_visualization_selection(collection, id, force, window, cx);
                        },
                    )
                    .enabled(has_files),
                );
            }
            items.push(
                MenuItem::action("Generate missing playlist thumbnails", move |this, _, cx| {
                    this.generate_inactive_playlist_assets(collection, id, false, true, true, cx);
                })
                .enabled(has_files),
            );
            items.push(
                MenuItem::action("Generate missing filmstrip thumbnails", move |this, _, cx| {
                    this.generate_inactive_playlist_assets(collection, id, false, false, true, cx);
                })
                .enabled(has_files && self.settings.timeline_thumbnails),
            );
            items.push(
                MenuItem::action("Generate missing waveforms", move |this, _, cx| {
                    this.generate_inactive_playlist_assets(collection, id, true, false, true, cx);
                })
                .enabled(has_files && self.settings.timeline_waveform),
            );
            items.push(
                MenuItem::action("Regenerate audio waveforms", move |this, _, cx| {
                    this.generate_inactive_playlist_assets(collection, id, true, false, false, cx);
                })
                .enabled(has_files && self.settings.timeline_waveform),
            );
            for force in [false, true] {
                let mut entries = vec![MenuItem::action("All barcode types", move |this, _, cx| {
                    this.generate_inactive_source_barcodes(collection, id, None, force, cx);
                })];
                for mode in crate::settings::BarcodeImportRules::MODES {
                    entries.push(MenuItem::action(mode.label(), move |this, _, cx| {
                        this.generate_inactive_source_barcodes(collection, id, Some(mode), force, cx);
                    }));
                }
                items.push(
                    MenuItem::submenu(
                        if force { "Regenerate source barcodes" } else { "Generate missing source barcodes" },
                        entries,
                    )
                    .enabled(has_files),
                );
            }
        }
        self.open_playlist_management(id, items, window.mouse_position(), active, cx);
    }

    pub(super) fn set_collection_panel_replace(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.collection_panel_replace == replace {
            return;
        }
        self.settings.collection_panel_replace = replace;
        self.settings.save();
        if self.collection_panel.open && self.playlist_region_shown() {
            window.focus(&self.collection_panel.focus);
        }
        cx.notify();
    }

    pub(super) fn toggle_collection_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        self.playlist_previews.hover = None;
        self.playlist_previews.pointer = None;
        self.playlist_hovered = None;
        self.cache_badges.audio_hover = None;
        self.collection_panel.browse.hide();
        self.collection_panel.clear_order_drag();
        self.collection_panel.open = !self.collection_panel.open;
        if !self.collection_panel.open {
            self.collection_panel.clear_artwork_cache();
        }
        self.collection_panel.invalidate(false);
        if self.collection_panel.open {
            self.collection_panel.headers = self.playlist_library.playlist_summary_headers(false);
            self.collection_panel.selected = self.playlist_library.active_playlist_id();
            self.collection_panel.filter_open = false;
            self.collection_panel.scroll.0.borrow().base_handle.set_offset(point(px(0.), px(0.)));
            let indices = self.collection_indices(cx);
            if let Some(row) = indices.iter().position(|&i| i == self.playlist_library.active) {
                self.collection_panel.scroll.scroll_to_item(row, gpui::ScrollStrategy::Top);
            }
            window.focus(&self.collection_panel.focus);
        } else {
            window.focus(&self.playlist_focus);
        }
        cx.notify();
    }

    pub(super) fn toggle_collection_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        self.collection_panel.clear_scrub();
        self.collection_panel.filter_open = !self.collection_panel.filter_open;
        // Opening or closing the filter must not change the browsed playlist.
        self.collection_panel.scroll.0.borrow().base_handle.set_offset(point(px(0.), px(0.)));
        if self.collection_panel.filter_open {
            let t = self.theme;
            let input = self.input("collection_filter", "Filter playlists…", window, cx);
            input.update(cx, |input, cx| {
                input.set_text("", cx);
                input.colors = (t.text, t.text_disabled, t.accent_soft, t.accent);
            });
            window.focus(&input.focus_handle(cx));
        } else {
            window.focus(&self.collection_panel.focus);
        }
        cx.notify();
    }

    pub(super) fn activate_collection_playlist(&mut self, id: PlaylistId, window: &mut Window, cx: &mut Context<Self>) {
        // Resolve by persistent identity again: indices may change after an Inbox import.
        let Some(index) = self.playlist_library.playlist_index(id) else {
            return;
        };
        self.switch_playlist_workspace(index, window, cx);
        self.collection_panel.selected = Some(id);
        self.collection_panel.browse.hide();
        if self.collection_panel.replace_media || self.settings.collection_close_on_activate {
            self.toggle_collection_panel(window, cx);
        } else {
            window.focus(&self.collection_panel.focus);
        }
        cx.notify();
    }

    pub(super) fn collection_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        if key == "escape" {
            self.toggle_collection_panel(window, cx);
            return;
        }
        if key == "tab" {
            if self.focus_browsed_playlist(window, cx) {
                return;
            }
            if self.playlist_shown() {
                self.playlist_focus_list(window, cx);
            } else {
                window.focus(&self.focus);
            }
            cx.notify();
            return;
        }
        let visible = self.collection_indices(cx);
        if visible.is_empty() {
            return;
        }
        let current =
            visible.iter().position(|&i| Some(self.collection_panel.headers[i].id) == self.collection_panel.selected);
        if key == "enter" {
            let id = self.collection_panel.headers[visible[current.unwrap_or(0)]].id;
            self.activate_collection_playlist(id, window, cx);
            return;
        }
        let page = (f32::from(self.collection_panel.scroll.0.borrow().base_handle.bounds().size.height)
            / row_height(self.settings.collection_panel_thumbnails.inline()))
        .floor()
        .max(1.) as usize;
        let pos = current.unwrap_or(0);
        let target = match key {
            "up" => pos.saturating_sub(1),
            "down" => {
                if current.is_some() {
                    pos.saturating_add(1)
                } else {
                    0
                }
            }
            "pageup" => pos.saturating_sub(page),
            "pagedown" => pos.saturating_add(page),
            "home" => 0,
            "end" => visible.len() - 1,
            _ => return,
        }
        .min(visible.len() - 1);
        self.collection_panel.clear_scrub();
        self.collection_panel.selected = Some(self.collection_panel.headers[visible[target]].id);
        self.collection_panel.scroll.scroll_to_item(
            target,
            if target < pos { gpui::ScrollStrategy::Top } else { gpui::ScrollStrategy::Bottom },
        );
        cx.notify();
    }

    fn collection_scrub_allowed(&self, window: &Window, cx: &App) -> bool {
        self.collection_panel.open
            && self.playlist_region_shown()
            && self.settings.collection_panel_thumbnails.scrubbing()
            && window.is_window_hovered()
            && self.menu.is_none()
            && self.dialog.is_none()
            && self.drag.is_none()
            && self.playlist_pan.is_none()
            && !self.collection_pan_inertial
            && !cx.has_active_drag()
    }

    fn collection_scrub_target(&self, playlist: PlaylistId, fraction: f32) -> Option<ScrubTarget> {
        let (index, count, row, custom_title, runtime_title, runtime_duration) =
            if self.playlist_library.active_playlist_id() == Some(playlist) {
                let count = self.playlist.items.len();
                let index = scrub_index(fraction, count)?;
                let item = self.playlist.items.get(index)?;
                (
                    index,
                    count,
                    RowKey { id: item.persistent_id, source: item.source.clone(), choice: item.thumbnail_selection },
                    item.custom_title.clone(),
                    (item.custom_title.is_some() || item.title.as_ref().is_some_and(|title| !title.trim().is_empty()))
                        .then(|| item.display_title()),
                    item.duration.filter(|d| d.is_finite() && *d > 0.).map(format_time),
                )
            } else {
                let snapshot = self.playlist_library.playlist_browse_snapshot(playlist)?;
                let count = snapshot.sources.len();
                let index = scrub_index(fraction, count)?;
                (
                    index,
                    count,
                    RowKey {
                        id: *snapshot.ids.get(index)?,
                        source: snapshot.sources.get(index)?.clone(),
                        choice: snapshot.thumbnail_selections.get(&index).copied(),
                    },
                    snapshot.custom_titles.get(&index).cloned(),
                    None,
                    None,
                )
            };
        Some(ScrubTarget {
            playlist,
            index,
            count,
            row,
            custom_title,
            runtime_title,
            runtime_duration,
            policy: self
                .playlist_library
                .playlist_browse_snapshot(playlist)?
                .thumbnail_quality
                .resolve(self.settings.collection_thumbnail_policy()),
            directory: self.settings.thumbnail_cache_dir(),
            color: self.theme.accent,
        })
    }

    fn update_collection_scrub(
        &mut self,
        playlist: PlaylistId,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.collection_scrub_allowed(window, cx)
            || !bounds.contains(&window.mouse_position())
            || bounds.size.width <= px(0.)
        {
            return;
        }
        let fraction = f32::from(window.mouse_position().x - bounds.left()) / f32::from(bounds.size.width);
        let target = self.collection_scrub_target(playlist, fraction);
        let offset = self.collection_panel.scroll.0.borrow().base_handle.offset();
        let scrub = &mut self.collection_panel.scrub;
        let changed =
            scrub.target != target || scrub.bounds.origin != bounds.origin || scrub.bounds.size != bounds.size;
        if scrub.target != target {
            // Coalesce mouse motion within the same playlist; do not interrupt
            // its initial index scan for every intermediate thumbnail.
            if scrub.target.as_ref().map(|t| t.playlist) != target.as_ref().map(|t| t.playlist) {
                if let Some(cancel) = &scrub.pending {
                    cancel.store(true, Ordering::Relaxed);
                }
                scrub.pack = None;
            }
            scrub.target = target;
        }
        scrub.bounds = bounds;
        scrub.scroll_offset = Some(offset);
        self.request_collection_scrub(window, cx);
        if changed {
            cx.notify();
        }
    }

    pub(super) fn request_collection_scrub(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scrub = &mut self.collection_panel.scrub;
        let Some(target) = scrub.target.clone() else {
            return;
        };
        if scrub.pending.is_some() || scrub.loaded.as_ref().is_some_and(|(key, _, _)| key == &target) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        scrub.pending = Some(cancel.clone());
        let settings = self.settings.with_thumbnail_policy(target.policy);
        let worker_cancel = cancel.clone();
        let existing = scrub.pack.take().filter(|(id, dir, _)| *id == target.playlist && dir == &target.directory);
        let task = cx.background_executor().spawn(async move {
            let mut pack = match existing {
                Some((_, _, pack)) => pack,
                None => Pack::open_for_browse(&target.directory, target.playlist, &worker_cancel).ok(),
            };
            let metadata = if worker_cancel.load(Ordering::Relaxed) {
                None
            } else {
                crate::engine::probe::cached_playlist(&target.row.source, &settings.engine_config())
            };
            let caption = ScrubCaption::new(&target, metadata.as_ref());
            let image = if worker_cancel.load(Ordering::Relaxed) {
                None
            } else {
                pack.as_mut()
                    .and_then(|pack| packed_thumbnail(pack, &target.row, metadata.as_ref(), &settings, target.color))
                    .or_else(|| {
                        if worker_cancel.load(Ordering::Relaxed) {
                            None
                        } else {
                            media_cached_thumbnail(&target.row, metadata.as_ref(), &settings, target.color)
                        }
                    })
            };
            (target, image, caption, pack)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (target, image, caption, pack) = task.await;
            let _ = this.update_in(cx, |v, window, cx| {
                let scrub = &mut v.collection_panel.scrub;
                scrub.pending = None;
                if !cancel.load(Ordering::Relaxed)
                    && scrub.target.as_ref().is_some_and(|wanted| {
                        wanted.playlist == target.playlist && wanted.directory == target.directory
                    })
                {
                    scrub.pack = Some((target.playlist, target.directory.clone(), pack));
                }
                if !cancel.load(Ordering::Relaxed) && scrub.target.as_ref() == Some(&target) {
                    if let Some((_, Some(old), _)) = scrub.loaded.take() {
                        v.collection_panel.artwork.retired.push(old.image.id);
                    }
                    scrub.loaded = Some((target, image.map(Preview::from_bgra), caption));
                }
                v.request_collection_scrub(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn validate_collection_scrub(&mut self, window: &Window, cx: &App) -> bool {
        if self.collection_panel.scrub.target.is_some()
            && (!self.collection_scrub_allowed(window, cx)
                || !self.collection_panel.scrub.bounds.contains(&window.mouse_position()))
        {
            self.collection_panel.clear_scrub();
            return true;
        }
        false
    }

    pub(super) fn collection_scrub_popup(&self, window: &Window, cx: &App) -> Option<AnyElement> {
        if !self.collection_scrub_allowed(window, cx) || !self.settings.collection_panel_thumbnails.side() {
            return None;
        }
        let scrub = &self.collection_panel.scrub;
        let target = scrub.target.as_ref()?;
        if !scrub.bounds.contains(&window.mouse_position()) {
            return None;
        }
        let (key, preview, caption) = scrub.loaded.as_ref()?;
        if key != target {
            return None;
        }
        let preview = preview.as_ref()?.clone();
        let title = caption.title.clone();
        let file_name = caption.file_name.clone().unwrap_or_default();
        let duration = caption.duration.clone().unwrap_or_default();
        let label = format!("Item {} of {}", target.index + 1, target.count);
        let region = self.collection_panel.region_bounds.clone();
        let top = scrub.bounds.top();
        let video = self.video_bounds.clone();
        let controls = self.control_bounds.clone();
        let reserve_controls = window.is_fullscreen() && self.controls_visible();
        let t = self.theme;
        Some(
            deferred(
                canvas(
                    move |area, window, cx| {
                        let right = region.get().left() - px(6.);
                        let upper = video.get().top().max(area.top()) + px(4.);
                        let bottom = if reserve_controls { controls.get().top() } else { video.get().bottom() };
                        let width = px(246.).min(right - area.left() - px(4.));
                        let height = px(195.).min(bottom - upper - px(4.));
                        if width < px(60.) || height < px(78.) {
                            return None;
                        }
                        let y = top.clamp(upper, bottom - height - px(4.));
                        let mut element = div()
                            .w(width)
                            .h(height)
                            .flex()
                            .flex_col()
                            .p(px(3.))
                            .rounded(px(5.))
                            .bg(Hsla { a: 1., ..t.popup })
                            .shadow_md()
                            .child(preview.element(f32::from(width - px(6.)), f32::from(height - px(60.))))
                            .child(
                                div()
                                    .h(px(18.))
                                    .flex_none()
                                    .px_1()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(t.text)
                                    .child(title.clone()),
                            )
                            .child(
                                div()
                                    .h(px(18.))
                                    .flex_none()
                                    .px_1()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .text_size(px(11.))
                                    .text_color(t.text_dim)
                                    .child(div().flex_1().min_w_0().truncate().child(file_name.clone()))
                                    .child(div().flex_none().child(duration.clone())),
                            )
                            .child(
                                div()
                                    .h(px(18.))
                                    .flex_none()
                                    .text_center()
                                    .text_size(px(11.))
                                    .text_color(t.text_dim)
                                    .child(label.clone()),
                            )
                            .into_any_element();
                        element.prepaint_as_root(
                            point(right - width, y),
                            size(gpui::AvailableSpace::Definite(width), gpui::AvailableSpace::Definite(height)),
                            window,
                            cx,
                        );
                        Some(element)
                    },
                    |_, element, window, cx| {
                        if let Some(mut element) = element {
                            element.paint(window, cx);
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .with_priority(5)
            .into_any_element(),
        )
    }

    fn collection_artwork_key(&self, id: PlaylistId) -> Option<ArtworkKey> {
        let snapshot = self.playlist_library.playlist_browse_snapshot(id)?;
        if let Some(artwork) = &snapshot.artwork {
            return Some(ArtworkKey::Custom(artwork.clone()));
        }
        let rows = if self.playlist_library.active_playlist_id() == Some(id) {
            self.playlist
                .items
                .iter()
                .take(AUTOMATIC_ARTWORK_CANDIDATES)
                .map(|item| RowKey {
                    id: item.persistent_id,
                    source: item.source.clone(),
                    choice: item.thumbnail_selection,
                })
                .collect()
        } else {
            snapshot
                .ids
                .iter()
                .zip(&snapshot.sources)
                .take(AUTOMATIC_ARTWORK_CANDIDATES)
                .enumerate()
                .map(|(index, (&id, source))| RowKey {
                    id,
                    source: source.clone(),
                    choice: snapshot.thumbnail_selections.get(&index).copied(),
                })
                .collect()
        };
        Some(ArtworkKey::Automatic {
            rows,
            directory: self.settings.thumbnail_cache_dir(),
            color: self.theme.accent,
            policy: snapshot.thumbnail_quality.resolve(self.settings.collection_thumbnail_policy()),
        })
    }

    fn request_collection_artwork(&mut self, indices: &[usize], window: &mut Window, cx: &mut Context<Self>) {
        if !self.collection_panel.open
            || !self.playlist_region_shown()
            || !self.settings.collection_panel_thumbnails.inline()
        {
            return;
        }
        let keys: Vec<_> = indices
            .iter()
            .filter_map(|&index| {
                let id = self.collection_panel.headers.get(index)?.id;
                Some((id, self.collection_artwork_key(id)?))
            })
            .collect();
        let artwork = &mut self.collection_panel.artwork;
        artwork.visible = keys.iter().map(|(id, _)| *id).collect();
        for (id, key) in &keys {
            if artwork.entries.get(id).is_some_and(|entry| &entry.key != key) {
                artwork.evict(*id);
            }
        }
        artwork.trim();
        if artwork.pending.is_some() {
            return;
        }
        let requests: Vec<_> = keys
            .into_iter()
            .filter(|(id, _)| artwork.entries.get(id).is_none_or(|entry| entry.stale))
            .take(ARTWORK_BATCH)
            .collect();
        if requests.is_empty() {
            return;
        }
        let generation = artwork.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        artwork.pending = Some(cancel.clone());
        let settings = self.settings.clone();
        let task = cx.background_executor().spawn(async move {
            let mut results = Vec::with_capacity(requests.len());
            for (id, key) in requests {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let thumbnail = key.load(id, &settings, &cancel);
                results.push((id, key, thumbnail));
            }
            results
        });
        cx.spawn_in(window, async move |this, cx| {
            let results = task.await;
            let _ = this.update_in(cx, |v, _, cx| {
                let shown = v.collection_panel.open
                    && v.playlist_region_shown()
                    && v.settings.collection_panel_thumbnails.inline();
                let artwork = &mut v.collection_panel.artwork;
                artwork.pending = None;
                if shown && artwork.generation == generation {
                    for (id, key, thumbnail) in results {
                        artwork.evict(id);
                        artwork.order.push_back(id);
                        artwork.entries.insert(
                            id,
                            CachedArtwork { key, preview: thumbnail.map(Preview::from_bgra), stale: false },
                        );
                    }
                    artwork.trim();
                }
                // A stale or cancelled batch must also wake up the current rows.
                if shown {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn request_collection_summaries(&mut self, indices: &[usize], window: &mut Window, cx: &mut Context<Self>) {
        if self.collection_panel.busy || !self.collection_panel.open || !self.playlist_region_shown() {
            return;
        }
        // Duration sorting needs the whole filtered set, not just visible
        // rows. First satisfy visible rows, then fill the remaining summaries.
        let mut candidates = indices.to_vec();
        if self.settings.collection_playlist_sort == CollectionPlaylistSort::Duration {
            let filtered = self.collection_indices(cx);
            let visible: HashSet<_> = indices.iter().copied().collect();
            candidates.extend(filtered.into_iter().filter(|i| !visible.contains(i)));
        }
        let requests: Vec<_> = candidates
            .into_iter()
            .filter(|&i| i != self.playlist_library.active)
            .filter(|&i| {
                self.collection_panel
                    .headers
                    .get(i)
                    .is_some_and(|h| !self.collection_panel.summaries.contains_key(&h.id))
            })
            .take(SUMMARY_BATCH)
            .filter_map(|i| self.playlist_library.playlist_summary_request(i, false))
            .collect();
        if requests.is_empty() {
            return;
        }
        let epoch = self.collection_panel.epoch;
        let refresh = self.collection_panel.refresh;
        self.collection_panel.busy = true;
        let task = cx.background_executor().spawn(async move {
            let cache = SummaryCache::default();
            let mut durations = DurationLookup::default();
            requests
                .iter()
                .map(|request| {
                    let mut summary = cache.resolve(request, refresh, |source| durations.get(source));
                    // A provisional disk summary may predate a completed metadata probe.
                    if !refresh && summary.unknown_duration_count != 0 {
                        summary = cache.resolve(request, true, |source| durations.get(source));
                    }
                    summary
                })
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let summaries = task.await;
            let _ = this.update_in(cx, |v, _, cx| {
                v.collection_panel.busy = false;
                if v.collection_panel.open && v.collection_panel.epoch == epoch {
                    for summary in summaries {
                        v.collection_panel.summaries.insert(summary.id, summary);
                    }
                }
                if v.collection_panel.open {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn active_collection_summary(&self, header: &PlaylistSummary) -> PlaylistSummary {
        let mut summary =
            PlaylistSummary::unknown(header.id, header.name.clone(), self.playlist.items.len(), header.has_artwork);
        for item in &self.playlist.items {
            if let Some(duration) = item.duration.filter(|s| s.is_finite() && *s >= 0.) {
                let micros = (duration * 1_000_000.).round();
                if micros < u64::MAX as f64
                    && let Some(total) = summary.known_duration_us.checked_add(micros as u64)
                {
                    summary.known_duration_us = total;
                    summary.unknown_duration_count -= 1;
                }
            }
        }
        summary
    }

    pub(super) fn render_collection_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let viewport = window.viewport_size();
        let replace_media = self.collection_panel.replace_media;
        let (width, max_width) = panel_width(
            f32::from(viewport.width),
            self.settings.playlist_width,
            self.settings.collection_panel_width,
            replace_media,
        );
        let headers = self.playlist_library.playlist_summary_headers(false);
        if self.collection_panel.headers != headers {
            self.collection_panel.clear_scrub();
            self.collection_panel.headers = headers;
            self.collection_panel.invalidate(false);
        }
        let visible = self.collection_indices(cx);
        let active = self.playlist_library.active_playlist_id();
        if self.collection_panel.last_active != active {
            self.collection_panel.clear_scrub();
            self.collection_panel.last_active = active;
            self.collection_panel.invalidate(false);
        }
        if !visible.iter().any(|&i| Some(self.collection_panel.headers[i].id) == self.collection_panel.selected) {
            self.collection_panel.selected = visible
                .iter()
                .find(|&&i| Some(self.collection_panel.headers[i].id) == active)
                .or_else(|| visible.first())
                .map(|&i| self.collection_panel.headers[i].id);
        }
        if self
            .collection_panel
            .scrub
            .target
            .as_ref()
            .is_some_and(|target| !visible.iter().any(|&i| self.collection_panel.headers[i].id == target.playlist))
            || (self.collection_panel.scrub.target.is_some()
                && self.collection_panel.scrub.scroll_offset
                    != Some(self.collection_panel.scroll.0.borrow().base_handle.offset()))
        {
            self.collection_panel.clear_scrub();
        }
        if !cx.has_active_drag() {
            self.collection_panel.clear_order_drag();
        }
        let count = visible.len();
        let durations_pending = self.collection_durations_pending(&visible);
        let can_reorder = self.collection_can_reorder(cx);
        let mode = self.settings.collection_panel_thumbnails;
        let show_artwork = mode.inline();
        let row_height = row_height(show_artwork);
        let thumb_width = (width * 0.30).clamp(36., 72.);
        let bar = self.collection_panel.scroll.0.borrow().base_handle.clone();
        let list = gpui::uniform_list(
            "collection-playlists",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                let indices: Vec<_> = range.filter_map(|row| visible.get(row).copied()).collect();
                this.request_collection_summaries(&indices, window, cx);
                if show_artwork {
                    this.request_collection_artwork(&indices, window, cx);
                }
                indices
                    .into_iter()
                    .filter_map(|i| {
                        let header = this.collection_panel.headers.get(i)?;
                        let id = header.id;
                        let active = Some(id) == this.playlist_library.active_playlist_id();
                        let selected = Some(id) == this.collection_panel.selected;
                        let summary = if active {
                            this.active_collection_summary(header)
                        } else {
                            this.collection_panel.summaries.get(&id).unwrap_or(header).clone()
                        };
                        let detail = format!(
                            "{} item{} · {}",
                            summary.item_count,
                            if summary.item_count == 1 { "" } else { "s" },
                            summary.duration_label()
                        );
                        let unknown = summary.unknown_duration_count;
                        let drag_title = SharedString::from(summary.name.clone());
                        let gap = this.collection_panel.drop_gap;
                        let dragging = this.collection_panel.dragging && can_reorder;
                        let static_preview =
                            this.collection_panel.artwork.entries.get(&id).and_then(|entry| entry.preview.as_ref());
                        let scrub = &this.collection_panel.scrub;
                        let target = scrub.target.as_ref().filter(|target| target.playlist == id && mode.scrubbing());
                        let inline_scrub = if mode == PlaylistThumbnails::Inline {
                            scrub.loaded.as_ref().filter(|(key, preview, _)| Some(key) == target && preview.is_some())
                        } else {
                            None
                        };
                        let preview = inline_scrub.and_then(|(_, preview, _)| preview.as_ref()).or(static_preview);
                        let detail = inline_scrub.map_or(detail, |(_, _, caption)| caption.title.clone());
                        let fraction = target.map(|target| (target.index as f32 + 0.5) / target.count as f32);
                        let measured = Rc::new(Cell::new(Bounds::default()));
                        let measure = measured.clone();
                        let exit_bounds = measured.clone();
                        let sync = canvas(move |b, _, _| measure.set(b), |_, _, _, _| {}).absolute().size_full();
                        let artwork = show_artwork.then(|| {
                            div()
                                .w(px(thumb_width))
                                .h(px(44.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(3.))
                                .bg(t.surface_alt)
                                .child(preview.map_or_else(
                                    || icon(Icon::Playlist, px(18.), t.text_disabled).into_any_element(),
                                    |image| image.element(thumb_width, 44.),
                                ))
                        });
                        Some(
                            div()
                                .id(SharedString::from(format!("collection-playlist-{id}")))
                                .relative()
                                .h(px(row_height))
                                .w_full()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_2()
                                .rounded(px(5.))
                                .cursor_pointer()
                                .hover(|s| s.bg(t.hover))
                                .when(active, |d| d.bg(t.accent_soft))
                                .when(selected, |d| d.border_1().border_color(t.accent))
                                .when(unknown != 0, |d| {
                                    d.tooltip(tooltip(format!("{unknown} item(s) with unknown duration"), t))
                                })
                                .child(sync)
                                .when(mode.scrubbing(), |d| {
                                    d.on_mouse_move(cx.listener(move |this, _: &MouseMoveEvent, window, cx| {
                                        this.update_collection_scrub(id, measured.get(), window, cx);
                                    }))
                                    .on_hover(cx.listener(
                                        move |this, hovered: &bool, window, cx| {
                                            if !*hovered
                                                && !exit_bounds.get().contains(&window.mouse_position())
                                                && this
                                                    .collection_panel
                                                    .scrub
                                                    .target
                                                    .as_ref()
                                                    .is_some_and(|target| target.playlist == id)
                                            {
                                                this.collection_panel.clear_scrub();
                                                cx.notify();
                                            }
                                        },
                                    ))
                                })
                                .when_some(artwork, |d, image| d.child(image))
                                .when(!show_artwork, |d| {
                                    d.child(icon(Icon::Playlist, px(18.), if active { t.accent } else { t.text_dim }))
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(div().truncate().child(summary.name))
                                        .child(
                                            div().truncate().text_size(px(11.)).text_color(t.text_dim).child(detail),
                                        ),
                                )
                                .when(active, |d| d.child(icon(Icon::Check, px(14.), t.accent)))
                                .when_some(fraction, |d, fraction| {
                                    d.child(
                                        div()
                                            .absolute()
                                            .left(relative(fraction))
                                            .top_0()
                                            .bottom_0()
                                            .w(px(2.))
                                            .bg(gpui::rgb(0x419cff)),
                                    )
                                })
                                .when(dragging && gap == Some(i), |d| {
                                    d.child(div().absolute().left_0().right_0().top_0().h(px(2.)).bg(t.accent))
                                })
                                .when(dragging && i + 1 == count && gap == Some(count), |d| {
                                    d.child(div().absolute().left_0().right_0().bottom_0().h(px(2.)).bg(t.accent))
                                })
                                .when(can_reorder, |d| {
                                    d.on_drag(
                                        CollectionPlaylistDrag { id, title: drag_title },
                                        move |drag, _, _, cx| {
                                            let title = drag.title.clone();
                                            cx.new(|_| CollectionDragPreview { title, theme: t })
                                        },
                                    )
                                })
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                        this.open_collection_playlist_actions(id, window, cx);
                                        cx.stop_propagation();
                                    }),
                                )
                                .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                                    if ev.is_right_click() || this.playlist_pan_suppress_click {
                                        return;
                                    }
                                    this.collection_panel.selected = Some(id);
                                    window.focus(&this.collection_panel.focus);
                                    if (this.settings.collection_activate_on_single_click && ev.click_count() == 1)
                                        || (!this.settings.collection_activate_on_single_click && ev.click_count() >= 2)
                                    {
                                        this.activate_collection_playlist(id, window, cx);
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                })),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(self.collection_panel.scroll.clone())
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(|this, ev: &MouseDownEvent, w, cx| {
                this.begin_collection_pan(MouseButton::Middle, ev.position);
                w.focus(&this.collection_panel.focus);
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, ev: &MouseDownEvent, w, cx| {
                this.stop_playlist_pan();
                this.playlist_pan_suppress_click = false;
                if this.settings.collection_order_locked {
                    this.begin_collection_pan(MouseButton::Left, ev.position);
                    w.focus(&this.collection_panel.focus);
                    cx.stop_propagation();
                    cx.notify();
                }
            }),
        )
        .on_drag_move(cx.listener(move |this, ev: &DragMoveEvent<CollectionPlaylistDrag>, _, cx| {
            if !this.collection_can_reorder(cx) {
                this.collection_panel.clear_order_drag();
                return;
            }
            this.collection_panel.dragging = true;
            this.collection_panel.clear_scrub();
            let gap = if ev.bounds.contains(&ev.event.position) {
                let offset = this.collection_panel.scroll.0.borrow().base_handle.offset().y;
                let y = f32::from(ev.event.position.y - ev.bounds.top() - offset) - 4.;
                Some(((y / row_height).round().max(0.) as usize).min(count))
            } else {
                None
            };
            if gap != this.collection_panel.drop_gap {
                this.collection_panel.drop_gap = gap;
                cx.notify();
            }
        }))
        .on_drop(cx.listener(|this, drag: &CollectionPlaylistDrag, _, cx| {
            let gap = this.collection_panel.drop_gap;
            this.collection_panel.clear_order_drag();
            if this.collection_can_reorder(cx)
                && let Some(from) = this.playlist_library.playlist_index(drag.id)
                && let Some(gap) = gap
                && let Some(to) = playlist_drop_index(from, gap, this.playlist_library.slots.len())
            {
                this.reorder_collection_playlist(drag.id, to, cx);
            }
            cx.stop_propagation();
            cx.notify();
        }))
        .flex_1()
        .pl_1()
        .pr(px(super::widgets::SCROLLBAR_W));
        let body = if count == 0 {
            div().p_2().text_color(t.text_dim).child("No matching playlists").into_any_element()
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(list.py_1())
                .child(scrollbar("collection-playlists-scroll", &bar, t))
                .into_any_element()
        };
        let filter_input =
            self.collection_panel.filter_open.then(|| self.input("collection_filter", "Filter playlists…", window, cx));
        let title = div()
            .id("collection-panel-title")
            .flex_1()
            .min_w_0()
            .truncate()
            .cursor_pointer()
            .child(self.playlist_library.collection_label().to_owned())
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.open_collection_actions(window.mouse_position(), cx);
                    cx.stop_propagation();
                }),
            )
            .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| {
                if !ev.is_right_click() {
                    let bounds = this.collection_panel.region_bounds.get();
                    this.open_collection_switch(point(bounds.left(), bounds.top() + px(40.)), window, cx);
                    cx.stop_propagation();
                }
            }));
        let search = self.icon_button(
            "collection-panel-filter",
            Icon::Search,
            "Filter playlists",
            t,
            |this, _, w, cx| this.toggle_collection_filter(w, cx),
            cx,
        );
        let refresh = self.icon_button(
            "collection-panel-refresh",
            Icon::Reset,
            "Refresh playlist durations, artwork and browsing cache",
            t,
            |this, _, _, cx| {
                this.collection_panel.invalidate(true);
                this.collection_panel.browse.clear_cache();
                cx.notify();
            },
            cx,
        );
        let layout = self.icon_button(
            "collection-panel-layout",
            if self.settings.collection_panel_replace { Icon::WindowRestore } else { Icon::WindowMaximize },
            if self.settings.collection_panel_replace {
                "Show panels side by side when space permits"
            } else {
                "Replace the media playlist panel"
            },
            t,
            |this, _, w, cx| {
                this.set_collection_panel_replace(!this.settings.collection_panel_replace, w, cx);
            },
            cx,
        );
        let settings = self.icon_button(
            "collection-panel-settings",
            Icon::Settings,
            "Collection panel settings",
            t,
            |this, _, w, cx| {
                this.stop_playlist_pan();
                this.collection_panel.clear_scrub();
                this.open_collection_settings(w, cx);
            },
            cx,
        );
        let lock = self
            .icon_button(
                "collection-panel-lock",
                if self.settings.collection_order_locked { Icon::Lock } else { Icon::Unlock },
                if self.settings.collection_order_locked {
                    "Unlock playlist order in collection"
                } else {
                    "Lock playlist order in collection"
                },
                t,
                |this, _, w, cx| {
                    this.toggle_collection_order_lock(cx);
                    w.focus(&this.collection_panel.focus);
                },
                cx,
            )
            .when(self.settings.collection_order_locked, |d| d.bg(t.accent_soft));
        let close = self.icon_button(
            "collection-panel-close",
            Icon::WindowClose,
            "Close collection panel",
            t,
            |this, _, w, cx| this.toggle_collection_panel(w, cx),
            cx,
        );
        let toolbar = if width >= 330. {
            div()
                .flex_none()
                .h(px(40.))
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .child(title)
                .child(search)
                .child(lock)
                .child(refresh)
                .child(layout)
                .child(settings)
                .child(close)
        } else if width >= 152. {
            div()
                .flex_none()
                .flex()
                .flex_col()
                .px_1()
                .child(div().h(px(32.)).flex().items_center().gap_1().child(title).child(settings).child(close))
                .child(
                    div()
                        .h(px(32.))
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(search)
                        .child(lock)
                        .child(refresh)
                        .child(layout),
                )
        } else {
            div()
                .flex_none()
                .flex()
                .flex_col()
                .px_1()
                .child(div().h(px(24.)).flex().items_center().child(title))
                .child(div().h(px(32.)).flex().items_center().gap_1().child(search).child(lock).child(refresh))
                .child(div().h(px(32.)).flex().items_center().gap_1().child(layout).child(settings).child(close))
        }
        .border_b_1()
        .border_color(t.chrome_border)
        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, _| this.stop_playlist_pan()));
        div()
            .id("collection-panel")
            .relative()
            .flex_none()
            .w(px(width))
            .min_h_0()
            .flex()
            .flex_col()
            .bg(t.surface)
            .border_l_1()
            .border_color(t.chrome_border)
            .child(toolbar)
            .when_some(filter_input, |d, input| {
                d.child(div().px_2().py_1().border_b_1().border_color(t.chrome_border).child(input))
            })
            .child(
                div()
                    .id("collection-playlists-focus")
                    .track_focus(&self.collection_panel.focus)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(body)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            w.focus(&this.collection_panel.focus);
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .border_color(t.chrome_border)
                    .text_color(t.text_dim)
                    .text_size(px(11.))
                    .child(if durations_pending {
                        format!("{count} playlists · Calculating durations…")
                    } else {
                        let activation = if self.settings.collection_activate_on_single_click {
                            "Click to activate"
                        } else {
                            "Double-click to activate"
                        };
                        format!("{count} playlist{} · {activation}", if count == 1 { "" } else { "s" })
                    }),
            )
            .child(
                div()
                    .id("collection-panel-resize")
                    .absolute()
                    .left_0()
                    .top_0()
                    .bottom_0()
                    .w(px(5.))
                    .cursor(CursorStyle::ResizeLeftRight)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            let start_x = f32::from(ev.position.x);
                            this.drag = Some(Drag {
                                bounds: Rc::new(Cell::new(Bounds::new(point(px(0.), px(0.)), viewport))),
                                vertical: false,
                                last: 0.,
                                on_change: Rc::new(move |this, fraction, _, _| {
                                    let new_width =
                                        (width + start_x - fraction * f32::from(viewport.width)).clamp(120., max_width);
                                    if replace_media {
                                        this.settings.playlist_width = new_width;
                                    } else {
                                        this.settings.collection_panel_width = new_width;
                                    }
                                }),
                                on_release: Some(Rc::new(|this, _, _, _| this.settings.save())),
                            });
                            cx.stop_propagation();
                        }),
                    ),
            )
            .on_scroll_wheel(cx.listener(|this, _: &gpui::ScrollWheelEvent, _, cx| {
                this.stop_playlist_pan();
                this.collection_panel.clear_scrub();
                cx.notify();
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                this.update_playlist_autohide(window, cx);
                if this.update_playlist_pan(ev, cx) {
                    cx.stop_propagation();
                    return;
                }
                if this.handle_drag_move(ev, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                // The overlay occludes the root, so a mouse exit from a media row
                // may not be delivered when crossing into the collection panel.
                this.playlist_previews.pointer = None;
                let changed = this.playlist_previews.hover.take().is_some()
                    | this.cache_badges.audio_hover.take().is_some()
                    | this.playlist_hovered.take().is_some();
                if this.validate_collection_scrub(window, cx) {
                    cx.notify();
                }
                if changed {
                    this.refresh_playlist_hover(cx);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.finish_playlist_pan(MouseButton::Left, window, cx);
                    if this.drag.is_some() {
                        this.end_drag(window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, _, window, cx| {
                    this.finish_playlist_pan(MouseButton::Middle, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.finish_playlist_pan(MouseButton::Left, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Middle,
                cx.listener(|this, _, window, cx| {
                    this.finish_playlist_pan(MouseButton::Middle, window, cx);
                }),
            )
            .on_drop(cx.listener(|this, _: &ExternalPaths, _, cx| {
                this.dropping = false;
                this.osd("Drop files onto an active playlist to add them", cx);
                cx.stop_propagation();
                cx.notify();
            }))
            .drag_over::<ExternalPaths>(|d, _, _, _| d)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_playlist_drop_index_handles_both_directions() {
        assert_eq!(playlist_drop_index(0, 3, 3), Some(2));
        assert_eq!(playlist_drop_index(2, 0, 3), Some(0));
        assert_eq!(playlist_drop_index(1, 1, 3), Some(1));
        assert_eq!(playlist_drop_index(1, 2, 3), Some(1));
        assert_eq!(playlist_drop_index(3, 0, 3), None);
        assert_eq!(playlist_drop_index(0, 4, 3), None);
    }

    #[test]
    fn collection_duration_sort_ranks_incomplete_totals_after_known_totals() {
        let mut summary = PlaylistSummary::unknown(PlaylistId::new(), "Test".into(), 2, false);
        assert_eq!(duration_rank(&summary), 2);
        summary.unknown_duration_count = 1;
        assert_eq!(duration_rank(&summary), 1);
        summary.unknown_duration_count = 0;
        assert_eq!(duration_rank(&summary), 0);
    }

    #[test]
    fn collection_scrub_caption_uses_custom_title_and_file_name() {
        let mut target = ScrubTarget {
            playlist: PlaylistId::new(),
            index: 0,
            count: 1,
            row: RowKey {
                id: crate::playlist::collections::PlaylistItemId::new(),
                source: crate::engine::MediaSource::File(PathBuf::from("/videos/clip.mp4")),
                choice: None,
            },
            custom_title: Some("Forest".into()),
            runtime_title: None,
            runtime_duration: None,
            policy: ThumbnailPolicy::default(),
            directory: PathBuf::new(),
            color: gpui::rgb(0x419cff).into(),
        };
        let caption = ScrubCaption::new(&target, None);
        assert_eq!(caption.title, "Forest");
        assert_eq!(caption.file_name.as_deref(), Some("clip.mp4"));
        assert_eq!(caption.duration, None);
        target.custom_title = None;
        let caption = ScrubCaption::new(&target, None);
        assert_eq!(caption.title, "clip.mp4");
        assert_eq!(caption.file_name, None);
        target.runtime_title = Some("Live title".into());
        target.runtime_duration = Some("04:32".into());
        let caption = ScrubCaption::new(&target, None);
        assert_eq!(caption.title, "Live title");
        assert_eq!(caption.duration.as_deref(), Some("04:32"));
    }

    #[test]
    fn collection_scrub_index_clamps_and_handles_empty_playlist() {
        assert_eq!(scrub_index(0., 0), None);
        assert_eq!(scrub_index(0., 180), Some(0));
        assert_eq!(scrub_index(0.5, 180), Some(90));
        assert_eq!(scrub_index(1., 180), Some(179));
        assert_eq!(scrub_index(-0.2, 1), Some(0));
        assert_eq!(scrub_index(f32::NAN, 1), None);
    }

    #[test]
    fn collection_artwork_row_height_follows_display_mode() {
        assert_eq!(row_height(PlaylistThumbnails::None.inline()), 44.);
        assert_eq!(row_height(PlaylistThumbnails::StaticInline.inline()), 52.);
    }

    #[test]
    fn collection_artwork_cache_retains_visible_rows_and_cancels_on_clear() {
        let art = PlaylistArtwork::from_bgra(image::RgbaImage::new(1, 1)).unwrap();
        let mut cache = CollectionArtwork::default();
        let visible = PlaylistId::new();
        cache.visible.insert(visible);
        cache.order.push_back(visible);
        cache
            .entries
            .insert(visible, CachedArtwork { key: ArtworkKey::Custom(art.clone()), preview: None, stale: false });
        for _ in 0..ARTWORK_CACHE_LIMIT {
            let id = PlaylistId::new();
            cache.order.push_back(id);
            cache
                .entries
                .insert(id, CachedArtwork { key: ArtworkKey::Custom(art.clone()), preview: None, stale: false });
        }
        cache.trim();
        assert_eq!(cache.entries.len(), ARTWORK_CACHE_LIMIT);
        assert!(cache.entries.contains_key(&visible));
        let cancel = Arc::new(AtomicBool::new(false));
        cache.pending = Some(cancel.clone());
        cache.clear();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(cache.entries.is_empty());
        assert!(cache.visible.is_empty());
    }

    #[test]
    fn collection_panel_width_reserves_video_and_other_panel() {
        assert_eq!(panel_width(1000., 320., 280., false), (280., 560.));
        assert_eq!(panel_width(500., 320., 280., false), (120., 120.));
        assert_eq!(panel_width(500., 320., 280., true), (320., 380.));
        assert_eq!(panel_width(300., 425., 280., true), (180., 180.));
        assert_eq!(panel_width(1000., 320., 500., true), (320., 880.));
    }

    #[test]
    fn collection_panel_filter_keeps_manual_order() {
        let headers = ["Nature", "Sony footage", "Nature B-roll"]
            .map(|name| PlaylistSummary::unknown(PlaylistId::new(), name.into(), 0, false));
        assert_eq!(visible_indices(&headers, "ntr"), vec![0, 2]);
        assert_eq!(visible_indices(&headers, ""), vec![0, 1, 2]);
    }
}
