//! In-window popup menus (menu bar menus, context menu, dropdowns).

use super::player::{PlayerView, TrashBatch, TrashBatchTarget, TrashSelection};
use super::theme::Theme;
use super::widgets::{icon, scrollbar_dragging, scrollbar_with_tolerance};
use crate::icons::Icon;
use crate::playlist::collections::{CollectionId, PlaylistId, PlaylistItemId};
use gpui::{
    AnyElement, Bounds, Context, Corner, Focusable, MouseButton, Pixels, Point, ScrollHandle, SharedString, Window,
    anchored, canvas, deferred, div, point, prelude::*, px,
};
use std::cell::RefCell;
use std::rc::Rc;

pub type MenuFn = Rc<dyn Fn(&mut PlayerView, &mut Window, &mut Context<PlayerView>)>;

#[derive(Clone)]
pub enum MenuItem {
    Action {
        label: SharedString,
        shortcut: Option<SharedString>,
        checked: Option<bool>,
        radio: bool,
        enabled: bool,
        icon: Option<Icon>,
        run: MenuFn,
        chapter_thumbnail: Option<(crate::engine::MediaSource, crate::engine::TrackId, f64, f64)>,
    },
    Submenu {
        label: SharedString,
        icon: Option<Icon>,
        enabled: bool,
        items: Vec<MenuItem>,
    },
    Header(SharedString),
    Separator,
}

impl MenuItem {
    pub fn action(
        label: impl Into<SharedString>,
        run: impl Fn(&mut PlayerView, &mut Window, &mut Context<PlayerView>) + 'static,
    ) -> Self {
        MenuItem::Action {
            label: label.into(),
            shortcut: None,
            checked: None,
            radio: false,
            enabled: true,
            icon: None,
            run: Rc::new(run),
            chapter_thumbnail: None,
        }
    }
    pub(super) fn chapter_thumbnail(mut self, st: &crate::engine::PlaybackState, start: f64, end: f64) -> Self {
        if let MenuItem::Action { chapter_thumbnail, .. } = &mut self
            && let (Some(source @ crate::engine::MediaSource::File(_)), Some(stream)) = (&st.source, st.selected.video)
        {
            *chapter_thumbnail = Some((source.clone(), stream, start, end));
        }
        self
    }
    pub fn submenu(label: impl Into<SharedString>, items: Vec<MenuItem>) -> Self {
        let enabled = !items.is_empty();
        MenuItem::Submenu { label: label.into(), icon: None, enabled, items }
    }
    /// Shows the current shortcut of `action` (see `keymap`).
    pub fn shortcut_of(mut self, action: &dyn gpui::Action) -> Self {
        if let MenuItem::Action { shortcut, .. } = &mut self {
            *shortcut = super::keymap::shortcut_for(action).map(Into::into);
        }
        self
    }
    pub fn checked(mut self, on: bool) -> Self {
        if let MenuItem::Action { checked, .. } = &mut self {
            *checked = Some(on);
        }
        self
    }
    /// Like `checked` but drawn as a radio choice.
    pub fn selected(mut self, on: bool) -> Self {
        if let MenuItem::Action { checked, radio, .. } = &mut self {
            *checked = Some(on);
            *radio = true;
        }
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        match &mut self {
            MenuItem::Action { enabled, .. } | MenuItem::Submenu { enabled, .. } => *enabled = on,
            _ => {}
        }
        self
    }
    pub fn icon(mut self, i: Icon) -> Self {
        match &mut self {
            MenuItem::Action { icon, .. } | MenuItem::Submenu { icon, .. } => *icon = Some(i),
            _ => {}
        }
        self
    }
}

pub(super) enum CopyChoice {
    Items(Vec<u64>),
    MoveItems(Vec<u64>),
    Playlist,
    MovePlaylist,
    QueuePlaylist,
    InactivePlaylistTransfer(Option<CollectionId>, PlaylistId, bool, bool),
    QueueItems(Vec<u64>),
    QueueMoveItems(Vec<u64>),
    RestoreCollection {
        deletion: uuid::Uuid,
        selected: Option<Vec<PlaylistItemId>>,
        choices: Vec<(CollectionId, String)>,
    },
    RestoreItemsTarget {
        deletion: uuid::Uuid,
        selected: Option<Vec<PlaylistItemId>>,
        collection: CollectionId,
        collection_name: String,
        choices: Vec<(PlaylistId, String)>,
    },
    RestoreBatchCollection {
        batch: TrashBatch,
        choices: Vec<(CollectionId, String)>,
    },
    RestoreBatchItemsTarget {
        batch: TrashBatch,
        collection: Option<(CollectionId, String)>,
        choices: Vec<(PlaylistId, String)>,
    },
    QueueMoveItemsTarget(
        Vec<u64>,
        crate::playlist::collections::CollectionId,
        Vec<crate::playlist::collections::PlaylistId>,
    ),
    QueueItemsTarget(
        Vec<u64>,
        crate::playlist::collections::CollectionId,
        Vec<crate::playlist::collections::PlaylistId>,
    ),
}

#[derive(Clone, Copy)]
pub(super) enum PanelMenuAnchor {
    Playlist,
    Region,
}

pub struct OpenMenu {
    pub(super) timeline_settings: bool,
    pub(super) playlist_switch: Option<super::search_combo::SearchCombo>,
    pub(super) collection_choices: Option<Vec<crate::playlist::collections::CollectionId>>,
    pub(super) recovery_choices: bool,
    pub(super) copy_choice: Option<CopyChoice>,
    pub(super) playlist_context: bool,
    pub(super) playlist_settings: bool,
    pub(super) playlist_properties: bool,
    pub(super) playlist_management: Option<PlaylistId>,
    pub(super) collection_settings: bool,
    pub(super) playlist_item: Option<u64>,
    pub(super) panel_drag: Option<(Point<Pixels>, Pixels)>,
    pub(super) panel_anchor: Option<PanelMenuAnchor>,
    // None places the panel directly beside its anchor; an offset preserves a manual drag or context click.
    pub(super) panel_offset: Option<Point<Pixels>>,
    pub items: Vec<MenuItem>,
    pub pos: Point<Pixels>,
    /// Which submenu is open at each nesting level.
    pub open_path: Vec<usize>,
    /// Index in the menu bar this menu belongs to.
    pub menubar_index: Option<usize>,
    pub min_width: Pixels,
    /// Measured on-screen bounds of the open submenu row at each level, so
    /// submenu panels can be anchored next to it (GPUI can't nest `deferred`).
    pub anchors: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    /// Scroll position of the panel at each nesting level, with the submenu
    /// path it belongs to (another submenu starts at the top).
    pub scrolls: RefCell<Vec<(Vec<usize>, ScrollHandle)>>,
}

