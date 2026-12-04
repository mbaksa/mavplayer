//! Compact playlist control panels, using the timeline settings visual style.

use super::menu::{MenuItem, OpenMenu, PanelMenuAnchor};
use super::player::PlayerView;
use super::theme::Theme;
use super::thumbnails::Preview;
use super::widgets::{icon, scrollbar, tooltip};
use crate::icons::Icon;
use crate::playlist::collections::{PlaylistId, artwork::PlaylistArtwork};
use crate::settings::{CollectionPlaylistSort, PlaylistItemSort, PlaylistThumbnails as P};
use gpui::{
    AnyElement, Bounds, Context, Div, ExternalPaths, ImageId, MouseButton, PathPromptOptions, SharedString, Window,
    anchored, canvas, div, fill, point, prelude::*, px, rgb, size,
};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

/// Only the visible playlist settings artwork needs a decoded texture for now.
/// A failed decode is also cached so a damaged image does not repeat work on
/// every render. The stored compressed artwork itself remains untouched.
#[derive(Default)]
pub(super) struct ArtworkPreviewCache {
    image: RefCell<Option<(PlaylistArtwork, Option<Preview>)>>,
    retired: RefCell<Vec<ImageId>>,
}

impl ArtworkPreviewCache {
    pub(super) fn clear(&self) {
        if let Some((_, Some(preview))) = self.image.borrow_mut().take() {
            self.retired.borrow_mut().push(preview.image.id);
        }
    }

    pub(super) fn take_retired_images(&self) -> Vec<ImageId> {
        std::mem::take(&mut *self.retired.borrow_mut())
    }

    fn get(&self, artwork: Option<&PlaylistArtwork>) -> Option<Preview> {
        let Some(artwork) = artwork else {
            self.clear();
            return None;
        };
        if let Some((cached, preview)) = self.image.borrow().as_ref()
            && cached == artwork
        {
            return preview.clone();
        }
        self.clear();
        let preview = match artwork.decode_bgra() {
            Ok(image) => Some(Preview::from_bgra(crate::engine::thumbnails::Thumbnail { time: 0.0, image })),
            Err(err) => {
                log::warn!("Could not decode playlist artwork: {err}");
                None
            }
        };
        *self.image.borrow_mut() = Some((artwork.clone(), preview.clone()));
        preview
    }
}

// Draw schematic previews, not media images. No thumbnail cache access is needed.
fn swatch(mode: P, t: Theme) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w < 8. || h < 12. {
                return;
            }
            let mut rect = |x: f32, y: f32, width: f32, height: f32, color: gpui::Hsla| {
                window.paint_quad(fill(
                    Bounds::new(point(bounds.left() + px(x), bounds.top() + px(y)), size(px(width), px(height))),
                    color,
                ));
            };
            let list_w = if mode.side() { w * 0.59 } else { w };
            let list_x = if mode.side() { w - list_w } else { 0. };
            let row_h = h / 3.;
            let thumb_w = (row_h * 1.5).min(list_w * 0.36);
            let colors = [0x526c78, 0x87916b, 0xa57c58];
            for (i, color) in colors.into_iter().enumerate() {
                let y = row_h * i as f32;
                rect(list_x, y + 1., list_w, row_h - 2., if i == 1 { t.accent_soft } else { t.track });
                let x = if mode.inline() {
                    rect(list_x + 2., y + 2., thumb_w, row_h - 4., rgb(color).into());
                    if mode == P::Inline && i == 1 {
                        rect(list_x + 2. + thumb_w * 0.50, y + 2., thumb_w * 0.50, row_h - 4., rgb(0x526c78).into());
                    }
                    thumb_w + 5.
                } else {
                    4.
                };
                let text_y = if mode.inline() { 0.32 } else { 0.44 };
                rect(list_x + x, y + row_h * text_y, (list_w - x - 5.).max(0.) * 0.76, 2., t.text_dim);
                if mode.inline() {
                    rect(list_x + x, y + row_h * 0.63, (list_w - x - 5.).max(0.) * 0.48, 1., t.text_disabled);
                }
                if mode.scrubbing() && i == 1 {
                    rect(list_x + list_w * 0.72, y + 1., 1.5, row_h - 2., t.accent);
                }
            }
            if mode.side() {
                let x = 0.;
                let width = (list_x - 3.).max(0.);
                rect(x, h * 0.20, width, h * 0.60, rgb(0x526c78).into());
                rect(x, h * 0.57, width, h * 0.23, rgb(0x354c40).into());
                rect(x + width * 0.60, h * 0.30, width * 0.20, h * 0.18, rgb(0xa6a879).into());
                if mode == P::Hover {
                    rect(x + width * 0.12, h * 0.40, width * 0.30, h * 0.17, rgb(0x87916b).into());
                }
            }
        },
    )
    .w_full()
    .h(px(30.))
    .into_any_element()
}

fn filmstrip_icon(color: gpui::Hsla) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let mut rect = |x: f32, y: f32, w: f32, h: f32| {
                window.paint_quad(fill(
                    Bounds::new(point(bounds.left() + px(x), bounds.top() + px(y)), size(px(w), px(h))),
                    color,
                ));
            };
            rect(0., 1., 16., 1.);
            rect(0., 12., 16., 1.);
            for x in [0., 5., 10., 15.] {
                rect(x, 2., 1., 10.);
            }
            for x in [1., 6., 11.] {
                rect(x, 4., 4., 1.);
                rect(x, 9., 4., 1.);
            }
        },
    )
    .w(px(16.))
    .h(px(14.))
    .into_any_element()
}

