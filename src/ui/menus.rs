//! Menu contents (menu bar, context menu, control-bar popups).
//!
//! The menus hold what you do to the media playing now (tracks, seeking,
//! picture shape, delays) and how you get around (open, view, windows).
//! How the player behaves in general (decoding, deinterlacing, tone mapping,
//! channels, subtitle style and size, theme) belongs in Preferences, and is
//! not repeated here. Upscaling and the audio device are the exceptions:
//! people switch them while watching.

use super::actions::*;
use super::dialogs::Dialog;
use super::menu::MenuItem as M;
use super::player::{ASPECTS, PlayerView, SPEEDS};
use super::widgets::format_time;
use crate::engine::{self, Anime4KMode, DvdCommand, DvdDomain, DvdMenu, MediaSource, Rotation, TrackKind, Upscaler};
use crate::icons::Icon;
use crate::settings::{
    CollectionPlaylistSort, PlaylistItemSort, PlaylistThumbnails, RepeatMode, TimelineVisualization as V,
};
use gpui::{Action, App, Context, Window};

pub const MENUBAR: &[&str] =
    &["Media", "Playback", "Audio", "Video", "Subtitle", "Manage", "Playlist", "Collection", "View", "Help"];

/// A menu item that dispatches `a`, showing its current shortcut.
fn act<A: Action + Clone>(label: &str, a: A) -> M {
    let item = M::action(label.to_string(), {
        let a = a.clone();
        move |_, w, cx| w.dispatch_action(a.boxed_clone(), cx)
    });
    item.shortcut_of(&a)
}

impl PlayerView {
    /// Every menu offers the same chronological history as the keyboard.
    pub(super) fn history_menu_items(&self, cx: &App) -> Vec<M> {
        let collection = self.playlist_library.collection_id();
        let pending = self.pending_history_notice();
        let mut items: Vec<M> = [false, true]
            .into_iter()
            .map(|redo| {
                let sequence = self.global_history_sequence(redo);
                let label =
                    self.global_history_label(redo).unwrap_or_else(|| if redo { "Redo".into() } else { "Undo".into() });
                let item = M::action(label, move |this, w, cx| {
                    if this.playlist_library.collection_id() != collection
                        || this.global_history_sequence(redo) != sequence
                    {
                        this.osd("History has changed. Open the menu again.", cx);
                        return;
                    }
                    this.replay_global_history(redo, w, cx);
                })
                .icon(if redo { Icon::Redo } else { Icon::Undo })
                .enabled(self.global_history_availability(redo, cx).is_ok());
                if redo { item.shortcut_of(&PlaylistRedoReorder) } else { item.shortcut_of(&PlaylistUndoReorder) }
            })
            .collect();
        if let Some(notice) = pending {
            items.insert(0, M::Header(notice.into()));
        }
        items
    }

    pub fn menubar_menu(&self, i: usize, cx: &mut Context<Self>) -> Vec<M> {
        match i {
            0 => self.menu_media(cx),
            1 => self.menu_playback(),
            2 => self.menu_audio(),
            3 => self.menu_video(),
            4 => self.menu_subtitle(),
            5 => self.menu_management(cx),
            6 => self.menu_playlist(cx),
            7 => self.menu_collection(cx),
            8 => self.menu_view(),
            9 => self.menu_help(),
            _ => Vec::new(),
        }
    }

    /// The in-window menu bar shows (it never does on macOS, which has a
    /// native one, nor in fullscreen).
    pub fn menubar_visible(&self, window: &Window) -> bool {
        self.settings.show_menubar && !window.is_fullscreen() && !cfg!(target_os = "macos")
    }

