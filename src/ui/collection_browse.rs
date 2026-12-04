//! Read-only media list for the selected, non-playing playlist. Never replace
//! the playback queue with a browsing snapshot, even temporarily.
use super::player::{Drag, PlayerView};
use super::thumbnails::Preview;
use super::widgets::{format_time, icon, scrollbar};
use crate::engine::thumbnails::FrameSampling;
use crate::engine::{
    MediaSource,
    probe::{self, ProbeResult},
    thumbnails::{
        Thumbnail, ThumbnailPolicy,
        cache::{compatible_representative_jpeg, decode_representative},
    },
};
use crate::icons::Icon;
use crate::playlist::{
    PlaylistItem,
    collections::{
        PlaylistId, PlaylistItemId, ThumbnailSelection,
        thumbnail_cache::{Pack, Selection, SourceVersion},
    },
};
use crate::settings::{PlaylistLabels, Settings};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, ExternalPaths, FocusHandle, Hsla, ImageId, MouseButton,
    MouseDownEvent, MouseMoveEvent, SharedString, UniformListScrollHandle, Window, div, point, prelude::*, px,
};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const BATCH: usize = 8;
const MAX_ROWS: usize = 96;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RowKey {
    pub(super) id: PlaylistItemId,
    pub(super) source: MediaSource,
    pub(super) choice: Option<ThumbnailSelection>,
}

impl RowKey {
    pub(super) fn item(&self, custom_title: Option<String>, metadata: Option<&ProbeResult>) -> PlaylistItem {
        PlaylistItem {
            id: 0,
            persistent_id: self.id,
            source: self.source.clone(),
            custom_title,
            thumbnail_selection: self.choice,
            title: metadata.and_then(|m| m.title.clone()),
            artist: metadata.and_then(|m| m.artist.clone()),
            duration: metadata.map(|m| m.duration).filter(|d| d.is_finite() && *d > 0.),
            video_stream: metadata.and_then(|m| m.video_stream),
            audio_stream: metadata.and_then(|m| m.audio_stream),
            has_subtitles: metadata.is_some_and(|m| m.has_subtitles),
            probed: metadata.is_some(),
            failed: false,
        }
    }
}

struct CachedRow {
    key: RowKey,
    metadata: Option<ProbeResult>,
    preview: Option<Preview>,
}

/// Match the same selection as the active playlist worker when stream/duration
/// metadata exists. If it does not, the last complete packed record is usable
/// offline, but must still match the path and any explicit frame choice.
pub(super) fn packed_thumbnail(
    pack: &mut Pack,
    row: &RowKey,
    metadata: Option<&ProbeResult>,
    settings: &Settings,
    color: Hsla,
) -> Option<Thumbnail> {
    let MediaSource::File(path) = &row.source else { return None };
    let stored = pack.browse_selection(row.id, path)?;
    let item = row.item(None, metadata);
    let selection = if let Some(key) = super::playlist_thumbnails::Key::new(&item, settings) {
        key.selection(key.representative_time(settings, item.duration?, row.choice))
    } else if let Some(stream) = item.audio_stream.filter(|_| item.video_stream.is_none()) {
        Selection {
            path: path.clone(),
            stream,
            count: 0,
            width: 240,
            height: 135,
            frame_sampling: FrameSampling::Fast,
            target: 0.,
        }
    } else {
        if let Some(stream) = item.video_stream {
            if stored.count == 0 || stored.stream != stream {
                return None;
            }
        }
        if stored.count != 0 {
            if let Some(ThumbnailSelection::Frame { stream, time_us }) = row.choice {
                if stored.stream != stream || (stored.target * 1_000_000. - time_us as f64).abs() > 0.5 {
                    return None;
                }
            }
        }
        stored
    };
    if selection.count == 0 {
        let png = pack.read_browse_waveform_png(row.id, &selection).ok()??;
        return super::cache_badges::browse_waveform_thumbnail(&png, color);
    }
    let selection = pack.compatible_selection(row.id, &selection)?;
    let (time, jpeg) = pack.read(row.id, &selection).ok()??;
    let mut image = decode_representative(jpeg, selection.spec(), time).ok()?;
    let pixels: &mut [u8] = image.image.as_mut();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(image)
}

