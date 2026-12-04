//! Independent, cancellable thumbnail extraction for local video files.
//! Timestamps use the same media-relative clock as the playback engine.

use super::av::{self, Frame, Packet, ff};
use super::packet_analysis::{KeyframeSeekHints, cache::load_keyframe_seek_hints};
use super::{EngineConfig, MediaSource, ScaleQuality};
use image::RgbaImage;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

// Instrument only explicit benchmark runs; normal builds contain no timers.
#[cfg(test)]
pub(crate) mod metrics;

macro_rules! thumb_timed {
    ($field:ident, $expr:expr) => {{
        #[cfg(test)]
        let started = metrics::start();
        let result = $expr;
        #[cfg(test)]
        metrics::record(|m| m.$field += metrics::elapsed_ms(started));
        result
    }};
}

macro_rules! thumb_count {
    ($field:ident) => {{
        #[cfg(test)]
        metrics::record(|m| m.$field += 1);
    }};
}

#[derive(Debug)]
pub struct Thumbnail {
    pub time: f64,
    pub image: RgbaImage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThumbnailSpec {
    pub stream: usize,
    pub count: u32,
    pub width: u32,
    pub height: u32,
    pub frame_sampling: FrameSampling,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(from = "StoredFrameSampling", into = "StoredFrameSampling")]
pub enum FrameSampling {
    #[default]
    Fast,
    BetweenKeyframes,
    Auto,
}

// Keep the previous settings and cache keys byte-compatible for both existing modes.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum StoredFrameSampling {
    Toggle(bool),
    Mode(AutomaticSampling),
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum AutomaticSampling {
    Auto,
}

impl From<StoredFrameSampling> for FrameSampling {
    fn from(value: StoredFrameSampling) -> Self {
        match value {
            StoredFrameSampling::Toggle(false) => Self::Fast,
            StoredFrameSampling::Toggle(true) => Self::BetweenKeyframes,
            StoredFrameSampling::Mode(AutomaticSampling::Auto) => Self::Auto,
        }
    }
}

impl From<FrameSampling> for StoredFrameSampling {
    fn from(value: FrameSampling) -> Self {
        match value {
            FrameSampling::Fast => Self::Toggle(false),
            FrameSampling::BetweenKeyframes => Self::Toggle(true),
            FrameSampling::Auto => Self::Mode(AutomaticSampling::Auto),
        }
    }
}

impl FrameSampling {
    pub(crate) fn is_fast(&self) -> bool {
        *self == Self::Fast
    }

    fn should_retry(self, requested: u32, extracted: usize) -> bool {
        self == Self::Auto && extracted * 2 < requested as usize
    }
}

pub const MAX_THUMBNAILS: u32 = 960;
const LEGACY_MAX_THUMBNAILS: u32 = 480;
const LEGACY_MAX_PIXELS: u64 = 16_000_000;
pub(crate) const DECODED_SET_BUDGET: u64 = 128 * 1024 * 1024;

pub(crate) fn validate_decoded_set(width: u32, height: u32, count: usize) -> anyhow::Result<()> {
    validate_decoded_set_with_budget(width, height, count, DECODED_SET_BUDGET)
}

pub(crate) fn validate_decoded_set_with_budget(
    width: u32,
    height: u32,
    count: usize,
    budget: u64,
) -> anyhow::Result<()> {
    let bytes = u64::from(width).saturating_mul(u64::from(height)).saturating_mul(4).saturating_mul(count as u64);
    anyhow::ensure!(bytes <= budget, "decoded thumbnail set exceeds memory budget");
    Ok(())
}

/// Stable variation per file: avoid identical intro frames across episodes.
pub fn representative_fraction(path: &Path) -> f64 {
    let hash = path
        .to_string_lossy()
        .bytes()
        .fold(0xcbf29ce484222325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3));
    0.03 + 0.05 * (hash % 10001) as f64 / 10000.0
}

/// Work units are requested sample positions, not necessarily distinct frames.
/// The final percentage is reserved for cache publication.
pub struct GenerationProgress {
    total: AtomicU32,
    done: AtomicU32,
    extracted: AtomicU32,
    auto_pass: AtomicU32,
}