fn mode_tooltip(mode: P) -> SharedString {
    let description = match mode {
        P::None => "show only media icons",
        P::StaticInline => "show a representative picture next to each title",
        P::Inline => "scrub through thumbnails inside each row",
        P::InlineSide => "show a picture in the row and a larger preview to the left",
        P::Hover => "show a larger preview to the left without inline pictures",
    };
    format!("{}\n({description})", mode.label()).into()
}

fn action_tooltip(label: &str) -> SharedString {
    let description = match label {
        "Queue playlist copy…" => {
            "Copy this playlist to another collection when it can process the request, without removing the original. Check progress in Manage > Transactions."
        }
        "Save current playlist state" => "Save the current contents and state of the playlist for later use.",
        "Import playlist from file…" => "Import entries from an M3U, M3U8 or PLS file into the current playlist.",
        "Copy file path" | "Copy file paths" => "Copy the selected media paths or URLs to the clipboard.",
        "Reset thumbnail" => "Restore the default representative thumbnail.",
        "Set as playlist thumbnail" => {
            "Use this item's picture as the permanent playlist artwork. Shift-click while scrubbing a video to use that frame without changing the item thumbnail."
        }
        "Thumbnail from file…" => "Choose a JPEG or PNG image for the playlist.",
        "Clear thumbnail" => "Remove the custom playlist artwork without deleting any media.",
        "Add files" => "Add individual media files to the current playlist.",
        "Add folder" => "Add media files from a folder to the current playlist.",
        "Export playlist (M3U)" => "Export the playlist as a standard M3U file, without saving its internal state.",
        "Clear playlist" => "Remove all entries from the playlist without deleting media files.",
        _ if label.starts_with("Generate missing playlist thumbnails") => {
            "Create missing representative pictures for the playlist."
        }
        _ if label.starts_with("Generate playlist thumbnail") => {
            "Create a representative picture for the selected media."
        }
        _ if label.starts_with("Generate missing filmstrip") => {
            "Sample video frames for scrubbing, timeline previews and visualizations; keep existing filmstrips."
        }
        _ if label.starts_with("Regenerate filmstrip") => "Replace existing filmstrips by sampling the video again.",
        _ if label.starts_with("Generate missing waveforms") => {
            "Analyze audio amplitude over time where a waveform is not cached."
        }
        _ if label.starts_with("Regenerate") && label.contains("waveform") => {
            "Analyze the audio again and replace the existing waveform cache."
        }
        _ => label,
    };
    SharedString::from(description.to_owned())
}

fn heading(text: impl Into<SharedString>, t: Theme) -> Div {
    div().pt_1().text_size(px(11.)).text_color(t.text_dim).child(text.into())
}

impl PlayerView {
    pub(super) fn playlist_mode_cards(&self, columns: usize, cx: &mut Context<Self>) -> Div {
        self.thumbnail_mode_cards(columns, false, cx)
    }

    pub(super) fn collection_mode_cards(&self, columns: usize, cx: &mut Context<Self>) -> Div {
        self.thumbnail_mode_cards(columns, true, cx)
    }

    pub(super) fn set_playlist_thumbnail_mode(&mut self, mode: P, cx: &mut Context<Self>) {
        if self.settings.playlist_thumbnails != mode {
            self.settings.playlist_thumbnails = mode;
            self.apply_settings(cx);
        }
    }