    /// The right-click menu. With the menu bar showing it only has what is
    /// handy over the picture; without, it holds every menu.
    pub fn context_menu(&self, menubar: bool, cx: &mut Context<Self>) -> Vec<M> {
        let playing = self.player.is_active();
        let paused = self.player.paused();
        let disc = self.disc_menu();
        let mut v = vec![
            act(if paused || !playing { "Play" } else { "Pause" }, TogglePause)
                .icon(if paused || !playing { Icon::Play } else { Icon::Pause })
                .enabled(playing),
            act("Stop", Stop).icon(Icon::Stop).enabled(playing),
            act("Previous", PlayPrevious).icon(Icon::Previous).enabled(!self.playlist.items.is_empty()),
            act("Next", PlayNext).icon(Icon::Next).enabled(!self.playlist.items.is_empty()),
            M::Separator,
        ];
        if menubar {
            let start = v.len();
            if let Some(d) = disc {
                v.push(M::submenu("Disc", d).icon(Icon::Disc));
            }
            // Only offer a track submenu that holds a choice: two audio
            // tracks, or one subtitle track (against Off).
            if playing && self.track_count(TrackKind::Audio) > 1 {
                v.push(M::submenu("Audio Track", self.track_items(TrackKind::Audio, false)).icon(Icon::Audio));
            }
            if playing && self.track_count(TrackKind::Subtitle) > 0 {
                v.push(M::submenu("Subtitles", self.track_items(TrackKind::Subtitle, true)).icon(Icon::Subtitles));
            }
            if v.len() > start {
                v.push(M::Separator);
            }
            v.extend([
                act("Fullscreen", ToggleFullscreen).icon(Icon::Fullscreen),
                act("Media Information", ShowMediaInfo).icon(Icon::Info).enabled(playing),
                act("Bitrate Analysis…", ShowBitrateAnalysis).enabled(playing),
            ]);
            return v;
        }
        v.extend([
            M::submenu("Media", self.menu_media(cx)),
            M::submenu("Playback", self.menu_playback()),
            M::submenu("Audio", self.menu_audio()),
            M::submenu("Video", self.menu_video()),
            M::submenu("Subtitle", self.menu_subtitle()),
            M::submenu("Manage", self.menu_management(cx)),
            M::submenu("Playlist", self.menu_playlist(cx)),
            M::submenu("Collection", self.menu_collection(cx)),
            M::submenu("View", self.menu_view()),
            M::submenu("Help", self.menu_help()),
            M::Separator,
            act("Fullscreen", ToggleFullscreen).icon(Icon::Fullscreen),
            act("Media Information", ShowMediaInfo).icon(Icon::Info).enabled(playing),
            act("Bitrate Analysis…", ShowBitrateAnalysis).enabled(playing),
            act("Preferences…", ShowPreferences).icon(Icon::Settings),
        ]);
        if let Some(d) = disc {
            v.insert(5, M::submenu("Disc", d).icon(Icon::Disc));
        }
        v
    }

    /// The DVD menu commands while a disc plays with its menus.
    fn disc_menu(&self) -> Option<Vec<M>> {
        let d = self.player.with_state(|s| s.dvd.clone())?;
        let menu = |label: &str, m: DvdMenu| M::action(label.to_string(), move |this, w, cx| this.dvd_menu(m, w, cx));
        let titles: Vec<M> = (1..=d.titles)
            .map(|n| {
                M::action(format!("Title {n}"), move |this, _, cx| this.dvd(DvdCommand::PlayTitle(n), cx))
                    .selected(d.title == n)
            })
            .collect();
        let mut v = vec![
            act("Disc Menu", DiscMenu),
            act("Title Menu", DiscTitleMenu),
            menu("Audio Menu", DvdMenu::Audio),
            menu("Subtitle Menu", DvdMenu::Subtitle),
            menu("Chapter Menu", DvdMenu::Chapter),
            M::action(if d.domain == DvdDomain::Title { "Up a Level" } else { "Resume" }, |this, _, cx| {
                this.dvd(DvdCommand::Back, cx)
            }),
            M::Separator,
            M::submenu("Titles", titles),
        ];
        if d.angles > 1 {
            let angles = (1..=d.angles)
                .map(|n| {
                    M::action(format!("Angle {n}"), move |this, _, cx| this.dvd(DvdCommand::Angle(n), cx))
                        .selected(d.angle == n)
                })
                .collect();
            v.push(menu("Angle Menu", DvdMenu::Angle));
            v.push(M::submenu("Camera Angle", angles));
        }
        Some(v)
    }

    fn menu_media(&self, cx: &mut Context<Self>) -> Vec<M> {
        let mut recent: Vec<M> = self
            .settings
            .recent
            .iter()
            .map(|r| {
                let src = r.clone();
                M::action(src.display_name(), move |this, w, cx| this.open_sources(vec![src.clone()], w, cx))
            })
            .collect();
        if !recent.is_empty() {
            recent.push(M::Separator);
            recent.push(M::action("Clear Recent", |this, _, _| {
                this.settings.recent.clear();
                this.settings.save();
            }));
        }
        let mut v = vec![
            act("Open File…", OpenFile).icon(Icon::OpenFile),
            act("Open Folder…", OpenFolder).icon(Icon::OpenFolder),
            act("Open Disc…", OpenDisc).icon(Icon::Disc),
            act("Open URL…", OpenUrl).icon(Icon::Url),
            M::submenu("Recent Media", recent).icon(Icon::Recent),
            M::Separator,
        ];
        if self.can_hide_to_tray(cx) {
            v.push(act("Hide to Tray", HideToTray));
        }
        v.push(act("Quit", Quit));
        v
    }

