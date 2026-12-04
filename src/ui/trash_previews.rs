//! Cache-only previews for deleted playlists and media. Keep the deletion ID
//! in the key: the same item can occur in different historical snapshots.
use super::collection_browse::{RowKey, first_cached_thumbnail, media_cached_thumbnail, packed_thumbnail};
use super::dialogs::Dialog;
use super::player::PlayerView;
use super::thumbnails::Preview;
use super::widgets::icon;
use crate::engine::{probe, thumbnails::Thumbnail};
use crate::icons::Icon;
use crate::playlist::collections::{PlaylistId, PlaylistItemId, artwork::PlaylistArtwork, thumbnail_cache::Pack};
use crate::settings::Settings;
use gpui::{
    AnyElement, AvailableSpace, Bounds, Context, Hsla, ImageId, Pixels, SharedString, Window, canvas, deferred, div,
    point, prelude::*, px, size,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

const BATCH: usize = 8;
const MAX_ROWS: usize = 96;
type Key = (Uuid, Option<PlaylistItemId>);

enum Source {
    Item(RowKey),
    Playlist(Option<PlaylistArtwork>, Vec<RowKey>),
}

#[derive(Default)]
pub(super) struct TrashPreviews {
    visible: Rc<RefCell<Vec<Key>>>,
    entries: HashMap<Key, Option<Preview>>,
    hovered: Option<Key>,
    hover_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    order: VecDeque<Key>,
    pending: Option<Arc<AtomicBool>>,
    packs: HashMap<PlaylistId, Option<Pack>>,
    generation: u64,
    retired: Vec<ImageId>,
    scope: Option<(std::path::PathBuf, Hsla)>,
}

impl TrashPreviews {
    pub(super) fn begin_render(&self) {
        self.visible.borrow_mut().clear();
        *self.hover_bounds.borrow_mut() = None;
    }

    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(cancel) = &self.pending {
            cancel.store(true, Ordering::Relaxed);
        }
        self.retired.extend(self.entries.drain().filter_map(|(_, p)| p.map(|p| p.image.id)));
        self.hovered = None;
        *self.hover_bounds.borrow_mut() = None;
        self.order.clear();
        self.packs.clear();
        self.visible.borrow_mut().clear();
    }

    pub(super) fn take_retired_images(&mut self) -> Vec<ImageId> {
        std::mem::take(&mut self.retired)
    }

    fn trim(&mut self, visible: &HashSet<Key>) {
        let limit = MAX_ROWS.max(visible.len());
        while self.entries.len() > limit {
            let Some(index) = self.order.iter().position(|key| !visible.contains(key)) else { break };
            if let Some(key) = self.order.remove(index) {
                if let Some(Some(preview)) = self.entries.remove(&key) {
                    self.retired.push(preview.image.id);
                }
            }
        }
    }
}

