use super::FrameSampling;
use super::{GenerationProgress, Thumbnail, ThumbnailFrequency, ThumbnailResolution, ThumbnailSpec, generate_each};
use crate::engine::EngineConfig;
use anyhow::Context;
use image::ImageFormat;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const MAGIC: &[u8; 8] = b"MAVTHM03";
const MAX_BYTES: u64 = 80 * 1024 * 1024;
pub(crate) static CACHE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Key {
    revision: u32,
    path: PathBuf,
    size: u64,
    modified: std::time::SystemTime,
    stream: usize,
    count: u32,
    width: u32,
    height: u32,
    #[serde(default, rename = "include_non_keyframes", skip_serializing_if = "FrameSampling::is_fast")]
    frame_sampling: FrameSampling,
}

impl Key {
    fn new(path: &Path, spec: ThumbnailSpec) -> anyhow::Result<Self> {
        let path = path.canonicalize()?;
        let meta = path.metadata()?;
        anyhow::ensure!(meta.is_file(), "not a regular file");
        Ok(Self {
            revision: 3,
            path,
            size: meta.len(),
            modified: meta.modified()?,
            stream: spec.stream,
            count: spec.count,
            width: spec.width,
            height: spec.height,
            frame_sampling: spec.frame_sampling,
        })
    }

    fn spec(&self) -> ThumbnailSpec {
        ThumbnailSpec {
            stream: self.stream,
            count: self.count,
            width: self.width,
            height: self.height,
            frame_sampling: self.frame_sampling,
        }
    }

    /// Recipe compatibility alone is insufficient: never reuse another
    /// source revision or a cache produced by a different format revision.
    fn satisfies(&self, requested: &Self) -> bool {
        self.revision == requested.revision
            && self.path == requested.path
            && self.size == requested.size
            && self.modified == requested.modified
            && self.spec().satisfies(requested.spec())
    }

    fn file(&self, directory: &Path) -> anyhow::Result<PathBuf> {
        // Stable FNV-1a filename; the complete key is checked on every read.
        let bytes = serde_json::to_vec(self)?;
        let hash = bytes.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3));
        Ok(directory.join("v3").join(format!("{hash:016x}.bin")))
    }
}

/// Enumerate only known recipes, plus the exact request (including custom
/// dimensions). The cache key stores count rather than duration, so counts
/// from all duration bands must be considered and deduplicated.
fn compatible_specs(requested: ThumbnailSpec) -> Vec<ThumbnailSpec> {
    let mut specs = vec![requested];
    let frequencies = [
        ThumbnailFrequency::Low,
        ThumbnailFrequency::Standard,
        ThumbnailFrequency::High,
        ThumbnailFrequency::VeryHigh,
        ThumbnailFrequency::Ultra,
    ];
    let resolutions = [
        ThumbnailResolution::Low,
        ThumbnailResolution::Standard,
        ThumbnailResolution::High,
        ThumbnailResolution::VeryHigh,
        ThumbnailResolution::Ultra,
    ];
    for duration in [60.0, 600.0, 3600.0, 3601.0] {
        for frequency in frequencies {
            for resolution in resolutions {
                let (width, height) = resolution.dimensions();
                let candidate = ThumbnailSpec { count: frequency.count(duration), width, height, ..requested };
                if candidate.satisfies(requested) {
                    specs.push(candidate);
                }
            }
        }
    }
    // Exact match first, then minimize nominal decoded memory cost. The
    // remaining fields provide deterministic ordering for equal costs.
    specs.sort_unstable_by_key(|spec| {
        (
            *spec != requested,
            u64::from(spec.count) * u64::from(spec.width) * u64::from(spec.height),
            spec.count,
            spec.width,
            spec.height,
        )
    });
    specs.dedup();
    specs
}

/// Resolve an indexed cache without walking the directory or opening FFmpeg.
/// Return the actual stored recipe, not the requested recipe: consumers must
/// use its dimensions and account for its decoded memory cost.
/// This checks the header and index, not every JPEG payload.
pub(crate) fn compatible_cached_spec(
    path: &Path,
    requested: ThumbnailSpec,
    directory: &Path,
    stop: &AtomicBool,
) -> anyhow::Result<ThumbnailSpec> {
    with_compatible_cache(path, requested, directory, stop, Ok)
}

/// Try candidates in preference order. A consumer can reject a candidate
/// whose payload cannot be loaded or decoded, without losing other matches.
pub(crate) fn with_compatible_cache<T>(
    path: &Path,
    requested: ThumbnailSpec,
    directory: &Path,
    stop: &AtomicBool,
    mut load: impl FnMut(ThumbnailSpec) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    super::cancelled(stop)?;
    requested.validate()?;
    let requested_key = Key::new(path, requested)?;
    for spec in compatible_specs(requested) {
        super::cancelled(stop)?;
        let key = Key { count: spec.count, width: spec.width, height: spec.height, ..requested_key.clone() };
        if !key.satisfies(&requested_key) {
            continue;
        }
        let file = key.file(directory)?;
        let Ok(handle) = fs::File::open(file) else {
            continue;
        };
        let mut reader = BufReader::new(handle);
        if read_index(&mut reader, &key).is_err() {
            continue;
        }
        drop(reader);
        if let Ok(value) = load(spec) {
            super::cancelled(stop)?;
            anyhow::ensure!(Key::new(path, requested)? == requested_key, "source changed during cache lookup");
            return Ok(value);
        }
    }
    super::cancelled(stop)?;
    anyhow::bail!("no compatible thumbnail cache")
}

/// A persistent generation token, independent of cache last-use timestamps.
/// Separate video/audio streams so regenerating one does not invalidate another.
fn generation_file(directory: &Path, path: &Path, stream: usize, audio: bool) -> anyhow::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    let bytes = serde_json::to_vec(&(canonical, stream, audio))?;
    let hash = bytes.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3));
    Ok(directory.join("generation-v1").join(format!("{hash:016x}.rev")))
}

