//! Cached packet bitrate for the current timeline.

use super::{bitrate_panel::plot_columns, theme::Theme};
use crate::engine::{
    MediaSource, PlaybackState, TrackId, TrackKind,
    packet_analysis::{DEFAULT_BIN_MS, cache},
};
use crate::settings::{Settings, TimelineBitrateStyle};
use gpui::{AnyElement, Bounds, canvas, fill, point, prelude::*, px, rgb, size};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    mpsc::{Receiver, TryRecvError},
};

#[derive(Clone, PartialEq)]
struct Request {
    path: PathBuf,
    stream: usize,
    duration: f64,
    directory: PathBuf,
}

impl Request {
    fn for_playback(state: &PlaybackState, settings: &Settings) -> Option<(Self, Option<Self>)> {
        let (Some(MediaSource::File(path)), Some(media)) = (&state.source, &state.media) else { return None };
        if !media.seekable || media.is_live || !media.duration.is_finite() || media.duration <= 0.0 {
            return None;
        }
        let stream = |id, kind| {
            let Some(TrackId::Stream(index)) = id else { return None };
            media
                .tracks
                .iter()
                .any(|track| track.id == TrackId::Stream(index) && track.kind == kind && !track.is_cover_art)
                .then_some(index)
        };
        let video = stream(state.selected.video, TrackKind::Video);
        let audio = stream(state.selected.audio, TrackKind::Audio);
        let primary = Self {
            path: path.clone(),
            stream: video.or(audio)?,
            duration: media.duration,
            directory: settings.thumbnail_cache_dir(),
        };
        let overlay = if settings.timeline_bitrate_audio_overlay && video.is_some() {
            audio.map(|stream| Self { stream, ..primary.clone() })
        } else {
            None
        };
        Some((primary, overlay))
    }

    fn read(self) -> Option<Arc<[f64]>> {
        let report = cache::load_cached(&self.path, self.stream, DEFAULT_BIN_MS, &self.directory).ok()??;
        report.playback_bins().next()?;
        Some(plot_columns(report.playback_bins(), 0.0, self.duration))
    }
}

struct Reader {
    revision: u64,
    result: Receiver<Option<Arc<[f64]>>>,
}

#[derive(Default)]
struct CachedStream {
    request: Option<Request>,
    attempted: bool,
    revision: u64,
    reader: Option<Reader>,
    columns: Option<Arc<[f64]>>,
}

impl CachedStream {
    fn reset(&mut self) {
        self.request = None;
        self.invalidate();
    }

    fn update(&mut self, request: Option<Request>) -> bool {
        let mut changed = self.request != request;
        if changed {
            self.request = request;
            self.invalidate();
        }
        if let Some(reader) = &self.reader {
            match reader.result.try_recv() {
                Ok(columns) => {
                    if reader.revision == self.revision {
                        self.columns = columns;
                        changed = true;
                    }
                    self.reader = None;
                }
                Err(TryRecvError::Disconnected) => self.reader = None,
                Err(TryRecvError::Empty) => return changed,
            }
        }
        if !self.attempted
            && let Some(request) = self.request.clone()
        {
            self.attempted = true;
            let (tx, result) = std::sync::mpsc::channel();
            if std::thread::Builder::new()
                .name("timeline-bitrate-cache".into())
                .spawn(move || {
                    super::background_priority::lower();
                    let _ = tx.send(request.read());
                })
                .is_ok()
            {
                self.reader = Some(Reader { revision: self.revision, result });
            }
        }
        changed
    }

    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.columns = None;
        self.attempted = false;
    }

    fn cache_updated(&mut self, path: &Path, stream: usize) {
        if self.request.as_ref().is_some_and(|request| request.path == path && request.stream == stream) {
            self.invalidate();
        }
    }

    fn columns_for(&self, request: &Request) -> Option<&Arc<[f64]>> {
        self.columns.as_ref().filter(|_| self.request.as_ref() == Some(request))
    }
}