impl OpenMenu {
    pub(super) fn scroll(&self, level: usize) -> ScrollHandle {
        let path: Vec<usize> = self.open_path.iter().take(level).copied().collect();
        let mut s = self.scrolls.borrow_mut();
        if s.len() <= level {
            s.resize_with(level + 1, Default::default);
        }
        if s[level].0 != path {
            s[level] = (path, ScrollHandle::new());
        }
        s[level].1.clone()
    }
}

const ITEM_H: f32 = 28.0;
const MENU_W: f32 = 250.0;

impl PlayerView {
    pub fn open_menu(
        &mut self,
        items: Vec<MenuItem>,
        pos: Point<Pixels>,
        menubar_index: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.menu = Some(OpenMenu {
            timeline_settings: false,
            playlist_switch: None,
            collection_choices: None,
            recovery_choices: false,
            copy_choice: None,
            playlist_context: false,
            playlist_settings: false,
            playlist_properties: false,
            playlist_management: None,
            collection_settings: false,
            playlist_item: None,
            panel_drag: None,
            panel_anchor: None,
            panel_offset: None,
            items,
            pos,
            open_path: vec![],
            menubar_index,
            min_width: px(MENU_W),
            anchors: Default::default(),
            scrolls: Default::default(),
        });
        cx.notify();
    }

    pub fn close_menu(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.menu.take() {
            if menu.playlist_item.is_some() {
                self.cache_badges.audio_hover = None;
            }
            if menu.timeline_settings {
                self.settings.save();
                self.drag = None;
            }
            self.playlist_previews.resume_hover();
            if !menu.playlist_context {
                self.note_activity(cx);
            }
            cx.notify();
        }
    }

    pub(super) fn panel_menu_origin(&self, anchor: PanelMenuAnchor, window: &Window) -> Option<Point<Pixels>> {
        if !self.playlist_region_shown() {
            return None;
        }
        let viewport = f32::from(window.viewport_size().width);
        let region = self.collection_panel.open && matches!(anchor, PanelMenuAnchor::Region);
        let bounds = if region { self.collection_panel.region_bounds.get() } else { self.playlist_bounds.get() };
        if bounds.size.width <= px(0.) {
            return None;
        }
        // Use the current viewport, not the bounds from the previous layout, for horizontal placement.
        let width = if region {
            self.collection_region_width(viewport)
        } else {
            let reserve = if self.collection_panel.open && !self.collection_panel.replace_media { 240. } else { 120. };
            self.settings.playlist_width.clamp(120., (viewport - reserve).max(120.))
        };
        Some(point(px(viewport - width), bounds.top()))
    }

    pub(super) fn panel_menu_width(&self, menu: &OpenMenu, window: &Window) -> Pixels {
        let mut width = menu.min_width.min((window.viewport_size().width - px(8.)).max(px(100.)));
        if menu.playlist_management.is_some()
            && let Some(origin) = menu.panel_anchor.and_then(|anchor| self.panel_menu_origin(anchor, window))
            && origin.x - px(8.) >= px(280.)
        {
            width = width.min(origin.x - px(8.));
        }
        width
    }

    pub(super) fn panel_menu_position(&self, menu: &OpenMenu, window: &Window) -> Point<Pixels> {
        let Some(origin) = menu.panel_anchor.and_then(|anchor| self.panel_menu_origin(anchor, window)) else {
            return menu.pos;
        };
        if let Some(offset) = menu.panel_offset {
            point(origin.x + offset.x, origin.y + offset.y)
        } else {
            point((origin.x - self.panel_menu_width(menu, window) - px(4.)).max(px(4.)), origin.y.max(px(4.)))
        }
    }