    pub(super) fn set_playlist_sort(&mut self, sort: PlaylistItemSort, cx: &mut Context<Self>) {
        if self.settings.playlist_item_sort != sort {
            self.settings.playlist_item_sort = sort;
            self.playlist_view_order_changed(cx);
        }
    }

    pub(super) fn set_collection_sort(&mut self, sort: CollectionPlaylistSort, cx: &mut Context<Self>) {
        if self.settings.collection_playlist_sort != sort {
            self.settings.collection_playlist_sort = sort;
            self.collection_view_order_changed(cx);
        }
    }

    pub(super) fn toggle_playlist_sort_direction(&mut self, cx: &mut Context<Self>) {
        if self.settings.playlist_item_sort != PlaylistItemSort::Manual {
            self.settings.playlist_sort_descending = !self.settings.playlist_sort_descending;
            self.playlist_view_order_changed(cx);
        }
    }

    pub(super) fn toggle_collection_sort_direction(&mut self, cx: &mut Context<Self>) {
        if self.settings.collection_playlist_sort != CollectionPlaylistSort::Manual {
            self.settings.collection_sort_descending = !self.settings.collection_sort_descending;
            self.collection_view_order_changed(cx);
        }
    }

    pub(super) fn toggle_playlist_order_lock(&mut self, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        self.settings.playlist_order_locked = !self.settings.playlist_order_locked;
        self.pl_drop = None;
        self.settings.save();
        cx.notify();
    }

    pub(super) fn toggle_collection_order_lock(&mut self, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        self.settings.collection_order_locked = !self.settings.collection_order_locked;
        self.collection_panel.clear_order_drag();
        self.collection_panel.clear_scrub();
        self.settings.save();
        cx.notify();
    }

    fn playlist_order_menu(&self) -> M {
        let mut items: Vec<_> = PlaylistItemSort::ALL
            .into_iter()
            .map(|sort| {
                M::action(sort.label(), move |this, _, cx| this.set_playlist_sort(sort, cx))
                    .selected(self.settings.playlist_item_sort == sort)
            })
            .collect();
        items.push(M::Separator);
        items.push(
            M::action("Descending order", |this, _, cx| this.toggle_playlist_sort_direction(cx))
                .checked(self.settings.playlist_sort_descending)
                .enabled(self.settings.playlist_item_sort != PlaylistItemSort::Manual),
        );
        M::submenu("Sort items", items)
    }

    fn collection_order_menu(&self) -> M {
        let mut items: Vec<_> = CollectionPlaylistSort::ALL
            .into_iter()
            .map(|sort| {
                M::action(sort.label(), move |this, _, cx| this.set_collection_sort(sort, cx))
                    .selected(self.settings.collection_playlist_sort == sort)
            })
            .collect();
        items.push(M::Separator);
        items.push(
            M::action("Descending order", |this, _, cx| this.toggle_collection_sort_direction(cx))
                .checked(self.settings.collection_sort_descending)
                .enabled(self.settings.collection_playlist_sort != CollectionPlaylistSort::Manual),
        );
        M::submenu("Sort playlists", items)
    }

    fn menu_management(&self, cx: &App) -> Vec<M> {
        let mut items = self.history_menu_items(cx);
        items.extend([
            M::Separator,
            M::action("Background Tasks…", |this, w, cx| {
                this.show_dialog(super::dialogs::Dialog::BackgroundTasks, w, cx)
            }),
            self.transfers_menu_item(),
            M::Separator,
            self.recycle_bin_menu_item(),
        ]);
        items
    }