#[derive(Default)]
pub(super) struct TimelineBitrate {
    primary: CachedStream,
    audio: CachedStream,
}

impl TimelineBitrate {
    pub(super) fn reset(&mut self) {
        self.primary.reset();
        self.audio.reset();
    }

    pub(super) fn update(&mut self, state: Option<(&PlaybackState, &Settings)>) -> bool {
        let (primary, audio) = state
            .and_then(|(state, settings)| Request::for_playback(state, settings))
            .map_or((None, None), |(primary, audio)| (Some(primary), audio));
        self.primary.update(primary) | self.audio.update(audio)
    }

    pub(super) fn cache_updated(&mut self, path: &Path, stream: usize) {
        self.primary.cache_updated(path, stream);
        self.audio.cache_updated(path, stream);
    }

    pub(super) fn ready(&self, state: &PlaybackState, settings: &Settings) -> bool {
        Request::for_playback(state, settings).is_some_and(|(primary, _)| self.primary.columns_for(&primary).is_some())
    }

    pub(super) fn element(&self, state: &PlaybackState, settings: &Settings, height: f32, theme: Theme) -> AnyElement {
        let Some((primary, audio)) = Request::for_playback(state, settings) else {
            return gpui::div().into_any_element();
        };
        let Some(columns) = self.primary.columns_for(&primary).cloned() else { return gpui::div().into_any_element() };
        let audio = audio.and_then(|request| self.audio.columns_for(&request).cloned());
        let style = settings.timeline_bitrate_style;
        let peak = stream_peak(&columns);
        let audio_peak = audio.as_deref().map(stream_peak);
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);
                if width <= 0.0 || height <= 0.0 {
                    return;
                }
                let count = ((width / 5.0) as usize).clamp(1, columns.len());
                let pitch = width / count as f32;
                let mut rect = |x, y, w, h, color: gpui::Hsla| {
                    window.paint_quad(fill(
                        Bounds::new(point(bounds.left() + px(x), bounds.top() + px(y)), size(px(w), px(h))),
                        color,
                    ));
                };
                match style {
                    TimelineBitrateStyle::Barcode => {
                        let column_width = width / columns.len() as f32;
                        for (i, &rate) in columns.iter().enumerate() {
                            let gray = 0x18 + (0xc8 as f64 * (rate / peak).clamp(0.0, 1.0)).round() as u32;
                            rect(i as f32 * column_width, 0., column_width, height, rgb(gray * 0x010101).into());
                        }
                    }
                    TimelineBitrateStyle::Bars => {
                        rect(0., 0., width, height, theme.surface);
                        let bar_width = (pitch - 1.).max(pitch * 0.5);
                        for (i, rate) in column_peaks(&columns, count).enumerate() {
                            if rate > 0.0 {
                                let bar = (height * (rate / peak) as f32).max(1.).min(height);
                                rect(
                                    i as f32 * pitch + (pitch - bar_width) / 2.,
                                    height - bar,
                                    bar_width,
                                    bar,
                                    theme.accent,
                                );
                            }
                        }
                    }
                }
                if let (Some(audio), Some(peak)) = (&audio, audio_peak) {
                    let dash = 3.0_f32.min(pitch * 0.7);
                    for (i, rate) in column_peaks(audio, count).enumerate() {
                        if rate > 0.0 {
                            let x = i as f32 * pitch + (pitch - dash) / 2.;
                            let y = (height - 3.).max(0.) * (1. - (rate / peak) as f32);
                            rect(x - 0.5, y, dash + 1., 3., rgb(0x19151e).into());
                            rect(x, y + 0.5, dash, 2., theme.accent_end);
                        }
                    }
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .h(px(height))
        .into_any_element()
    }
}

fn stream_peak(columns: &[f64]) -> f64 {
    columns.iter().copied().fold(0.0_f64, f64::max).max(1.0)
}

