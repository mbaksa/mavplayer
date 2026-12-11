use super::dialogs::Dialog;
use super::player::PlayerView;
use super::playlist_thumbnails::RepresentativeRow;
use crate::engine::{MediaSource, Status};
use crate::playlist::PlaylistItem;
use crate::web_remote::{
    Command, Item, PAGE_SIZE, Remote, Reply, State, encode_thumbnail, generate_pairing_key, pairing_key, pairing_url,
};
use futures::{FutureExt, StreamExt};
use gpui::{AnyElement, ClipboardItem, Context, Focusable, RenderImage, Task, Window, div, img, prelude::*, px};
use hyper::body::Bytes;
use qrcode::{Color, QrCode};
use std::sync::Arc;

pub(super) struct WebRemote {
    primary: bool,
    session: Option<Session>,
    error: Option<String>,
    autostart_draft: bool,
}

impl WebRemote {
    pub(super) fn new(primary: bool) -> Self {
        Self { primary, session: None, error: None, autostart_draft: false }
    }
}

struct Session {
    remote: Remote,
    address: usize,
    qr: Arc<RenderImage>,
    thumbnail: Option<(u64, Thumbnail)>,
    _task: Task<()>,
}

enum Thumbnail {
    ReadingCache(Task<Option<Bytes>>),
    WaitingForFrame,
    Encoding(Task<Option<Bytes>>),
    Ready(Option<Bytes>),
}