    fn thumbnail_mode_cards(&self, columns: usize, collection: bool, cx: &mut Context<Self>) -> Div {
        let t = self.theme;
        let current =
            if collection { self.settings.collection_panel_thumbnails } else { self.settings.playlist_thumbnails };
        let prefix = if collection { "collection" } else { "playlist" };
        let mut cards = div().flex().flex_col().gap_1();
        for pair in P::ALL.chunks(columns) {
            let mut row = div().flex().gap_1();
            for &mode in pair {
                let selected = current == mode;
                row = row.child(
                    div()
                        .id(SharedString::from(format!("{prefix}-mode-{mode:?}")))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_1()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(if selected { t.accent } else { t.border })
                        .bg(if selected { t.accent_soft } else { t.surface_alt })
                        .child(swatch(mode, t))
                        .tooltip(tooltip(mode_tooltip(mode), t))
                        .cursor_pointer()
                        .hover(|s| s.bg(t.hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if collection {
                                this.set_collection_thumbnail_mode(mode, cx);
                            } else {
                                this.set_playlist_thumbnail_mode(mode, cx);
                            }
                        })),
                );
            }
            // Keep the last card the same width as the preceding cards.
            for _ in pair.len()..columns {
                row = row.child(div().flex_1().min_w_0());
            }
            cards = cards.child(row);
        }
        cards
    }

    fn collection_order_controls(&self, cx: &mut Context<Self>) -> Div {
        let t = self.theme;
        let mut controls = div().flex().flex_col().gap_1();
        for pair in CollectionPlaylistSort::ALL.chunks(2) {
            let mut row = div().flex().gap_1();
            for &sort in pair {
                let selected = self.settings.collection_playlist_sort == sort;
                row = row.child(
                    div()
                        .id(SharedString::from(format!("collection-sort-{sort:?}")))
                        .flex_1()
                        .min_w_0()
                        .p_1()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(if selected { t.accent } else { t.border })
                        .bg(if selected { t.accent_soft } else { t.surface_alt })
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(|s| s.bg(t.hover))
                        .child(sort.label())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_collection_sort(sort, cx);
                        })),
                );
            }
            controls = controls.child(row);
        }
        controls.when(self.settings.collection_playlist_sort != CollectionPlaylistSort::Manual, |d| {
            d.child(self.timeline_panel_toggle(
                "collection-sort-descending",
                "Descending order",
                self.settings.collection_sort_descending,
                true,
                "Reverse the current sort order without changing the saved manual order.",
                |this, _, _, cx| {
                    this.toggle_collection_sort_direction(cx);
                },
                cx,
            ))
        })
    }

    fn playlist_order_controls(&self, cx: &mut Context<Self>) -> Div {
        let t = self.theme;
        let mut controls = div().flex().flex_col().gap_1();
        for pair in PlaylistItemSort::ALL.chunks(2) {
            let mut row = div().flex().gap_1();
            for &sort in pair {
                let selected = self.settings.playlist_item_sort == sort;
                row = row.child(
                    div()
                        .id(SharedString::from(format!("playlist-sort-{sort:?}")))
                        .flex_1()
                        .min_w_0()
                        .p_1()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(if selected { t.accent } else { t.border })
                        .bg(if selected { t.accent_soft } else { t.surface_alt })
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(|s| s.bg(t.hover))
                        .child(sort.label())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_playlist_sort(sort, cx);
                        })),
                );
            }
            controls = controls.child(row);
        }
        controls.when(self.settings.playlist_item_sort != PlaylistItemSort::Manual, |d| {
            d.child(self.timeline_panel_toggle(
                "playlist-sort-descending",
                "Descending order",
                self.settings.playlist_sort_descending,
                true,
                "Reverse the displayed order without changing playback or the saved manual order.",
                |this, _, _, cx| {
                    this.toggle_playlist_sort_direction(cx);
                },
                cx,
            ))
        })
    }

    fn playlist_action_button(&self, index: usize, item: &MenuItem, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let (label, ic, enabled, submenu) = match item {
            MenuItem::Action { label, icon, enabled, .. } => (label, *icon, *enabled, false),
            MenuItem::Submenu { label, icon, enabled, .. } => (label, *icon, *enabled, true),
            _ => return div().into_any_element(),
        };
        let keep_open = matches!(
            label.as_ref(),
            "Reset thumbnail"
                | "Set as playlist thumbnail"
                | "Thumbnail from file…"
                | "Clear thumbnail"
                | "Save current playlist state"
        );
        let run = match item {
            MenuItem::Action { run, .. } => Some(run.clone()),
            _ => None,
        };
        let waveform = label.contains("waveform") && (label.starts_with("Generate") || label.starts_with("Regenerate"));
        let picture = label.starts_with("Generate") && label.contains("playlist thumbnail");
        let filmstrip =
            (label.starts_with("Generate") || label.starts_with("Regenerate")) && label.contains("filmstrip");
        let display = if let Some(text) = label.strip_prefix("Generate ") {
            let mut chars = text.chars();
            SharedString::from(
                chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default(),
            )
        } else {
            label.clone()
        };
        let color = if enabled { t.text } else { t.text_disabled };
        let history_shortcut = match item {
            MenuItem::Action { icon: Some(Icon::Undo | Icon::Redo), shortcut, .. } => shortcut.clone(),
            _ => None,
        };
        div()
            .id(SharedString::from(format!("playlist-panel-action-{index}")))
            .flex_1()
            .min_w_0()
            .min_h(if self.menu.as_ref().is_some_and(|m| m.playlist_management.is_some()) { px(26.) } else { px(30.) })
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .rounded(px(5.))
            .border_1()
            .border_color(t.border)
            .bg(t.surface_alt)
            .text_size(px(12.))
            .text_color(color)
            .when(waveform, |d| d.child(super::render::waveform_badge(color)))
            .when(filmstrip, |d| d.child(filmstrip_icon(color)))
            .when_some(if picture { Some(Icon::Screenshot) } else { ic }, |d, ic| d.child(icon(ic, px(14.), color)))
            .child(div().flex_1().min_w_0().child(display))
            .when_some(history_shortcut, |d, shortcut| d.child(div().text_size(px(10.)).opacity(0.65).child(shortcut)))
            .tooltip(tooltip(action_tooltip(label.as_ref()), t))
            .when(submenu, |d| d.child(icon(Icon::ChevronRight, px(12.), color)))
            .when(enabled, |d| {
                d.cursor_pointer().hover(|s| s.bg(t.hover)).on_click(cx.listener(
                    move |this, ev: &gpui::ClickEvent, window, cx| {
                        if let Some(menu) = this.menu.as_ref()
                            && let Some(id) = menu.playlist_management
                            && (this.playlist_library.playlist_index(id).is_none()
                                || (this.playlist_library.active_playlist_id() == Some(id)) != menu.playlist_properties)
                        {
                            this.close_menu(cx);
                            return;
                        }
                        if let Some(run) = &run {
                            this.playlist_previews.pointer = Some(ev.position());
                            if !keep_open {
                                this.close_menu(cx);
                            }
                            run(this, window, cx);
                            if !keep_open {
                                this.note_activity(cx);
                            }
                        } else if let Some(menu) = this.menu.as_mut() {
                            menu.open_path = vec![index];
                        }
                        cx.notify();
                    },
                ))
            })
            .into_any_element()
    }

    fn begin_playlist_artwork(
        &mut self,
        id: PlaylistId,
        cx: &mut Context<Self>,
    ) -> Option<(PlaylistId, u64, Option<crate::playlist::collections::CollectionId>)> {
        let Some(name) = self.playlist_library.playlist_browse_name(id) else { return None };
        if !self.playlist_library.writable {
            self.osd(
                format!("Could not change the thumbnail for \"{name}\" - this playlist is open for viewing only."),
                cx,
            );
            return None;
        }
        self.playlist_artwork_request = self.playlist_artwork_request.wrapping_add(1);
        Some((id, self.playlist_artwork_request, self.playlist_library.collection_id()))
    }

    fn finish_playlist_artwork(
        &mut self,
        id: PlaylistId,
        request: u64,
        collection: Option<crate::playlist::collections::CollectionId>,
        result: anyhow::Result<Option<PlaylistArtwork>>,
        cx: &mut Context<Self>,
    ) {
        // Never redirect a late picker/decode to the active playlist, or to a
        // same-ID playlist in another collection. Newer requests win.
        if self.playlist_library.collection_id() != collection
            || self.playlist_artwork_request != request
            || self.playlist_library.playlist_index(id).is_none()
        {
            return;
        }
        let name = self.playlist_library.playlist_browse_name(id).unwrap().to_owned();
        let previous_artwork = self.playlist_library.playlist_browse_snapshot(id).and_then(|s| s.artwork.clone());
        match result
            .and_then(|artwork| self.playlist_library.set_playlist_artwork(id, artwork).map_err(anyhow::Error::from))
        {
            Ok(()) => {
                self.refresh_parked_playlist_artwork(id, previous_artwork);
                self.playlist_artwork_preview.clear();
                self.collection_panel.invalidate_media_previews();
                let action = if self.playlist_library.playlist_browse_snapshot(id).is_some_and(|s| s.artwork.is_some())
                {
                    "updated"
                } else {
                    "cleared"
                };
                self.osd(format!("Playlist thumbnail {action}: \"{name}\""), cx);
            }
            Err(err) => self.osd(format!("Could not change the thumbnail for \"{name}\" - {err}"), cx),
        }
        cx.notify();
    }

    fn load_playlist_artwork_file(
        &mut self,
        id: PlaylistId,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((id, request, collection)) = self.begin_playlist_artwork(id, cx) else { return };
        let task = cx.background_executor().spawn(async move { PlaylistArtwork::from_file(&path).map(Some) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |v, _, cx| v.finish_playlist_artwork(id, request, collection, result, cx));
        })
        .detach();
    }

    fn prompt_playlist_artwork_file(&mut self, id: PlaylistId, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, request, collection)) = self.begin_playlist_artwork(id, cx) else { return };
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose playlist thumbnail (JPEG or PNG)".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = match rx.await {
                Ok(Ok(Some(mut paths))) => {
                    let Some(path) = paths.pop() else { return };
                    cx.background_executor().spawn(async move { PlaylistArtwork::from_file(&path).map(Some) }).await
                }
                Ok(Err(err)) => Err(anyhow::anyhow!("File dialog failed: {err}")),
                _ => return,
            };
            let _ = this.update_in(cx, |v, _, cx| v.finish_playlist_artwork(id, request, collection, result, cx));
        })
        .detach();
    }

    fn set_playlist_artwork_from_preview(&mut self, preview: &Preview, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.playlist_library.active_playlist_id() else { return };
        let Some((id, request, collection)) = self.begin_playlist_artwork(id, cx) else { return };
        let Some(sample) = preview.sample() else {
            self.osd("Could not set the playlist thumbnail - the picture is no longer available.", cx);
            return;
        };
        let task = cx.background_executor().spawn(async move { PlaylistArtwork::from_bgra(sample.image).map(Some) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |v, _, cx| v.finish_playlist_artwork(id, request, collection, result, cx));
        })
        .detach();
    }

    pub(super) fn set_playlist_artwork_from_scrub(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, preview)) = self.playlist_panel_scrub_preview(id) {
            self.set_playlist_artwork_from_preview(&preview, window, cx);
        } else {
            self.osd("Could not set the playlist thumbnail - wait until the video preview is available.", cx);
        }
    }

    fn clear_playlist_artwork(&mut self, id: PlaylistId, cx: &mut Context<Self>) {
        let Some((id, request, collection)) = self.begin_playlist_artwork(id, cx) else { return };
        self.finish_playlist_artwork(id, request, collection, Ok(None), cx);
    }

    fn playlist_artwork_panel(&self, id: PlaylistId, cx: &mut Context<Self>) -> Div {
        let t = self.theme;
        let artwork = self.playlist_library.playlist_browse_snapshot(id).and_then(|s| s.artwork.as_ref());
        let preview = self.playlist_artwork_preview.get(artwork);
        let has_preview = preview.is_some();
        let writable = self.playlist_library.writable;
        let target = div()
            .id("playlist-artwork-drop")
            .w(px(112.))
            .h(px(63.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.))
            .border_1()
            .border_color(t.border)
            .bg(t.surface_alt)
            .when_some(preview, |d, p| d.child(p.element(108., 59.)))
            .when(!has_preview, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .child(icon(Icon::Playlist, px(24.), t.text_disabled))
                        .child(div().text_size(px(11.)).text_color(t.text_dim).child(if artwork.is_some() {
                            "Thumbnail unavailable"
                        } else {
                            "Drop an image here"
                        })),
                )
            })
            .tooltip(tooltip("Drop a JPEG or PNG image here to set the playlist thumbnail.", t))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.dropping = false;
                this.pl_drop = None;
                if paths.paths().len() == 1 {
                    this.load_playlist_artwork_file(id, paths.paths()[0].clone(), window, cx);
                } else {
                    this.osd("Choose one image for the playlist thumbnail.", cx);
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(t.hover));
        let choose =
            MenuItem::action("Thumbnail from file…", move |this, w, cx| this.prompt_playlist_artwork_file(id, w, cx))
                .icon(Icon::OpenFile)
                .enabled(writable);
        let clear = MenuItem::action("Clear thumbnail", move |this, _, cx| this.clear_playlist_artwork(id, cx))
            .icon(Icon::Clear)
            .enabled(writable && artwork.is_some());
        div().flex().items_center().gap_2().child(target).child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(self.playlist_action_button(10000, &choose, cx))
                .child(self.playlist_action_button(10001, &clear, cx)),
        )
    }

    pub(super) fn open_playlist_settings(&mut self, window: &Window, cx: &mut Context<Self>) {
        let bounds = self.playlist_bounds.get();
        let width = px(420.).min((window.viewport_size().width - px(8.)).max(px(100.)));
        let pos = point((bounds.left() - width - px(4.)).max(px(4.)), bounds.top().max(px(4.)));
        self.open_menu(Vec::new(), pos, None, cx);
        if let Some(menu) = self.menu.as_mut() {
            menu.playlist_context = true;
            menu.playlist_settings = true;
            menu.panel_anchor = Some(PanelMenuAnchor::Playlist);
            menu.min_width = px(420.);
        }
    }

    pub(super) fn open_playlist_properties(&mut self, window: &Window, cx: &mut Context<Self>) {
        let bounds = self.playlist_bounds.get();
        let width = px(380.).min((window.viewport_size().width - px(8.)).max(px(100.)));
        let pos = point((bounds.left() - width - px(4.)).max(px(4.)), bounds.top().max(px(4.)));
        self.open_playlist_actions(pos, cx);
    }

    pub(super) fn open_playlist_actions(&mut self, pos: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let items = self.playlist_panel_menu(cx);
        if let Some(id) = self.playlist_library.active_playlist_id() {
            self.open_playlist_management(id, items, pos, true, cx);
        } else {
            self.open_menu(items, pos, None, cx);
        }
    }

    pub(super) fn open_playlist_management(
        &mut self,
        id: PlaylistId,
        items: Vec<MenuItem>,
        pos: gpui::Point<gpui::Pixels>,
        active: bool,
        cx: &mut Context<Self>,
    ) {
        let mut items = items;
        items.retain(|item| !matches!(item, MenuItem::Action { label, .. } if label.as_ref() == "Rename playlist…"));
        let width = px(380.);
        let mut pos = pos;
        let mut anchor = None;
        if self.playlist_region_shown() {
            let bounds = if self.collection_panel.open {
                self.collection_panel.region_bounds.get()
            } else {
                self.playlist_bounds.get()
            };
            if bounds.size.width > px(0.) {
                anchor = Some(PanelMenuAnchor::Region);
                pos.x = (bounds.left() - width - px(4.)).max(px(4.));
                pos.y = bounds.top().max(px(4.));
            }
        }
        self.open_menu(items, pos, None, cx);
        if let Some(menu) = self.menu.as_mut() {
            menu.playlist_context = true;
            menu.playlist_management = Some(id);
            menu.panel_anchor = anchor;
            menu.playlist_properties = active;
            menu.min_width = width;
        }
    }

    pub(super) fn open_collection_settings(&mut self, window: &Window, cx: &mut Context<Self>) {
        let bounds = if self.collection_panel.open {
            self.collection_panel.region_bounds.get()
        } else {
            self.playlist_bounds.get()
        };
        let width = px(400.).min((window.viewport_size().width - px(8.)).max(px(100.)));
        let pos = point((bounds.left() - width - px(4.)).max(px(4.)), bounds.top().max(px(4.)));
        self.open_menu(Vec::new(), pos, None, cx);
        if let Some(menu) = self.menu.as_mut() {
            menu.playlist_context = true;
            menu.collection_settings = true;
            menu.panel_anchor = Some(PanelMenuAnchor::Region);
            menu.min_width = px(400.);
        }
    }

    pub(super) fn open_collection_actions(&mut self, pos: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        self.collection_panel.clear_scrub();
        let items = self.collection_panel_menu(cx);
        let playlist = self.playlist_bounds.get();
        let (anchor, bounds) = if self.playlist_shown() && playlist.contains(&pos) {
            (PanelMenuAnchor::Playlist, playlist)
        } else if self.collection_panel.open {
            (PanelMenuAnchor::Region, self.collection_panel.region_bounds.get())
        } else {
            (PanelMenuAnchor::Playlist, playlist)
        };
        self.open_menu(items, pos, None, cx);
        if bounds.size.width > px(0.)
            && self.playlist_region_shown()
            && let Some(menu) = self.menu.as_mut()
        {
            menu.panel_anchor = Some(anchor);
            menu.panel_offset = Some(point(pos.x - bounds.left(), pos.y - bounds.top()));
        }
    }

    pub(super) fn playlist_context_panel(
        &self,
        menu: &OpenMenu,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let mut items = menu.items.clone();
        if let Some(id) = menu.playlist_item
            && let Some(reset) = self.playlist_panel_reset_action(id)
            && let Some(index) = items
                .iter()
                .position(|item| matches!(item, MenuItem::Action { label, .. } if label.as_ref() == "Edit title"))
        {
            items.insert(index + 1, reset);
        }
        let viewport = window.viewport_size();
        let mut width = self.panel_menu_width(menu, window);
        if !menu.playlist_settings && !menu.collection_settings && menu.playlist_management.is_none() {
            let left_space = self.playlist_bounds.get().left() - px(8.);
            if left_space >= px(280.) {
                width = width.min(left_space);
            }
        }
        let columns = if width >= px(300.) { 2 } else { 1 };
        let mut pos = self.panel_menu_position(menu, window);
        let mut max_h = if menu.playlist_management.is_some() {
            (viewport.height - px(8.)).max(px(1.))
        } else {
            (viewport.height - px(8.)).clamp(px(100.), px(680.))
        };
        if !menu.playlist_settings && !menu.collection_settings && menu.playlist_management.is_none() {
            // Keep the item panel above the controls, including fullscreen visualizations.
            let playlist = self.playlist_bounds.get();
            let controls = self.control_bounds.get();
            let bottom = if controls.size.height > px(0.) && controls.top() > playlist.top() {
                playlist.bottom().min(controls.top())
            } else {
                playlist.bottom()
            };
            // Reserve room for fullscreen controls even when the item panel hides them.
            let bottom = if window.is_fullscreen() {
                let reserve = super::render::FULLSCREEN_CONTROL_BAR_H
                    + if self.player.with_state(|st| self.thumbnails.has_previews(st, &self.settings, true)) {
                        self.settings.visualization_height(true) as f32 + 2.
                    } else {
                        0.
                    };
                bottom.min(viewport.height - px(reserve))
            } else {
                bottom.min(viewport.height)
            } - px(4.);
            pos.x = (playlist.left() - width - px(4.)).max(px(4.));
            let top = playlist.top().max(px(4.));
            let available = (bottom - top).max(px(1.));
            // Allow extra height for wrapped button labels, with scrolling on short windows.
            let mut rows = 0;
            let mut buttons = 0usize;
            let mut headings = 0;
            for item in &items {
                if matches!(item, MenuItem::Header(_) | MenuItem::Separator) {
                    rows += buttons.div_ceil(columns);
                    buttons = 0;
                    headings += 1;
                } else {
                    buttons += 1;
                }
            }
            rows += buttons.div_ceil(columns);
            max_h = px(170. + rows as f32 * 46. + headings as f32 * 28.).min(available).min(px(680.));
            pos.y = pos.y.clamp(top, (bottom - max_h).max(top));
        }
        let scroll = menu.scroll(0);
        let mut body = div().flex().flex_col().gap_1().p_2();
        if menu.playlist_settings && !menu.playlist_properties {
            body = body.child(heading("THUMBNAIL DISPLAY", t)).child(self.playlist_mode_cards(P::ALL.len(), cx)).child(
                self.timeline_panel_toggle(
                    "playlist-panel-autohide",
                    if self.in_fullscreen { "Autohide playlist in fullscreen" } else { "Autohide playlist in window" },
                    self.playlist_autohide(),
                    true,
                    "Automatically hide the playlist panel.",
                    |this, _, _, cx| {
                        this.set_playlist_autohide(!this.playlist_autohide());
                        this.apply_settings(cx);
                    },
                    cx,
                ),
            );
        }
        if menu.playlist_settings && !menu.playlist_properties {
            body = body
                .child(self.timeline_panel_toggle(
                    "playlist-panel-scrub-bitrate",
                    "Bitrate while scrubbing",
                    self.settings.playlist_scrub_bitrate,
                    true,
                    "Show video and audio bitrate from saved analysis beside the playlist.",
                    |_, _, window, cx| {
                        window.dispatch_action(Box::new(super::actions::TogglePlaylistScrubBitrate), cx);
                    },
                    cx,
                ))
                .child(heading("ITEM ORDER", t))
                .child(self.playlist_order_controls(cx));
        }
        let management_target = menu.playlist_management;
        let management_valid = management_target.is_none_or(|id| {
            self.playlist_library.playlist_index(id).is_some()
                && (self.playlist_library.active_playlist_id() == Some(id)) == menu.playlist_properties
        });
        if !management_valid {
            items.clear();
            body = body.child("Playlist selection has changed. Close and reopen this panel.");
        }
        if let Some(id) = management_target.filter(|_| management_valid) {
            if let Some(index) = self.playlist_library.playlist_index(id) {
                let slot = &self.playlist_library.slots[index];
                let summary = self.collection_panel.browse_summary(id);
                let count = if menu.playlist_properties {
                    self.playlist.items.len()
                } else {
                    self.playlist_library.playlist_browse_snapshot(id).map_or(0, |snapshot| snapshot.sources.len())
                };
                let editable = self.playlist_library.writable;
                let rename_editable = self.playlist_library.writable;
                let rename = div()
                    .id("management-rename")
                    .flex_none()
                    .px_1()
                    .rounded(px(4.))
                    .text_size(px(17.))
                    .text_color(if rename_editable { t.text } else { t.text_disabled })
                    .child("✎")
                    .tooltip(tooltip(
                        if rename_editable { "Rename playlist" } else { "This playlist is open for viewing only." },
                        t,
                    ))
                    .when(rename_editable, |d| {
                        d.cursor_pointer().hover(|s| s.bg(t.hover)).on_click(cx.listener(move |this, _, w, cx| {
                            if this.playlist_library.writable && this.playlist_library.playlist_index(id).is_some() {
                                let dialog = if this.playlist_library.active_playlist_id() == Some(id) {
                                    super::dialogs::Dialog::NamePlaylist(true)
                                } else {
                                    super::dialogs::Dialog::RenameInactivePlaylist(id)
                                };
                                this.show_dialog(dialog, w, cx);
                            }
                        }))
                    });
                let autosave = self
                    .timeline_panel_toggle(
                        "management-autosave",
                        "Autosave",
                        slot.autosave,
                        editable,
                        "Automatically save changes to this playlist. Enabling Autosave also saves pending edits.",
                        move |this, _, _, cx| {
                            if !this.playlist_library.writable {
                                return;
                            }
                            if this.playlist_library.active_playlist_id() == Some(id) {
                                this.toggle_playlist_autosave(cx);
                            } else if let Some(index) = this.playlist_library.playlist_index(id) {
                                let enabled = !this.playlist_library.slots[index].autosave;
                                this.save_inactive_playlist_workspace(id, Some(enabled), cx);
                            }
                        },
                        cx,
                    )
                    .flex_none()
                    .w(px(120.))
                    .p(px(0.));
                body = body
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().min_w_0().text_size(px(15.)).truncate().child(slot.name.clone()))
                            .child(rename)
                            .child(div().flex_1())
                            .child(autosave),
                    )
                    .child(div().text_size(px(11.)).text_color(t.text_dim).child(format!(
                        "{count} items{}",
                        summary.map_or(String::new(), |s| format!(" · {}", s.duration_label()))
                    )));
                if !menu.playlist_properties {
                    body = body.child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.text_dim)
                            .child("Playback continues in the active playlist while you manage this playlist."),
                    );
                }
            }
        }
        if management_valid {
            if let Some(id) = management_target {
                body = body.child(self.playlist_artwork_panel(id, cx));
                let owner = self.playlist_library.collection_id();
                let quality = MenuItem::action("Thumbnail generation quality…", move |this, w, cx| {
                    this.show_dialog(super::dialogs::Dialog::PlaylistThumbnailQuality(owner, id), w, cx);
                })
                .enabled(self.playlist_library.writable);
                body = body.child(self.playlist_action_button(10003, &quality, cx));
                let rules = MenuItem::action("Playlist import rules…", move |this, w, cx| {
                    this.show_dialog(super::dialogs::Dialog::PlaylistImportRules(owner, id), w, cx);
                })
                .enabled(self.playlist_library.writable);
                body = body.child(self.playlist_action_button(10004, &rules, cx));
            }
        }
        if menu.collection_settings {
            body = body
                .child(heading("THUMBNAIL DISPLAY", t))
                .child(self.collection_mode_cards(P::ALL.len(), cx))
                .child(heading("PLAYLIST ORDER", t))
                .child(self.collection_order_controls(cx))
                .child(heading("LAYOUT", t))
                .child(self.timeline_panel_toggle(
                    "collection-panel-replace-media",
                    "Replace the media playlist panel",
                    self.settings.collection_panel_replace,
                    true,
                    "Use the same panel space for playlists and media items.",
                    |this, _, w, cx| this.set_collection_panel_replace(!this.settings.collection_panel_replace, w, cx),
                    cx,
                ))
                .child(heading("BEHAVIOR", t))
                .child(self.timeline_panel_toggle(
                    "collection-activate-on-single-click",
                    "Activate playlist on single click",
                    self.settings.collection_activate_on_single_click,
                    true,
                    "Activate a playlist on a single click instead of a double-click. Enter still activates it.",
                    |this, _, _, cx| {
                        this.settings.collection_activate_on_single_click =
                            !this.settings.collection_activate_on_single_click;
                        this.settings.save();
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.timeline_panel_toggle(
                    "collection-close-on-activate",
                    "Close panel after activating a playlist",
                    self.settings.collection_close_on_activate,
                    true,
                    "Close the collection panel when activating a playlist. In replacement mode it always closes.",
                    |this, _, _, cx| {
                        this.settings.collection_close_on_activate = !this.settings.collection_close_on_activate;
                        this.settings.save();
                        cx.notify();
                    },
                    cx,
                ));
        }
        if let Some(item) = menu.playlist_item.and_then(|id| self.playlist.items.iter().find(|it| it.id == id)) {
            let scrub = self.playlist_panel_scrub_preview(item.id).map(|(_, preview)| preview);
            let preview = super::playlist_thumbnails::Key::new(item, &self.settings).and_then(|key| {
                let duration = item.duration.unwrap_or_default();
                let target = key.representative_time(&self.settings, duration, item.thumbnail_selection);
                self.thumbnails.for_playlist(&key.path, key.spec(), target).or_else(|| {
                    self.playlist_previews.cached_representative(
                        &key,
                        target,
                        duration * crate::engine::thumbnails::representative_fraction(&key.path),
                    )
                })
            });
            let audio_preview = if item.video_stream.is_none() {
                super::cache_badges::Entry::new(item, &self.settings).and_then(|entry| {
                    if let Some(hover) = self.cache_badges.audio_hover.as_ref().filter(|h| {
                        h.entry == entry && h.bounds.contains(&window.mouse_position()) && window.is_window_hovered()
                    }) && let Some(peaks) = self.cache_badges.audio_peaks(&entry)
                    {
                        Some(super::render::audio_zoom_preview(
                            peaks,
                            hover.duration,
                            hover.fraction,
                            t.accent,
                            104.,
                            58.,
                        ))
                    } else {
                        self.cache_badges.cached_waveform(&entry, t.accent).map(|p| p.element(104., 58.))
                    }
                })
            } else {
                None
            };
            let artwork_source = scrub.as_ref().or(preview).cloned().or_else(|| {
                if item.video_stream.is_some() {
                    return None;
                }
                let entry = super::cache_badges::Entry::new(item, &self.settings)?;
                self.cache_badges.cached_waveform(&entry, t.accent).cloned()
            });
            let artwork_enabled = self.playlist_library.writable && artwork_source.is_some();
            let set_artwork = MenuItem::action("Set as playlist thumbnail", move |this, window, cx| {
                if let Some(preview) = &artwork_source {
                    this.set_playlist_artwork_from_preview(preview, window, cx);
                }
            })
            .icon(Icon::Screenshot)
            .enabled(artwork_enabled);
            let (title, filename) = item.labels(crate::settings::PlaylistLabels::Both);
            body = body
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .p_1()
                        .when_some(scrub.as_ref().or(preview), |d, p| d.child(p.element(104., 58.)))
                        .when_some(audio_preview, |d, p| d.child(p))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(title)
                                .when_some(filename, |d, name| {
                                    d.child(div().text_size(px(11.)).text_color(t.text_dim).child(name))
                                }),
                        ),
                )
                .child(self.playlist_action_button(10002, &set_artwork, cx));
        }
        let mut i = 0;
        let mut section = "";
        while i < items.len() {
            match &items[i] {
                MenuItem::Header(label) => {
                    section = label.as_ref();
                    body = body
                        .when(menu.playlist_management.is_none(), |d| d.child(div().mt_1().h(px(1.)).bg(t.border)))
                        .child(heading(label.clone(), t));
                    i += 1;
                }
                MenuItem::Separator => {
                    body = body.child(div().my_1().h(px(1.)).bg(t.border));
                    i += 1;
                }
                _ => {
                    if section == "GENERATE" && columns == 2 {
                        let start = i;
                        while i < items.len() && !matches!(&items[i], MenuItem::Header(_) | MenuItem::Separator) {
                            i += 1;
                        }
                        let mut pictures = div().flex_1().min_w_0().flex().flex_col().gap_1();
                        let mut audio = div().flex_1().min_w_0().flex().flex_col().gap_1();
                        for index in start..i {
                            let item = &items[index];
                            let is_audio = matches!(item, MenuItem::Action { label, .. } if label.contains("waveform"));
                            let button = div().flex_none().flex().child(self.playlist_action_button(index, item, cx));
                            if is_audio {
                                audio = audio.child(button);
                            } else {
                                pictures = pictures.child(button);
                            }
                        }
                        body = body.child(div().flex().items_start().gap_1().child(pictures).child(audio));
                        continue;
                    }
                    let row_columns = if (section == "ORGANIZE" || (!menu.playlist_settings && section.is_empty()))
                        && width >= px(300.)
                    {
                        3
                    } else {
                        columns
                    };
                    let mut row = div().flex().gap_1();
                    let mut n = 0;
                    while n < row_columns
                        && i < items.len()
                        && !matches!(&items[i], MenuItem::Header(_) | MenuItem::Separator)
                    {
                        row = row.child(self.playlist_action_button(i, &items[i], cx));
                        i += 1;
                        n += 1;
                    }
                    body = body.child(row);
                }
            }
        }
        let panel_bounds = Rc::new(Cell::new(Bounds::default()));
        let drag_bounds = panel_bounds.clone();
        let title = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(t.border)
            .when(menu.playlist_settings || menu.collection_settings || menu.playlist_management.is_some(), |d| {
                d.cursor_pointer().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                        if let Some(menu) = this.menu.as_mut() {
                            let bounds = drag_bounds.get();
                            menu.panel_drag = Some((
                                point(ev.position.x - bounds.left(), ev.position.y - bounds.top()),
                                bounds.size.height,
                            ));
                        }
                        cx.stop_propagation();
                    }),
                )
            })
            .child(if menu.collection_settings {
                "Collection panel settings"
            } else if menu.playlist_management.is_some() {
                "Playlist management"
            } else if menu.playlist_properties {
                "Playlist properties"
            } else if menu.playlist_settings {
                "Playlist panel settings"
            } else {
                "Playlist item actions"
            })
            .child(
                div()
                    .id("playlist-panel-close")
                    .cursor_pointer()
                    .p_1()
                    .rounded(px(4.))
                    .hover(|s| s.bg(t.hover))
                    .child(icon(Icon::WindowClose, px(16.), t.text))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| this.close_menu(cx))),
            );
        let panel = div()
            .id("playlist-settings-panel")
            .w(width)
            .relative()
            .child(canvas(move |bounds, _, _| panel_bounds.set(bounds), |_, _, _, _| {}).absolute().size_full())
            .max_h(max_h)
            .flex()
            .flex_col()
            .rounded(px(8.))
            .bg(t.popup)
            .border_1()
            .border_color(t.border)
            .shadow_lg()
            .text_color(t.text)
            .text_size(px(13.))
            .occlude()
            .when(menu.playlist_item.is_some(), |d| {
                d.on_mouse_move(cx.listener(|this, _: &gpui::MouseMoveEvent, _, cx| {
                    this.clear_playlist_panel_scrub(cx);
                }))
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(title)
            .child(
                div()
                    .relative()
                    .flex_shrink()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .id("playlist-settings-scroll")
                            .flex_1()
                            .min_w_0()
                            .overflow_y_scroll()
                            .track_scroll(&scroll)
                            .child(body),
                    )
                    .child(scrollbar("playlist-settings-scrollbar", &scroll, t)),
            );
        anchored().position(pos).snap_to_window_with_margin(px(4.)).child(panel).into_any_element()
    }
}