// A missing playlist record does not mean that the media cache is missing.
// This is a cache-only fallback: never probe or decode the source media.
pub(super) fn media_cached_thumbnail(
    row: &RowKey,
    metadata: Option<&ProbeResult>,
    settings: &Settings,
    color: Hsla,
) -> Option<Thumbnail> {
    load_media_cached_thumbnail(row, metadata, settings, color, false).map(|(thumbnail, _)| thumbnail)
}

enum BrowsePackPayload {
    Video { selection: Selection, time: f64, jpeg: Vec<u8>, version: SourceVersion },
    Audio { selection: Selection, png: Vec<u8>, peaks: crate::engine::waveform::Peaks, version: SourceVersion },
}

impl BrowsePackPayload {
    fn append(self, pack: &mut Pack, item: PlaylistItemId) -> std::io::Result<()> {
        match self {
            Self::Video { selection, time, jpeg, version } => {
                pack.append_versioned(item, selection, time, &jpeg, &version)
            }
            Self::Audio { selection, png, peaks, version } => {
                pack.append_waveform_versioned(item, selection, &png, &peaks, &version)
            }
        }
    }
}

fn load_media_cached_thumbnail(
    row: &RowKey,
    metadata: Option<&ProbeResult>,
    settings: &Settings,
    color: Hsla,
    persist: bool,
) -> Option<(Thumbnail, Option<BrowsePackPayload>)> {
    let item = row.item(None, metadata);
    let MediaSource::File(path) = &row.source else { return None };
    if let Some(key) = super::playlist_thumbnails::Key::new(&item, settings) {
        let target = key.representative_time(settings, item.duration?, row.choice);
        let directory = settings.thumbnail_cache_dir();
        let spec = key.spec();
        let selection = key.selection(target);
        let version = persist.then(|| SourceVersion::read(&directory, &selection).ok()).flatten();
        let (actual, jpeg, mut image) =
            compatible_representative_jpeg(path, spec, &directory, target, &AtomicBool::new(false)).ok()?;
        let selection = Selection { count: actual.count, width: actual.width, height: actual.height, ..selection };
        let payload = version.map(|version| BrowsePackPayload::Video { selection, time: image.time, jpeg, version });
        let pixels: &mut [u8] = image.image.as_mut();
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        return Some((image, payload));
    }
    let stream = item.audio_stream.filter(|_| item.video_stream.is_none())?;
    let directory = settings.thumbnail_cache_dir();
    let selection = Selection {
        path: path.clone(),
        stream,
        count: 0,
        width: 240,
        height: 135,
        frame_sampling: FrameSampling::Fast,
        target: 0.,
    };
    let version = persist.then(|| SourceVersion::read(&directory, &selection).ok()).flatten();
    let (thumbnail, payload) =
        super::cache_badges::browse_cached_audio_thumbnail(path, stream, &directory, color, version.is_some())?;
    let payload =
        payload.zip(version).map(|((png, peaks), version)| BrowsePackPayload::Audio { selection, png, peaks, version });
    Some((thumbnail, payload))
}

/// Find an automatic playlist cover without starting media generation. Try the
/// packed images first, then the existing media caches. The caller supplies a
/// bounded prefix of the playlist, never an entire collection.
pub(super) fn first_cached_thumbnail(
    playlist: PlaylistId,
    rows: &[RowKey],
    settings: &Settings,
    color: Hsla,
    cancel: &AtomicBool,
) -> Option<Thumbnail> {
    if rows.is_empty() || cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut pack = Pack::open_for_browse(&settings.thumbnail_cache_dir(), playlist, cancel).ok();
    let config = settings.engine_config();
    let mut metadata = Vec::with_capacity(rows.len());
    for row in rows {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let cached = probe::cached_playlist(&row.source, &config);
        if let Some(image) =
            pack.as_mut().and_then(|pack| packed_thumbnail(pack, row, cached.as_ref(), settings, color))
        {
            return Some(image);
        }
        metadata.push(cached);
    }
    for (row, cached) in rows.iter().zip(&metadata) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(image) = media_cached_thumbnail(row, cached.as_ref(), settings, color) {
            return Some(image);
        }
    }
    None
}