    pub fn render_menu(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let theme = self.theme;
        let win_w = window.viewport_size().width;
        // Taller menus scroll rather than run off a short window.
        let available_h = (window.viewport_size().height - px(16.)).max(px(1.));
        let max_h = if menu.playlist_context {
            available_h.min(px(563.))
        } else if menu.menubar_index.is_some() {
            (available_h - self.menubar_bounds.get().size.height).max(px(1.))
        } else {
            available_h
        };
        let menu_pos = self.panel_menu_position(menu, window);
        let open_left = menu_pos.x + px(MENU_W * 2.0) > win_w;
        // The backdrop takes every click and hover outside the menu, so
        // nothing behind it reacts. A menu-bar menu leaves the menu bar
        // uncovered: hovering another title there switches menus.
        let backdrop = |id: &'static str| {
            div()
                .id(id)
                .absolute()
                .left_0()
                .w_full()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                        this.playlist_previews.pointer = Some(ev.position);
                        if this.menu.as_ref().is_some_and(|m| {
                            m.playlist_context
                                && !m.playlist_settings
                                && !m.collection_settings
                                && m.playlist_management.is_none()
                                && m.collection_choices.is_none()
                        }) && let Some((id, _)) = this.playlist_item_at(ev.position)
                        {
                            if this.menu.as_ref().and_then(|m| m.playlist_item) == Some(id) {
                                if this.scrub_playlist_panel_item(ev.position, cx) {
                                    if ev.modifiers.shift && this.playlist_previews.hover.is_some() {
                                        this.set_playlist_artwork_from_scrub(id, window, cx);
                                    } else {
                                        this.save_playlist_panel_thumbnail(id, cx);
                                    }
                                }
                            } else {
                                this.playlist_selection.single(id);
                                this.open_playlist_item_actions(id, ev.position, window, cx);
                            }
                        } else {
                            this.close_menu(cx);
                        }
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                        this.playlist_previews.pointer = Some(ev.position);
                        if this.menu.as_ref().is_some_and(|m| {
                            m.playlist_context && m.playlist_management.is_none() && m.collection_choices.is_none()
                        }) && this.playlist_shown()
                            && this.playlist_bounds.get().contains(&ev.position)
                        {
                            if this.collection_header_contains(ev.position) {
                                this.open_collection_actions(ev.position, cx);
                            } else if let Some((id, _)) = this.playlist_item_at(ev.position) {
                                if this.menu.as_ref().and_then(|m| m.playlist_item) == Some(id) {
                                    this.close_menu(cx);
                                } else {
                                    this.open_playlist_item_actions(id, ev.position, window, cx);
                                }
                            } else if this.menu.as_ref().is_some_and(|m| m.playlist_settings) {
                                this.close_menu(cx);
                            } else {
                                this.open_playlist_actions(ev.position, cx);
                            }
                        } else {
                            this.close_menu(cx);
                        }
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                        this.playlist_previews.pointer = Some(ev.position);
                        this.close_menu(cx);
                        cx.stop_propagation();
                    }),
                )
                .when(menu.playlist_item.is_some(), |d| {
                    d.on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, _, cx| {
                        this.playlist_previews.pointer = Some(ev.position);
                        if this.scrub_playlist_panel_item(ev.position, cx) {
                            cx.stop_propagation();
                        }
                    }))
                })
                .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .when(menu.timeline_settings, |d| {
                    d.on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, window, cx| {
                        if this.handle_drag_move(ev, window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if this.drag.is_some() {
                                this.end_drag(window, cx);
                                cx.stop_propagation();
                            }
                        }),
                    )
                })
        };
        let bar = self.menubar_bounds.get();
        let mut layer = div().absolute().top_0().left_0().size_full().on_mouse_move(cx.listener(
            |this, ev: &gpui::MouseMoveEvent, _, cx| {
                this.playlist_previews.pointer = Some(ev.position);
                if this.menu.as_ref().and_then(|m| m.playlist_item).is_some()
                    && this.playlist_previews.hover.as_ref().is_some_and(|h| !h.bounds.contains(&ev.position))
                {
                    this.playlist_previews.hover = None;
                    this.refresh_playlist_hover(cx);
                    cx.notify();
                }
            },
        ));
        layer = if menu.menubar_index.is_some() && bar.size.height > px(0.) {
            layer
                .child(backdrop("menu-backdrop-top").top_0().h(bar.top()))
                .child(backdrop("menu-backdrop").top(bar.bottom()).bottom_0())
        } else {
            layer.child(backdrop("menu-backdrop").top_0().bottom_0())
        };
        if menu.playlist_switch.is_some() {
            layer = layer.child(self.playlist_switch_panel(menu, window, cx));
            return Some(deferred(layer).with_priority(10).into_any_element());
        }
        if menu.timeline_settings {
            layer = layer
                .on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, window, cx| {
                    if this.handle_drag_move(ev, window, cx) {
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        if this.drag.is_some() {
                            this.end_drag(window, cx);
                            cx.stop_propagation();
                        }
                    }),
                )
                .child(self.timeline_settings_panel(menu, window, cx));
            return Some(deferred(layer).with_priority(10).into_any_element());
        }
        if menu.playlist_settings || menu.collection_settings || menu.playlist_management.is_some() {
            layer = layer
                .on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, window, cx| {
                    let origin = this
                        .menu
                        .as_ref()
                        .and_then(|menu| menu.panel_anchor)
                        .and_then(|anchor| this.panel_menu_origin(anchor, window));
                    let width = this.menu.as_ref().map(|menu| this.panel_menu_width(menu, window));
                    if let Some(menu) = this.menu.as_mut()
                        && let Some((offset, height)) = menu.panel_drag
                    {
                        if ev.pressed_button == Some(MouseButton::Left) {
                            let viewport = window.viewport_size();
                            let width = width.unwrap_or(menu.min_width);
                            menu.pos = point(
                                (ev.position.x - offset.x).clamp(px(4.), (viewport.width - width - px(4.)).max(px(4.))),
                                (ev.position.y - offset.y)
                                    .clamp(px(4.), (viewport.height - height - px(4.)).max(px(4.))),
                            );
                            if let Some(origin) = origin {
                                menu.panel_offset = Some(point(menu.pos.x - origin.x, menu.pos.y - origin.y));
                            }
                        } else {
                            menu.panel_drag = None;
                        }
                        cx.notify();
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _cx| {
                        if let Some(menu) = this.menu.as_mut() {
                            menu.panel_drag = None;
                        }
                    }),
                );
        }
        if menu.playlist_context && menu.open_path.is_empty() {
            layer = layer.child(self.playlist_context_panel(menu, window, cx));
            return Some(deferred(layer).with_priority(10).into_any_element());
        }
        if menu.playlist_context {
            let mut items = menu.items.as_slice();
            let mut level = 0;
            for &index in &menu.open_path {
                let Some(MenuItem::Submenu { items: children, enabled: true, .. }) = items.get(index) else { break };
                items = children;
                level += 1;
            }
            let width = self.panel_menu_width(menu, window);
            let panel = self.menu_panel(
                items,
                level,
                &menu.open_path,
                theme,
                width,
                (max_h, menu.scroll(level)),
                &menu.anchors,
                cx,
            );
            layer = layer.child(anchored().position(menu_pos).snap_to_window_with_margin(px(4.)).child(panel));
            return Some(deferred(layer).with_priority(10).into_any_element());
        }
        layer = layer.child(anchored().position(menu_pos).snap_to_window_with_margin(px(4.)).child(self.menu_panel(
            &menu.items,
            0,
            &menu.open_path,
            theme,
            menu.min_width,
            (max_h, menu.scroll(0)),
            &menu.anchors,
            cx,
        )));
        // Open submenus, each anchored beside the row that opened it.
        let anchors = menu.anchors.borrow().clone();
        let mut items = &menu.items;
        for (level, &ix) in menu.open_path.iter().enumerate() {
            let Some(MenuItem::Submenu { items: sub, enabled: true, .. }) = items.get(ix) else { break };
            let Some(row) = anchors.get(level).copied().filter(|b| b.size.width > px(0.)) else { break };
            let (pos, corner) = if open_left {
                (point(row.left() - px(4.), row.top() - px(5.)), Corner::TopRight)
            } else {
                (point(row.right() + px(4.), row.top() - px(5.)), Corner::TopLeft)
            };
            layer = layer.child(anchored().position(pos).anchor(corner).snap_to_window_with_margin(px(4.)).child(
                self.menu_panel(
                    sub,
                    level + 1,
                    &menu.open_path,
                    theme,
                    px(200.),
                    (max_h, menu.scroll(level + 1)),
                    &menu.anchors,
                    cx,
                ),
            ));
            items = sub;
        }
        Some(deferred(layer).with_priority(10).into_any_element())
    }

    pub(super) fn open_collection_switch(&mut self, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let choices = match crate::playlist::session::Library::collection_choices(&crate::settings::config_dir()) {
            Ok(choices) => choices,
            Err(err) => {
                self.osd(format!("Could not list collections: {err}"), cx);
                return;
            }
        };
        let active = choices.iter().position(|(id, _)| Some(*id) == self.playlist_library.collection_id());
        let combo = super::search_combo::SearchCombo::new(
            choices
                .iter()
                .enumerate()
                .map(|(i, (_, name))| (i, name.clone()))
                .chain(std::iter::once((choices.len(), "New collection…".into()))),
            active,
        );
        self.open_menu(Vec::new(), pos, None, cx);
        if let Some(menu) = self.menu.as_mut() {
            menu.playlist_switch = Some(combo);
            menu.collection_choices = Some(choices.into_iter().map(|(id, _)| id).collect());
            menu.playlist_context = true;
        }
        let t = self.theme;
        let input = self.input("playlist_switch", "Filter…", window, cx);
        input.update(cx, |input, cx| {
            input.set_text("", cx);
            input.colors = (t.text, t.text_disabled, t.accent_soft, t.accent);
        });
        window.focus(&input.focus_handle(cx));
    }

    pub(super) fn open_recovery_switch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choices = match crate::playlist::session::Library::session_choices(&crate::settings::config_dir()) {
            Ok(choices) => choices,
            Err(err) => {
                self.osd(format!("Could not list sessions: {err}"), cx);
                return;
            }
        };
        if choices.is_empty() {
            self.osd("No sessions available for recovery", cx);
            return;
        }
        let combo = super::search_combo::SearchCombo::new(
            choices.iter().enumerate().map(|(i, (_, label))| (i, label.clone())),
            None,
        );
        let pos = self.playlist_bounds.get().origin;
        self.open_menu(Vec::new(), pos, None, cx);
        if let Some(menu) = self.menu.as_mut() {
            menu.playlist_switch = Some(combo);
            menu.collection_choices = Some(choices.into_iter().map(|(id, _)| id).collect());
            menu.recovery_choices = true;
            menu.playlist_context = true;
        }
        let t = self.theme;
        let input = self.input("playlist_switch", "Filter…", window, cx);
        input.update(cx, |input, cx| {
            input.set_text("", cx);
            input.colors = (t.text, t.text_disabled, t.accent_soft, t.accent);
        });
        window.focus(&input.focus_handle(cx));
    }

    pub(super) fn open_copy_items(&mut self, ids: Vec<u64>, window: &mut Window, cx: &mut Context<Self>) {
        let combo = super::search_combo::SearchCombo::new(
            self.playlist_library
                .slots
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != self.playlist_library.active)
                .map(|(i, slot)| (i, slot.name.clone())),
            None,
        );
        self.open_copy_combo(combo, None, CopyChoice::Items(ids), window, cx);
    }

    pub(super) fn open_move_items(&mut self, ids: Vec<u64>, window: &mut Window, cx: &mut Context<Self>) {
        let combo = super::search_combo::SearchCombo::new(
            self.playlist_library
                .slots
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != self.playlist_library.active)
                .map(|(i, slot)| (i, slot.name.clone())),
            None,
        );
        self.open_copy_combo(combo, None, CopyChoice::MoveItems(ids), window, cx);
    }

    pub(super) fn open_copy_playlist(&mut self, choice: CopyChoice, window: &mut Window, cx: &mut Context<Self>) {
        let choices = match crate::playlist::session::Library::collection_choices(&crate::settings::config_dir()) {
            Ok(choices) => choices
                .into_iter()
                .filter(|(id, _)| Some(*id) != self.playlist_library.collection_id())
                .collect::<Vec<_>>(),
            Err(err) => {
                self.osd(format!("Could not list collections: {err}"), cx);
                return;
            }
        };
        if choices.is_empty() {
            self.osd("No other collections available", cx);
            return;
        }
        let combo = super::search_combo::SearchCombo::new(
            choices.iter().enumerate().map(|(i, (_, name))| (i, name.clone())),
            None,
        );
        self.open_copy_combo(combo, Some(choices.into_iter().map(|(id, _)| id).collect()), choice, window, cx);
    }

    /// Reuse the fuzzy transfer picker, but keep it inside the Recycle Bin
    /// interaction: outside clicks must not act on the live media playlist.
    pub(super) fn open_trash_collection_picker(
        &mut self,
        deletion: uuid::Uuid,
        selected: Option<Vec<PlaylistItemId>>,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog != Some(super::dialogs::Dialog::RecycleBin)
            || !self.playlist_library.writable
            || self.playlist_library.collection_id().is_none()
        {
            return;
        }
        self.trash_destination = None;
        self.trash_purge_confirmation = None;
        self.trash_message = None;
        let choices = match crate::playlist::session::Library::collection_choices(&crate::settings::config_dir()) {
            Ok(choices) => choices
                .into_iter()
                .filter(|(id, _)| Some(*id) != self.playlist_library.collection_id())
                .collect::<Vec<_>>(),
            Err(err) => {
                self.trash_message = Some(format!("Could not list destination collections: {err}"));
                cx.notify();
                return;
            }
        };
        if choices.is_empty() {
            self.trash_message = Some("No other collections are available for restoration.".into());
            cx.notify();
            return;
        }
        let combo = super::search_combo::SearchCombo::new(
            choices.iter().enumerate().map(|(i, (_, name))| (i, name.clone())),
            None,
        );
        let ids = choices.iter().map(|(id, _)| *id).collect();
        self.open_copy_combo(
            combo,
            Some(ids),
            CopyChoice::RestoreCollection { deletion, selected, choices },
            window,
            cx,
        );
        if let Some(menu) = self.menu.as_mut() {
            menu.pos = pos;
            menu.playlist_context = false;
        }
    }

    pub(super) fn open_trash_batch_collection_picker(
        &mut self,
        batch: TrashBatch,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog != Some(super::dialogs::Dialog::RecycleBin)
            || !self.playlist_library.writable
            || self.playlist_library.collection_id().is_none()
            || batch.is_empty()
        {
            return;
        }
        if batch.len() == 1 {
            // Preserve the established name-conflict prompt for a single
            // deleted playlist, and the direct restore path for single groups.
            let (deletion, selected) = batch.into_iter().next().unwrap();
            let selected = match selected {
                TrashSelection::Playlist => None,
                TrashSelection::Items(ids) => Some(ids),
            };
            self.open_trash_collection_picker(deletion, selected, pos, window, cx);
            return;
        }
        if !batch.iter().all(|(_, selection)| matches!(selection, TrashSelection::Items(_)))
            && !batch.iter().all(|(_, selection)| matches!(selection, TrashSelection::Playlist))
        {
            self.trash_message =
                Some("Select either media items or deleted playlists for a common destination.".into());
            cx.notify();
            return;
        }
        self.trash_destination = None;
        self.trash_purge_confirmation = None;
        self.trash_message = None;
        let choices = match crate::playlist::session::Library::collection_choices(&crate::settings::config_dir()) {
            Ok(choices) => choices
                .into_iter()
                .filter(|(id, _)| Some(*id) != self.playlist_library.collection_id())
                .collect::<Vec<_>>(),
            Err(err) => {
                self.trash_message = Some(format!("Could not list destination collections: {err}"));
                cx.notify();
                return;
            }
        };
        if choices.is_empty() {
            self.trash_message = Some("No other collections are available for restoration.".into());
            cx.notify();
            return;
        }
        let combo = super::search_combo::SearchCombo::new(
            choices.iter().enumerate().map(|(i, (_, name))| (i, name.clone())),
            None,
        );
        let ids = choices.iter().map(|(id, _)| *id).collect();
        self.open_copy_combo(combo, Some(ids), CopyChoice::RestoreBatchCollection { batch, choices }, window, cx);
        if let Some(menu) = self.menu.as_mut() {
            menu.pos = pos;
            menu.playlist_context = false;
        }
    }

    pub(super) fn open_trash_batch_playlist_picker(
        &mut self,
        batch: TrashBatch,
        collection: Option<(CollectionId, String)>,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog != Some(super::dialogs::Dialog::RecycleBin)
            || !self.playlist_library.writable
            || batch.is_empty()
            || !batch.iter().all(|(_, selection)| matches!(selection, TrashSelection::Items(_)))
        {
            return;
        }
        self.trash_destination = None;
        self.trash_purge_confirmation = None;
        self.trash_message = None;
        let choices = if let Some((id, name)) = &collection {
            match crate::playlist::session::Library::inbox_playlist_choices(&crate::settings::config_dir(), *id) {
                Ok(choices) => choices,
                Err(err) => {
                    self.trash_message = Some(format!("Could not list playlists in \"{name}\": {err}"));
                    cx.notify();
                    return;
                }
            }
        } else {
            // Exclude the original destination only when all selected groups
            // share it. A common destination may otherwise be one of the
            // original playlists of a subset of the selected items.
            let original =
                self.trash_records.iter().find(|record| record.id == batch[0].0).map(|record| record.playlist().id);
            let common_original = original.filter(|id| {
                batch.iter().all(|(deletion, _)| {
                    self.trash_records.iter().any(|record| record.id == *deletion && record.playlist().id == *id)
                })
            });
            self.playlist_library
                .playlist_summary_headers(false)
                .into_iter()
                .filter(|playlist| Some(playlist.id) != common_original)
                .map(|playlist| (playlist.id, playlist.name))
                .collect()
        };
        if choices.is_empty() {
            self.trash_message = Some("No other destination playlists are available for restoration.".into());
            cx.notify();
            return;
        }
        let combo = super::search_combo::SearchCombo::new(
            choices.iter().enumerate().map(|(i, (_, name))| (i, name.clone())),
            None,
        );
        self.open_copy_combo(
            combo,
            None,
            CopyChoice::RestoreBatchItemsTarget { batch, collection, choices },
            window,
            cx,
        );
        if let Some(menu) = self.menu.as_mut() {
            menu.pos = pos;
            menu.playlist_context = false;
        }
    }

    fn choose_trash_collection(
        &mut self,
        deletion: uuid::Uuid,
        selected: Option<Vec<PlaylistItemId>>,
        collection: CollectionId,
        collection_name: String,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::playlist::collections::trash::TrashContent;
        if self.dialog != Some(super::dialogs::Dialog::RecycleBin) {
            return;
        }
        let Some(record) = self.trash_records.iter().find(|record| record.id == deletion) else {
            self.trash_message = Some("This deletion is no longer available.".into());
            cx.notify();
            return;
        };
        let whole = matches!(&record.content, TrashContent::Playlist { .. });
        let original = record.playlist().name.clone();
        let choices =
            match crate::playlist::session::Library::inbox_playlist_choices(&crate::settings::config_dir(), collection)
            {
                Ok(choices) => choices,
                Err(err) => {
                    self.trash_message = Some(format!("Could not list playlists in \"{collection_name}\": {err}"));
                    cx.notify();
                    return;
                }
            };
        if whole {
            let available = |name: &str| !choices.iter().any(|(_, existing)| existing.eq_ignore_ascii_case(name));
            let confirm_name = !available(&original);
            let suggested = if !confirm_name {
                original
            } else {
                (2..).map(|i| format!("{original} {i}")).find(|name| available(name)).unwrap()
            };
            self.set_trash_destination(
                super::player::TrashRestoreDestination {
                    deletion,
                    selected: None,
                    collection,
                    collection_name,
                    playlist: None,
                },
                Some(suggested),
                confirm_name,
                window,
                cx,
            );
        } else {
            if choices.is_empty() {
                self.trash_message = Some(format!("Collection \"{collection_name}\" has no destination playlists."));
                cx.notify();
                return;
            }
            let combo = super::search_combo::SearchCombo::new(
                choices.iter().enumerate().map(|(i, (_, name))| (i, name.clone())),
                None,
            );
            self.open_copy_combo(
                combo,
                None,
                CopyChoice::RestoreItemsTarget { deletion, selected, collection, collection_name, choices },
                window,
                cx,
            );
            if let Some(menu) = self.menu.as_mut() {
                menu.pos = pos;
                menu.playlist_context = false;
            }
        }
    }

    fn open_copy_combo(
        &mut self,
        combo: super::search_combo::SearchCombo,
        collections: Option<Vec<crate::playlist::collections::CollectionId>>,
        choice: CopyChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The playlist panel may be hidden or replaced by the collection panel.
        // Anchor transfer pickers at the invoking pointer, not stale playlist bounds.
        self.open_menu(Vec::new(), window.mouse_position(), None, cx);
        if let Some(menu) = self.menu.as_mut() {
            menu.playlist_switch = Some(combo);
            menu.collection_choices = collections;
            menu.copy_choice = Some(choice);
            menu.playlist_context = true;
        }
        let t = self.theme;
        let input = self.input("playlist_switch", "Filter…", window, cx);
        input.update(cx, |input, cx| {
            input.set_text("", cx);
            input.colors = (t.text, t.text_disabled, t.accent_soft, t.accent);
        });
        window.focus(&input.focus_handle(cx));
    }

    fn select_combo(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let recovering = self.menu.as_ref().is_some_and(|menu| menu.recovery_choices);
        let collection = self
            .menu
            .as_ref()
            .and_then(|menu| menu.collection_choices.as_ref())
            .map(|choices| choices.get(index).copied());
        let pos = self.menu.as_ref().map(|menu| menu.pos).unwrap_or_else(|| window.mouse_position());
        let copy = self.menu.as_mut().and_then(|menu| menu.copy_choice.take());
        self.close_menu(cx);
        if self.dialog == Some(super::dialogs::Dialog::RecycleBin) {
            window.focus(&self.focus);
        } else if self.collection_panel.open && self.playlist_region_shown() && copy.is_none() && collection.is_some() {
            window.focus(&self.collection_panel.focus);
        } else {
            window.focus(&self.playlist_focus);
        }
        if let Some(copy) = copy {
            match copy {
                CopyChoice::RestoreCollection { deletion, selected, choices } => {
                    if let Some((collection, name)) = choices.get(index) {
                        self.choose_trash_collection(deletion, selected, *collection, name.clone(), pos, window, cx);
                    }
                }
                CopyChoice::RestoreItemsTarget { deletion, selected, collection, collection_name, choices } => {
                    if let Some(playlist) = choices.get(index) {
                        self.set_trash_destination(
                            super::player::TrashRestoreDestination {
                                deletion,
                                selected,
                                collection,
                                collection_name,
                                playlist: Some(playlist.clone()),
                            },
                            None,
                            false,
                            window,
                            cx,
                        );
                    }
                }
                CopyChoice::RestoreBatchCollection { batch, choices } => {
                    if let Some((id, name)) = choices.get(index) {
                        if batch.iter().all(|(_, selection)| matches!(selection, TrashSelection::Playlist)) {
                            self.restore_trash_batch(
                                batch,
                                TrashBatchTarget::Collection { id: *id, name: name.clone() },
                                cx,
                            );
                        } else {
                            self.open_trash_batch_playlist_picker(batch, Some((*id, name.clone())), pos, window, cx);
                        }
                    }
                }
                CopyChoice::RestoreBatchItemsTarget { batch, collection, choices } => {
                    if let Some((playlist, playlist_name)) = choices.get(index) {
                        let target = match collection {
                            Some((collection, collection_name)) => TrashBatchTarget::CollectionPlaylist {
                                collection,
                                collection_name,
                                playlist: *playlist,
                                playlist_name: playlist_name.clone(),
                            },
                            None => TrashBatchTarget::Playlist(*playlist),
                        };
                        self.restore_trash_batch(batch, target, cx);
                    }
                }
                CopyChoice::Items(ids) => self.copy_playlist_items_to(index, &ids, cx),
                CopyChoice::MoveItems(ids) => self.move_playlist_items_to(index, &ids, window, cx),
                CopyChoice::InactivePlaylistTransfer(source_collection, source, moving, queued) => {
                    if let Some(Some(destination)) = collection {
                        self.transfer_inactive_playlist(source_collection, source, destination, moving, queued, cx);
                    }
                }
                CopyChoice::MovePlaylist => {
                    if let Some(Some(id)) = collection {
                        self.move_playlist_to_collection(id, window, cx);
                    }
                }
                CopyChoice::QueuePlaylist => {
                    if let Some(Some(id)) = collection {
                        self.queue_playlist_to_collection(id, cx);
                    }
                }
                CopyChoice::QueueMoveItems(ids) => {
                    if let Some(Some(id)) = collection {
                        match crate::playlist::session::Library::inbox_playlist_choices(
                            &crate::settings::config_dir(),
                            id,
                        ) {
                            Ok(choices) => {
                                let combo = super::search_combo::SearchCombo::new(
                                    choices.iter().enumerate().map(|(i, (_, name))| (i, name.clone())),
                                    None,
                                );
                                self.open_copy_combo(
                                    combo,
                                    None,
                                    CopyChoice::QueueMoveItemsTarget(
                                        ids,
                                        id,
                                        choices.into_iter().map(|(id, _)| id).collect(),
                                    ),
                                    window,
                                    cx,
                                );
                            }
                            Err(err) => self.osd(format!("Could not list destination playlists: {err}"), cx),
                        }
                    }
                }
                CopyChoice::QueueMoveItemsTarget(ids, collection, targets) => {
                    if let Some(&target) = targets.get(index) {
                        self.queue_move_items_to_collection(collection, target, &ids, cx);
                    }
                }
                CopyChoice::QueueItems(ids) => {
                    if let Some(Some(id)) = collection {
                        match crate::playlist::session::Library::inbox_playlist_choices(
                            &crate::settings::config_dir(),
                            id,
                        ) {
                            Ok(choices) => {
                                let combo = super::search_combo::SearchCombo::new(
                                    choices.iter().enumerate().map(|(i, (_, name))| (i, name.clone())),
                                    None,
                                );
                                self.open_copy_combo(
                                    combo,
                                    None,
                                    CopyChoice::QueueItemsTarget(
                                        ids,
                                        id,
                                        choices.into_iter().map(|(id, _)| id).collect(),
                                    ),
                                    window,
                                    cx,
                                );
                            }
                            Err(err) => self.osd(format!("Could not list destination playlists: {err}"), cx),
                        }
                    }
                }
                CopyChoice::QueueItemsTarget(ids, collection, targets) => {
                    if let Some(&target) = targets.get(index) {
                        self.queue_items_to_collection(collection, target, &ids, cx);
                    }
                }
                CopyChoice::Playlist => {
                    if let Some(Some(id)) = collection {
                        self.copy_playlist_to_collection(id, cx);
                    }
                }
            }
            return;
        }
        match collection {
            Some(Some(id)) if recovering => self.switch_temporary_workspace(Some(id), window, cx),
            Some(Some(id)) => self.switch_collection_workspace(id, window, cx),
            Some(None) => self.show_dialog(super::dialogs::Dialog::NewCollection, window, cx),
            None => self.switch_playlist_workspace(index, window, cx),
        }
    }

    pub(super) fn combo_page_step(&self) -> isize {
        self.menu
            .as_ref()
            .map_or(1, |menu| (f32::from(menu.scroll(0).bounds().size.height) / 42.).floor().max(1.) as isize)
    }

    pub(super) fn combo_move(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.as_mut() else { return };
        let scroll = menu.scroll(0);
        if let Some(combo) = menu.playlist_switch.as_mut() {
            combo.move_by(delta, &scroll);
        }
        cx.notify();
    }

    pub(super) fn combo_submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) =
            self.menu.as_ref().and_then(|menu| menu.playlist_switch.as_ref()).and_then(|combo| combo.selected_id())
        {
            self.select_combo(index, window, cx);
        }
    }

    fn playlist_switch_panel(&self, menu: &OpenMenu, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(combo) = menu.playlist_switch.as_ref() else { return div().into_any_element() };
        combo.render(
            menu.pos,
            self.theme,
            menu.scroll(0),
            self.inputs.get("playlist_switch").cloned(),
            if menu.collection_choices.is_some() { Icon::OpenFolder } else { Icon::Playlist },
            |this, id, w, cx| this.select_combo(id, w, cx),
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn menu_panel(
        &self,
        items: &[MenuItem],
        level: usize,
        open_path: &[usize],
        theme: Theme,
        min_width: Pixels,
        (max_h, scroll): (Pixels, ScrollHandle),
        anchors: &Rc<RefCell<Vec<Bounds<Pixels>>>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let roomy = self.menu.as_ref().is_some_and(|menu| menu.playlist_context);
        let row_height = if roomy { 40. } else { ITEM_H };
        let has_checks = items.iter().any(|i| {
            matches!(i, MenuItem::Action { checked: Some(_), .. })
                || matches!(i, MenuItem::Action { icon: Some(_), .. })
                || matches!(i, MenuItem::Submenu { icon: Some(_), .. })
        });
        let frame = div()
            .relative()
            .flex()
            .flex_col()
            .min_w(min_width)
            .when(roomy, |d| d.w(min_width))
            .max_h(max_h)
            .bg(theme.popup)
            .border_1()
            .border_color(theme.border)
            .rounded(px(8.))
            .shadow_lg()
            .text_size(px(13.))
            .text_color(theme.text)
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(roomy, |d| d.on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation()));
        let mut panel = div()
            .id(SharedString::from(format!("menu-panel-{level}")))
            .flex()
            .flex_col()
            .flex_shrink()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .py_1();
        let chapter_state = items
            .iter()
            .any(|item| matches!(item, MenuItem::Action { chapter_thumbnail: Some(_), .. }))
            .then(|| self.player.state());
        if let Some(st) = &chapter_state {
            self.thumbnails.prepare_chapters(st, &self.settings);
        }
        for (i, item) in items.iter().enumerate() {
            let open_here = open_path.get(level) == Some(&i);
            let path_prefix: Vec<usize> = open_path.iter().take(level).copied().collect();
            let el: AnyElement = match item {
                MenuItem::Separator => div().flex_none().h(px(1.)).my_1().mx_2().bg(theme.border).into_any_element(),
                MenuItem::Header(t) => div()
                    .flex_none()
                    .px_3()
                    .pt_1()
                    .pb(px(2.))
                    .text_size(px(11.))
                    .text_color(theme.text_dim)
                    .child(t.clone())
                    .into_any_element(),
                MenuItem::Action { label, shortcut, checked, radio, enabled, icon: ic, run, chapter_thumbnail } => {
                    let chapter = chapter_thumbnail.as_ref().and_then(|(source, stream, start, end)| {
                        let st = chapter_state.as_ref()?;
                        (st.source.as_ref() == Some(source) && st.selected.video == Some(*stream))
                            .then_some((st, *start, *end))
                    });
                    let has_thumbnail = chapter.is_some_and(|(st, start, end)| {
                        self.thumbnails.chapter_has_sample(st, &self.settings, start, end)
                    });
                    let thumbnail = chapter
                        .and_then(|(st, start, end)| self.thumbnails.chapter_preview(st, &self.settings, start, end));
                    let run = run.clone();
                    let enabled = *enabled;
                    let color = if enabled { theme.text } else { theme.text_disabled };
                    let lead: AnyElement = match (checked, ic) {
                        (Some(true), _) if *radio => div()
                            .size(px(14.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(div().size(px(7.)).rounded_full().bg(theme.accent))
                            .into_any_element(),
                        (Some(true), _) => icon(Icon::Check, px(14.), theme.accent).into_any_element(),
                        (_, Some(ic)) => icon(*ic, px(14.), color).into_any_element(),
                        _ => div().size(px(14.)).into_any_element(),
                    };
                    let pp = path_prefix.clone();
                    div()
                        .id(SharedString::from(format!("mi-{level}-{i}")))
                        .h(px(if has_thumbnail { 56.0 } else { row_height }))
                        .flex_none()
                        .mx_1()
                        .px_2()
                        .gap_2()
                        .flex()
                        .items_center()
                        .rounded(px(5.))
                        .text_color(color)
                        .when(enabled, |d| d.hover(|s| s.bg(theme.accent).text_color(theme.on_accent)))
                        // Every lead (radio dot, check, icon or blank) takes the same
                        // fixed slot, so the labels line up.
                        .when(has_checks, |d| {
                            d.child(div().size(px(14.)).flex_none().flex().items_center().justify_center().child(lead))
                        })
                        .when(has_thumbnail, |d| {
                            d.child(thumbnail.map_or_else(
                                || div().w(px(88.)).h(px(50.)).flex_none().into_any_element(),
                                |preview| preview.element(88., 50.),
                            ))
                        })
                        .child(div().flex_1().truncate().child(label.clone()))
                        .when_some(shortcut.clone(), |d, sc| d.child(div().text_size(px(11.)).opacity(0.65).child(sc)))
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered
                                && !roomy
                                && !scrollbar_dragging()
                                && let Some(m) = this.menu.as_mut()
                                && m.open_path.len() > pp.len()
                            {
                                m.open_path.truncate(pp.len());
                                cx.notify();
                            }
                        }))
                        .when(enabled, |d| {
                            d.on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
                                this.playlist_previews.pointer = Some(ev.position());
                                this.close_menu(cx);
                                run(this, window, cx);
                                this.note_activity(cx);
                                cx.notify();
                            }))
                        })
                        .into_any_element()
                }
                MenuItem::Submenu { label, icon: ic, enabled, .. } => {
                    let enabled = *enabled;
                    let color = if enabled { theme.text } else { theme.text_disabled };
                    let mut pp = path_prefix.clone();
                    pp.push(i);
                    let pp2 = pp.clone();
                    let mut row = div()
                        .id(SharedString::from(format!("ms-{level}-{i}")))
                        .relative()
                        .h(px(row_height))
                        .flex_none()
                        .mx_1()
                        .px_2()
                        .gap_2()
                        .flex()
                        .items_center()
                        .rounded(px(5.))
                        .text_color(color)
                        .when(open_here, |d| d.bg(theme.hover))
                        .when(enabled, |d| d.hover(|s| s.bg(theme.hover)))
                        .when(has_checks, |d| {
                            d.child(match ic {
                                Some(ic) => icon(*ic, px(14.), color).into_any_element(),
                                None => div().size(px(14.)).into_any_element(),
                            })
                        })
                        .child(div().flex_1().truncate().child(label.clone()))
                        .child(icon(Icon::ChevronRight, px(12.), theme.text_dim));
                    if enabled {
                        row = row
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                if *hovered
                                    && !roomy
                                    && !scrollbar_dragging()
                                    && let Some(m) = this.menu.as_mut()
                                    && m.open_path != pp
                                {
                                    m.open_path = pp.clone();
                                    cx.notify();
                                }
                            }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(m) = this.menu.as_mut() {
                                    m.open_path = pp2.clone();
                                    cx.notify();
                                }
                            }));
                    }
                    if open_here && enabled && !roomy {
                        // Record where this row is so the submenu can be placed next to it.
                        let anchors = anchors.clone();
                        row = row.child(
                            canvas(
                                move |b, window, _| {
                                    let mut a = anchors.borrow_mut();
                                    if a.len() <= level {
                                        a.resize(level + 1, Bounds::default());
                                    }
                                    if a[level] != b {
                                        a[level] = b;
                                        window.request_animation_frame();
                                    }
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                        );
                    }
                    row.into_any_element()
                }
            };
            panel = panel.child(el);
        }
        // Fractional display scaling can leave a tiny apparent overflow even
        // when the menu content fits. Keep the normal tolerance in other UI.
        frame
            .when(roomy, |d| {
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_2()
                        .py_1()
                        .border_b_1()
                        .border_color(theme.border)
                        .when(level > 0, |d| {
                            d.child(
                                div()
                                    .id("playlist-menu-back")
                                    .cursor_pointer()
                                    .p_2()
                                    .hover(|s| s.bg(theme.hover))
                                    .child("‹ Back")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(menu) = this.menu.as_mut() {
                                            menu.open_path.pop();
                                        }
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            div()
                                .id("playlist-menu-close")
                                .cursor_pointer()
                                .p_2()
                                .hover(|s| s.bg(theme.hover))
                                .child(icon(Icon::WindowClose, px(16.), theme.text))
                                .on_click(cx.listener(|this, _, _, cx| this.close_menu(cx))),
                        ),
                )
            })
            .child(panel)
            .child(scrollbar_with_tolerance(format!("menu-bar-{level}"), &scroll, theme, px(3.)))
            .into_any_element()
    }
}

pub fn below(bounds: gpui::Bounds<Pixels>) -> Point<Pixels> {
    point(bounds.left(), bounds.bottom() + px(2.))
}