impl PlayerView {
    pub(super) fn trash_preview_element(
        &self,
        deletion: Uuid,
        item: Option<PlaylistItemId>,
        fallback: Icon,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = (deletion, item);
        let visible = self.trash_previews.visible.clone();
        let scroll = self.modal_scroll.clone();
        let t = self.theme;
        let hovered = self.trash_previews.hovered == Some(key);
        let hover_bounds = self.trash_previews.hover_bounds.clone();
        let preview = self.trash_previews.entries.get(&key).and_then(|p| p.as_ref());
        div()
            .id(SharedString::from(format!("trash-preview-{deletion}-{item:?}")))
            .relative()
            .w(px(64.))
            .h(px(36.))
            .flex_none()
            .rounded(px(4.))
            .bg(t.surface_alt)
            .flex()
            .items_center()
            .justify_center()
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                let previews = &mut this.trash_previews;
                if *over {
                    previews.hovered = Some(key);
                } else if previews.hovered == Some(key) {
                    previews.hovered = None;
                } else {
                    return;
                }
                cx.notify();
            }))
            .child(
                preview.map_or_else(|| icon(fallback, px(20.), t.text_dim).into_any_element(), |p| p.element(64., 36.)),
            )
            .child(
                canvas(
                    move |bounds, _, _| {
                        if hovered {
                            *hover_bounds.borrow_mut() = Some(bounds);
                        }
                    },
                    move |bounds, _, _, _| {
                        let viewport = scroll.bounds();
                        if viewport.size.height > px(0.)
                            && bounds.bottom() > viewport.top()
                            && bounds.top() < viewport.bottom()
                        {
                            let mut visible = visible.borrow_mut();
                            if !visible.contains(&key) {
                                visible.push(key);
                            }
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .into_any_element()
    }

    /// Draw outside the scrolling region, above the modal but below its menus.
    /// Reuse the existing texture; no additional cache read or decode on hover.
    pub(super) fn trash_hover_popup(&self) -> Option<AnyElement> {
        if self.dialog != Some(Dialog::RecycleBin) || self.menu.is_some() {
            return None;
        }
        let key = self.trash_previews.hovered?;
        let preview = self.trash_previews.entries.get(&key)?.as_ref()?.clone();
        let bounds = self.trash_previews.hover_bounds.clone();
        let scroll = self.modal_scroll.clone();
        let t = self.theme;
        Some(
            deferred(
                canvas(
                    move |area, window, cx| {
                        let row = (*bounds.borrow())?;
                        let mouse = window.mouse_position();
                        if !row.contains(&mouse) || !scroll.bounds().contains(&mouse) {
                            return None;
                        }
                        let right = row.right() + px(6.);
                        let left = row.left() - px(6.);
                        let right_space = area.right() - px(4.) - right;
                        let left_space = left - area.left() - px(4.);
                        let use_right = right_space >= px(246.) || right_space >= left_space;
                        let width = px(246.).min(if use_right { right_space } else { left_space });
                        let height = px(141.).min(area.size.height - px(8.));
                        if width < px(80.) || height < px(48.) {
                            return None;
                        }
                        let x = if use_right { right } else { left - width };
                        let y = row.top().clamp(area.top() + px(4.), area.bottom() - height - px(4.));
                        let mut element = div()
                            .w(width)
                            .h(height)
                            .p(px(3.))
                            .rounded(px(5.))
                            .bg(Hsla { a: 1., ..t.popup })
                            .shadow_md()
                            .child(preview.element(f32::from(width - px(6.)), f32::from(height - px(6.))))
                            .into_any_element();
                        element.prepaint_as_root(
                            point(x, y),
                            size(AvailableSpace::Definite(width), AvailableSpace::Definite(height)),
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
            .with_priority(6)
            .into_any_element(),
        )
    }

    pub(super) fn update_trash_previews(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog != Some(Dialog::RecycleBin) {
            return;
        }
        let scope = (self.settings.thumbnail_cache_dir(), self.theme.accent);
        if self.trash_previews.scope.as_ref() != Some(&scope) {
            self.trash_previews.clear();
            self.trash_previews.scope = Some(scope);
            cx.notify();
            return;
        }
        if self.trash_previews.pending.is_some() {
            return;
        }
        let visible = self.trash_previews.visible.borrow().clone();
        let mut seen = HashSet::new();
        let keys: Vec<_> = visible
            .into_iter()
            .filter(|key| seen.insert(*key) && !self.trash_previews.entries.contains_key(key))
            .take(BATCH)
            .collect();
        if keys.is_empty() {
            return;
        }
        let requests: Vec<_> = keys
            .into_iter()
            .filter_map(|key| {
                let record = self.trash_records.iter().find(|r| r.id == key.0)?;
                let before = record.playlist();
                let row = |entry: &crate::playlist::collections::PlaylistEntry| RowKey {
                    id: entry.id,
                    source: entry.source.clone(),
                    choice: entry.thumbnail_selection,
                };
                let source = if let Some(id) = key.1 {
                    Source::Item(row(before.entries.iter().find(|entry| entry.id == id)?))
                } else {
                    Source::Playlist(before.artwork.clone(), before.entries.iter().take(8).map(row).collect())
                };
                Some((key, before.id, source))
            })
            .collect();
        if requests.is_empty() {
            return;
        }
        let generation = self.trash_previews.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.trash_previews.pending = Some(cancel.clone());
        let settings = self.settings.clone();
        let color = self.theme.accent;
        let mut packs = std::mem::take(&mut self.trash_previews.packs);
        let task = cx.background_executor().spawn(async move {
            let mut results = Vec::new();
            for (key, playlist, source) in requests {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let thumbnail = load(source, playlist, &settings, color, &cancel, &mut packs);
                results.push((key, thumbnail));
            }
            (results, packs)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (results, packs) = task.await;
            let _ = this.update_in(cx, |v, _, cx| {
                let shown = v.dialog == Some(Dialog::RecycleBin);
                let previews = &mut v.trash_previews;
                previews.pending = None;
                if shown && previews.generation == generation {
                    previews.packs = packs;
                    for (key, thumbnail) in results {
                        if let Some(Some(old)) = previews.entries.insert(key, thumbnail.map(Preview::from_bgra)) {
                            previews.retired.push(old.image.id);
                        }
                        previews.order.push_back(key);
                    }
                    let visible = previews.visible.borrow().iter().copied().collect();
                    previews.trim(&visible);
                }
                if shown {
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

fn load(
    source: Source,
    playlist: PlaylistId,
    settings: &Settings,
    color: Hsla,
    cancel: &AtomicBool,
    packs: &mut HashMap<PlaylistId, Option<Pack>>,
) -> Option<Thumbnail> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let thumbnail = match source {
        Source::Playlist(artwork, rows) => artwork
            .and_then(|art| art.decode_bgra().ok())
            .map(|image| Thumbnail { time: 0., image })
            .or_else(|| first_cached_thumbnail(playlist, &rows, settings, color, cancel)),
        Source::Item(row) => {
            let metadata = probe::cached_playlist(&row.source, &settings.engine_config());
            if !packs.contains_key(&playlist) && packs.len() >= 4 {
                packs.clear();
            }
            let pack = packs
                .entry(playlist)
                .or_insert_with(|| Pack::open_for_browse(&settings.thumbnail_cache_dir(), playlist, cancel).ok());
            pack.as_mut()
                .and_then(|pack| packed_thumbnail(pack, &row, metadata.as_ref(), settings, color))
                .or_else(|| media_cached_thumbnail(&row, metadata.as_ref(), settings, color))
        }
    }?;
    let Thumbnail { time, image } = thumbnail;
    let image = if image.width() > 240 || image.height() > 135 {
        image::DynamicImage::ImageRgba8(image).thumbnail(240, 135).into_rgba8()
    } else {
        image
    };
    Some(Thumbnail { time, image })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MediaSource;
    use crate::playlist::collections::{ThumbnailSelection, thumbnail_cache::Selection};

    #[test]
    fn trash_preview_loads_retained_offline_frame_without_creating_cache() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-trash-preview-{}", Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            let playlist = PlaylistId::new();
            let path = root.join("offline.mp4");
            let row = RowKey {
                id: PlaylistItemId::new(),
                source: MediaSource::File(path.clone()),
                choice: ThumbnailSelection::frame(0, 5.),
            };
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
                .encode_image(&image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0])))?;
            let mut writer = Pack::open(&root, playlist)?;
            writer.append(
                row.id,
                Selection {
                    path,
                    stream: 0,
                    count: 20,
                    width: 240,
                    height: 135,
                    frame_sampling: crate::engine::thumbnails::FrameSampling::Fast,
                    target: 5.,
                },
                4.9,
                &jpeg,
            )?;
            drop(writer);
            let settings = Settings { thumbnail_cache_dir: Some(root.clone()), ..Settings::default() };
            let color = super::super::theme::Theme::dark().accent;
            let cancel = AtomicBool::new(false);
            let mut packs = HashMap::new();
            let image = load(Source::Item(row.clone()), playlist, &settings, color, &cancel, &mut packs)
                .expect("retained frame");
            assert_eq!(image.time, 4.9);
            assert!(image.image.get_pixel(0, 0)[2] > 240);
            let missing = PlaylistId::new();
            assert!(load(Source::Item(row), missing, &settings, color, &cancel, &mut packs).is_none());
            assert!(!root.join("playlist-v2").join(format!("{missing}.bin")).exists());
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(root);
        result
    }

    #[test]
    fn trash_preview_uses_embedded_artwork_and_respects_cancellation() -> anyhow::Result<()> {
        let art = PlaylistArtwork::from_bgra(image::RgbaImage::from_pixel(320, 180, image::Rgba([0, 0, 255, 255])))?;
        let settings = Settings::default();
        let color = super::super::theme::Theme::dark().accent;
        let cancel = AtomicBool::new(false);
        let mut packs = HashMap::new();
        let image =
            load(Source::Playlist(Some(art.clone()), vec![]), PlaylistId::new(), &settings, color, &cancel, &mut packs)
                .expect("artwork");
        assert_eq!(image.image.dimensions(), (240, 135));
        assert!(image.image.get_pixel(0, 0)[2] > 240);
        cancel.store(true, Ordering::Relaxed);
        assert!(
            load(Source::Playlist(Some(art), vec![]), PlaylistId::new(), &settings, color, &cancel, &mut packs)
                .is_none()
        );
        Ok(())
    }
}