pub(super) struct BrowsePanel {
    pub focus: FocusHandle,
    scroll: UniformListScrollHandle,
    playlist: Option<PlaylistId>,
    selected: Option<PlaylistItemId>,
    scope: Option<(PathBuf, Hsla, bool, ThumbnailPolicy)>,
    generation: u64,
    pending: Option<Arc<AtomicBool>>,
    pack: Option<Pack>,
    pack_attempted: bool,
    cache: HashMap<PlaylistItemId, CachedRow>,
    order: VecDeque<PlaylistItemId>,
    visible: HashSet<PlaylistItemId>,
    retired: Vec<ImageId>,
}

impl BrowsePanel {
    pub fn new(focus: FocusHandle) -> Self {
        Self {
            focus,
            scroll: UniformListScrollHandle::new(),
            playlist: None,
            selected: None,
            scope: None,
            generation: 0,
            pending: None,
            pack: None,
            pack_attempted: false,
            cache: HashMap::new(),
            order: VecDeque::new(),
            visible: HashSet::new(),
            retired: Vec::new(),
        }
    }

    pub fn clear_cache(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(cancel) = &self.pending {
            cancel.store(true, Ordering::Relaxed);
        }
        self.retired.extend(self.cache.drain().filter_map(|(_, row)| row.preview.map(|p| p.image.id)));
        self.order.clear();
        self.visible.clear();
        self.pack = None;
        self.pack_attempted = false;
    }

    pub fn refresh_media_previews(&mut self, path: &Path) {
        let rows: Vec<_> = self
            .cache
            .iter()
            .filter_map(|(&id, row)| matches!(&row.key.source, MediaSource::File(file) if file == path).then_some(id))
            .collect();
        if rows.is_empty() && self.pending.is_none() {
            return;
        }
        for id in rows {
            self.evict(id);
        }
        self.generation = self.generation.wrapping_add(1);
        if let Some(cancel) = &self.pending {
            cancel.store(true, Ordering::Relaxed);
        }
        self.pack = None;
        self.pack_attempted = false;
    }

    pub fn hide(&mut self) {
        if self.playlist.is_some() {
            self.clear_cache();
            self.playlist = None;
            self.selected = None;
            self.scope = None;
        }
    }

    fn show(&mut self, playlist: PlaylistId, directory: PathBuf, color: Hsla, inline: bool, policy: ThumbnailPolicy) {
        let scope = (directory, color, inline, policy);
        if self.playlist != Some(playlist) || self.scope.as_ref() != Some(&scope) {
            self.clear_cache();
            if self.playlist != Some(playlist) {
                self.selected = None;
                self.scroll.0.borrow().base_handle.set_offset(point(px(0.), px(0.)));
            }
            self.playlist = Some(playlist);
            self.scope = Some(scope);
        }
    }

    fn evict(&mut self, id: PlaylistItemId) {
        if let Some(row) = self.cache.remove(&id) {
            if let Some(preview) = row.preview {
                self.retired.push(preview.image.id);
            }
        }
        self.order.retain(|&old| old != id);
    }

    fn trim(&mut self) {
        let limit = MAX_ROWS.max(self.visible.len());
        while self.cache.len() > limit {
            let Some(id) = self.order.iter().find(|id| !self.visible.contains(*id)).copied() else {
                break;
            };
            self.evict(id);
        }
    }

    pub fn take_retired_images(&mut self) -> Vec<ImageId> {
        std::mem::take(&mut self.retired)
    }
}