fn column_peaks(columns: &[f64], count: usize) -> impl Iterator<Item = f64> + '_ {
    (0..count).map(move |i| {
        let start = i * columns.len() / count;
        let end = (i + 1) * columns.len() / count;
        columns[start..end].iter().copied().fold(0.0, f64::max)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{MediaInfo, Track};

    fn track(index: usize, kind: TrackKind) -> Track {
        Track {
            id: TrackId::Stream(index),
            kind,
            codec: String::new(),
            language: None,
            title: None,
            default: false,
            forced: false,
            hearing_impaired: false,
            width: 0,
            height: 0,
            fps: 0.0,
            is_cover_art: false,
            channels: 0,
            channel_layout: String::new(),
            sample_rate: 0,
            bitrate: 0,
            external_path: None,
        }
    }

    #[test]
    fn timeline_bitrate_requests_the_selected_audio_only_for_the_overlay_or_as_primary() {
        let mut state = PlaybackState {
            source: Some(MediaSource::File(PathBuf::from("clip.mkv"))),
            media: Some(Arc::new(MediaInfo {
                seekable: true,
                duration: 10.0,
                tracks: vec![track(0, TrackKind::Video), track(1, TrackKind::Audio), track(2, TrackKind::Audio)],
                ..MediaInfo::default()
            })),
            ..PlaybackState::default()
        };
        state.selected.video = Some(TrackId::Stream(0));
        state.selected.audio = Some(TrackId::Stream(2));
        let mut settings = Settings::default();
        let (video, audio) = Request::for_playback(&state, &settings).unwrap();
        assert_eq!(video.stream, 0);
        assert!(audio.is_none());

        settings.timeline_bitrate_audio_overlay = true;
        let (primary, overlay) = Request::for_playback(&state, &settings).unwrap();
        assert!(primary == video);
        assert_eq!(overlay.unwrap().stream, 2);

        state.selected.video = None;
        settings.timeline_bitrate_audio_overlay = false;
        let (primary, overlay) = Request::for_playback(&state, &settings).unwrap();
        assert_eq!(primary.stream, 2);
        assert!(overlay.is_none());
    }

    #[test]
    fn timeline_bitrate_bars_keep_peak_rates_and_empty_buckets() {
        let columns = [1.0, 7.0, 0.0, 0.0, 2.0, 1.0, 9.0];
        assert_eq!(column_peaks(&columns, 3).collect::<Vec<_>>(), [7.0, 0.0, 9.0]);
        assert_eq!(column_peaks(&columns, 1).collect::<Vec<_>>(), [9.0]);
    }

    #[test]
    fn automatic_video_bitrate_requires_opt_in_and_an_eligible_video_stream() {
        use crate::engine::Status;
        use crate::ui::bitrate_generation::Request;

        let mut cover = track(2, TrackKind::Video);
        cover.is_cover_art = true;
        let mut state = PlaybackState {
            source: Some(MediaSource::File(PathBuf::from("clip.mkv"))),
            status: Status::Playing,
            media: Some(Arc::new(MediaInfo {
                seekable: true,
                duration: 10.0,
                tracks: vec![track(0, TrackKind::Video), track(1, TrackKind::Audio), cover],
                ..MediaInfo::default()
            })),
            ..PlaybackState::default()
        };
        state.selected.video = Some(TrackId::Stream(0));
        state.selected.audio = Some(TrackId::Stream(1));
        let mut settings: Settings = serde_json::from_str(r#"{"timeline_bitrate_audio_overlay":true}"#).unwrap();
        assert!(Request::for_playback(&state, &settings).is_none());
        settings.bitrate_auto_playback = true;
        assert_eq!(Request::for_playback(&state, &settings).unwrap().stream, 0);
        state.status = Status::Loading;
        assert!(Request::for_playback(&state, &settings).is_none());
        state.status = Status::Paused;
        state.selected.video = Some(TrackId::Stream(2));
        assert!(Request::for_playback(&state, &settings).is_none());
        state.selected.video = None;
        assert!(Request::for_playback(&state, &settings).is_none());
    }
}