impl GenerationProgress {
    pub fn new(count: u32) -> Self {
        Self {
            total: AtomicU32::new(count),
            done: AtomicU32::new(0),
            extracted: AtomicU32::new(0),
            auto_pass: AtomicU32::new(0),
        }
    }

    pub(crate) fn set_total(&self, count: u32) {
        self.total.store(count, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> (u32, u32, u32) {
        let total = self.total.load(Ordering::Relaxed).max(1);
        let done = self.done.load(Ordering::Relaxed).min(total);
        let percent = done * 100 / total;
        let percent = match self.auto_pass.load(Ordering::Relaxed) {
            1 => percent / 2,
            2 => 50 + percent / 2,
            _ => percent,
        };
        (total, percent.min(99), self.extracted.load(Ordering::Relaxed))
    }

    fn start_sampling(&self, mode: FrameSampling) {
        self.done.store(0, Ordering::Relaxed);
        self.auto_pass.store(u32::from(mode == FrameSampling::Auto), Ordering::Relaxed);
    }

    fn start_retry(&self) {
        self.auto_pass.store(2, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
    }

    fn finish_sampling(&self) {
        self.done.store(self.total.load(Ordering::Relaxed), Ordering::Relaxed);
        self.auto_pass.store(0, Ordering::Relaxed);
    }
}

/// Candidate presets. Only Standard is used by production callers until the
/// resource limits and cache consumers support every combination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)] // Higher tiers are activated in the subsequent integration.
pub enum ThumbnailFrequency {
    Low,
    #[default]
    Standard,
    High,
    VeryHigh,
    Ultra,
}

impl ThumbnailFrequency {
    pub fn count(self, duration: f64) -> u32 {
        let standard = if duration <= 60.0 {
            20
        } else if duration <= 600.0 {
            60
        } else if duration <= 3600.0 {
            120
        } else {
            240
        };
        match self {
            Self::Low => standard / 2,
            Self::Standard => standard,
            Self::High => standard * 2,
            Self::VeryHigh => standard * 3,
            Self::Ultra => standard * 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)] // Higher tiers are activated in the subsequent integration.
pub enum ThumbnailResolution {
    Low,
    #[default]
    Standard,
    High,
    VeryHigh,
    Ultra,
}

impl ThumbnailResolution {
    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Self::Low => (160, 90),
            Self::Standard => (240, 135),
            Self::High => (320, 180),
            Self::VeryHigh => (480, 270),
            Self::Ultra => (640, 360),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ThumbnailPolicy {
    pub frequency: ThumbnailFrequency,
    pub resolution: ThumbnailResolution,
    #[serde(default, rename = "include_non_keyframes", skip_serializing_if = "FrameSampling::is_fast")]
    pub frame_sampling: FrameSampling,
}

impl ThumbnailPolicy {
    /// Reject requests outside current engine limits; never silently lower quality.
    #[allow(dead_code)] // Used by settings integration after resource-limit work.
    pub fn spec(self, stream: usize, duration: f64) -> anyhow::Result<ThumbnailSpec> {
        anyhow::ensure!(duration.is_finite() && duration > 0.0, "invalid thumbnail duration");
        let (width, height) = self.resolution.dimensions();
        let spec = ThumbnailSpec {
            stream,
            count: self.frequency.count(duration),
            width,
            height,
            frame_sampling: self.frame_sampling,
        };
        spec.validate()?;
        Ok(spec)
    }
}

pub fn sample_count(duration: f64) -> u32 {
    ThumbnailFrequency::default().count(duration)
}

impl ThumbnailSpec {
    pub fn standard(stream: usize, count: u32) -> Self {
        let (width, height) = ThumbnailResolution::default().dimensions();
        Self { stream, count, width, height, frame_sampling: FrameSampling::Fast }
    }

    /// Whether this generated recipe can satisfy a preview request for the
    /// same source revision. Counts describe requested sampling positions,
    /// not distinct decoded frames (keyframe deduplication is intentional).
    /// A single representative frame uses a different sampling recipe.
    pub(crate) fn satisfies(self, requested: Self) -> bool {
        self.validate().is_ok()
            && requested.validate().is_ok()
            && self.stream == requested.stream
            && self.frame_sampling == requested.frame_sampling
            && (self.count == 1) == (requested.count == 1)
            && self.count >= requested.count
            && self.width >= requested.width
            && self.height >= requested.height
            && u64::from(self.width) * u64::from(requested.height)
                == u64::from(requested.width) * u64::from(self.height)
    }

    pub fn validate(self) -> anyhow::Result<()> {
        anyhow::ensure!((1..=MAX_THUMBNAILS).contains(&self.count), "invalid thumbnail count");
        anyhow::ensure!((1..=640).contains(&self.width) && (1..=640).contains(&self.height), "invalid thumbnail size");
        Ok(())
    }
}

#[allow(dead_code)] // Also useful for consumers of the raw thumbnail set.
pub fn nearest(thumbnails: &[Thumbnail], time: f64) -> Option<&Thumbnail> {
    thumbnails.iter().min_by(|a, b| (a.time - time).abs().total_cmp(&(b.time - time).abs()))
}

fn cancelled(stop: &AtomicBool) -> anyhow::Result<()> {
    anyhow::ensure!(!stop.load(Ordering::Relaxed), "thumbnail generation cancelled");
    Ok(())
}

fn cached_seek_hints(path: &Path, spec: ThumbnailSpec, directory: &Path) -> Option<KeyframeSeekHints> {
    if spec.frame_sampling != FrameSampling::BetweenKeyframes {
        return None;
    }
    load_keyframe_seek_hints(path, spec.stream, directory)
}

/// Deliver each distinct frame immediately. Chapter samples may arrive out of
/// timestamp order; consumers that need sorted records must sort their output.
/// A consumer error stops extraction and is returned to the worker.
fn generate_each(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    seek_hints: Option<&KeyframeSeekHints>,
    stop: &AtomicBool,
    progress: &GenerationProgress,
    mut publish: impl FnMut(Thumbnail) -> anyhow::Result<()>,
) -> anyhow::Result<usize> {
    let result =
        generate_each_impl(path, cfg, spec, false, None, seek_hints, stop, progress, |_, sample| publish(sample))?;
    Ok(result.regular_samples)
}

/// Stream distinct source-resolution frames for uniform media-time targets.
#[allow(dead_code)]
pub(crate) fn generate_source_samples(
    path: &Path,
    cfg: &EngineConfig,
    stream: usize,
    count: u32,
    stop: &AtomicBool,
    progress: &GenerationProgress,
    mut publish: impl FnMut(Thumbnail) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    anyhow::ensure!((2..=MAX_THUMBNAILS).contains(&count), "invalid source sample count");
    let result = generate_each_impl(
        path,
        cfg,
        ThumbnailSpec::standard(stream, count),
        true,
        None,
        None,
        stop,
        progress,
        |_, sample| publish(sample),
    )?;
    anyhow::ensure!(result.regular_samples > 0, "no thumbnails decoded");
    Ok(())
}

struct Extraction {
    duration: f64,
    regular_samples: usize,
}

/// Decode a sorted union of normalized sample positions with one decoder.
/// Each callback identifies the requested target, even if two targets resolve
/// to the same actual frame. Consumers deduplicate within their own recipe.
pub(crate) fn generate_source_targets(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    targets: &[f64],
    seek_hints: Option<&KeyframeSeekHints>,
    stop: &AtomicBool,
    progress: &GenerationProgress,
    publish: impl FnMut(usize, Thumbnail) -> anyhow::Result<()>,
) -> anyhow::Result<f64> {
    anyhow::ensure!(!targets.is_empty() && targets.len() <= 1800, "invalid source target count");
    anyhow::ensure!(
        targets.iter().all(|&t| t.is_finite() && t > 0.0 && t < 1.0) && targets.windows(2).all(|w| w[0] < w[1]),
        "invalid source target order"
    );
    let result = generate_each_impl(path, cfg, spec, true, Some(targets), seek_hints, stop, progress, publish)?;
    Ok(result.duration)
}

fn generate_each_impl(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    source_resolution: bool,
    source_targets: Option<&[f64]>,
    seek_hints: Option<&KeyframeSeekHints>,
    stop: &AtomicBool,
    progress: &GenerationProgress,
    mut publish: impl FnMut(usize, Thumbnail) -> anyhow::Result<()>,
) -> anyhow::Result<Extraction> {
    #[cfg(test)]
    let setup_started = metrics::start();
    spec.validate()?;
    cancelled(stop)?;
    let source = MediaSource::File(path.to_path_buf());
    let ic = super::demux::open_input(&source, cfg, None)?;
    let info = super::demux::build_media_info(&ic, &source);
    anyhow::ensure!(info.seekable && info.duration.is_finite() && info.duration > 0.0, "media is not seekable");
    anyhow::ensure!(spec.stream < ic.nb_streams(), "invalid video stream");
    let stream = ic.stream(spec.stream);
    unsafe {
        anyhow::ensure!((*(*stream).codecpar).codec_type == ff::AVMediaType::AVMEDIA_TYPE_VIDEO, "not a video stream");
        anyhow::ensure!((*stream).disposition & ff::AV_DISPOSITION_ATTACHED_PIC == 0, "cover art is not video");
        for i in 0..ic.nb_streams() {
            (*ic.stream(i)).discard =
                if i == spec.stream { ff::AVDiscard::AVDISCARD_DEFAULT } else { ff::AVDiscard::AVDISCARD_ALL };
        }
    }
    let si = super::video::StreamInfo::from_stream(&ic, spec.stream);
    let tb = av::q2d(si.time_base);
    anyhow::ensure!(tb.is_finite() && tb > 0.0, "invalid video time base");
    let codec = super::decoder::open_codec(stream, 1, None, None)?;
    let mut converter = super::present::Converter::new();
    let mut packet = Packet::new();
    let mut frame = Frame::new();
    let mut times: Vec<f64> = Vec::new();
    let mut regular_samples = 0;
    progress.extracted.store(0, Ordering::Relaxed);
    unsafe {
        // HEVC random access can emit decoder diagnostics even when a usable
        // preview is produced. Keep them at info level in this decoder only.
        (*codec.ctx.0).log_level_offset = 16;
        let mut targets: Vec<(f64, Option<(f64, f64)>)> = (0..spec.count)
            .map(|i| {
                (
                    info.duration
                        * if spec.count == 1 {
                            representative_fraction(path)
                        } else {
                            (f64::from(i) + 0.5) / f64::from(spec.count)
                        },
                    None,
                )
            })
            .collect();
        if let Some(fractions) = source_targets {
            targets = fractions.iter().map(|&f| (info.duration * f, None)).collect();
        }
        // Preserve the historical chapter sampling limit for existing cache keys.
        let pixels = u64::from(spec.width) * u64::from(spec.height);
        let legacy = spec.count <= LEGACY_MAX_THUMBNAILS
            && spec.width <= 512
            && spec.height <= 512
            && u64::from(spec.count) * pixels <= LEGACY_MAX_PIXELS;
        let chapter_limit =
            if legacy { LEGACY_MAX_THUMBNAILS.min((LEGACY_MAX_PIXELS / pixels) as u32) } else { MAX_THUMBNAILS };
        for chapter in info.chapters.iter().filter(|_| !source_resolution && spec.count > 1) {
            let start = chapter.start.max(0.0);
            let end = chapter.end.min(info.duration);
            if start.is_finite() && end.is_finite() && end > start && targets.len() < chapter_limit as usize {
                targets.push((start + (end - start) * 0.25, Some((start, end))));
            }
        }
        let total = targets.len() as u32;
        progress.total.store(total, Ordering::Relaxed);
        // The last frame decoded for a precise target (stream time base), while
        // the decoder can carry on from there.
        let mut position: Option<i64> = None;
        #[cfg(test)]
        metrics::record(|m| {
            m.setup_ms += metrics::elapsed_ms(setup_started);
            m.targets += u64::from(total);
        });
        for (index, (target, chapter)) in targets.into_iter().enumerate() {
            progress.done.store(index as u32, Ordering::Relaxed);
            cancelled(stop)?;
            if let Some((start, end)) = chapter
                && times.iter().any(|&time| time >= start && time < end)
            {
                thumb_count!(chapter_skips);
                continue;
            }
            let ts = ((target + info.start_time) / tb).round() as i64;
            // Short clips get the frame at each target, not the keyframe before
            // it, unless that keyframe is close anyway: decoding forward from it
            // costs up to a whole GOP of frames for every thumbnail.
            let tolerance = (info.duration / f64::from(spec.count) * 0.25).min(1.0);
            let precise = spec.frame_sampling == FrameSampling::BetweenKeyframes
                || source_resolution
                || chapter.is_some()
                || (info.duration <= 60.0
                    && keyframe_before(stream, ts).is_none_or(|k| ts.saturating_sub(k) > (tolerance / tb) as i64));
            // On the way to a precise target, frames nothing refers to need not be
            // decoded (the target may then be the next reference frame).
            (*codec.ctx.0).skip_frame = if spec.frame_sampling == FrameSampling::BetweenKeyframes {
                ff::AVDiscard::AVDISCARD_DEFAULT
            } else if precise {
                ff::AVDiscard::AVDISCARD_NONREF
            } else {
                ff::AVDiscard::AVDISCARD_NONKEY
            };
            // A seek would land on a keyframe the decoder has already passed: carry
            // on decoding instead (a long GOP would otherwise be decoded again
            // from its start for every target in it).
            let earlier_seek = if spec.frame_sampling == FrameSampling::BetweenKeyframes && chapter.is_none() {
                seek_hints.and_then(|hints| hints.earlier_seek_ticks(ts, [si.time_base.num, si.time_base.den]))
            } else {
                None
            };
            let carry_on = precise
                && position.is_some_and(|p| {
                    p < ts && earlier_seek.or_else(|| keyframe_before(stream, ts)).is_some_and(|key| key <= p)
                });
            if precise {
                thumb_count!(precise_targets);
            }
            let initial_seek = (!carry_on).then_some(earlier_seek.unwrap_or(ts));
            let fallback = earlier_seek.map(|_| Some(ts));
            'attempts: for seek in std::iter::once(initial_seek).chain(fallback) {
                if let Some(seek) = seek {
                    position = None;
                    thumb_count!(seek_calls);
                    if seek < ts {
                        thumb_count!(keyframe_preroll_seeks);
                    }
                    if thumb_timed!(
                        seek_ms,
                        ff::av_seek_frame(ic.0, spec.stream as i32, seek, ff::AVSEEK_FLAG_BACKWARD)
                    ) < 0
                    {
                        thumb_count!(seek_failures);
                        continue;
                    }
                    thumb_timed!(flush_ms, ff::avcodec_flush_buffers(codec.ctx.0));
                    packet.unref();
                } else {
                    thumb_count!(carry_on_targets);
                }
                frame.unref();
                // Bound the work on malformed files or unusual GOP structures.
                let mut draining = false;
                for _ in 0..4096 {
                    cancelled(stop)?;
                    thumb_count!(receive_calls);
                    let r = thumb_timed!(receive_ms, ff::avcodec_receive_frame(codec.ctx.0, frame.0));
                    if r >= 0 {
                        thumb_count!(received_frames);
                        let pts = frame.raw().best_effort_timestamp;
                        position = (precise && pts != av::NOPTS).then_some(pts);
                        let time = av::ts_to_secs(pts, si.time_base) - info.start_time;
                        if time.is_finite() && time >= -0.1 && time <= info.duration + 0.1 {
                            let time = time.clamp(0.0, info.duration);
                            let acceptable = if let Some((start, end)) = chapter {
                                time >= start && time < end
                            } else {
                                !precise || time >= target
                            };
                            if !acceptable {
                                thumb_count!(rejected_frames);
                                frame.unref();
                                if chapter.is_some_and(|(_, end)| time >= end) {
                                    break;
                                }
                                continue;
                            }
                            if source_targets.is_none()
                                && times.iter().any(|&previous| (previous - time).abs() < 0.000_001)
                            {
                                thumb_count!(duplicate_frames);
                            } else if let Some(image) =
                                thumb_timed!(convert_ms, convert(&mut converter, &frame, &si, spec, source_resolution))
                            {
                                cancelled(stop)?;
                                thumb_timed!(publish_ms, publish(index, Thumbnail { time, image }))?;
                                thumb_count!(published_frames);
                                times.push(time);
                                regular_samples += usize::from(chapter.is_none());
                                progress.extracted.store(times.len() as u32, Ordering::Relaxed);
                            } else {
                                thumb_count!(conversion_failures);
                            }
                            break 'attempts;
                        }
                        thumb_count!(rejected_frames);
                        frame.unref();
                        continue;
                    }
                    if r != av::EAGAIN || draining {
                        break;
                    }
                    packet.unref();
                    thumb_count!(read_calls);
                    let r = thumb_timed!(read_ms, ff::av_read_frame(ic.0, packet.0));
                    if r < 0 {
                        draining = true;
                        position = None;
                        thumb_count!(send_calls);
                        if thumb_timed!(send_ms, ff::avcodec_send_packet(codec.ctx.0, std::ptr::null())) < 0 {
                            break;
                        }
                    } else if packet.stream_index() == spec.stream as i32 {
                        // receive_frame returned EAGAIN, so the decoder can accept input.
                        thumb_count!(send_calls);
                        if thumb_timed!(send_ms, ff::avcodec_send_packet(codec.ctx.0, packet.0)) < 0 {
                            break;
                        }
                    }
                }
            }
        }
        progress.done.store(total, Ordering::Relaxed);
    }
    cancelled(stop)?;
    Ok(Extraction { duration: info.duration, regular_samples })
}

/// Where the keyframe a backward seek to `ts` lands on is, going by the
/// demuxer's index (`None` without one).
unsafe fn keyframe_before(stream: *mut ff::AVStream, ts: i64) -> Option<i64> {
    unsafe {
        let i = ff::av_index_search_timestamp(stream, ts, ff::AVSEEK_FLAG_BACKWARD);
        if i < 0 {
            return None;
        }
        let entry = ff::avformat_index_get_entry(stream, i);
        (!entry.is_null()).then(|| (*entry).timestamp)
    }
}

/// Limit temporary allocation for malformed or unusually large input, without
/// silently downscaling analysis frames. 8K UHD fits within this limit.
fn source_sample_dimensions(width: i32, height: i32) -> Option<(u32, u32)> {
    let (w, h) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    (w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 64 * 1024 * 1024).then_some((w, h))
}

fn convert(
    converter: &mut super::present::Converter,
    frame: &Frame,
    si: &super::video::StreamInfo,
    spec: ThumbnailSpec,
    source_resolution: bool,
) -> Option<RgbaImage> {
    if frame.width() <= 0 || frame.height() <= 0 {
        return None;
    }
    let (w, h) = if source_resolution {
        source_sample_dimensions(frame.width(), frame.height())?
    } else {
        let sar = frame.raw().sample_aspect_ratio;
        let sar = if sar.num > 0 && sar.den > 0 { av::q2d(sar) } else { si.sar };
        let aspect = frame.width() as f64 * sar / frame.height() as f64;
        if !aspect.is_finite() || aspect <= 0.0 {
            return None;
        }
        let (mw, mh) =
            if matches!(si.rotation, 90 | 270) { (spec.height, spec.width) } else { (spec.width, spec.height) };
        let h = (f64::from(mw) / aspect).min(f64::from(mh));
        let w = (h * aspect).round().clamp(1.0, f64::from(mw)) as u32;
        let h = h.round().clamp(1.0, f64::from(mh)) as u32;
        (w, h)
    };
    let mut pixels = converter.convert(frame, w, h, 0, ScaleQuality::Linear)?;
    for p in pixels.as_chunks_mut::<4>().0 {
        p.swap(0, 2); // BGRA -> RGBA
        p[3] = 255;
    }
    let image = RgbaImage::from_raw(w, h, pixels)?;
    Some(match si.rotation {
        90 => image::imageops::rotate90(&image),
        180 => image::imageops::rotate180(&image),
        270 => image::imageops::rotate270(&image),
        _ => image,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_sample_dimensions_preserve_native_pixels() {
        for (w, h) in [(1920, 1080), (3840, 2160), (7680, 4320), (720, 576)] {
            assert_eq!(source_sample_dimensions(w, h), Some((w as u32, h as u32)));
        }
        assert_eq!(source_sample_dimensions(0, 1080), None);
        assert_eq!(source_sample_dimensions(-1, 1080), None);
        assert_eq!(source_sample_dimensions(i32::MAX, i32::MAX), None);
    }

    #[test]
    fn representative_fraction_is_stable_and_varies_by_file() {
        let a = Path::new("series/episode01.mkv");
        let b = Path::new("series/episode02.mkv");
        assert_eq!(representative_fraction(a), representative_fraction(a));
        assert_ne!(representative_fraction(a), representative_fraction(b));
        for i in 0..100 {
            assert!((0.03..=0.08).contains(&representative_fraction(Path::new(&format!("episode{i}.mkv")))));
        }
    }

    #[test]
    fn sample_count_duration_boundaries() {
        for (duration, count) in
            [(10.0, 20), (60.0, 20), (60.01, 60), (600.0, 60), (600.01, 120), (3600.0, 120), (3600.01, 240)]
        {
            assert_eq!(sample_count(duration), count);
        }
    }

    #[test]
    fn thumbnail_policy_preserves_standard_and_separates_axes() {
        let default = ThumbnailPolicy::default();
        let standard = default.spec(2, 601.0).unwrap();
        assert_eq!(standard, ThumbnailSpec::standard(2, 120));
        let low_frequency = ThumbnailPolicy { frequency: ThumbnailFrequency::Low, ..default };
        let low_resolution = ThumbnailPolicy { resolution: ThumbnailResolution::Low, ..default };
        assert_eq!(low_frequency.spec(2, 601.0).unwrap(), ThumbnailSpec { count: 60, ..standard });
        assert_eq!(low_resolution.spec(2, 601.0).unwrap(), ThumbnailSpec { width: 160, height: 90, ..standard });
    }

    #[test]
    fn thumbnail_policy_accepts_all_presets_and_rejects_invalid_specs() {
        use ThumbnailFrequency as F;
        use ThumbnailResolution as R;
        for frequency in [F::Low, F::Standard, F::High, F::VeryHigh, F::Ultra] {
            for resolution in [R::Low, R::Standard, R::High, R::VeryHigh, R::Ultra] {
                for duration in [30.0, 60.01, 600.01, 3600.01] {
                    assert!(
                        ThumbnailPolicy { frequency, resolution, ..ThumbnailPolicy::default() }
                            .spec(0, duration)
                            .is_ok()
                    );
                }
            }
        }
        let standard = ThumbnailSpec::standard(0, 240);
        assert!(ThumbnailSpec { count: 961, ..standard }.validate().is_err());
        assert!(ThumbnailSpec { width: 641, ..standard }.validate().is_err());
        assert!(ThumbnailSpec { height: 0, ..standard }.validate().is_err());
        assert!(ThumbnailPolicy::default().spec(0, f64::NAN).is_err());
        assert!(ThumbnailPolicy::default().spec(0, 0.0).is_err());
    }

    #[test]
    fn thumbnail_compatibility_is_independent_on_both_axes() {
        use ThumbnailFrequency as F;
        use ThumbnailResolution as R;
        let frequencies = [F::Low, F::Standard, F::High, F::VeryHigh, F::Ultra];
        let resolutions = [R::Low, R::Standard, R::High, R::VeryHigh, R::Ultra];
        for duration in [30.0, 60.01, 600.01, 3600.01] {
            for (fi, frequency) in frequencies.into_iter().enumerate() {
                for (ri, resolution) in resolutions.into_iter().enumerate() {
                    let candidate = ThumbnailPolicy { frequency, resolution, ..ThumbnailPolicy::default() }
                        .spec(2, duration)
                        .unwrap();
                    for (fj, frequency) in frequencies.into_iter().enumerate() {
                        for (rj, resolution) in resolutions.into_iter().enumerate() {
                            let requested = ThumbnailPolicy { frequency, resolution, ..ThumbnailPolicy::default() }
                                .spec(2, duration)
                                .unwrap();
                            assert_eq!(candidate.satisfies(requested), fi >= fj && ri >= rj);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn thumbnail_compatibility_rejects_different_recipes_and_invalid_specs() {
        let requested = ThumbnailSpec::standard(2, 240);
        assert!(!ThumbnailSpec { stream: 3, ..requested }.satisfies(requested));
        assert!(!ThumbnailSpec { width: 640, height: 480, ..requested }.satisfies(requested));
        assert!(!ThumbnailSpec { count: 961, ..requested }.satisfies(requested));
        assert!(!requested.satisfies(ThumbnailSpec { height: 0, ..requested }));
        let single = ThumbnailSpec { count: 1, ..requested };
        assert!(!single.satisfies(requested));
        assert!(!requested.satisfies(single));
        assert!(ThumbnailSpec { width: 640, height: 360, ..single }.satisfies(single));
    }

    #[test]
    fn decoded_set_budget_rejects_oversized_eager_sets() {
        assert!(validate_decoded_set(240, 135, 480).is_ok());
        assert!(validate_decoded_set(320, 180, 480).is_ok());
        assert!(validate_decoded_set(640, 360, 960).is_err());
        assert!(validate_decoded_set_with_budget(640, 360, 960, 1024 * 1024 * 1024).is_ok());
        assert!(validate_decoded_set(u32::MAX, u32::MAX, usize::MAX).is_err());
    }

    #[test]
    fn thumbnail_policy_serialization_round_trip() {
        let policy = ThumbnailPolicy {
            frequency: ThumbnailFrequency::VeryHigh,
            resolution: ThumbnailResolution::High,
            ..ThumbnailPolicy::default()
        };
        let json = serde_json::to_string(&policy).unwrap();
        assert_eq!(serde_json::from_str::<ThumbnailPolicy>(&json).unwrap(), policy);
    }

    #[test]
    fn generation_progress_counts_samples_and_unique_frames() {
        let progress = GenerationProgress::new(20);
        assert_eq!(progress.snapshot(), (20, 0, 0));
        progress.total.store(25, Ordering::Relaxed);
        progress.done.store(10, Ordering::Relaxed);
        progress.extracted.store(7, Ordering::Relaxed);
        assert_eq!(progress.snapshot(), (25, 40, 7));
        progress.done.store(25, Ordering::Relaxed);
        assert_eq!(progress.snapshot(), (25, 99, 7));
    }

    #[test]
    fn nearest_uses_actual_timestamp() {
        let thumbs = [
            Thumbnail { time: 2.0, image: RgbaImage::new(1, 1) },
            Thumbnail { time: 9.0, image: RgbaImage::new(1, 1) },
        ];
        assert_eq!(nearest(&thumbs, 6.0).unwrap().time, 9.0);
        assert!(nearest(&[], 0.0).is_none());
    }
}

pub mod barcode_cache;
/// Persistent JPEG cache shared by filmstrip and hover preview.
pub mod cache;

pub(crate) mod source_barcode;
#[test]
fn auto_sampling_retries_only_below_half_of_the_requested_samples() {
    assert!(FrameSampling::Auto.should_retry(240, 119));
    assert!(!FrameSampling::Auto.should_retry(240, 120));
    assert!(FrameSampling::Auto.should_retry(5, 2));
    assert!(!FrameSampling::Auto.should_retry(5, 3));
    assert!(!FrameSampling::Fast.should_retry(240, 0));
    assert!(!FrameSampling::BetweenKeyframes.should_retry(240, 0));
}