impl PlayerView {
    pub(super) fn browsed_playlist_id(&self) -> Option<PlaylistId> {
        let panel = &self.collection_panel;
        if !panel.open || panel.replace_media || !self.playlist_region_shown() {
            return None;
        }
        let selected = panel.selected?;
        (Some(selected) != self.playlist_library.active_playlist_id()
            && self.playlist_library.playlist_index(selected).is_some())
        .then_some(selected)
    }

    pub(super) fn browse_keyboard_focused(&self, window: &Window, _cx: &App) -> bool {
        self.browsed_playlist_id().is_some()
            && self.menu.is_none()
            && self.dialog.is_none()
            && self.collection_panel.browse.focus.is_focused(window)
    }

    pub(super) fn focus_browsed_playlist(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.browsed_playlist_id() else {
            return false;
        };
        let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(id) else {
            return false;
        };
        if !self.collection_panel.browse.selected.is_some_and(|item| snapshot.ids.contains(&item)) {
            self.collection_panel.browse.selected = snapshot.ids.first().copied();
        }
        window.focus(&self.collection_panel.browse.focus);
        cx.notify();
        true
    }

    fn play_browsed_item(
        &mut self,
        playlist: PlaylistId,
        item: PlaylistItemId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.browsed_playlist_id() != Some(playlist) {
            return;
        }
        if self.playlist_library.playlist_item_index(playlist, item).is_none() {
            return;
        }
        self.play_playlist_workspace_item(playlist, item, window, cx);
        self.collection_panel.selected = Some(playlist);
        self.collection_panel.browse.hide();
        self.playlist_focus_list(window, cx);
        cx.notify();
    }