impl PlayerView {
    pub(super) fn autostart_web_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.web_remote.primary && self.settings.web_remote_autostart {
            self.start_web_remote(window, cx);
        }
    }

    fn start_web_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (port, url, key) = if self.web_remote.primary {
            let url = match pairing_url(&self.settings.web_remote_url) {
                Ok(url) => url,
                Err(error) => {
                    self.web_remote.error = Some(error.into());
                    cx.notify();
                    return;
                }
            };
            (self.settings.web_remote_port, url, self.settings.web_remote_key.as_str())
        } else {
            (0, None, "")
        };
        match Remote::start(port, url, key) {
            Ok((remote, mut requests)) => {
                let qr = pairing_code(&remote.link(0));
                let task = cx.spawn_in(window, async move |this, cx| {
                    while let Some(request) = requests.next().await {
                        if request.reply.is_closed() {
                            continue;
                        }
                        if this
                            .update_in(cx, |view, window, cx| {
                                let _ = request.reply.send(view.handle_web_remote(request.command, window, cx));
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                self.web_remote.session = Some(Session { remote, address: 0, qr, thumbnail: None, _task: task });
                self.web_remote.error = None;
            }
            Err(err) => {
                self.web_remote.error = Some(if port != 0 && err.kind() == std::io::ErrorKind::AddrInUse {
                    format!("Port {port} is already in use. Choose another port in Web Remote Settings.")
                } else {
                    format!("Could not start the web remote. {err}")
                });
            }
        }
        cx.notify();
    }

    pub(super) fn web_remote_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let mut body = div().p_4().flex().flex_col().items_center().gap_3().text_center();
        if let Some(session) = self.web_remote.session.as_ref() {
            body = body
                .child(if session.remote.has_custom_url && session.address == 0 {
                    "Scan to open the remote at your configured URL."
                } else if session.remote.loopback_only {
                    "No local IPv4 network detected. The link opens on this computer."
                } else {
                    "Scan with your phone on the same local network."
                })
                .child(img(session.qr.clone()).size(px(224.)))
                .child(div().text_color(t.text_dim).child(session.remote.addresses[session.address].clone()));
            if session.remote.addresses.len() > 1 {
                body = body.child(self.text_button(
                    "remote-address",
                    "Show another network address",
                    false,
                    |this, _, _, cx| {
                        if let Some(session) = this.web_remote.session.as_mut() {
                            session.address = (session.address + 1) % session.remote.addresses.len();
                            session.qr = pairing_code(&session.remote.link(session.address));
                            cx.notify();
                        }
                    },
                    cx,
                ));
            }
            body = body.child(
                div()
                    .flex()
                    .gap_2()
                    .child(self.text_button(
                        "remote-copy",
                        "Copy pairing link",
                        true,
                        |this, _, _, cx| {
                            if let Some(session) = this.web_remote.session.as_ref() {
                                cx.write_to_clipboard(ClipboardItem::new_string(session.remote.link(session.address)));
                                this.osd("Pairing link copied", cx);
                            }
                        },
                        cx,
                    ))
                    .child(self.text_button(
                        "remote-stop",
                        "Stop remote",
                        false,
                        |this, _, _, cx| {
                            this.web_remote.session = None;
                            this.web_remote.error = None;
                            cx.notify();
                        },
                        cx,
                    )),
            );
        } else {
            body = body
                .child("Use a phone or another computer on your local network to control this player.")
                .child("Start the remote on a network you trust.")
                .child(self.text_button(
                    "remote-start",
                    "Start remote",
                    true,
                    |this, _, window, cx| this.start_web_remote(window, cx),
                    cx,
                ));
            if let Some(error) = &self.web_remote.error {
                body = body.child(error.clone());
            }
        }
        if self.web_remote.primary {
            body = body.child(self.text_button(
                "remote-settings",
                "Settings…",
                false,
                |this, _, w, cx| this.show_dialog(Dialog::WebRemoteSettings, w, cx),
                cx,
            ));
        }
        body.into_any_element()
    }

    pub(super) fn prepare_web_remote_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.web_remote.error = None;
        self.web_remote.autostart_draft = self.settings.web_remote_autostart;
        let port = self.input("web_remote_port", "8765", window, cx);
        port.update(cx, |input, cx| input.set_text(self.settings.web_remote_port.to_string(), cx));
        let url = self.input("web_remote_url", "https://remote.example.com/", window, cx);
        url.update(cx, |input, cx| input.set_text(self.settings.web_remote_url.clone(), cx));
        let key = self.input("web_remote_key", "New random key each time", window, cx);
        key.update(cx, |input, cx| input.set_text(self.settings.web_remote_key.clone(), cx));
        window.focus(&port.focus_handle(cx));
    }

    pub(super) fn web_remote_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let autostart = self.web_remote.autostart_draft;
        let mut body = div()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .child("Start remote")
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(self.text_button("remote-manual", "Manually", !autostart, |this, _, _, cx| {
                        this.web_remote.autostart_draft = false;
                        cx.notify();
                    }, cx))
                    .child(self.text_button("remote-autostart", "On launch", autostart, |this, _, _, cx| {
                        this.web_remote.autostart_draft = true;
                        cx.notify();
                    }, cx)),
            )
            .child(div().mt_2().child("Fixed port"))
            .child(self.input_box("web_remote_port"))
            .child(div().mt_2().child("Pairing URL"))
            .child(self.input_box("web_remote_url"))
            .child(div().text_size(px(13.)).text_color(self.theme.text_dim).child(
                "Leave the URL empty to pair over the local IP address. Other instances use their local IP address and an available port.",
            ))
            .child(div().mt_2().child("Pairing key"))
            .child(self.input_box("web_remote_key"))
            .child(div().flex().justify_end().child(self.text_button(
                "remote-generate-key",
                "Generate key",
                false,
                |this, _, _, cx| {
                    this.inputs["web_remote_key"].update(cx, |input, cx| input.set_text(generate_pairing_key(), cx));
                },
                cx,
            )))
            .child(div().text_size(px(13.)).text_color(self.theme.text_dim).child(
                "Save a key to reuse the same pairing link. Leave it empty for a new key each time.",
            ));
        if self.web_remote.session.is_some() {
            body = body.child(
                div()
                    .text_size(px(13.))
                    .text_color(self.theme.text_dim)
                    .child("Changes apply the next time you start the remote."),
            );
        }
        if let Some(error) = &self.web_remote.error {
            body = body.child(error.clone());
        }
        body.child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(self.text_button(
                    "remote-settings-back",
                    "Cancel",
                    false,
                    |this, _, w, cx| {
                        this.web_remote.error = None;
                        this.show_dialog(Dialog::WebRemote, w, cx);
                    },
                    cx,
                ))
                .child(self.text_button(
                    "remote-settings-save",
                    "Save",
                    true,
                    |this, _, w, cx| this.save_web_remote_settings(w, cx),
                    cx,
                )),
        )
        .into_any_element()
    }

    pub(super) fn save_web_remote_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let port = self.inputs["web_remote_port"].read(cx).text();
        let Ok(port) = port.trim().parse::<std::num::NonZeroU16>() else {
            self.web_remote.error = Some("Enter a port between 1 and 65535.".into());
            cx.notify();
            return;
        };
        let url = self.inputs["web_remote_url"].read(cx).text();
        let key = self.inputs["web_remote_key"].read(cx).text();
        let key = match pairing_key(&key) {
            Ok(key) => key.unwrap_or_default().to_owned(),
            Err(error) => {
                self.web_remote.error = Some(error.into());
                cx.notify();
                return;
            }
        };
        match pairing_url(&url) {
            Ok(url) => {
                self.settings.web_remote_port = port.get();
                self.settings.web_remote_url = url.map(|url| url.to_string()).unwrap_or_default();
                self.settings.web_remote_key = key;
                self.settings.web_remote_autostart = self.web_remote.autostart_draft;
                self.settings.save();
                self.web_remote.error = None;
                self.show_dialog(Dialog::WebRemote, window, cx);
            }
            Err(error) => {
                self.web_remote.error = Some(error.into());
                cx.notify();
            }
        }
    }

    fn handle_web_remote(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) -> Reply {
        match command {
            Command::State(page) => {
                let thumbnail = self.refresh_remote_thumbnail(cx);
                return Reply::State(self.web_remote_state(page, thumbnail, window.is_fullscreen()));
            }
            Command::Pair => {
                if self.dialog == Some(Dialog::WebRemote) {
                    self.close_dialog(window, cx);
                }
            }
            Command::Fullscreen => window.toggle_fullscreen(),
            Command::Thumbnail(id) => {
                return match self.web_remote.session.as_ref().and_then(|session| session.thumbnail.as_ref()) {
                    Some((session_id, Thumbnail::Ready(Some(jpeg))))
                        if id == *session_id && self.remote_thumbnail_session() == Some(id) =>
                    {
                        Reply::Thumbnail(jpeg.clone())
                    }
                    _ => Reply::Unavailable,
                };
            }
            Command::Toggle => self.on_media_event(super::media_keys::Event::Toggle, window, cx),
            Command::Previous => {
                if let Some(index) = self.playlist.prev_index() {
                    self.play_index(index, window, cx);
                }
            }
            Command::Next => self.next_item(window, cx),
            Command::Skip(seconds) if self.web_remote_seekable() => self.seek_relative(f64::from(seconds), false, cx),
            Command::Seek(id, fraction)
                if self.web_remote_seekable() && self.web_remote_current().is_some_and(|item| item.id == id) =>
            {
                self.seek_fraction(fraction, cx);
            }
            Command::Play(id) => {
                let Some(index) = self.playlist.items.iter().position(|item| item.id == id) else {
                    return Reply::Unavailable;
                };
                self.play_index(index, window, cx);
            }
            Command::Volume(step) => self.step_volume(f64::from(step), cx),
            _ => return Reply::Unavailable,
        }
        Reply::Applied
    }

    fn web_remote_current(&self) -> Option<&PlaylistItem> {
        self.playlist.current.and_then(|index| self.playlist.items.get(index))
    }

    fn web_remote_seekable(&self) -> bool {
        self.player.is_active()
            && self.player.duration().is_finite()
            && self.player.duration() > 0.0
            && self.web_remote_current().is_some_and(|item| {
                self.player.with_state(|state| {
                    state.source.as_ref() == Some(&item.source)
                        && state.media.as_ref().is_some_and(|media| media.seekable && !media.is_live)
                })
            })
    }

    fn remote_thumbnail_session(&self) -> Option<u64> {
        let session = self.player.session_id();
        let item = self.web_remote_current()?;
        (session != 0
            && self.player.with_state(|state| {
                state.source.as_ref() == Some(&item.source)
                    && state.media.is_some()
                    && !matches!(state.status, Status::Error(_))
            }))
        .then_some(session)
    }

    fn refresh_remote_thumbnail(&mut self, cx: &Context<Self>) -> Option<String> {
        let Some(id) = self.remote_thumbnail_session() else {
            self.web_remote.session.as_mut()?.thumbnail = None;
            return None;
        };
        let cached_id = self.web_remote.session.as_ref()?.thumbnail.as_ref().map(|(session, _)| *session);
        if cached_id != Some(id) {
            let thumbnail = if let Some(row) =
                self.web_remote_current().and_then(|item| RepresentativeRow::new(item, &self.settings))
            {
                let playlist = self.playlist_library.active_playlist_id();
                let previews = self.playlist_previews.pack.clone();
                Thumbnail::ReadingCache(
                    cx.background_executor()
                        .spawn(async move { row.cached_jpeg(playlist, &previews).map(Bytes::from) }),
                )
            } else {
                Thumbnail::WaitingForFrame
            };
            self.web_remote.session.as_mut()?.thumbnail = Some((id, thumbnail));
        }
        let (_, thumbnail) = self.web_remote.session.as_mut()?.thumbnail.as_mut()?;
        if let Thumbnail::ReadingCache(task) = thumbnail
            && let Some(result) = task.now_or_never()
        {
            *thumbnail = match result {
                Some(jpeg) => Thumbnail::Ready(Some(jpeg)),
                None => Thumbnail::WaitingForFrame,
            };
        }
        if matches!(thumbnail, Thumbnail::WaitingForFrame)
            && self.frame_session == id
            && let Some(frame) = self.frame.clone()
        {
            let (width, height) = self.frame_size;
            let pad = self.frame_pad;
            *thumbnail = Thumbnail::Encoding(
                cx.background_executor()
                    .spawn(async move { encode_thumbnail(frame.as_bytes(0)?, width, height, pad).map(Bytes::from) }),
            );
        }
        if let Thumbnail::Encoding(task) = thumbnail
            && let Some(jpeg) = task.now_or_never()
        {
            *thumbnail = Thumbnail::Ready(jpeg);
        }
        matches!(thumbnail, Thumbnail::Ready(Some(_))).then(|| id.to_string())
    }

    fn web_remote_state(&self, page: usize, thumbnail: Option<String>, fullscreen: bool) -> State {
        let current = self.web_remote_current();
        let total = self.playlist.items.len();
        let pages = total.div_ceil(PAGE_SIZE).max(1);
        let page = page.min(pages - 1);
        let offset = page * PAGE_SIZE;
        let active = self.player.is_active();
        let duration = finite_time(self.player.duration());
        State {
            current: current.map(|item| item.id.to_string()),
            title: current.map(remote_title),
            thumbnail,
            fullscreen,
            playing: active
                && !self.player.paused()
                && self.player.with_state(|state| matches!(state.status, Status::Playing | Status::Loading)),
            seekable: self.web_remote_seekable(),
            position: finite_time(self.player.position()),
            duration,
            volume: if self.player.muted() { 0 } else { (self.player.volume() * 100.0).round() as u32 },
            page,
            pages,
            offset,
            total,
            items: self
                .playlist
                .items
                .iter()
                .skip(offset)
                .take(PAGE_SIZE)
                .map(|item| Item { id: item.id.to_string(), title: remote_title(item) })
                .collect(),
        }
    }
}

