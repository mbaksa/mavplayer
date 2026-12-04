//! Cached stream bitrate for the playlist scrub preview.

use super::{bitrate_panel::plot_columns, theme::Theme, widgets::format_time};
use crate::{
    engine::{
        MediaSource,
        packet_analysis::{DEFAULT_BIN_MS, cache},
    },
    playlist::PlaylistItem,
    settings::Settings,
};
use gpui::{AnyElement, Bounds, canvas, div, fill, point, prelude::*, px, size};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, TryRecvError},
    },
};

#[derive(Clone, PartialEq)]
pub(super) struct Request {
    path: PathBuf,
    streams: [Option<usize>; 2],
    duration: f64,
    directory: PathBuf,
}

impl Request {
    pub(super) fn eligible(item: &PlaylistItem) -> bool {
        matches!(&item.source, MediaSource::File(_))
            && item.duration.is_some_and(|duration| duration.is_finite() && duration > 0.0)
            && (item.video_stream.is_some() || item.audio_stream.is_some())
    }

    pub(super) fn new(item: &PlaylistItem, settings: &Settings) -> Option<Self> {
        if !Self::eligible(item) {
            return None;
        }
        let MediaSource::File(path) = &item.source else { return None };
        Some(Self {
            path: path.clone(),
            streams: [item.video_stream, item.audio_stream],
            duration: item.duration?,
            directory: settings.thumbnail_cache_dir(),
        })
    }

    fn read(self) -> Option<Arc<Preview>> {
        let lanes = self.streams.map(|stream| {
            let report = cache::load_cached(&self.path, stream?, DEFAULT_BIN_MS, &self.directory).ok()??;
            let bins: Vec<_> = report.playback_bins().collect();
            if bins.is_empty() {
                return None;
            }
            let columns = plot_columns(bins.iter().copied(), 0.0, self.duration);
            let peak = columns.iter().copied().fold(0.0, f64::max).max(1.0);
            Some(Lane { bins, columns, peak })
        });
        lanes.iter().any(Option::is_some).then(|| Arc::new(Preview { duration: self.duration, lanes }))
    }
}

type Bin = (f64, f64, f64);

fn rate_at(bins: &[Bin], time: f64) -> Option<f64> {
    let &(first, _, _) = bins.first()?;
    if time < first {
        return None;
    }
    let &(start, _, rate) = bins.get(bins.partition_point(|&(_, end, _)| end <= time))?;
    Some(if start <= time { rate } else { 0.0 })
}

struct Lane {
    bins: Vec<Bin>,
    columns: Arc<[f64]>,
    peak: f64,
}

pub(super) struct Preview {
    duration: f64,
    lanes: [Option<Lane>; 2],
}

impl Preview {
    pub(super) fn height(&self) -> f32 {
        18.0 + 34.0 * self.lanes.iter().flatten().count() as f32
    }

    pub(super) fn element(&self, fraction: f32, theme: Theme) -> AnyElement {
        let time = self.duration * f64::from(fraction);
        let mut content = div()
            .w_full()
            .h(px(self.height()))
            .flex_none()
            .flex()
            .flex_col()
            .child(div().h(px(18.)).text_center().text_color(theme.text).child(format_time(time)));
        for (lane, (label, color)) in self.lanes.iter().zip([("Video", theme.accent), ("Audio", theme.accent_end)]) {
            let Some(lane) = lane else { continue };
            let rate = match rate_at(&lane.bins, time) {
                Some(rate) if rate < 1_000_000.0 => format!("{:.1} kb/s", rate / 1_000.0),
                Some(rate) => format!("{:.2} Mb/s", rate / 1_000_000.0),
                None => "—".into(),
            };
            let columns = lane.columns.clone();
            let peak = lane.peak;
            content = content.child(
                div()
                    .h(px(34.))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .child(div().h(px(16.)).truncate().text_color(theme.text).child(format!("{label} · {rate}")))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, window, _| {
                                let width = f32::from(bounds.size.width) / columns.len().max(1) as f32;
                                let height = f32::from(bounds.size.height);
                                for (i, &rate) in columns.iter().enumerate() {
                                    if rate > 0.0 {
                                        let bar = (height * (rate / peak) as f32).max(1.0);
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                point(bounds.left() + px(i as f32 * width), bounds.bottom() - px(bar)),
                                                size(px(width), px(bar)),
                                            ),
                                            color,
                                        ));
                                    }
                                }
                                let marker = bounds.left() + (bounds.size.width - px(1.)) * fraction;
                                window.paint_quad(fill(
                                    Bounds::new(point(marker, bounds.top()), size(px(1.), bounds.size.height)),
                                    theme.text,
                                ));
                            },
                        )
                        .w_full()
                        .h(px(14.))
                        .bg(theme.track),
                    ),
            );
        }
        content.text_size(px(11.)).into_any_element()
    }
}