    pub(super) fn browse_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(playlist) = self.browsed_playlist_id() else {
            return;
        };
        if key == "escape" || key == "tab" {
            if key == "escape" {
                self.collection_panel.selected = self.playlist_library.active_playlist_id();
                self.collection_panel.browse.hide();
            }
            window.focus(&self.collection_panel.focus);
            cx.notify();
            return;
        }
        let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(playlist) else {
            return;
        };
        if snapshot.ids.is_empty() {
            return;
        }
        let browse = &mut self.collection_panel.browse;
        let current = browse.selected.and_then(|id| snapshot.ids.iter().position(|&i| i == id));
        if key == "enter" {
            let item = snapshot.ids[current.unwrap_or(0)];
            self.play_browsed_item(playlist, item, window, cx);
            return;
        }
        let row_height = self.playlist_row_height();
        let page = (f32::from(self.collection_panel.browse.scroll.0.borrow().base_handle.bounds().size.height)
            / row_height)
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
            "end" => snapshot.ids.len() - 1,
            _ => return,
        }
        .min(snapshot.ids.len() - 1);
        self.collection_panel.browse.selected = Some(snapshot.ids[target]);
        self.collection_panel.browse.scroll.scroll_to_item(
            target,
            if target < pos { gpui::ScrollStrategy::Top } else { gpui::ScrollStrategy::Bottom },
        );
        cx.notify();
    }

    fn request_browse_rows(
        &mut self,
        playlist: PlaylistId,
        rows: &[RowKey],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let browse = &mut self.collection_panel.browse;
        if browse.playlist != Some(playlist) {
            return;
        }
        browse.visible = rows.iter().map(|row| row.id).collect();
        for row in rows {
            if browse.cache.get(&row.id).is_some_and(|old| &old.key != row) {
                browse.evict(row.id);
            }
        }
        browse.trim();
        if browse.pending.is_some() {
            return;
        }
        let rows: Vec<_> = rows.iter().filter(|row| !browse.cache.contains_key(&row.id)).take(BATCH).cloned().collect();
        if rows.is_empty() {
            return;
        }
        let Some((directory, color, inline, policy)) = browse.scope.clone() else {
            return;
        };
        let generation = browse.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        browse.pending = Some(cancel.clone());
        let mut pack = browse.pack.take();
        let attempted = browse.pack_attempted;
        let persist = self.playlist_library.writable;
        let settings = self.settings.with_thumbnail_policy(policy);
        let task = cx.background_executor().spawn(async move {
            if inline && !attempted && !cancel.load(Ordering::Relaxed) {
                pack = Pack::open_for_browse(&directory, playlist, &cancel).ok();
            }
            let config = settings.engine_config();
            let mut metadata_cache = HashMap::new();
            let mut results = Vec::new();
            let mut writes = Vec::new();
            for row in rows {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let metadata = metadata_cache
                    .entry(row.source.clone())
                    .or_insert_with(|| probe::cached_playlist(&row.source, &config))
                    .clone();
                let thumbnail = if inline {
                    pack.as_mut()
                        .and_then(|pack| packed_thumbnail(pack, &row, metadata.as_ref(), &settings, color))
                        .or_else(|| {
                            if cancel.load(Ordering::Relaxed) {
                                return None;
                            }
                            let (thumbnail, payload) =
                                load_media_cached_thumbnail(&row, metadata.as_ref(), &settings, color, persist)?;
                            if let Some(payload) = payload {
                                writes.push((results.len(), payload));
                            }
                            Some(thumbnail)
                        })
                } else {
                    None
                };
                results.push((row, metadata, thumbnail));
            }
            // Prepare payloads before taking the writer lock. In particular,
            // never hold it while checking a source on a potentially slow NAS.
            // The browser keeps only an unlocked read handle between batches.
            if !writes.is_empty() && !cancel.load(Ordering::Relaxed) {
                drop(pack.take());
                if let Ok(mut writer) = Pack::open(&directory, playlist) {
                    for (index, payload) in writes {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let (row, metadata, _) = &results[index];
                        // Another worker may have supplied the record while we
                        // were reading the media cache. Keep its valid image.
                        if packed_thumbnail(&mut writer, row, metadata.as_ref(), &settings, color).is_none() {
                            if let Err(err) = payload.append(&mut writer, row.id) {
                                log::debug!("Could not populate browsed playlist thumbnail {playlist}: {err}");
                            }
                        }
                    }
                }
                if !cancel.load(Ordering::Relaxed) {
                    pack = Pack::open_for_browse(&directory, playlist, &cancel).ok();
                }
            }
            (pack, results)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (pack, results) = task.await;
            let _ = this.update_in(cx, |v, _, cx| {
                let wanted = v.browsed_playlist_id() == Some(playlist);
                let browse = &mut v.collection_panel.browse;
                browse.pending = None;
                if wanted && browse.playlist == Some(playlist) && browse.generation == generation {
                    browse.pack = pack;
                    browse.pack_attempted = true;
                    for (key, metadata, thumbnail) in results {
                        browse.evict(key.id);
                        browse.order.push_back(key.id);
                        browse
                            .cache
                            .insert(key.id, CachedRow { key, metadata, preview: thumbnail.map(Preview::from_bgra) });
                    }
                    browse.trim();
                }
                // Also wake the new selection if this was a cancelled job.
                if v.browsed_playlist_id().is_some() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn render_browsed_playlist(
        &mut self,
        playlist: PlaylistId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let viewport = window.viewport_size();
        let max_width = (f32::from(viewport.width) - 240.).max(120.);
        let width = self.settings.playlist_width.clamp(120., max_width);
        let inline = self.settings.playlist_thumbnails.inline();
        let row_height = self.playlist_row_height();
        self.playlist_row_bounds.borrow_mut().clear();
        self.playlist_scrub_bounds.borrow_mut().clear();
        self.playlist_bounds.set(Bounds::default());
        self.playlist_previews.hover = None;
        self.playlist_previews.pointer = None;
        self.playlist_hovered = None;
        self.cache_badges.audio_hover = None;
        if self.collection_panel.browse.playlist != Some(playlist) {
            self.stop_playlist_pan();
        }
        let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(playlist) else {
            return div().into_any_element();
        };
        let policy = snapshot.thumbnail_quality.resolve(self.settings.collection_thumbnail_policy());
        self.collection_panel.browse.show(playlist, self.settings.thumbnail_cache_dir(), t.accent, inline, policy);
        let count = snapshot.sources.len();
        let name = self.playlist_library.playlist_browse_name(playlist).unwrap_or_default().to_owned();
        let summary = self.collection_panel.browse_summary(playlist);
        let detail = summary.map_or_else(
            || format!("{count} items · Browsing"),
            |summary| format!("{count} items · {} · Browsing", summary.duration_label()),
        );
        let bar = self.collection_panel.browse.scroll.0.borrow().base_handle.clone();
        let list = gpui::uniform_list(
            "browsed-playlist-items",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                if this.browsed_playlist_id() != Some(playlist) {
                    return Vec::new();
                }
                let Some(snapshot) = this.playlist_library.playlist_browse_snapshot(playlist) else {
                    return Vec::new();
                };
                let rows: Vec<_> = range
                    .filter_map(|index| {
                        Some((
                            RowKey {
                                id: *snapshot.ids.get(index)?,
                                source: snapshot.sources.get(index)?.clone(),
                                choice: snapshot.thumbnail_selections.get(&index).copied(),
                            },
                            snapshot.custom_titles.get(&index).cloned(),
                        ))
                    })
                    .collect();
                let keys: Vec<_> = rows.iter().map(|(key, _)| key.clone()).collect();
                this.request_browse_rows(playlist, &keys, window, cx);
                let labels = if inline {
                    this.settings.playlist_inline_labels
                } else if this.settings.playlist_compact_prefer_title {
                    PlaylistLabels::Title
                } else {
                    PlaylistLabels::FileName
                };
                rows.into_iter()
                    .map(|(key, title)| {
                        let id = key.id;
                        let cached = this.collection_panel.browse.cache.get(&id).filter(|row| row.key == key);
                        let item = key.item(title, cached.and_then(|row| row.metadata.as_ref()));
                        let (title, secondary) = item.labels(labels);
                        let duration = item.duration.map(format_time).unwrap_or_default();
                        let selected = this.collection_panel.browse.selected == Some(id);
                        let thumbnail = inline.then(|| {
                            let image = cached.and_then(|row| row.preview.as_ref());
                            div()
                                .w(px(72.))
                                .h(px(44.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(3.))
                                .bg(t.surface_alt)
                                .child(image.map_or_else(
                                    || {
                                        icon(
                                            if item.video_stream.is_none() && item.audio_stream.is_some() {
                                                Icon::Audio
                                            } else {
                                                Icon::Video
                                            },
                                            px(18.),
                                            t.text_disabled,
                                        )
                                        .into_any_element()
                                    },
                                    |image| image.element(72., 44.),
                                ))
                        });
                        div()
                            .id(SharedString::from(format!("browsed-item-{id}")))
                            .w_full()
                            .h(px(row_height))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .rounded(px(5.))
                            .cursor_pointer()
                            .hover(|d| d.bg(t.hover))
                            .when(selected, |d| d.bg(t.accent_soft))
                            .when_some(thumbnail, |d, image| d.child(image))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(div().truncate().child(title))
                                    .when_some(secondary, |d, text| {
                                        d.child(div().truncate().text_size(px(11.)).text_color(t.text_dim).child(text))
                                    }),
                            )
                            .child(div().flex_none().text_size(px(11.)).text_color(t.text_dim).child(duration))
                            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                                if ev.is_right_click() || this.browsed_playlist_id() != Some(playlist) {
                                    return;
                                }
                                this.collection_panel.browse.selected = Some(id);
                                window.focus(&this.collection_panel.browse.focus);
                                if ev.click_count() >= 2 {
                                    this.play_browsed_item(playlist, id, window, cx);
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(self.collection_panel.browse.scroll.clone())
        .flex_1()
        .pl_1()
        .pr(px(super::widgets::SCROLLBAR_W));
        let body = if count == 0 {
            div().p_2().text_color(t.text_dim).child("The playlist is empty").into_any_element()
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(list.py_1())
                .child(scrollbar("browsed-playlist-scroll", &bar, t))
                .into_any_element()
        };
        let activate = self.icon_button(
            "browse-activate",
            Icon::Check,
            "Activate playlist",
            t,
            move |this, _, w, cx| this.activate_collection_playlist(playlist, w, cx),
            cx,
        );
        let back = self.icon_button(
            "browse-back",
            Icon::ChevronRight,
            "Return to the playing playlist",
            t,
            |this, _, w, cx| {
                this.collection_panel.selected = this.playlist_library.active_playlist_id();
                this.collection_panel.browse.hide();
                w.focus(&this.playlist_focus);
                cx.notify();
            },
            cx,
        );
        div()
            .id("browsed-playlist")
            .relative()
            .flex_none()
            .w(px(width))
            .min_h_0()
            .flex()
            .flex_col()
            .bg(t.surface)
            .border_l_1()
            .border_color(t.chrome_border)
            .child(
                div()
                    .flex_none()
                    .h(px(40.))
                    .flex()
                    .items_center()
                    .px_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(t.chrome_border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().truncate().child(name))
                            .child(div().truncate().text_size(px(11.)).text_color(t.text_dim).child(detail)),
                    )
                    .child(activate)
                    .child(back),
            )
            .child(
                div()
                    .id("browsed-playlist-focus")
                    .track_focus(&self.collection_panel.browse.focus)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(body)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            this.stop_playlist_pan();
                            w.focus(&this.collection_panel.browse.focus);
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .text_size(px(11.))
                    .text_color(t.text_dim)
                    .child("Browse only · Double-click an item to play"),
            )
            .child(
                div()
                    .id("browsed-playlist-resize")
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
                                    this.settings.playlist_width =
                                        (width + start_x - fraction * f32::from(viewport.width)).clamp(120., max_width);
                                }),
                                on_release: Some(Rc::new(|this, _, _, _| this.settings.save())),
                            });
                            cx.stop_propagation();
                        }),
                    ),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, w, cx| {
                this.update_playlist_autohide(w, cx);
                if this.handle_drag_move(ev, w, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| {
                    if this.drag.is_some() {
                        this.end_drag(w, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            // Do not let a drop onto the read-only preview fall through to the
            // root handler, which opens files in the actual playback queue.
            .on_drop(cx.listener(move |this, _: &ExternalPaths, _, cx| {
                this.dropping = false;
                let name = this.playlist_library.playlist_browse_name(playlist).unwrap_or("this playlist");
                this.osd(format!("Could not add files to \"{name}\" - activate the playlist first"), cx);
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
    fn collection_artwork_automatic_uses_existing_pack_and_respects_cancellation() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-collection-artwork-{}", uuid::Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            let playlist = PlaylistId::new();
            let path = root.join("offline.mp4");
            let first =
                RowKey { id: PlaylistItemId::new(), source: MediaSource::File(root.join("missing.mp4")), choice: None };
            let second = RowKey {
                id: PlaylistItemId::new(),
                source: MediaSource::File(path.clone()),
                choice: ThumbnailSelection::frame(0, 5.),
            };
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
                .encode_image(&image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0])))?;
            let mut pack = Pack::open(&root, playlist)?;
            pack.append(
                second.id,
                Selection {
                    path,
                    stream: 0,
                    count: 20,
                    width: 240,
                    height: 135,
                    frame_sampling: FrameSampling::Fast,
                    target: 5.,
                },
                4.9,
                &jpeg,
            )?;
            drop(pack);
            let settings = Settings { thumbnail_cache_dir: Some(root.clone()), ..Settings::default() };
            let color = super::super::theme::Theme::dark().accent;
            let rows = [first, second];
            let cancel = AtomicBool::new(false);
            let thumbnail = first_cached_thumbnail(playlist, &rows, &settings, color, &cancel).expect("packed artwork");
            assert_eq!(thumbnail.time, 4.9);
            assert!(thumbnail.image.get_pixel(0, 0)[2] > 240);
            cancel.store(true, Ordering::Relaxed);
            assert!(first_cached_thumbnail(playlist, &rows, &settings, color, &cancel).is_none());
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(root);
        result
    }

    #[test]
    fn collection_browse_payloads_are_self_contained() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-browse-populate-{}", uuid::Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            let playlist = PlaylistId::new();
            let video = PlaylistItemId::new();
            let audio = PlaylistItemId::new();
            let video_selection = Selection {
                path: root.join("offline.mp4"),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.,
            };
            let audio_selection = Selection {
                path: root.join("offline.flac"),
                stream: 0,
                count: 0,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 0.,
            };
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
                .encode_image(&image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0])))?;
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, 288, 176);
                encoder.set_color(png::ColorType::Grayscale);
                encoder.set_depth(png::BitDepth::One);
                encoder.write_header()?.write_image_data(&vec![0xff; 288 / 8 * 176])?;
            }
            let peaks = vec![[-123, 456]; 4096];
            let mut writer = Pack::open(&root, playlist)?;
            BrowsePackPayload::Video {
                selection: video_selection.clone(),
                time: 4.9,
                jpeg: jpeg.clone(),
                version: SourceVersion::read(&root, &video_selection)?,
            }
            .append(&mut writer, video)?;
            BrowsePackPayload::Audio {
                selection: audio_selection.clone(),
                png: png.clone(),
                peaks: peaks.clone(),
                version: SourceVersion::read(&root, &audio_selection)?,
            }
            .append(&mut writer, audio)?;
            drop(writer);
            let mut reader = Pack::open_for_browse(&root, playlist, &AtomicBool::new(false))?;
            assert_eq!(reader.read(video, &video_selection)?, Some((4.9, jpeg)));
            assert_eq!(reader.read_browse_waveform_png(audio, &audio_selection)?, Some(png.clone()));
            assert_eq!(reader.read_waveform(audio, &audio_selection)?, Some((png, peaks)));
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(root);
        result
    }

    #[test]
    fn collection_browse_offline_frame_respects_item_identity_and_choice() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-browse-frame-{}", uuid::Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            let playlist = PlaylistId::new();
            let path = root.join("missing.mp4");
            let row = RowKey {
                id: PlaylistItemId::new(),
                source: MediaSource::File(path.clone()),
                choice: ThumbnailSelection::frame(0, 5.),
            };
            let selection = Selection {
                path,
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.,
            };
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
                .encode_image(&image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0])))?;
            let mut pack = Pack::open(&root, playlist)?;
            pack.append(row.id, selection, 4.9, &jpeg)?;
            drop(pack);
            let mut pack = Pack::open_for_browse(&root, playlist, &AtomicBool::new(false))?;
            let settings = Settings::default();
            let color = super::super::theme::Theme::dark().accent;
            let thumbnail = packed_thumbnail(&mut pack, &row, None, &settings, color).expect("packed offline frame");
            assert_eq!(thumbnail.time, 4.9);
            assert!(thumbnail.image.get_pixel(0, 0)[2] > 240);
            assert!(
                packed_thumbnail(
                    &mut pack,
                    &RowKey { id: PlaylistItemId::new(), ..row.clone() },
                    None,
                    &settings,
                    color
                )
                .is_none()
            );
            assert!(
                packed_thumbnail(
                    &mut pack,
                    &RowKey { choice: ThumbnailSelection::frame(0, 9.), ..row.clone() },
                    None,
                    &settings,
                    color
                )
                .is_none()
            );
            assert!(
                packed_thumbnail(
                    &mut pack,
                    &RowKey { source: MediaSource::File(root.join("different.mp4")), ..row },
                    None,
                    &settings,
                    color
                )
                .is_none()
            );
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(root);
        result
    }
}