pub(crate) fn generation_token(
    directory: &Path,
    path: &Path,
    stream: usize,
    audio: bool,
) -> anyhow::Result<Option<uuid::Uuid>> {
    let file = generation_file(directory, path, stream, audio)?;
    match fs::read_to_string(file) {
        Ok(value) => Ok(Some(uuid::Uuid::parse_str(&value)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// A single notification token for all streams in this cache directory.
/// Individual generation tokens remain the authority for disk record validity.
pub(crate) fn generation_epoch(directory: &Path) -> anyhow::Result<Option<uuid::Uuid>> {
    match fs::read_to_string(directory.join("generation-v1").join("epoch")) {
        Ok(value) => Ok(Some(uuid::Uuid::parse_str(&value)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn mark_regenerated(directory: &Path, path: &Path, stream: usize, audio: bool) -> anyhow::Result<()> {
    let file = generation_file(directory, path, stream, audio)?;
    write_generation_token(&file)?;
    // Publish only after the per-stream revision is visible. Concurrent publishers
    // use distinct tokens; observers need only detect that the value changed.
    write_generation_token(&directory.join("generation-v1").join("epoch"))
}

fn write_generation_token(file: &Path) -> anyhow::Result<()> {
    let parent = file.parent().context("invalid generation path")?;
    create_private_dir(parent)?;
    let token = uuid::Uuid::new_v4();
    let temp = parent.join(format!(".tmp-{token}"));
    let result = (|| -> anyhow::Result<()> {
        let mut handle = OpenOptions::new().write(true).create_new(true).open(&temp)?;
        handle.write_all(token.to_string().as_bytes())?;
        handle.flush()?;
        drop(handle);
        fs::rename(&temp, file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub struct GenerationControl<'a> {
    pub stop: &'a AtomicBool,
    pub generating: &'a AtomicBool,
    pub progress: &'a GenerationProgress,
    pub checkpoint: &'a dyn Fn() -> bool,
}

/// Blocking operation: call on a dedicated worker. Cache errors do not prevent
/// playback or extraction. A changed source is never published to the cache.
pub fn load_or_generate(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    directory: &Path,
    force: bool,
    control: GenerationControl<'_>,
) -> anyhow::Result<Vec<Thumbnail>> {
    load_or_generate_selected(path, cfg, spec, directory, force, control, None, &|| super::DECODED_SET_BUDGET)
        .map(|(images, _)| images)
}

/// When a generated filmstrip is safely stored, decode only its representative.
/// If persistence fails, decode the in-memory fallback while its full set fits the live budget.
pub fn generate_for_playlist(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    directory: &Path,
    control: GenerationControl<'_>,
    target: f64,
    decoded_budget: &dyn Fn() -> u64,
) -> anyhow::Result<(Vec<Thumbnail>, bool)> {
    load_or_generate_selected(path, cfg, spec, directory, true, control, Some(target), decoded_budget)
}

fn generation_checkpoint(stop: &AtomicBool, checkpoint: &dyn Fn() -> bool) -> anyhow::Result<()> {
    super::cancelled(stop)?;
    anyhow::ensure!(checkpoint(), "thumbnail generation cancelled");
    super::cancelled(stop)
}

fn load_or_generate_selected(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    directory: &Path,
    force: bool,
    control: GenerationControl<'_>,
    target: Option<f64>,
    decoded_budget: &dyn Fn() -> u64,
) -> anyhow::Result<(Vec<Thumbnail>, bool)> {
    let GenerationControl { stop, generating, progress, checkpoint } = control;
    spec.validate()?;
    generation_checkpoint(stop, checkpoint)?;
    if target.is_none() {
        super::validate_decoded_set(spec.width, spec.height, spec.count as usize)?;
    }
    let key = Key::new(path, spec).ok();
    {
        if !force
            && let Some(key) = &key
            && let Ok(file) = key.file(directory)
            && let Ok(thumbnails) = load_selected(&file, key, target, stop, checkpoint)
        {
            super::cancelled(stop)?;
            if Key::new(path, spec).ok().as_ref() == Some(key) {
                // Explicitly update last use; filesystem atime may be disabled.
                if let Ok(handle) = OpenOptions::new().write(true).open(&file) {
                    let _ = handle.set_modified(SystemTime::now());
                }
                return Ok((thumbnails, false));
            }
        }
    }
    let (records, persisted) = generate_compressed_records(
        path,
        cfg,
        spec,
        directory,
        force,
        key.as_ref(),
        GenerationControl { stop, generating, progress, checkpoint },
    )?;
    if persisted && let Some(target) = target {
        generation_checkpoint(stop, checkpoint)?;
        let representative = decode_nearest_record(records, spec, target)?;
        generation_checkpoint(stop, checkpoint)?;
        return Ok((vec![representative], true));
    }
    // Existing consumers still expect decoded images. Consume compressed records
    // as we decode, rather than retaining both complete representations.
    let decoded = decode_records(records, spec, stop, decoded_budget, checkpoint);
    if target.is_some() && !persisted {
        return decoded
            .context("could not save filmstrip cache or retain the complete preview set in memory")
            .map(|images| (images, false));
    }
    decoded.map(|images| (images, false))
}

/// Shared extraction and publication, independent of the decoded-set budget.
/// A future adaptive consumer can retain the returned JPEGs even if writing fails.
fn generate_compressed_records(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    directory: &Path,
    force: bool,
    key: Option<&Key>,
    control: GenerationControl<'_>,
) -> anyhow::Result<(Vec<(f64, Vec<u8>)>, bool)> {
    let GenerationControl { stop, generating, progress, checkpoint } = control;
    super::cancelled(stop)?;
    generating.store(true, Ordering::Relaxed);
    anyhow::ensure!(checkpoint(), "thumbnail generation cancelled");
    let collect = |spec| -> anyhow::Result<_> {
        let mut records = Vec::new();
        let mut encoded_bytes = 0u64;
        let hints = super::cached_seek_hints(path, spec, directory);
        let regular_count = generate_each(path, cfg, spec, hints.as_ref(), stop, progress, |thumbnail| {
            generation_checkpoint(stop, checkpoint)?;
            let record = encode_thumbnail(thumbnail)?;
            encoded_bytes += record.1.len() as u64;
            anyhow::ensure!(encoded_bytes <= MAX_BYTES, "thumbnail JPEG set too large");
            records.push(record);
            Ok(())
        })?;
        Ok((records, regular_count))
    };
    progress.start_sampling(spec.frame_sampling);
    let (mut records, regular_count) = collect(spec)?;
    if spec.frame_sampling.should_retry(spec.count, regular_count) {
        generation_checkpoint(stop, checkpoint)?;
        progress.start_retry();
        let more = collect(ThumbnailSpec { frame_sampling: FrameSampling::BetweenKeyframes, ..spec });
        generation_checkpoint(stop, checkpoint)?;
        match more {
            Ok((more, _)) if more.len() > records.len() => records = more,
            Err(err) if records.is_empty() => return Err(err),
            Err(err) => log::debug!("thumbnail sampling retry: {err:#}"),
            _ => {}
        }
    }
    progress.finish_sampling();
    generation_checkpoint(stop, checkpoint)?;
    anyhow::ensure!(!records.is_empty(), "no thumbnails decoded");
    // Chapter samples can arrive after the regular samples, out of order.
    records.sort_by(|a, b| a.0.total_cmp(&b.0));
    super::cancelled(stop)?;
    let mut persisted = false;
    if let Some(key) = key {
        anyhow::ensure!(Key::new(path, spec).ok().as_ref() == Some(key), "source changed during thumbnail generation");
        let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        super::cancelled(stop)?;
        match key.file(directory).and_then(|file| write_indexed(&file, key, &records, stop)) {
            Ok(()) if force => {
                persisted = true;
                if let Err(err) = mark_regenerated(directory, &key.path, spec.stream, false) {
                    log::warn!("thumbnail generation marker: {err}");
                }
            }
            Ok(()) => persisted = true,
            Err(err) => log::debug!("thumbnail cache: {err}"),
        }
    }
    super::cancelled(stop)?;
    Ok((records, persisted))
}

/// Generate a compressed set after the caller has exhausted compatible caches.
/// Keep generated JPEGs available even if publishing the disk cache fails.
pub(crate) fn generate_compressed(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    directory: &Path,
    control: GenerationControl<'_>,
) -> anyhow::Result<HoverCache> {
    spec.validate()?;
    super::cancelled(control.stop)?;
    let key = Key::new(path, spec).ok();
    let (records, _) = generate_compressed_records(path, cfg, spec, directory, false, key.as_ref(), control)?;
    HoverCache::from_records(spec, records)
}

fn decode_nearest_record(records: Vec<(f64, Vec<u8>)>, spec: ThumbnailSpec, target: f64) -> anyhow::Result<Thumbnail> {
    let (time, jpeg) = records
        .into_iter()
        .min_by(|a, b| (a.0 - target).abs().total_cmp(&(b.0 - target).abs()))
        .context("no representative thumbnail")?;
    decode_jpeg_dimensions(jpeg, spec.width, spec.height, time)
}

fn decode_records(
    records: Vec<(f64, Vec<u8>)>,
    spec: ThumbnailSpec,
    stop: &AtomicBool,
    decoded_budget: &dyn Fn() -> u64,
    checkpoint: &dyn Fn() -> bool,
) -> anyhow::Result<Vec<Thumbnail>> {
    let count = records.len();
    let check = || {
        generation_checkpoint(stop, checkpoint)?;
        super::validate_decoded_set_with_budget(spec.width, spec.height, count, decoded_budget())
    };
    check()?;
    let mut decoded = Vec::with_capacity(count);
    for (time, jpeg) in records {
        decoded.push(decode_jpeg_dimensions(jpeg, spec.width, spec.height, time)?);
        check()?;
    }
    Ok(decoded)
}

fn read_u32(r: &mut impl Read) -> anyhow::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_blob(r: &mut impl Read, max: u32) -> anyhow::Result<Vec<u8>> {
    let len = read_u32(r)?;
    anyhow::ensure!(len <= max, "invalid cache record size");
    let mut bytes = vec![0; len as usize];
    r.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A cache-only lookup: never opens the media with FFmpeg. A representative
/// lookup decodes only the nearest JPEG, not the entire set.
#[cfg(test)]
pub fn load_cached(
    path: &Path,
    spec: ThumbnailSpec,
    directory: &Path,
    target: Option<f64>,
) -> anyhow::Result<Vec<Thumbnail>> {
    load_cached_cancellable(path, spec, directory, target, &AtomicBool::new(false))
}

/// Cache-only lookup that releases partially decoded images when cancelled.
pub(crate) fn load_cached_cancellable(
    path: &Path,
    spec: ThumbnailSpec,
    directory: &Path,
    target: Option<f64>,
    stop: &AtomicBool,
) -> anyhow::Result<Vec<Thumbnail>> {
    super::cancelled(stop)?;
    spec.validate()?;
    let key = Key::new(path, spec)?;
    let file = key.file(directory)?;
    let result = load_selected(&file, &key, target, stop, &|| true)?;
    anyhow::ensure!(Key::new(path, spec)? == key, "source changed during cache read");
    if let Ok(handle) = OpenOptions::new().write(true).open(&file) {
        let _ = handle.set_modified(SystemTime::now());
    }
    Ok(result)
}

/// Reuse a representative from a compatible filmstrip without publishing a new cache.
pub(crate) fn load_compatible_representative(
    path: &Path,
    requested: ThumbnailSpec,
    directory: &Path,
    target: f64,
    stop: &AtomicBool,
) -> anyhow::Result<Thumbnail> {
    with_compatible_cache(path, requested, directory, stop, |spec| {
        load_cached_cancellable(path, spec, directory, Some(target), stop)?.pop().context("no representative thumbnail")
    })
}

/// Check the source identity and index without decoding any JPEGs.
#[cfg(test)]
fn cached(path: &Path, spec: ThumbnailSpec, directory: &Path) -> bool {
    (|| -> anyhow::Result<()> {
        spec.validate()?;
        let key = Key::new(path, spec)?;
        let mut reader = BufReader::new(fs::File::open(key.file(directory)?)?);
        read_index(&mut reader, &key)?;
        Ok(())
    })()
    .is_ok()
}

fn decode_jpeg(jpeg: Vec<u8>, key: &Key, time: f64) -> anyhow::Result<Thumbnail> {
    decode_jpeg_dimensions(jpeg, key.width, key.height, time)
}

fn decode_jpeg_dimensions(jpeg: Vec<u8>, width: u32, height: u32, time: f64) -> anyhow::Result<Thumbnail> {
    #[cfg(test)]
    let started = super::metrics::start();
    let result = decode_jpeg_dimensions_inner(jpeg, width, height, time);
    #[cfg(test)]
    if result.is_ok() {
        let elapsed = super::metrics::elapsed_ms(started);
        super::metrics::record(|m| {
            m.cache.jpeg_decode_calls += 1;
            m.cache.jpeg_decode_ms += elapsed;
        });
    }
    result
}

fn decode_jpeg_dimensions_inner(jpeg: Vec<u8>, width: u32, height: u32, time: f64) -> anyhow::Result<Thumbnail> {
    let mut reader = image::ImageReader::with_format(Cursor::new(jpeg), ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode()?.into_rgba8();
    anyhow::ensure!(image.width() <= width && image.height() <= height, "invalid cached dimensions");
    Ok(Thumbnail { time, image })
}

#[derive(Clone, Copy)]
struct IndexEntry {
    time: f64,
    offset: u64,
    size: u32,
}

fn read_index(r: &mut BufReader<fs::File>, key: &Key) -> anyhow::Result<Vec<IndexEntry>> {
    #[cfg(test)]
    let started = super::metrics::start();
    let result = read_index_inner(r, key);
    #[cfg(test)]
    if result.is_ok() {
        let elapsed = super::metrics::elapsed_ms(started);
        super::metrics::record(|m| {
            m.cache.index_read_calls += 1;
            m.cache.index_read_ms += elapsed;
        });
    }
    result
}

fn read_index_inner(r: &mut BufReader<fs::File>, key: &Key) -> anyhow::Result<Vec<IndexEntry>> {
    let file_len = r.get_ref().metadata()?.len();
    anyhow::ensure!(file_len <= MAX_BYTES, "oversized cache file");
    let mut magic = [0; 8];
    r.read_exact(&mut magic)?;
    anyhow::ensure!(&magic == MAGIC, "unsupported cache format");
    let stored: Key = serde_json::from_slice(&read_blob(r, 1024 * 1024)?)?;
    anyhow::ensure!(&stored == key, "stale cache");
    let count = read_u32(r)?;
    anyhow::ensure!(count > 0 && count <= super::MAX_THUMBNAILS, "invalid cache count");
    let mut index: Vec<IndexEntry> = Vec::with_capacity(count as usize);
    let mut end = r.stream_position()? + u64::from(count) * 20;
    for _ in 0..count {
        let mut b = [0; 8];
        r.read_exact(&mut b)?;
        let time = f64::from_le_bytes(b);
        anyhow::ensure!(
            time.is_finite() && time >= 0.0 && index.last().is_none_or(|p| p.time < time),
            "invalid cached timestamp"
        );
        r.read_exact(&mut b)?;
        let offset = u64::from_le_bytes(b);
        let size = read_u32(r)?;
        anyhow::ensure!(
            size > 0
                && size <= 2 * 1024 * 1024
                && offset >= end
                && offset.checked_add(u64::from(size)).is_some_and(|e| e <= file_len),
            "invalid cache index"
        );
        end = offset + u64::from(size);
        index.push(IndexEntry { time, offset, size });
    }
    Ok(index)
}

/// Read the original compressed representative without recompression.
pub(crate) fn representative_jpeg(
    path: &Path,
    spec: ThumbnailSpec,
    directory: &Path,
    target: f64,
) -> anyhow::Result<(f64, Vec<u8>)> {
    spec.validate()?;
    anyhow::ensure!(target.is_finite() && target >= 0.0, "invalid representative time");
    let key = Key::new(path, spec)?;
    let mut reader = BufReader::new(fs::File::open(key.file(directory)?)?);
    let index = read_index(&mut reader, &key)?;
    let selected = index[nearest_index(&index, target)];
    let jpeg = jpeg_at(&mut reader, selected)?;
    anyhow::ensure!(Key::new(path, spec)? == key, "source changed during cache read");
    Ok((selected.time, jpeg))
}

/// Find and validate a representative, preserving the actual filmstrip recipe.
/// The standalone representative fallback keeps the caller's existing pack
/// recipe convention; it does not advertise a standalone file as a filmstrip.
pub(crate) fn compatible_representative_jpeg(
    path: &Path,
    requested: ThumbnailSpec,
    directory: &Path,
    target: f64,
    stop: &AtomicBool,
) -> anyhow::Result<(ThumbnailSpec, Vec<u8>, Thumbnail)> {
    let read = |spec| {
        let (time, jpeg) = representative_jpeg(path, spec, directory, target)?;
        let image = decode_representative(jpeg.clone(), spec, time)?;
        super::cancelled(stop)?;
        Ok((spec, jpeg, image))
    };
    if let Ok(result) = with_compatible_cache(path, requested, directory, stop, read) {
        return Ok(result);
    }
    super::cancelled(stop)?;
    let (_, jpeg, image) = read(ThumbnailSpec { count: 1, ..requested })?;
    Ok((requested, jpeg, image))
}

pub(crate) fn decode_representative(jpeg: Vec<u8>, spec: ThumbnailSpec, time: f64) -> anyhow::Result<Thumbnail> {
    decode_jpeg_dimensions(jpeg, spec.width, spec.height, time)
}

fn jpeg_at(r: &mut BufReader<fs::File>, entry: IndexEntry) -> anyhow::Result<Vec<u8>> {
    #[cfg(test)]
    let started = super::metrics::start();
    let result = jpeg_at_inner(r, entry);
    #[cfg(test)]
    if result.is_ok() {
        let elapsed = super::metrics::elapsed_ms(started);
        super::metrics::record(|m| {
            m.cache.payload_read_calls += 1;
            m.cache.payload_read_ms += elapsed;
        });
    }
    result
}

fn jpeg_at_inner(r: &mut BufReader<fs::File>, entry: IndexEntry) -> anyhow::Result<Vec<u8>> {
    r.seek(SeekFrom::Start(entry.offset))?;
    let mut jpeg = vec![0; entry.size as usize];
    r.read_exact(&mut jpeg)?;
    Ok(jpeg)
}

fn nearest_index(index: &[IndexEntry], target: f64) -> usize {
    let i = index.partition_point(|e| e.time < target);
    if i == 0 {
        0
    } else if i == index.len() || target - index[i - 1].time <= index[i].time - target {
        i - 1
    } else {
        i
    }
}

fn load_selected(
    file: &Path,
    key: &Key,
    target: Option<f64>,
    stop: &AtomicBool,
    checkpoint: &dyn Fn() -> bool,
) -> anyhow::Result<Vec<Thumbnail>> {
    generation_checkpoint(stop, checkpoint)?;
    let mut r = BufReader::new(fs::File::open(file)?);
    let index = read_index(&mut r, key)?;
    let selected = match target {
        Some(target) => &index[nearest_index(&index, target)..][..1],
        None => index.as_slice(),
    };
    super::validate_decoded_set(key.width, key.height, selected.len())?;
    let mut result = Vec::with_capacity(selected.len());
    for entry in selected {
        let jpeg = jpeg_at(&mut r, *entry)?;
        generation_checkpoint(stop, checkpoint)?;
        result.push(decode_jpeg(jpeg, key, entry.time)?);
        generation_checkpoint(stop, checkpoint)?;
    }
    Ok(result)
}

/// Keep the compressed set in RAM for the lifetime of a hover session.

pub(crate) struct HoverCache {
    spec: ThumbnailSpec,
    index: Vec<IndexEntry>,
    jpegs: Vec<Vec<u8>>,
}

pub(crate) struct HoverWindow<T = Thumbnail> {
    pub lower: f64,
    pub upper: f64,
    pub images: Vec<T>,
    pub cache: std::sync::Arc<HoverCache>,
}

impl HoverCache {
    /// Select a compatible recipe and decode the initial window before accepting it.
    /// Keep its actual dimensions in the returned immutable cache.
    pub(crate) fn compatible_window(
        path: &Path,
        requested: ThumbnailSpec,
        directory: &Path,
        target: f64,
        stop: &AtomicBool,
        budget: u64,
    ) -> anyhow::Result<HoverWindow> {
        with_compatible_cache(path, requested, directory, stop, |spec| {
            std::sync::Arc::new(Self::load(path, spec, directory, stop)?).window(target, stop, true, budget)
        })
    }

    pub(crate) fn load(path: &Path, spec: ThumbnailSpec, directory: &Path, stop: &AtomicBool) -> anyhow::Result<Self> {
        spec.validate()?;
        let key = Key::new(path, spec)?;
        let file = key.file(directory)?;
        let mut reader = BufReader::new(fs::File::open(&file)?);
        let index = read_index(&mut reader, &key)?;
        let mut jpegs = Vec::with_capacity(index.len());
        for entry in &index {
            super::cancelled(stop)?;
            jpegs.push(jpeg_at(&mut reader, *entry)?);
        }
        super::cancelled(stop)?;
        anyhow::ensure!(Key::new(path, spec)? == key, "source changed during cache read");
        if let Ok(handle) = OpenOptions::new().write(true).open(&file) {
            let _ = handle.set_modified(SystemTime::now());
        }
        Ok(Self { spec, index, jpegs })
    }

    /// Generated records do not need a disk identity or a successful cache write.
    fn from_records(spec: ThumbnailSpec, records: Vec<(f64, Vec<u8>)>) -> anyhow::Result<Self> {
        spec.validate()?;
        anyhow::ensure!(
            !records.is_empty() && records.len() <= super::MAX_THUMBNAILS as usize,
            "invalid thumbnail count"
        );
        let mut index = Vec::with_capacity(records.len());
        let mut jpegs = Vec::with_capacity(records.len());
        let mut offset = 0u64;
        for (time, jpeg) in records {
            anyhow::ensure!(time.is_finite() && time >= 0.0, "invalid thumbnail time");
            anyhow::ensure!(
                index.last().is_none_or(|entry: &IndexEntry| entry.time < time),
                "unordered thumbnail times"
            );
            let size = u32::try_from(jpeg.len())?;
            anyhow::ensure!(
                size > 0 && size <= 2 * 1024 * 1024 && offset + u64::from(size) <= MAX_BYTES,
                "invalid JPEG set size"
            );
            index.push(IndexEntry { time, offset, size });
            offset += u64::from(size);
            jpegs.push(jpeg);
        }
        Ok(Self { spec, index, jpegs })
    }

    pub(crate) fn into_decoded(self, stop: &AtomicBool, budget: u64) -> anyhow::Result<Vec<Thumbnail>> {
        super::validate_decoded_set_with_budget(self.spec.width, self.spec.height, self.index.len(), budget)?;
        self.index
            .into_iter()
            .zip(self.jpegs)
            .map(|(entry, jpeg)| {
                super::cancelled(stop)?;
                decode_jpeg_dimensions(jpeg, self.spec.width, self.spec.height, entry.time)
            })
            .collect()
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (self.spec.width, self.spec.height)
    }

    pub(crate) fn sample_times(&self) -> impl ExactSizeIterator<Item = f64> + '_ {
        self.index.iter().map(|entry| entry.time)
    }

    pub(crate) fn decode_at(&self, index: usize, stop: &AtomicBool) -> anyhow::Result<Thumbnail> {
        super::cancelled(stop)?;
        let entry = self.index.get(index).context("thumbnail index out of bounds")?;
        let jpeg = self.jpegs.get(index).context("missing thumbnail JPEG")?;
        let image = decode_jpeg_dimensions(jpeg.clone(), self.spec.width, self.spec.height, entry.time)?;
        super::cancelled(stop)?;
        Ok(image)
    }

    /// Analysis uses the same BGRA channel order as decoded timeline previews.
    pub(crate) fn barcode_samples<'a>(
        &'a self,
        stop: &'a AtomicBool,
    ) -> impl Iterator<Item = anyhow::Result<Thumbnail>> + 'a {
        (0..self.index.len()).map(move |index| {
            let mut sample = self.decode_at(index, stop)?;
            for pixel in sample.image.pixels_mut() {
                pixel.0.swap(0, 2);
            }
            super::cancelled(stop)?;
            Ok(sample)
        })
    }

    pub(crate) fn window(
        self: &std::sync::Arc<Self>,
        target: f64,
        stop: &AtomicBool,
        initial: bool,
        budget: u64,
    ) -> anyhow::Result<HoverWindow> {
        self.window_with(target, stop, initial, budget, |index, _| self.decode_at(index, stop))
    }

    /// Previous images must be ordered by timestamp and come from this same cache.
    pub(crate) fn window_reusing<T: Clone>(
        self: &std::sync::Arc<Self>,
        target: f64,
        stop: &AtomicBool,
        budget: u64,
        previous: &[T],
        time_of: impl Fn(&T) -> f64,
        mut prepare: impl FnMut(Thumbnail) -> T,
    ) -> anyhow::Result<HoverWindow<T>> {
        self.window_with(target, stop, false, budget, |index, time| {
            if let Ok(index) = previous.binary_search_by(|image| time_of(image).total_cmp(&time)) {
                Ok(previous[index].clone())
            } else {
                Ok(prepare(self.decode_at(index, stop)?))
            }
        })
    }

    fn window_with<T>(
        self: &std::sync::Arc<Self>,
        target: f64,
        stop: &AtomicBool,
        initial: bool,
        budget: u64,
        mut image_at: impl FnMut(usize, f64) -> anyhow::Result<T>,
    ) -> anyhow::Result<HoverWindow<T>> {
        anyhow::ensure!(target.is_finite(), "invalid hover time");
        let index = &self.index;
        let center = nearest_index(index, target);
        let full = !initial && self.fits_decoded_budget(budget);
        let (start, end) =
            if full { (0, index.len()) } else { (center.saturating_sub(4), (center + 5).min(index.len())) };
        let midpoint = |a: usize, b: usize| index[a].time + (index[b].time - index[a].time) / 2.0;
        let lower = if start == 0 { f64::NEG_INFINITY } else { midpoint(start - 1, start) };
        let upper = if end == index.len() { f64::INFINITY } else { midpoint(end - 1, end) };
        let mut images = Vec::with_capacity(end - start);
        for i in start..end {
            super::cancelled(stop)?;
            images.push(image_at(i, index[i].time)?);
        }
        super::cancelled(stop)?;
        Ok(HoverWindow { lower, upper, images, cache: self.clone() })
    }

    pub(crate) fn fits_decoded_budget(&self, budget: u64) -> bool {
        self.decoded_pixel_bytes() <= budget
    }

    pub(crate) fn decoded_pixel_bytes(&self) -> u64 {
        u64::from(self.spec.width) * u64::from(self.spec.height) * 4 * self.index.len() as u64
    }
}

#[cfg(test)]
fn load_hover_window(
    path: &Path,
    spec: ThumbnailSpec,
    directory: &Path,
    target: f64,
    stop: &AtomicBool,
) -> anyhow::Result<HoverWindow> {
    std::sync::Arc::new(HoverCache::load(path, spec, directory, stop)?).window(
        target,
        stop,
        false,
        super::DECODED_SET_BUDGET,
    )
}

/// Deliver the requested image first, then the rest, without reopening the file.
/// The desired time can change while prefetching; the next image follows it.
#[cfg(test)]
fn stream_cached(
    path: &Path,
    spec: ThumbnailSpec,
    directory: &Path,
    desired: &AtomicU64,
    stop: &AtomicBool,
    mut publish: impl FnMut(Thumbnail) -> bool,
) -> anyhow::Result<()> {
    spec.validate()?;
    let key = Key::new(path, spec)?;
    let file = key.file(directory)?;
    let mut r = BufReader::new(fs::File::open(&file)?);
    let index = read_index(&mut r, &key)?;
    let mut done = vec![false; index.len()];
    for n in 0..index.len() {
        super::cancelled(stop)?;
        let target = nearest_index(&index, f64::from_bits(desired.load(Ordering::Relaxed)));
        let i = (0..index.len()).filter(|i| !done[*i]).min_by_key(|i| i.abs_diff(target)).expect("remaining thumbnail");
        let e = index[i];
        let thumb = decode_jpeg(jpeg_at(&mut r, e)?, &key, e.time)?;
        if n == 0 {
            anyhow::ensure!(Key::new(path, spec)? == key, "source changed during cache read");
        }
        if !publish(thumb) {
            return Ok(());
        }
        done[i] = true;
    }
    anyhow::ensure!(Key::new(path, spec)? == key, "source changed during cache read");
    if let Ok(handle) = OpenOptions::new().write(true).open(&file) {
        let _ = handle.set_modified(SystemTime::now());
    }
    Ok(())
}

fn write_blob(w: &mut impl Write, bytes: &[u8]) -> anyhow::Result<()> {
    w.write_all(&u32::try_from(bytes.len())?.to_le_bytes())?;
    w.write_all(bytes)?;
    Ok(())
}

fn encode_thumbnail(thumb: Thumbnail) -> anyhow::Result<(f64, Vec<u8>)> {
    #[cfg(test)]
    let started = super::metrics::start();
    let result = encode_thumbnail_inner(thumb);
    #[cfg(test)]
    if result.is_ok() {
        let elapsed = super::metrics::elapsed_ms(started);
        super::metrics::record(|m| {
            m.cache.jpeg_encode_calls += 1;
            m.cache.jpeg_encode_ms += elapsed;
        });
    }
    result
}

fn encode_thumbnail_inner(thumb: Thumbnail) -> anyhow::Result<(f64, Vec<u8>)> {
    let rgb = image::DynamicImage::ImageRgba8(thumb.image).into_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&rgb)?;
    Ok((thumb.time, jpeg))
}

#[cfg(test)]
fn save(file: &Path, key: &Key, thumbnails: &[Thumbnail], stop: &AtomicBool) -> anyhow::Result<()> {
    let mut records = Vec::with_capacity(thumbnails.len());
    for thumb in thumbnails {
        super::cancelled(stop)?;
        records.push(encode_thumbnail(Thumbnail { time: thumb.time, image: thumb.image.clone() })?);
    }
    write_indexed(file, key, &records, stop)
}

fn write_indexed(file: &Path, key: &Key, records: &[(f64, Vec<u8>)], stop: &AtomicBool) -> anyhow::Result<()> {
    #[cfg(test)]
    let started = super::metrics::start();
    let result = write_indexed_inner(file, key, records, stop);
    #[cfg(test)]
    if result.is_ok() {
        let elapsed = super::metrics::elapsed_ms(started);
        super::metrics::record(|m| {
            m.cache.cache_write_calls += 1;
            m.cache.cache_write_ms += elapsed;
        });
    }
    result
}

fn write_indexed_inner(file: &Path, key: &Key, records: &[(f64, Vec<u8>)], stop: &AtomicBool) -> anyhow::Result<()> {
    let metadata = serde_json::to_vec(key)?;
    let mut offset = 16 + metadata.len() as u64 + records.len() as u64 * 20;
    anyhow::ensure!(
        offset + records.iter().map(|(_, jpeg)| jpeg.len() as u64).sum::<u64>() <= MAX_BYTES,
        "cache entry too large"
    );
    let parent = file.parent().context("invalid cache path")?;
    create_private_dir(parent)?;
    let temp = parent.join(format!(".tmp-{}-{}", std::process::id(), TEMP_ID.fetch_add(1, Ordering::Relaxed)));
    let handle = OpenOptions::new().write(true).create_new(true).open(&temp)?;
    let result = (|| -> anyhow::Result<()> {
        let mut w = BufWriter::new(handle);
        w.write_all(MAGIC)?;
        write_blob(&mut w, &metadata)?;
        w.write_all(&u32::try_from(records.len())?.to_le_bytes())?;
        for (time, jpeg) in records {
            w.write_all(&time.to_le_bytes())?;
            w.write_all(&offset.to_le_bytes())?;
            w.write_all(&u32::try_from(jpeg.len())?.to_le_bytes())?;
            offset += jpeg.len() as u64;
        }
        for (_, jpeg) in records {
            super::cancelled(stop)?;
            w.write_all(jpeg)?;
        }
        w.flush()?;
        anyhow::ensure!(w.get_ref().metadata()?.len() <= MAX_BYTES, "cache entry too large");
        drop(w);
        super::cancelled(stop)?;
        // Same-directory rename prevents readers observing incomplete records.
        fs::rename(&temp, file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Creates a cache folder (and any missing parents) readable only by the
/// user: the entries hold pictures from their media and its full paths.
/// Folders that already exist keep their permissions.
pub(crate) fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub directory: PathBuf,
    pub days: u32,
    pub mb: u32,
}

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub bytes: u64,
    pub count: usize,
}

/// Only remove MavPlayer cache records, never arbitrary files in a chosen folder.
/// Only the current indexed cache format is managed.
pub fn maintain(policy: &Policy, clear: bool) -> anyhow::Result<Stats> {
    let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut entries = Vec::new();
    for (version, magic) in [
        ("v3", MAGIC),
        ("waveform-v1", crate::engine::waveform::MAGIC),
        ("barcode-v1", super::barcode_cache::MAGIC),
        ("barcode-source-v1", super::barcode_cache::SOURCE_MAGIC),
        (crate::engine::packet_analysis::cache::DIRECTORY, crate::engine::packet_analysis::cache::MAGIC),
        (
            crate::engine::packet_analysis::cache::KEYFRAME_DIRECTORY,
            crate::engine::packet_analysis::cache::KEYFRAME_MAGIC,
        ),
    ] {
        let dir = policy.directory.join(version);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().and_then(|s| s.strip_suffix(".bin")) else { continue };
            if name.len() != 16 || !name.bytes().all(|b| b.is_ascii_hexdigit()) || !entry.file_type()?.is_file() {
                continue;
            }
            let Ok(mut file) = fs::File::open(entry.path()) else { continue };
            let mut header = [0; 8];
            if file.read_exact(&mut header).is_err() || &header != magic {
                continue;
            }
            let meta = file.metadata()?;
            entries.push((meta.modified()?, meta.len(), entry.path()));
        }
    }
    entries.sort_by_key(|e| e.0);
    let mut stats = Stats { bytes: entries.iter().map(|e| e.1).sum(), count: entries.len() };
    let now = SystemTime::now();
    for (modified, bytes, path) in entries {
        let expired = policy.days != 0
            && now.duration_since(modified).unwrap_or_default() >= Duration::from_secs(u64::from(policy.days) * 86400);
        let oversized = policy.mb != 0 && stats.bytes > u64::from(policy.mb) * 1024 * 1024;
        if clear || expired || oversized {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            stats.bytes = stats.bytes.saturating_sub(bytes);
            stats.count -= 1;
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_compatibility_requires_matching_source_revision() {
        let requested = Key {
            revision: 3,
            path: PathBuf::from("media.mp4"),
            size: 123,
            modified: std::time::UNIX_EPOCH,
            stream: 2,
            count: 240,
            width: 240,
            height: 135,
            frame_sampling: FrameSampling::Fast,
        };
        let mut candidate = Key { path: requested.path.clone(), count: 960, width: 640, height: 360, ..requested };
        assert!(candidate.satisfies(&requested));
        candidate.frame_sampling = FrameSampling::BetweenKeyframes;
        assert!(!candidate.satisfies(&requested));
        candidate.frame_sampling = FrameSampling::Fast;
        candidate.stream += 1;
        assert!(!candidate.satisfies(&requested));
        candidate.stream = requested.stream;
        candidate.size += 1;
        assert!(!candidate.satisfies(&requested));
        candidate.size = requested.size;
        candidate.modified = requested.modified + Duration::from_secs(1);
        assert!(!candidate.satisfies(&requested));
        candidate.modified = requested.modified;
        candidate.revision += 1;
        assert!(!candidate.satisfies(&requested));
        candidate.revision = requested.revision;
        candidate.path = PathBuf::from("other.mp4");
        assert!(!candidate.satisfies(&requested));
    }

    #[test]
    fn compatible_cache_lookup_prefers_exact_then_smallest_valid_recipe() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mavplayer-compatible-cache-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("media.mp4");
            fs::write(&source, b"media")?;
            let stop = AtomicBool::new(false);
            let requested =
                ThumbnailSpec { stream: 0, count: 240, width: 240, height: 135, frame_sampling: FrameSampling::Fast };
            let denser = ThumbnailSpec { count: 480, ..requested };
            let larger = ThumbnailSpec { width: 320, height: 180, ..requested };
            let richest = ThumbnailSpec { count: 960, width: 640, height: 360, ..requested };
            let incompatible = ThumbnailSpec { count: 960, width: 160, height: 90, ..requested };
            let representative = ThumbnailSpec { count: 1, ..richest };
            let write = |spec| -> anyhow::Result<PathBuf> {
                let key = Key::new(&source, spec)?;
                let file = key.file(&root)?;
                let sample = Thumbnail { time: 0.0, image: image::RgbaImage::new(spec.width, spec.height) };
                save(&file, &key, &[sample], &stop)?;
                Ok(file)
            };
            let lookup = |spec| compatible_cached_spec(&source, spec, &root, &stop);
            assert!(lookup(requested).is_err());
            write(incompatible)?;
            write(representative)?;
            assert!(lookup(requested).is_err());
            write(richest)?;
            assert_eq!(lookup(requested)?, richest);
            let between = ThumbnailSpec { frame_sampling: FrameSampling::BetweenKeyframes, ..requested };
            assert!(lookup(between).is_err());
            let automatic = ThumbnailSpec { frame_sampling: FrameSampling::Auto, ..requested };
            let between_larger = ThumbnailSpec { frame_sampling: FrameSampling::BetweenKeyframes, ..larger };
            write(between_larger)?;
            assert!(lookup(automatic).is_err());
            write(automatic)?;
            assert_eq!(lookup(automatic)?, automatic);
            assert_eq!(lookup(between)?, between_larger);
            assert_eq!(lookup(requested)?, richest);
            let reused = load_compatible_representative(&source, requested, &root, 0.0, &stop)?;
            assert_eq!(reused.image.dimensions(), (640, 360));
            let (actual, jpeg, image) = compatible_representative_jpeg(&source, requested, &root, 0.0, &stop)?;
            assert_eq!(actual, richest);
            assert_eq!(image.image.dimensions(), (640, 360));
            assert_eq!(jpeg, representative_jpeg(&source, richest, &root, 0.0)?.1);

            assert!(!Key::new(&source, requested)?.file(&root)?.exists());
            write(denser)?;
            assert_eq!(lookup(requested)?, denser);
            let larger_file = write(larger)?;
            assert_eq!(lookup(requested)?, larger);
            let exact = write(requested)?;
            assert_eq!(lookup(requested)?, requested);
            let loaded = with_compatible_cache(&source, requested, &root, &stop, |spec| {
                anyhow::ensure!(spec != requested, "simulate unreadable JPEG payload");
                HoverCache::load(&source, spec, &root, &stop)
            })?;
            assert_eq!(loaded.dimensions(), (320, 180));
            assert_eq!(loaded.into_decoded(&stop, 1024 * 1024)?[0].image.dimensions(), (320, 180));
            fs::write(&exact, b"invalid header")?;
            assert_eq!(lookup(requested)?, larger);
            let window = HoverCache::compatible_window(&source, requested, &root, 0.0, &stop, 200_000)?;
            assert_eq!(window.cache.dimensions(), (320, 180));
            assert_eq!(window.images[0].image.dimensions(), (320, 180));
            // The requested dimensions fit, but the actual dimensions do not.
            assert!(!window.cache.fits_decoded_budget(200_000));
            assert!(window.cache.fits_decoded_budget(240_000));
            // A valid index with a different stored key must not be accepted.
            fs::copy(Key::new(&source, denser)?.file(&root)?, &larger_file)?;
            assert_eq!(lookup(requested)?, denser);
            assert!(lookup(ThumbnailSpec { stream: 1, ..requested }).is_err());
            assert_eq!(lookup(representative)?, representative);
            stop.store(true, Ordering::Relaxed);
            assert!(lookup(requested).is_err());
            assert!(load_compatible_representative(&source, requested, &root, 0.0, &stop).is_err());
            stop.store(false, Ordering::Relaxed);
            fs::write(&source, b"changed media size")?;
            assert!(lookup(requested).is_err());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn compatible_cache_recovers_from_corrupt_jpeg_payload() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mavplayer-compatible-corrupt-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("media.mp4");
            fs::write(&source, b"media")?;
            let stop = AtomicBool::new(false);
            let requested = ThumbnailSpec::standard(0, 240);
            let rich = ThumbnailSpec { width: 320, height: 180, ..requested };
            let exact_key = Key::new(&source, requested)?;
            let exact_file = exact_key.file(&root)?;
            // Valid header and index, deliberately invalid JPEG bytes.
            write_indexed(&exact_file, &exact_key, &[(0.0, b"not a JPEG".to_vec())], &stop)?;
            let rich_key = Key::new(&source, rich)?;
            let rich_file = rich_key.file(&root)?;
            let sample = Thumbnail { time: 0.0, image: image::RgbaImage::new(rich.width, rich.height) };
            save(&rich_file, &rich_key, &[sample], &stop)?;
            assert_eq!(compatible_cached_spec(&source, requested, &root, &stop)?, requested);
            let image = load_compatible_representative(&source, requested, &root, 0.0, &stop)?;
            assert_eq!(image.image.dimensions(), (320, 180));
            let (actual, jpeg, _) = compatible_representative_jpeg(&source, requested, &root, 0.0, &stop)?;
            assert_eq!(actual, rich);
            assert_eq!(jpeg, representative_jpeg(&source, rich, &root, 0.0)?.1);
            let window = HoverCache::compatible_window(&source, requested, &root, 0.0, &stop, 1024 * 1024)?;
            assert_eq!(window.cache.dimensions(), (320, 180));
            assert!(exact_file.exists());
            assert!(rich_file.exists());
            stop.store(true, Ordering::Relaxed);
            assert!(compatible_representative_jpeg(&source, requested, &root, 0.0, &stop).is_err());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn compatible_cache_candidates_include_exact_custom_recipe_and_no_duplicates() {
        let requested =
            ThumbnailSpec { stream: 7, count: 77, width: 240, height: 135, frame_sampling: FrameSampling::Fast };
        let candidates = compatible_specs(requested);
        assert_eq!(candidates.first(), Some(&requested));
        assert!(candidates.iter().all(|spec| spec.satisfies(requested)));
        for (index, candidate) in candidates.iter().enumerate() {
            assert!(!candidates[..index].contains(candidate));
        }
        let representative = ThumbnailSpec { count: 1, ..requested };
        assert_eq!(compatible_specs(representative), vec![representative]);
    }

    #[test]
    fn hover_window_reuses_overlap_without_changing_samples() -> anyhow::Result<()> {
        use std::sync::Arc;
        let stop = AtomicBool::new(false);
        let spec = ThumbnailSpec { stream: 0, count: 16, width: 8, height: 8, frame_sampling: FrameSampling::Fast };
        let records = (0..16)
            .map(|i| {
                encode_thumbnail(Thumbnail {
                    time: f64::from(i),
                    image: image::RgbaImage::from_pixel(8, 8, image::Rgba([i * 12, 50, 70, 255])),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let cache = Arc::new(HoverCache::from_records(spec, records)?);
        let previous: Vec<_> = cache.window(4.0, &stop, true, 0)?.images.into_iter().map(Arc::new).collect();
        let expected = cache.window(9.0, &stop, false, 0)?;
        let mut decoded = 0;
        let result = cache.window_reusing(
            9.0,
            &stop,
            0,
            &previous,
            |p| p.time,
            |image| {
                decoded += 1;
                Arc::new(image)
            },
        )?;
        assert_eq!((result.lower, result.upper), (expected.lower, expected.upper));
        assert_eq!(decoded, 5);
        assert!(Arc::ptr_eq(&result.images[0], &previous[5]));
        assert_eq!(result.images.len(), expected.images.len());
        for (actual, expected) in result.images.iter().zip(expected.images) {
            assert_eq!(actual.time, expected.time);
            assert_eq!(actual.image, expected.image);
        }
        stop.store(true, Ordering::Relaxed);
        assert!(cache.window_reusing(4.0, &stop, 0, &previous, |p| p.time, Arc::new).is_err());
        Ok(())
    }

    #[test]
    fn incremental_jpeg_records_roundtrip_and_cancel() -> anyhow::Result<()> {
        let spec = ThumbnailSpec { stream: 0, count: 20, width: 8, height: 8, frame_sampling: FrameSampling::Fast };
        let make_records = || -> anyhow::Result<Vec<(f64, Vec<u8>)>> {
            let mut records = Vec::new();
            for time in [20., 0., 10.] {
                records.push(encode_thumbnail(Thumbnail {
                    time,
                    image: image::RgbaImage::from_pixel(8, 8, image::Rgba([30, 50, 70, 255])),
                })?);
            }
            records.sort_by(|a, b| a.0.total_cmp(&b.0));
            Ok(records)
        };
        let stop = AtomicBool::new(false);
        assert_eq!(decode_nearest_record(make_records()?, spec, 8.)?.time, 10.);
        assert_eq!(decode_nearest_record(make_records()?, spec, 5.)?.time, 0.);
        assert!(decode_nearest_record(Vec::new(), spec, 0.).is_err());
        let compressed = HoverCache::from_records(spec, make_records()?)?;
        assert_eq!(compressed.sample_times().collect::<Vec<_>>(), vec![0., 10., 20.]);
        assert_eq!(compressed.decode_at(1, &stop)?.time, 10.);
        let decoded = compressed.barcode_samples(&stop).collect::<anyhow::Result<Vec<_>>>()?;
        let expected = super::super::barcode_cache::fingerprint_bytes(
            decoded.len(),
            decoded.iter().map(|sample| {
                (sample.time, sample.image.width(), sample.image.height(), sample.image.as_raw().as_slice())
            }),
            &stop,
        );
        assert_eq!(
            super::super::barcode_cache::fingerprint_decoded_samples(
                compressed.sample_times().len(),
                compressed.barcode_samples(&stop),
                &stop,
            ),
            expected,
        );
        let rgba = compressed.decode_at(0, &stop)?;
        let [r, g, b, a] = rgba.image.get_pixel(0, 0).0;
        assert_eq!(decoded[0].image.get_pixel(0, 0).0, [b, g, r, a]);
        let cancelled = AtomicBool::new(true);
        assert!(
            super::super::barcode_cache::fingerprint_decoded_samples(
                compressed.sample_times().len(),
                compressed.barcode_samples(&cancelled),
                &cancelled,
            )
            .is_none()
        );
        assert!(!compressed.fits_decoded_budget(767));
        assert!(compressed.fits_decoded_budget(768));
        assert_eq!(compressed.into_decoded(&stop, super::super::DECODED_SET_BUDGET)?.len(), 3);
        assert!(HoverCache::from_records(spec, Vec::new()).is_err());
        assert!(decode_records(make_records()?, spec, &stop, &|| 767, &|| true).is_err());
        let images = decode_records(make_records()?, spec, &stop, &|| 768, &|| true)?;
        assert_eq!(images.iter().map(|thumb| thumb.time).collect::<Vec<_>>(), vec![0., 10., 20.]);
        assert!(images.iter().all(|thumb| thumb.image.dimensions() == (8, 8)));
        let checks = std::cell::Cell::new(0);
        let shrinking_budget = || {
            checks.set(checks.get() + 1);
            if checks.get() < 3 { 768 } else { 767 }
        };
        let error = decode_records(make_records()?, spec, &stop, &shrinking_budget, &|| true).unwrap_err();
        assert!(error.to_string().contains("exceeds memory budget"));
        assert_eq!(checks.get(), 3);
        let checkpoints = std::cell::Cell::new(0);
        let cancel_after_first_jpeg = || {
            checkpoints.set(checkpoints.get() + 1);
            checkpoints.get() < 2
        };
        let error = decode_records(make_records()?, spec, &stop, &|| 768, &cancel_after_first_jpeg).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(checkpoints.get(), 2);
        stop.store(true, Ordering::Relaxed);
        assert!(decode_records(make_records()?, spec, &stop, &|| 768, &|| true).is_err());
        Ok(())
    }

    fn concurrent_filmstrip_records(variant: u8) -> anyhow::Result<Vec<(f64, Vec<u8>)>> {
        (0..12)
            .map(|index| {
                encode_thumbnail(Thumbnail {
                    time: f64::from(variant) + f64::from(index) * 10.0,
                    image: image::RgbaImage::from_pixel(8, 8, image::Rgba([variant * 50, index as u8 * 10, 70, 255])),
                })
            })
            .collect()
    }

    #[test]
    fn thumbnail_cache_concurrent_writer_child() -> anyhow::Result<()> {
        let Some(root) = std::env::var_os("MAV_TEST_FILMSTRIP_CONCURRENT_ROOT") else {
            return Ok(());
        };
        let root = PathBuf::from(root);
        let variant: u8 = std::env::var("MAV_TEST_FILMSTRIP_CONCURRENT_VARIANT")?.parse()?;
        anyhow::ensure!([2, 3].contains(&variant), "invalid test variant");
        let spec = ThumbnailSpec { stream: 0, count: 20, width: 8, height: 8, frame_sampling: FrameSampling::Fast };
        let key = Key::new(&root.join("video.mp4"), spec)?;
        let file = key.file(&root)?;
        let records = concurrent_filmstrip_records(variant)?;
        for _ in 0..32 {
            write_indexed(&file, &key, &records, &AtomicBool::new(false))?;
            std::thread::yield_now();
        }
        Ok(())
    }

    #[test]
    fn thumbnail_cache_concurrent_process_replacement() -> anyhow::Result<()> {
        use std::process::{Command, Stdio};
        let root = std::env::temp_dir().join(format!("mav-filmstrip-concurrent-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("video.mp4");
            fs::write(&source, b"media")?;
            let spec = ThumbnailSpec { stream: 0, count: 20, width: 8, height: 8, frame_sampling: FrameSampling::Fast };
            let key = Key::new(&source, spec)?;
            let file = key.file(&root)?;
            let variants =
                [concurrent_filmstrip_records(1)?, concurrent_filmstrip_records(2)?, concurrent_filmstrip_records(3)?];
            let stop = AtomicBool::new(false);
            write_indexed(&file, &key, &variants[0], &stop)?;
            let executable = std::env::current_exe()?;
            let spawn = |variant: &str| {
                Command::new(&executable)
                    .arg("thumbnail_cache_concurrent_writer_child")
                    .env("MAV_TEST_FILMSTRIP_CONCURRENT_ROOT", &root)
                    .env("MAV_TEST_FILMSTRIP_CONCURRENT_VARIANT", variant)
                    .stdout(Stdio::null())
                    .spawn()
            };
            let mut first = spawn("2")?;
            let mut second = match spawn("3") {
                Ok(child) => child,
                Err(error) => {
                    let _ = first.kill();
                    let _ = first.wait();
                    return Err(error.into());
                }
            };
            let validate = || -> anyhow::Result<usize> {
                let mut reader = BufReader::new(fs::File::open(&file)?);
                let index = read_index(&mut reader, &key)?;
                anyhow::ensure!(index.len() == 12, "incomplete filmstrip index");
                let variant = variants
                    .iter()
                    .position(|records| records[0].0 == index[0].time)
                    .context("unexpected filmstrip variant")?;
                for (entry, (time, expected_jpeg)) in index.iter().zip(&variants[variant]) {
                    anyhow::ensure!(entry.time == *time, "mixed filmstrip timestamps");
                    let jpeg = jpeg_at(&mut reader, *entry)?;
                    anyhow::ensure!(&jpeg == expected_jpeg, "mixed or incomplete JPEG payload");
                    let decoded = decode_jpeg(jpeg, &key, entry.time)?;
                    anyhow::ensure!(decoded.image.dimensions() == (8, 8), "invalid thumbnail dimensions");
                }
                Ok(variant)
            };
            let reads = (|| -> anyhow::Result<()> {
                for _ in 0..128 {
                    validate()?;
                    std::thread::yield_now();
                }
                Ok(())
            })();
            // Reap both writers even when validation fails.
            let first_status = first.wait();
            let second_status = second.wait();
            reads?;
            anyhow::ensure!(first_status?.success(), "first filmstrip writer failed");
            anyhow::ensure!(second_status?.success(), "second filmstrip writer failed");
            anyhow::ensure!(validate()? != 0, "filmstrip cache was not replaced");
            assert_eq!(fs::read_dir(file.parent().unwrap())?.count(), 1);
            Ok(())
        })();
        let _ = fs::remove_dir_all(&root);
        result
    }

    #[test]
    fn thumbnail_cancelled_write_preserves_previous_cache() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mavplayer-thumbnail-cancel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("video.mp4");
            fs::write(&source, b"media")?;
            let spec = ThumbnailSpec { stream: 0, count: 20, width: 8, height: 8, frame_sampling: FrameSampling::Fast };
            let key = Key::new(&source, spec)?;
            let file = key.file(&root)?;
            let make_record = |color| {
                encode_thumbnail(Thumbnail { time: 1.0, image: image::RgbaImage::from_pixel(8, 8, image::Rgba(color)) })
            };
            let old = vec![make_record([30, 50, 70, 255])?];
            let new = vec![make_record([100, 120, 140, 255])?];
            write_indexed(&file, &key, &old, &AtomicBool::new(false))?;
            let original = fs::read(&file)?;
            assert!(write_indexed(&file, &key, &new, &AtomicBool::new(true)).is_err());
            assert_eq!(fs::read(&file)?, original);
            assert_eq!(fs::read_dir(file.parent().unwrap())?.count(), 1);
            write_indexed(&file, &key, &new, &AtomicBool::new(false))?;
            assert_ne!(fs::read(&file)?, original);
            assert_eq!(fs::read_dir(file.parent().unwrap())?.count(), 1);
            Ok(())
        })();
        let _ = fs::remove_dir_all(&root);
        result
    }

    #[test]
    fn generation_epoch_changes_across_streams() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mavplayer-epoch-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("media.mp4");
            fs::write(&source, b"media")?;
            assert_eq!(generation_epoch(&root)?, None);
            mark_regenerated(&root, &source, 0, false)?;
            let first = generation_epoch(&root)?;
            assert!(first.is_some());
            let video = generation_token(&root, &source, 0, false)?;
            mark_regenerated(&root, &source, 1, true)?;
            assert_ne!(generation_epoch(&root)?, first);
            assert_eq!(generation_token(&root, &source, 0, false)?, video);
            assert!(generation_token(&root, &source, 1, true)?.is_some());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn cache_only_lookup_selects_representative_and_rejects_changed_source() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "mavplayer-cache-test-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("test.mp4");
            fs::write(&source, b"test media fingerprint")?;
            let spec = ThumbnailSpec { stream: 0, count: 20, width: 8, height: 8, frame_sampling: FrameSampling::Fast };
            let key = Key::new(&source, spec)?;
            let images: Vec<_> = [0., 10., 20.]
                .into_iter()
                .map(|time| Thumbnail {
                    time,
                    image: image::RgbaImage::from_pixel(8, 8, image::Rgba([30, 50, 70, 255])),
                })
                .collect();
            save(&key.file(&root)?, &key, &images, &AtomicBool::new(false))?;
            assert!(cached(&source, spec, &root));
            let representative = load_cached(&source, spec, &root, Some(8.))?;
            assert_eq!(representative.len(), 1);
            assert_eq!(representative[0].time, 10.);
            let (time, jpeg) = representative_jpeg(&source, spec, &root, 8.)?;
            assert_eq!(time, 10.);
            assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
            assert_eq!(decode_representative(jpeg, spec, time)?.time, 10.);
            assert_eq!(load_cached(&source, spec, &root, Some(0.))?[0].time, 0.);
            assert_eq!(load_cached(&source, spec, &root, Some(19.))?[0].time, 20.);
            assert_eq!(load_cached(&source, spec, &root, None)?.len(), 3);
            let stop = AtomicBool::new(true);
            assert!(load_cached_cancellable(&source, spec, &root, None, &stop).is_err());
            assert!(load_cached_cancellable(&source, spec, &root, Some(10.), &stop).is_err());
            stop.store(false, Ordering::Relaxed);
            assert_eq!(load_cached_cancellable(&source, spec, &root, None, &stop)?.len(), 3);
            fs::write(&source, b"new contents of a different size")?;
            assert!(!cached(&source, spec, &root));
            assert!(representative_jpeg(&source, spec, &root, 8.).is_err());
            assert!(load_cached(&source, spec, &root, None).is_err());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn indexed_cache_streams_requested_image_first_and_rejects_invalid_index() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "mavplayer-index-test-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("test.mp4");
            fs::write(&source, b"media")?;
            let spec = ThumbnailSpec { stream: 0, count: 20, width: 8, height: 8, frame_sampling: FrameSampling::Fast };
            let key = Key::new(&source, spec)?;
            let file = key.file(&root)?;
            let stop = AtomicBool::new(false);
            let images: Vec<_> = [0., 10., 20.]
                .into_iter()
                .map(|time| Thumbnail {
                    time,
                    image: image::RgbaImage::from_pixel(8, 8, image::Rgba([30, 50, 70, 255])),
                })
                .collect();
            save(&file, &key, &images, &stop)?;
            let compressed = HoverCache::load(&source, spec, &root, &stop)?;
            assert_eq!(compressed.sample_times().collect::<Vec<_>>(), vec![0., 10., 20.]);
            assert_eq!(compressed.decode_at(2, &stop)?.time, 20.);
            assert_eq!(compressed.decode_at(0, &stop)?.time, 0.);
            assert!(compressed.decode_at(3, &stop).is_err());
            assert!(compressed.decode_at(0, &AtomicBool::new(true)).is_err());
            let window = load_hover_window(&source, spec, &root, 19.0, &stop)?;
            assert_eq!(window.images.len(), 3);
            assert_eq!(window.lower, f64::NEG_INFINITY);
            assert_eq!(window.upper, f64::INFINITY);
            let desired = AtomicU64::new(19.0f64.to_bits());
            let mut times = Vec::new();
            stream_cached(&source, spec, &root, &desired, &stop, |thumb| {
                times.push(thumb.time);
                desired.store(0.0f64.to_bits(), Ordering::Relaxed);
                true
            })?;
            assert_eq!(times, vec![20., 0., 10.]);
            let mut r = BufReader::new(fs::File::open(&file)?);
            let index = read_index(&mut r, &key)?;
            assert_eq!(index.len(), 3);
            let index_offset = 16 + serde_json::to_vec(&key)?.len() as u64;
            drop(r);
            let mut w = OpenOptions::new().write(true).open(&file)?;
            w.seek(SeekFrom::Start(index_offset + 8))?;
            w.write_all(&u64::MAX.to_le_bytes())?;
            drop(w);
            assert!(load_cached(&source, spec, &root, Some(10.)).is_err());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn cleanup_preserves_unrelated_files_and_expires_old_records() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "mavplayer-cache-test-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let dir = root.join("v3");
        fs::create_dir_all(&dir)?;
        let result = (|| -> anyhow::Result<()> {
            let old = dir.join("0000000000000001.bin");
            let recent = dir.join("0000000000000002.bin");
            let unrelated = dir.join("0000000000000003.bin");
            fs::write(&old, MAGIC)?;
            fs::write(&recent, MAGIC)?;
            fs::write(&unrelated, b"unrelated")?;
            OpenOptions::new()
                .write(true)
                .open(&old)?
                .set_modified(SystemTime::now() - Duration::from_secs(8 * 86400))?;
            let policy = Policy { directory: root.clone(), days: 7, mb: 0 };
            let stats = maintain(&policy, false)?;
            assert_eq!(stats.count, 1);
            assert!(!old.exists());
            assert!(recent.exists() && unrelated.exists());
            assert_eq!(maintain(&policy, true)?.count, 0);
            assert!(!recent.exists());
            assert!(unrelated.exists());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }
}
