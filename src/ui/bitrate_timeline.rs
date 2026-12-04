//! Cached packet bitrate for the current timeline.

use super::{
    bitrate_generation::Request as GenerationRequest,
    bitrate_panel::{PlaybackBin, format_bitrate, plot_columns, rate_at},
    theme::Theme,
};
use crate::engine::{
    MediaSource, PlaybackState, Status, TrackId, TrackKind,
    packet_analysis::{DEFAULT_BIN_MS, cache},
};
use crate::settings::{Settings, TimelineBitrateStyle, TimelineVisualization};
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

    fn read(self) -> CacheLookup {
        let Ok(Some(report)) = cache::load_cached(&self.path, self.stream, DEFAULT_BIN_MS, &self.directory) else {
            return CacheLookup::Missing;
        };
        let bins: Vec<_> = report.playback_bins().collect();
        CacheLookup::Cached((!bins.is_empty()).then(|| {
            let columns = plot_columns(bins.iter().copied(), 0.0, self.duration);
            Series { bins: bins.into(), columns }
        }))
    }
}

enum CacheLookup {
    Missing,
    Cached(Option<Series>),
}

#[derive(Clone)]
struct Series {
    bins: Arc<[PlaybackBin]>,
    columns: Arc<[f64]>,
}

struct Reader {
    revision: u64,
    result: Receiver<CacheLookup>,
}

#[derive(Default)]
struct CachedStream {
    request: Option<Request>,
    attempted: bool,
    revision: u64,
    reader: Option<Reader>,
    series: Option<Series>,
    missing: bool,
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
                Ok(lookup) => {
                    if reader.revision == self.revision {
                        match lookup {
                            CacheLookup::Missing => self.missing = true,
                            CacheLookup::Cached(series) => self.series = series,
                        }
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
        self.series = None;
        self.attempted = false;
        self.missing = false;
    }

    fn cache_updated(&mut self, path: &Path, stream: usize) {
        if self.request.as_ref().is_some_and(|request| request.path == path && request.stream == stream) {
            self.invalidate();
        }
    }

    fn series_for(&self, request: &Request) -> Option<&Series> {
        self.series.as_ref().filter(|_| self.request.as_ref() == Some(request))
    }
}

#[derive(Default)]
pub(super) struct TimelineBitrate {
    primary: CachedStream,
    audio: CachedStream,
}

impl TimelineBitrate {
    pub(super) fn generation_requests(
        state: &PlaybackState,
        settings: &Settings,
        fullscreen: bool,
    ) -> [Option<GenerationRequest>; 2] {
        if settings.timeline_visualization(fullscreen) != TimelineVisualization::Bitrate {
            return [GenerationRequest::for_playback(state, settings), None];
        }
        if !matches!(state.status, Status::Playing | Status::Paused | Status::Ended) {
            return [None, None];
        }
        let Some((primary, audio)) = Request::for_playback(state, settings) else { return [None, None] };
        [Some(primary), audio].map(|request| {
            request.map(|Request { path, stream, directory, .. }| GenerationRequest { path, stream, directory })
        })
    }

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

    pub(super) fn needs_generation(&self, job: &GenerationRequest) -> bool {
        [&self.primary, &self.audio].into_iter().any(|stream| {
            stream.missing
                && stream.request.as_ref().is_some_and(|request| {
                    request.path == job.path && request.stream == job.stream && request.directory == job.directory
                })
        })
    }

    pub(super) fn ready(&self, state: &PlaybackState, settings: &Settings) -> bool {
        Request::for_playback(state, settings).is_some_and(|(primary, _)| self.primary.series_for(&primary).is_some())
    }

    pub(super) fn hover_label(&self, state: &PlaybackState, settings: &Settings, fraction: f32) -> Option<String> {
        let (primary, audio) = Request::for_playback(state, settings)?;
        let time = (primary.duration * f64::from(fraction)).min(primary.duration.next_down());
        let rate = format_bitrate(rate_at(&self.primary.series_for(&primary)?.bins, time));
        if let Some(overlay) = audio.and_then(|request| self.audio.series_for(&request)) {
            let audio_rate = format_bitrate(rate_at(&overlay.bins, time));
            Some(format!("Video {rate} · Audio {audio_rate}"))
        } else {
            Some(rate)
        }
    }