fn finite_time(seconds: f64) -> f64 {
    if seconds.is_finite() { seconds.max(0.0) } else { 0.0 }
}

fn remote_title(item: &PlaylistItem) -> String {
    if let MediaSource::Url(url) = &item.source
        && item.custom_title.is_none()
        && !item.title.as_ref().is_some_and(|title| !title.trim().is_empty())
    {
        // A bare stream URL can contain credentials in its authority.
        let url = url.split(['?', '#']).next().unwrap_or(url);
        if url
            .split_once("://")
            .and_then(|(_, target)| target.split_once('/'))
            .is_none_or(|(_, path)| path.trim_matches('/').is_empty())
        {
            return "Network stream".into();
        }
    }
    item.display_title()
}

fn pairing_code(link: &str) -> Arc<RenderImage> {
    let code = QrCode::new(link).expect("pairing links fit in a QR code");
    let scale = 8;
    let size = (code.width() + 8) * scale;
    let bitmap = image::RgbaImage::from_fn(size as u32, size as u32, |x, y| {
        let x = (x as usize / scale).wrapping_sub(4);
        let y = (y as usize / scale).wrapping_sub(4);
        let shade = if x < code.width() && y < code.width() && code[(x, y)] == Color::Dark { 0 } else { 255 };
        image::Rgba([shade, shade, shade, 255])
    });
    Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(bitmap)]))
}