pub(super) struct PlaylistBitrate {
    wake: futures::channel::mpsc::UnboundedSender<()>,
    request: Option<Request>,
    pending: bool,
    reader: Option<Receiver<Option<Arc<Preview>>>>,
    preview: Option<Arc<Preview>>,
}

impl PlaylistBitrate {
    pub(super) fn new(wake: futures::channel::mpsc::UnboundedSender<()>) -> Self {
        Self { wake, request: None, pending: false, reader: None, preview: None }
    }

    pub(super) fn update(&mut self, request: Option<Request>) -> bool {
        let mut changed = self.request != request;
        if changed {
            self.reset();
            self.request = request;
            self.pending = self.request.is_some();
        }
        if let Some(reader) = &self.reader {
            match reader.try_recv() {
                Ok(preview) => {
                    if !self.pending && self.request.is_some() {
                        self.preview = preview;
                        changed |= self.preview.is_some();
                    }
                    self.reader = None;
                }
                Err(TryRecvError::Disconnected) => self.reader = None,
                Err(TryRecvError::Empty) => return changed,
            }
        }
        if self.pending
            && let Some(request) = self.request.clone()
        {
            self.pending = false;
            let (tx, rx) = std::sync::mpsc::channel();
            let wake = self.wake.clone();
            if std::thread::Builder::new()
                .name("playlist-bitrate-cache".into())
                .spawn(move || {
                    super::background_priority::lower();
                    let _ = tx.send(request.read());
                    let _ = wake.unbounded_send(());
                })
                .is_ok()
            {
                self.reader = Some(rx);
            }
        }
        changed
    }

    pub(super) fn reset(&mut self) {
        self.request = None;
        self.pending = false;
        self.preview = None;
    }

    pub(super) fn cache_updated(&mut self, path: &Path, stream: usize) {
        if self.request.as_ref().is_some_and(|request| request.path == path && request.streams.contains(&Some(stream)))
        {
            self.reset();
        }
    }

    pub(super) fn preview(&self, request: &Request) -> Option<Arc<Preview>> {
        self.preview.as_ref().filter(|_| self.request.as_ref() == Some(request)).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_bitrate_uses_half_open_bins_and_only_fills_interior_gaps() {
        let bins = [(0.0, 1.0, 2_500.0), (1.0, 2.0, 6_000.0), (3.0, 4.0, 9_000.0)];
        assert_eq!(rate_at(&bins, -0.5), None);
        assert_eq!(rate_at(&bins, 0.99), Some(2_500.0));
        assert_eq!(rate_at(&bins, 1.0), Some(6_000.0));
        assert_eq!(rate_at(&bins, 2.0), Some(0.0));
        assert_eq!(rate_at(&bins, 3.0), Some(9_000.0));
        assert_eq!(rate_at(&bins, 4.0), None);
        assert_eq!(rate_at(&[], 0.0), None);
    }

    #[test]
    fn playlist_bitrate_discards_results_from_a_previous_hover() {
        let (wake, _) = futures::channel::mpsc::unbounded();
        let mut state = PlaylistBitrate::new(wake);
        let request = Request {
            path: PathBuf::from("first.mp4"),
            streams: [Some(0), Some(1)],
            duration: 10.0,
            directory: PathBuf::from("cache"),
        };
        state.request = Some(request.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        state.reader = Some(rx);

        assert!(state.update(None));
        tx.send(Some(Arc::new(Preview { duration: request.duration, lanes: [None, None] }))).unwrap();
        assert!(!state.update(None));
        assert!(state.reader.is_none());
        assert!(state.preview.is_none());
    }
}