    pub(super) fn element(&self, state: &PlaybackState, settings: &Settings, height: f32, theme: Theme) -> AnyElement {
        let Some((primary, audio)) = Request::for_playback(state, settings) else {
            return gpui::div().into_any_element();
        };
        let Some(series) = self.primary.series_for(&primary).cloned() else { return gpui::div().into_any_element() };
        let audio = audio.and_then(|request| self.audio.series_for(&request).cloned());
        let duration = primary.duration;
        let style = settings.timeline_bitrate_style;
        let peak = stream_peak(&series.columns);
        let audio_peak = audio.as_ref().map(|series| stream_peak(&series.columns));
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);
                if width <= 0.0 || height <= 0.0 {
                    return;
                }
                let scale = window.scale_factor();
                let left = f32::from(bounds.left());
                let first_pixel = (left * scale).round();
                let pixel_count = ((f32::from(bounds.right()) * scale).round() - first_pixel) as usize;
                let pixel_width = 1.0 / scale;
                let pixel_origin = first_pixel * pixel_width - left;
                let mut rect = |x, y, w, h, color: gpui::Hsla| {
                    window.paint_quad(fill(
                        Bounds::new(point(bounds.left() + px(x), bounds.top() + px(y)), size(px(w), px(h))),
                        color,
                    ));
                };
                match style {
                    TimelineBitrateStyle::Barcode => {
                        let columns = &series.columns;
                        let column_width = width / columns.len() as f32;
                        for (i, &rate) in columns.iter().enumerate() {
                            let gray = 0x18 + (0xc8 as f64 * (rate / peak).clamp(0.0, 1.0)).round() as u32;
                            rect(i as f32 * column_width, 0., column_width, height, rgb(gray * 0x010101).into());
                        }
                        if let (Some(audio), Some(peak)) = (&audio, audio_peak) {
                            let count = ((width / 5.0) as usize).clamp(1, audio.columns.len());
                            let pitch = width / count as f32;
                            let dash = 3.0_f32.min(pitch * 0.7);
                            for (i, rate) in column_peaks(&audio.columns, count).enumerate() {
                                if rate > 0.0 {
                                    let x = i as f32 * pitch + (pitch - dash) / 2.;
                                    let y = (height - 3.).max(0.) * (1. - (rate / peak) as f32);
                                    rect(x - 0.5, y, dash + 1., 3., rgb(0x19151e).into());
                                    rect(x, y + 0.5, dash, 2., theme.accent_end);
                                }
                            }
                        }
                    }
                    TimelineBitrateStyle::Bars => {
                        rect(0., 0., width, height, theme.surface);
                        let levels = pixel_peaks(&series.bins, duration, pixel_count)
                            .map(|rate| pixel_level(rate, peak, height * scale));
                        paint_level_runs(levels, |first, len, level| {
                            let bar = (level as f32 * pixel_width).min(height);
                            rect(
                                pixel_origin + first as f32 * pixel_width,
                                height - bar,
                                len as f32 * pixel_width,
                                bar,
                                theme.accent,
                            );
                        });
                        if let (Some(audio), Some(peak)) = (&audio, audio_peak) {
                            let range = (height - 3.0).max(0.0);
                            let levels = pixel_peaks(&audio.bins, duration, pixel_count)
                                .map(|rate| pixel_level(rate, peak, range * scale));
                            paint_level_runs(levels, |first, len, level| {
                                let x = pixel_origin + first as f32 * pixel_width;
                                let y = (range - level as f32 * pixel_width).max(0.0);
                                let width = len as f32 * pixel_width;
                                rect(x, y, width, 3.0, rgb(0x19151e).into());
                                rect(x, y + 0.5, width, 2.0, theme.accent_end);
                            });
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

fn pixel_peaks(bins: &[PlaybackBin], duration: f64, count: usize) -> impl Iterator<Item = f64> + '_ {
    let mut remaining = bins;
    (0..count).map(move |pixel| {
        let start = duration * (pixel as f64 / count as f64);
        let end = duration * ((pixel + 1) as f64 / count as f64);
        while remaining.first().is_some_and(|&(_, end, _)| end <= start) {
            remaining = &remaining[1..];
        }
        remaining.iter().take_while(|&&(start, _, _)| start < end).map(|&(_, _, rate)| rate).fold(0.0, f64::max)
    })
}

fn pixel_level(rate: f64, peak: f64, height: f32) -> u32 {
    if rate > 0.0 { (height * (rate / peak) as f32).round().max(1.0) as u32 } else { 0 }
}

fn paint_level_runs(levels: impl Iterator<Item = u32>, mut paint: impl FnMut(usize, usize, u32)) {
    // Merge adjacent pixels with the same height into a single draw call.
    let mut first = 0;
    let mut level = 0;
    for (pixel, next) in levels.chain(std::iter::once(0)).enumerate() {
        if next != level {
            if level > 0 {
                paint(first, pixel - first, level);
            }
            first = pixel;
            level = next;
        }
    }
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
            status: Status::Paused,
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

        let requested = |state: &PlaybackState, settings: &Settings, fullscreen| {
            TimelineBitrate::generation_requests(state, settings, fullscreen).map(|job| job.map(|job| job.stream))
        };
        assert_eq!(requested(&state, &settings, false), [None, None]);
        settings.set_timeline_visualization(false, TimelineVisualization::Bitrate);
        assert_eq!(requested(&state, &settings, false), [Some(0), None]);
        assert_eq!(requested(&state, &settings, true), [Some(0), None]);
        settings.set_timeline_visualization(true, TimelineVisualization::None);
        assert_eq!(requested(&state, &settings, true), [None, None]);

        settings.timeline_bitrate_audio_overlay = true;
        let (primary, overlay) = Request::for_playback(&state, &settings).unwrap();
        assert!(primary == video);
        let overlay = overlay.unwrap();
        assert_eq!(overlay.stream, 2);
        assert_eq!(requested(&state, &settings, false), [Some(0), Some(2)]);

        let stream = |request, bins: Vec<PlaybackBin>| CachedStream {
            request: Some(request),
            series: Some(Series { bins: bins.into(), columns: Arc::from([99_000_000.0]) }),
            ..Default::default()
        };
        let timeline = TimelineBitrate {
            primary: stream(primary, vec![(0.0, 1.0, 2_000_000.0), (1.0, 2.0, 9_000_000.0)]),
            audio: stream(overlay, vec![(1.0, 2.0, 128_000.0)]),
        };
        assert_eq!(
            timeline.hover_label(&state, &settings, 0.15).as_deref(),
            Some("Video 9.00 Mb/s · Audio 128.0 kb/s")
        );
        settings.timeline_bitrate_audio_overlay = false;
        assert_eq!(timeline.hover_label(&state, &settings, 0.05).as_deref(), Some("2.00 Mb/s"));

        state.selected.video = None;
        let (primary, overlay) = Request::for_playback(&state, &settings).unwrap();
        assert_eq!(primary.stream, 2);
        assert!(overlay.is_none());
        assert_eq!(requested(&state, &settings, false), [Some(2), None]);
    }

    #[test]
    fn timeline_bitrate_generates_only_after_a_current_cache_miss() {
        let request = Request { path: "clip.mkv".into(), stream: 0, duration: 10.0, directory: "cache".into() };
        let job = GenerationRequest { path: request.path.clone(), stream: 0, directory: request.directory.clone() };
        let (tx, result) = std::sync::mpsc::channel();
        let mut timeline = TimelineBitrate {
            primary: CachedStream {
                request: Some(request.clone()),
                attempted: true,
                reader: Some(Reader { revision: 0, result }),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(!timeline.needs_generation(&job));
        tx.send(CacheLookup::Missing).unwrap();
        assert!(timeline.primary.update(Some(request.clone())));
        assert!(timeline.needs_generation(&job));
        timeline.cache_updated(&job.path, job.stream);
        assert!(!timeline.needs_generation(&job));

        let (tx, result) = std::sync::mpsc::channel();
        timeline.primary.reader = Some(Reader { revision: timeline.primary.revision, result });
        timeline.primary.attempted = true;
        // A valid cached report can have no plottable samples.
        tx.send(CacheLookup::Cached(None)).unwrap();
        assert!(timeline.primary.update(Some(request)));
        assert!(!timeline.needs_generation(&job));
    }

    #[test]
    fn timeline_bitrate_bars_keep_peak_rates_and_empty_buckets() {
        let columns = [1.0, 7.0, 0.0, 0.0, 2.0, 1.0, 9.0];
        assert_eq!(column_peaks(&columns, 3).collect::<Vec<_>>(), [7.0, 0.0, 9.0]);
        assert_eq!(column_peaks(&columns, 1).collect::<Vec<_>>(), [9.0]);

        let bins = [(0.0, 1.0, 2.0), (1.0, 2.0, 7.0), (3.0, 4.0, 4.0)];
        assert_eq!(pixel_peaks(&bins, 4.0, 4).collect::<Vec<_>>(), [2.0, 7.0, 0.0, 4.0]);
        assert_eq!(pixel_peaks(&bins, 4.0, 2).collect::<Vec<_>>(), [7.0, 4.0]);
        let pixels = pixel_peaks(&bins, 4.0, 1920).collect::<Vec<_>>();
        assert_eq!(pixels.len(), 1920);
        assert_eq!(&pixels[479..481], &[2.0, 7.0]);
        assert!(pixels[960..1440].iter().all(|&rate| rate == 0.0));

        let mut runs = Vec::new();
        paint_level_runs([0, 1, 1, 0, 2, 1, 1].into_iter(), |first, len, level| runs.push((first, len, level)));
        assert_eq!(runs, [(1, 2, 1), (4, 1, 2), (5, 2, 1)]);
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