    fn menu_playlist(&self, cx: &App) -> Vec<M> {
        let mut items = self.playlist_commands_menu(cx, true);
        items.push(M::Separator);
        items.push(self.playlist_order_menu());
        items.push(
            M::action("Lock item order", |this, _, cx| this.toggle_playlist_order_lock(cx))
                .checked(self.settings.playlist_order_locked),
        );
        let selection = vec![
            M::action("Select all", |this, w, cx| {
                if this.playlist_shown() {
                    this.playlist_key_select_all(cx);
                    w.focus(&this.playlist_focus);
                    cx.notify();
                }
            })
            .shortcut_of(&PlaylistSelectAll)
            .enabled(self.playlist_shown() && !self.visible_playlist_indices(cx).is_empty()),
            M::action("Deselect all", |this, w, cx| {
                if this.playlist_shown() {
                    this.playlist_selection.clear();
                    w.focus(&this.playlist_focus);
                    cx.notify();
                }
            })
            .enabled(
                self.playlist_shown()
                    && self.playlist.items.iter().any(|item| self.playlist_selection.contains(item.id)),
            ),
        ];
        items.push(M::submenu("Selection", selection));
        items.push(M::Separator);
        items.push(
            M::action("Autosave", |this, _, cx| this.toggle_playlist_autosave(cx))
                .checked(self.playlist_library.autosave())
                .enabled(self.playlist_library.writable),
        );
        items.push(
            M::action("Playlist Panel Settings…", |this, w, cx| this.open_playlist_settings(w, cx))
                .icon(Icon::Settings),
        );
        items.push(
            act("Bitrate while scrubbing", TogglePlaylistScrubBitrate).checked(self.settings.playlist_scrub_bitrate),
        );
        items
    }

    fn menu_collection(&self, cx: &App) -> Vec<M> {
        let mut items = self.collection_management_menu(cx, true);
        items.push(M::Separator);
        items.push(self.collection_order_menu());
        items.push(
            M::action("Lock playlist order", |this, _, cx| this.toggle_collection_order_lock(cx))
                .checked(self.settings.collection_order_locked),
        );
        items.insert(
            1,
            M::action("Open collection…", |this, w, cx| {
                this.open_collection_switch(w.mouse_position(), w, cx);
            }),
        );
        items.push(M::Separator);
        items.push(
            M::action("Collection Settings…", |this, w, cx| this.open_collection_settings(w, cx)).icon(Icon::Settings),
        );
        items
    }

    fn menu_playback(&self) -> Vec<M> {
        let active = self.player.is_active();
        let st = self.player.state();
        let speed = self.player.speed();
        let mut speeds: Vec<M> = SPEEDS
            .iter()
            .map(|&s| {
                M::action(format!("{s}×"), move |this, _, cx| this.set_speed(s, cx)).selected((speed - s).abs() < 1e-3)
            })
            .collect();
        speeds.extend([
            M::Separator,
            act("Faster", SpeedUp),
            act("Slower", SpeedDown),
            act("Normal Speed", SpeedReset),
        ]);
        let chapters: Vec<M> = st
            .media
            .as_ref()
            .map(|m| {
                let pos = self.player.position();
                m.chapters
                    .iter()
                    .map(|c| {
                        let start = c.start;
                        let cur = pos >= c.start && pos < c.end;
                        let item = M::action(format!("{}  ({})", c.title, format_time(c.start)), move |this, _, _| {
                            this.player.seek(start, false, true)
                        })
                        .selected(cur);
                        item.chapter_thumbnail(&st, c.start, c.end)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut v = vec![
            act(if self.player.paused() || !active { "Play" } else { "Pause" }, TogglePause).enabled(active),
            act("Stop", Stop).enabled(active),
            act("Previous", PlayPrevious),
            act("Next", PlayNext),
            M::Separator,
            act("Jump Forward", SeekForward).enabled(active),
            act("Jump Backward", SeekBackward).enabled(active),
            act("Jump to Time…", JumpToTime).enabled(active),
        ];
        if !chapters.is_empty() {
            v.push(M::submenu("Chapters", chapters));
        }
        if let Some(d) = self.disc_menu() {
            v.push(M::submenu("Disc", d).icon(Icon::Disc));
        } else if matches!(st.source, Some(MediaSource::Dvd { .. })) && engine::dvd_menus_available() {
            v.push(act("Disc Menu", DiscMenu).icon(Icon::Disc));
        }
        if let Some((path, titles)) = self.dvd_titles.as_ref().filter(|_| st.dvd.is_none()) {
            let cur = match &st.source {
                Some(MediaSource::Dvd { title, .. }) => *title,
                _ => 0,
            };
            let items: Vec<M> = titles
                .iter()
                .map(|t| {
                    let (p, n) = (path.clone(), t.number);
                    M::action(
                        format!("Title {}  ({}, {} chapters)", t.number, format_time(t.duration), t.chapters),
                        move |this, w, cx| this.play_dvd_title(p.clone(), n, w, cx),
                    )
                    .selected(cur == t.number)
                })
                .collect();
            v.push(M::submenu("DVD Titles", items).icon(Icon::Disc));
        }
        let rep = self.playlist.repeat;
        v.extend([
            M::Separator,
            M::submenu("Speed", speeds).icon(Icon::Speed),
            M::Separator,
            act("A-B Loop", ToggleAbLoop).checked(self.ab_loop.0.is_some()).enabled(active),
            act("Loop File", ToggleLoopFile).checked(self.loop_file),
            M::submenu(
                "Repeat",
                vec![
                    M::action("Off", |this, _, _| this.playlist.repeat = RepeatMode::Off)
                        .selected(rep == RepeatMode::Off),
                    M::action("Repeat All", |this, _, _| this.playlist.repeat = RepeatMode::All)
                        .selected(rep == RepeatMode::All),
                    M::action("Repeat Current", |this, _, _| this.playlist.repeat = RepeatMode::One)
                        .selected(rep == RepeatMode::One),
                ],
            )
            .icon(Icon::RepeatAll),
            act("Shuffle", ToggleShuffle).checked(self.playlist.shuffle()),
            M::Separator,
            act("Next Frame", FrameStep).enabled(active),
            act("Previous Frame", FrameBackStep).enabled(active),
        ]);
        v
    }

    /// How many tracks of `kind` the current media has, cover art aside.
    fn track_count(&self, kind: TrackKind) -> usize {
        self.player
            .with_state(|s| s.media.as_ref().map(|m| m.tracks_of(kind).filter(|t| !t.is_cover_art).count()))
            .unwrap_or(0)
    }

    fn track_items(&self, kind: TrackKind, with_off: bool) -> Vec<M> {
        let st = self.player.state();
        let cur = match kind {
            TrackKind::Audio => st.selected.audio,
            // Hidden subtitles read as off.
            TrackKind::Subtitle => st.selected.subtitle.filter(|_| self.subs_visible()),
            TrackKind::Video => st.selected.video,
        };
        let mut v: Vec<M> = Vec::new();
        if with_off {
            v.push(M::action("Off", move |this, _, cx| this.select_track(kind, None, cx)).selected(cur.is_none()));
        }
        if let Some(m) = &st.media {
            for (n, t) in m.tracks_of(kind).filter(|t| !t.is_cover_art).enumerate() {
                let id = t.id;
                v.push(
                    M::action(t.label(n + 1), move |this, _, cx| this.select_track(kind, Some(id), cx))
                        .selected(cur == Some(id)),
                );
            }
        }
        v
    }

    fn menu_audio(&self) -> Vec<M> {
        let dev = self.settings.audio_device.clone();
        let mut devices = vec![
            M::action("System Default", |this, _, cx| {
                this.settings.audio_device = None;
                this.apply_settings(cx);
                this.reload_current(cx);
            })
            .selected(dev.is_none()),
        ];
        for d in self.audio_devices.iter() {
            let name = d.clone();
            let sel = dev.as_deref() == Some(d.as_str());
            devices.push(
                M::action(d.clone(), move |this, _, cx| {
                    this.settings.audio_device = Some(name.clone());
                    this.apply_settings(cx);
                    this.reload_current(cx);
                })
                .selected(sel),
            );
        }
        vec![
            M::submenu("Audio Track", self.track_items(TrackKind::Audio, true)).icon(Icon::Audio),
            M::submenu("Audio Device", devices).icon(Icon::Speakers),
            M::Separator,
            act("Volume Up", VolumeUp),
            act("Volume Down", VolumeDown),
            act("Mute", ToggleMute).checked(self.player.muted()),
            M::Separator,
            act("Increase Audio Delay", AudioDelayIncrease),
            act("Decrease Audio Delay", AudioDelayDecrease),
            M::action("Reset Audio Delay", |this, _, cx| {
                this.player.set_audio_delay(0.0);
                this.osd("Audio delay 0 ms", cx)
            }),
            M::Separator,
            act("Equalizer & Effects…", ShowEffects),
        ]
    }

    fn menu_video(&self) -> Vec<M> {
        let adj = self.video_adjust.clone();
        let aspect = self.aspect;
        let aspects: Vec<M> = ASPECTS
            .iter()
            .map(|&a| {
                M::action(a.label(), move |this, _, cx| {
                    this.aspect = a;
                    cx.notify()
                })
                .selected(aspect == a)
            })
            .collect();
        let zoom = self.zoom;
        let zooms: Vec<M> = [0.5f32, 0.75, 1.0, 1.25, 1.5, 2.0]
            .iter()
            .map(|&z| {
                M::action(format!("{:.0}%", z * 100.0), move |this, _, cx| {
                    this.zoom = z;
                    cx.notify()
                })
                .selected((zoom - z).abs() < 0.01)
            })
            .collect();
        let rot = |label: &str, r: Rotation| {
            M::action(label.to_string(), move |this, _, cx| {
                let mut a = this.video_adjust.clone();
                a.rotation = r;
                this.set_video_adjust(a, cx)
            })
            .selected(adj.rotation == r)
        };
        // Crop edges [left, top, right, bottom] (fractions) for a target aspect.
        fn crop_edges(target: f64, src: f64) -> [f32; 4] {
            if target > src {
                let c = ((1.0 - src / target) / 2.0) as f32;
                [0.0, c, 0.0, c]
            } else {
                let c = ((1.0 - target / src) / 2.0) as f32;
                [c, 0.0, c, 0.0]
            }
        }
        let src_aspect = self.player.with_state(|s| s.video.as_ref().map(|v| v.display_aspect)).unwrap_or(16.0 / 9.0);
        let crop = |label: &str, target: Option<f64>| {
            let sel = match (target, adj.crop) {
                (None, None) => true,
                (Some(t), Some(cur)) => crop_edges(t, src_aspect).iter().zip(cur).all(|(a, b)| (a - b).abs() < 1e-3),
                _ => false,
            };
            M::action(label.to_string(), move |this, _, cx| {
                let mut a = this.video_adjust.clone();
                let src = this.player.with_state(|s| s.video.as_ref().map(|v| v.display_aspect)).unwrap_or(16.0 / 9.0);
                a.crop = target.map(|t| crop_edges(t, src));
                this.set_video_adjust(a, cx)
            })
            .selected(sel)
        };
        vec![
            M::submenu("Video Track", self.track_items(TrackKind::Video, true)).icon(Icon::Video),
            M::Separator,
            M::submenu("Aspect Ratio", aspects),
            M::submenu(
                "Crop",
                vec![
                    crop("None", None),
                    crop("16:9", Some(16.0 / 9.0)),
                    crop("4:3", Some(4.0 / 3.0)),
                    crop("2.35:1", Some(2.35)),
                    crop("2.39:1", Some(2.39)),
                    crop("1.85:1", Some(1.85)),
                    crop("1:1", Some(1.0)),
                ],
            ),
            M::submenu("Zoom", {
                let mut z = zooms;
                z.push(M::Separator);
                z.push(act("Zoom In", ZoomIn));
                z.push(act("Zoom Out", ZoomOut));
                z.push(act("Reset", ZoomReset));
                z
            })
            .icon(Icon::ZoomIn),
            M::submenu(
                "Rotate",
                vec![
                    rot("0°", Rotation::None),
                    rot("90°", Rotation::R90),
                    rot("180°", Rotation::R180),
                    rot("270°", Rotation::R270),
                ],
            ),
            M::action("Flip Horizontally", |this, _, cx| {
                let mut a = this.video_adjust.clone();
                a.hflip = !a.hflip;
                this.set_video_adjust(a, cx)
            })
            .checked(adj.hflip),
            M::action("Flip Vertically", |this, _, cx| {
                let mut a = this.video_adjust.clone();
                a.vflip = !a.vflip;
                this.set_video_adjust(a, cx)
            })
            .checked(adj.vflip),
            M::Separator,
            M::submenu("Upscaling", self.upscaling_items()),
            M::Separator,
            act("Take Screenshot", Screenshot).icon(Icon::Screenshot).enabled(self.player.has_frame()),
            M::action("Picture Adjustments…", |this, w, cx| this.show_dialog(Dialog::Effects(2), w, cx)),
        ]
    }

    /// Upscaler choices, with Anime4K's modes inline (as people switch
    /// between them while watching). Chroma and sharpening are in Preferences.
    fn upscaling_items(&self) -> Vec<M> {
        let gpu = engine::gpu_upscaling_available();
        let (cur, mode) = (self.settings.upscaler, self.settings.anime4k_mode);
        let pick = |label: String, u: Upscaler, m: Option<Anime4KMode>, on: bool| {
            M::action(label.clone(), move |this, _, cx| {
                this.settings.upscaler = u;
                if let Some(m) = m {
                    this.settings.anime4k_mode = m;
                }
                this.apply_settings(cx);
                this.osd(format!("Upscaling: {label}"), cx)
            })
            .selected(on)
        };
        let mut items: Vec<M> = Upscaler::ALL
            .into_iter()
            .filter(|u| (gpu || !u.needs_libplacebo()) && !matches!(u, Upscaler::Anime4K | Upscaler::CustomShader))
            .map(|u| pick(u.label().into(), u, None, cur == u))
            .collect();
        if gpu {
            items.push(M::Separator);
            for m in Anime4KMode::ALL {
                items.push(pick(
                    format!("Anime4K {}", m.name()),
                    Upscaler::Anime4K,
                    Some(m),
                    cur == Upscaler::Anime4K && mode == m,
                ));
            }
            if self.settings.custom_shader.is_some() {
                items.push(pick("Custom shader".into(), Upscaler::CustomShader, None, cur == Upscaler::CustomShader));
            }
        }
        items.push(M::Separator);
        items.push(M::action("Upscaling Settings…", |this, w, cx| this.show_dialog(Dialog::Settings(4), w, cx)));
        items
    }

    fn menu_subtitle(&self) -> Vec<M> {
        vec![
            M::submenu("Subtitle Track", self.track_items(TrackKind::Subtitle, true)).icon(Icon::Subtitles),
            act("Load Subtitle File…", OpenSubtitle).enabled(self.player.is_active()),
            act("Show Subtitles", ToggleSubtitles).checked(self.subs_shown()),
            act("Next Language", CycleSubtitle).enabled(self.player.is_active()),
            act("Previous Language", CycleSubtitleBack).enabled(self.player.is_active()),
            M::Separator,
            act("Delay +100 ms", SubDelayIncrease),
            act("Delay −100 ms", SubDelayDecrease),
            M::action("Reset Delay", |this, _, cx| {
                this.sub_delay = 0.0;
                this.osd("Subtitle delay 0 ms", cx)
            }),
        ]
    }

    fn panel_thumbnail_menu(&self, collection: bool) -> M {
        let current =
            if collection { self.settings.collection_panel_thumbnails } else { self.settings.playlist_thumbnails };
        let items = PlaylistThumbnails::ALL
            .into_iter()
            .map(|mode| {
                M::action(mode.label(), move |this, _, cx| {
                    if collection {
                        this.set_collection_thumbnail_mode(mode, cx);
                    } else {
                        this.set_playlist_thumbnail_mode(mode, cx);
                    }
                })
                .selected(current == mode)
            })
            .collect();
        M::submenu(if collection { "Collection thumbnails" } else { "Playlist thumbnails" }, items)
    }

    fn timeline_view_menu(&self, fullscreen: bool) -> M {
        let s = &self.settings;
        let current = s.timeline_visualization(fullscreen);
        let explicit = !fullscreen || s.timeline_fullscreen_visualization.is_some();
        let choice = |mode: V| {
            M::action(mode.label(), move |this, _, cx| {
                if mode == V::None
                    || mode.available(this.settings.timeline_thumbnails, this.settings.timeline_waveform) != V::None
                {
                    this.settings.set_timeline_visualization(fullscreen, mode);
                    this.apply_settings(cx);
                }
            })
            .selected(explicit && current == mode)
            .enabled(mode == V::None || mode.available(s.timeline_thumbnails, s.timeline_waveform) != V::None)
        };
        let mut items = Vec::new();
        if fullscreen {
            items.push(
                M::action("Same visualization as windowed mode", |this, _, cx| {
                    this.settings.timeline_fullscreen_visualization = None;
                    this.apply_settings(cx);
                })
                .selected(!explicit),
            );
            items.push(M::Separator);
        }
        items.extend(super::timeline_settings::MAIN.into_iter().map(&choice));
        let mut barcodes: Vec<_> = super::timeline_settings::BARCODES.into_iter().map(choice).collect();
        barcodes.push(M::Separator);
        barcodes
            .push(act("Use bars for single-row barcodes", ToggleTimelineBarcodeBars).checked(s.timeline_barcode_bars));
        items.push(M::submenu("Video barcodes", barcodes));
        items.push(M::Separator);
        if fullscreen {
            items.push(
                M::action("Use windowed preview setting", |this, _, cx| {
                    this.settings.timeline_fullscreen_hover = if this.settings.timeline_fullscreen_hover.is_none() {
                        Some(this.settings.timeline_hover_enabled(false))
                    } else {
                        None
                    };
                    this.apply_settings(cx);
                })
                .checked(s.timeline_fullscreen_hover.is_none())
                .enabled(s.timeline_thumbnails),
            );
        }
        items.push(
            M::action("Thumbnail preview on hover", move |this, _, cx| {
                if this.settings.timeline_thumbnails {
                    let enabled = !this.settings.timeline_hover_enabled(fullscreen);
                    this.settings.set_timeline_hover(fullscreen, enabled);
                    this.apply_settings(cx);
                }
            })
            .checked(s.timeline_hover_enabled(fullscreen))
            .enabled(s.timeline_thumbnails),
        );
        M::submenu(if fullscreen { "Fullscreen timeline" } else { "Windowed timeline" }, items)
    }

    fn menu_view(&self) -> Vec<M> {
        vec![
            act("Playlist", TogglePlaylist).checked(self.playlist_enabled()).icon(Icon::Playlist),
            M::action("Collection panel", |this, w, cx| {
                this.track_fullscreen(w);
                let was_enabled = this.playlist_enabled();
                if !was_enabled {
                    this.toggle_playlist(w, cx);
                }
                this.playlist_autohide_open = true;
                if was_enabled || !this.collection_panel.open {
                    this.toggle_collection_panel(w, cx);
                } else {
                    w.focus(&this.collection_panel.focus);
                    cx.notify();
                }
            })
            .checked(self.playlist_enabled() && self.collection_panel.open),
            self.panel_thumbnail_menu(false),
            self.panel_thumbnail_menu(true),
            M::submenu(
                "Collection layout",
                vec![
                    M::action("Side by side when space permits", |this, w, cx| {
                        this.set_collection_panel_replace(false, w, cx)
                    })
                    .selected(!self.settings.collection_panel_replace),
                    M::action("Replace the media playlist panel", |this, w, cx| {
                        this.set_collection_panel_replace(true, w, cx)
                    })
                    .selected(self.settings.collection_panel_replace),
                ],
            ),
            M::Separator,
            self.timeline_view_menu(false),
            self.timeline_view_menu(true),
            M::submenu(
                "Timeline bitrate",
                vec![
                    act("Use bitrate bars", ToggleTimelineBitrateStyle)
                        .checked(self.settings.timeline_bitrate_style == crate::settings::TimelineBitrateStyle::Bars),
                    act("Overlay audio bitrate", ToggleTimelineBitrateAudio)
                        .checked(self.settings.timeline_bitrate_audio_overlay),
                    act("Analyze video bitrate on playback", ToggleAutomaticVideoBitrate)
                        .checked(self.settings.bitrate_auto_playback),
                ],
            ),
            M::Separator,
            act("Menu Bar", ToggleMenubar).checked(self.settings.show_menubar),
            act("Fullscreen", ToggleFullscreen).icon(Icon::Fullscreen),
            act("Fit Window to Video", FitWindow),
            M::Separator,
            act("Media Information", ShowMediaInfo).icon(Icon::Info),
            act("Bitrate Analysis…", ShowBitrateAnalysis),
            act("Barcode Statistics…", ShowBarcodeStatistics),
            act("Preferences…", ShowPreferences).icon(Icon::Settings),
        ]
    }

    fn menu_help(&self) -> Vec<M> {
        vec![act("Keyboard Shortcuts", ShowShortcuts), act("About MavPlayer", ShowAbout).icon(Icon::About)]
    }

    /// Popup for the subtitle button in the control bar.
    pub fn subtitle_popup(&self) -> Vec<M> {
        let mut v = vec![M::Header("Subtitles".into())];
        v.extend(self.track_items(TrackKind::Subtitle, true));
        v.push(M::Separator);
        v.push(act("Load Subtitle File…", OpenSubtitle));
        v
    }

    pub fn audio_popup(&self) -> Vec<M> {
        let mut v = vec![M::Header("Audio track".into())];
        v.extend(self.track_items(TrackKind::Audio, false));
        v
    }
}
