//! Disposable packet analysis reports shared across callers.

use super::{
    BinOrigin, BitrateReport, BitrateStatistics, KeyframeReport, MediaKind, TotalBitrateAccumulator,
    TotalBitrateReport, ff, scan_bitrate, scan_bitrate_streams, scan_keyframes, validate_bin_width,
};
use crate::engine::thumbnails::cache::{CACHE_LOCK, create_private_dir};
use anyhow::Context;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(crate) const DIRECTORY: &str = "bitrate-v1";
pub(crate) const MAGIC: &[u8; 8] = b"MAVBRT01";
pub(crate) const KEYFRAME_DIRECTORY: &str = "keyframes-v1";
pub(crate) const KEYFRAME_MAGIC: &[u8; 8] = b"MAVKEY01";
const BITRATE_REVISION: u32 = 1;
const KEYFRAME_REVISION: u32 = 1;
const MAX_PAYLOAD_BYTES: u64 = 16 * 1024 * 1024;

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Recipe {
    path: PathBuf,
    stream: usize,
    width_ms: Option<u32>,
    ffmpeg_format_version: u32,
    revision: u32,
}

impl Recipe {
    fn new(path: PathBuf, stream: usize, width_ms: Option<u32>) -> Self {
        let revision = if width_ms.is_some() { BITRATE_REVISION } else { KEYFRAME_REVISION };
        Self { path, stream, width_ms, ffmpeg_format_version: unsafe { ff::avformat_version() }, revision }
    }

    fn file(&self, directory: &Path) -> anyhow::Result<PathBuf> {
        let id = fingerprint(&serde_json::to_vec(self)?);
        let subdirectory = if self.width_ms.is_some() { DIRECTORY } else { KEYFRAME_DIRECTORY };
        Ok(directory.join(subdirectory).join(format!("{id:016x}.bin")))
    }

    fn magic(&self) -> &[u8; 8] {
        if self.width_ms.is_some() { MAGIC } else { KEYFRAME_MAGIC }
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    modified: SystemTime,
}

impl Stamp {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let metadata = path.metadata()?;
        anyhow::ensure!(metadata.is_file(), "not a regular media file");
        Ok(Self { size: metadata.len(), modified: metadata.modified()? })
    }

    fn validate(&self, path: &Path) -> anyhow::Result<()> {
        anyhow::ensure!(&Self::read(path)? == self, "source changed during packet analysis");
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Entry<R> {
    recipe: Recipe,
    stamp: Stamp,
    report: R,
}

#[derive(PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CacheStatus {
    Hit,
    Stored,
    Uncached,
}

#[derive(Serialize)]
pub(crate) struct CachedReport {
    pub(crate) cache_status: CacheStatus,
    #[serde(flatten)]
    pub(crate) report: BitrateReport,
    pub(crate) statistics: Option<BitrateStatistics>,
}

#[derive(Serialize)]
pub(crate) struct CachedKeyframeReport {
    cache_status: CacheStatus,
    #[serde(flatten)]
    pub(super) report: KeyframeReport,
}

impl CachedReport {
    fn new(report: BitrateReport, cache_status: CacheStatus) -> Self {
        let statistics = report.statistics();
        Self { cache_status, report, statistics }
    }
}

fn fingerprint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3))
}

fn load<R: DeserializeOwned>(file: &Path, magic: &[u8; 8]) -> anyhow::Result<Entry<R>> {
    anyhow::ensure!(file.symlink_metadata()?.file_type().is_file(), "invalid analysis cache file");
    let mut reader = File::open(file)?;
    let mut header = [0; 8];
    reader.read_exact(&mut header)?;
    anyhow::ensure!(&header == magic, "invalid analysis cache header");
    let mut checksum = [0; 8];
    reader.read_exact(&mut checksum)?;
    let mut payload = Vec::new();
    reader.take(MAX_PAYLOAD_BYTES + 1).read_to_end(&mut payload)?;
    anyhow::ensure!(payload.len() as u64 <= MAX_PAYLOAD_BYTES, "analysis cache entry too large");
    anyhow::ensure!(u64::from_le_bytes(checksum) == fingerprint(&payload), "damaged analysis cache entry");
    Ok(serde_json::from_slice(&payload)?)
}

fn load_matching<R: DeserializeOwned>(
    file: &Path,
    recipe: &Recipe,
    stamp: &Stamp,
    validate: impl FnOnce(&R) -> bool,
) -> Option<R> {
    let entry = load(file, recipe.magic()).ok()?;
    (entry.recipe == *recipe && entry.stamp == *stamp && validate(&entry.report)).then_some(entry.report)
}

fn matches_bitrate(report: &BitrateReport, stream: usize, width_ms: u32) -> bool {
    report.schema_version == 1
        && report.packets.schema_version == 1
        && report.width_ms == width_ms
        && report.packets.stream_index == stream
}

fn touch(file: &Path) {
    if let Ok(handle) = OpenOptions::new().write(true).open(file) {
        let _ = handle.set_modified(SystemTime::now());
    }
}

/// Read a matching report without opening the media in FFmpeg.
pub(crate) fn load_cached(
    path: &Path,
    stream: usize,
    width_ms: u32,
    directory: &Path,
) -> anyhow::Result<Option<BitrateReport>> {
    validate_bin_width(width_ms)?;
    let recipe = Recipe::new(path.canonicalize()?, stream, Some(width_ms));
    read_cached_report(recipe, directory, |report| matches_bitrate(report, stream, width_ms))
}

pub(crate) fn load_total(
    path: &Path,
    stream_indices: &[usize],
    width_ms: u32,
    directory: &Path,
    checkpoint: impl Fn() -> bool,
) -> anyhow::Result<Option<TotalBitrateReport>> {
    validate_bin_width(width_ms)?;
    anyhow::ensure!(checkpoint(), "packet analysis cancelled");
    let Ok(path) = path.canonicalize() else { return Ok(None) };
    let Ok(stamp) = Stamp::read(&path) else { return Ok(None) };
    let mut total = None;
    let mut seen = HashSet::new();
    let mut used_files = Vec::new();
    for &stream in stream_indices {
        anyhow::ensure!(checkpoint(), "packet analysis cancelled");
        if !seen.insert(stream) {
            return Ok(None);
        }
        let recipe = Recipe::new(path.clone(), stream, Some(width_ms));
        let Ok(file) = recipe.file(directory) else { return Ok(None) };
        let Some(report) = load_matching(&file, &recipe, &stamp, |report| matches_bitrate(report, stream, width_ms))
        else {
            return Ok(None);
        };
        // A per-stream report may fall back to the start of that stream.
        // Combined analysis uses a single origin for every stream.
        let origin = BinOrigin::for_container_start(report.packets.container_start_us);
        let total = total.get_or_insert_with(|| TotalBitrateAccumulator::new(width_ms, origin));
        if report.origin != origin || total.bins.origin != origin {
            return Ok(None);
        }
        let counts = report.packets.counts;
        total.counts.add(counts.payload_bytes, counts.packets)?;
        total.unplaced.add(counts.bytes_without_timestamp, counts.packets_without_timestamp)?;
        for bin in report.bins {
            anyhow::ensure!(checkpoint(), "packet analysis cancelled");
            total.bins.add(bin.index, bin.payload_bytes, bin.packets)?;
        }
        used_files.push(file);
    }
    let Some(total) = total else { return Ok(None) };
    let report = total.finish(stream_indices)?;
    anyhow::ensure!(checkpoint(), "packet analysis cancelled");
    if stamp.validate(&path).is_err() {
        return Ok(None);
    }
    for file in used_files {
        touch(&file);
    }
    Ok(Some(report))
}

fn read_cached_report<R: DeserializeOwned>(
    recipe: Recipe,
    directory: &Path,
    validate: impl FnOnce(&R) -> bool,
) -> anyhow::Result<Option<R>> {
    let stamp = Stamp::read(&recipe.path)?;
    let file = recipe.file(directory)?;
    let Some(report) = load_matching(&file, &recipe, &stamp, validate) else {
        return Ok(None);
    };
    anyhow::ensure!(Stamp::read(&recipe.path)? == stamp, "source changed during analysis cache read");
    touch(&file);
    Ok(Some(report))
}

fn matches_keyframes(report: &KeyframeReport, stream: usize) -> bool {
    report.schema_version == 1
        && report.packets.schema_version == 1
        && report.packets.stream_index == stream
        && matches!(report.packets.media_type, MediaKind::Video)
        && report.keyframe_index.matches_count(report.packets.counts.key_flagged_packets)
}

/// Binds hints to the source revision the caller opened.
pub(crate) struct KeyframeHintSource {
    path: PathBuf,
    stamp: Stamp,
}

impl KeyframeHintSource {
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let path = path.canonicalize().ok()?;
        let stamp = Stamp::read(&path).ok()?;
        Some(Self { path, stamp })
    }

    pub(crate) fn load(&self, stream: usize, directory: &Path) -> Option<super::KeyframeSeekHints> {
        let recipe = Recipe::new(self.path.clone(), stream, None);
        let file = recipe.file(directory).ok()?;
        let report = load_matching(&file, &recipe, &self.stamp, |report| matches_keyframes(report, stream))?;
        if Stamp::read(&self.path).ok()? != self.stamp {
            return None;
        }
        touch(&file);
        report.keyframe_index.seek_hints(report.packets.time_base)
    }
}

/// Read only already-published hints. Extraction never triggers a full scan.
pub(crate) fn load_keyframe_seek_hints(
    path: &Path,
    stream: usize,
    directory: &Path,
) -> Option<super::KeyframeSeekHints> {
    KeyframeHintSource::read(path)?.load(stream, directory)
}

fn save(
    file: &Path,
    entry: &Entry<impl Serialize>,
    can_publish: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let payload = serde_json::to_vec(entry)?;
    anyhow::ensure!(payload.len() as u64 <= MAX_PAYLOAD_BYTES, "analysis cache entry too large");
    let parent = file.parent().context("missing analysis cache directory")?;
    let _guard = CACHE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    create_private_dir(parent)?;
    let temp = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut writer = options.open(&temp)?;
    let result = (|| {
        writer.write_all(entry.recipe.magic())?;
        writer.write_all(&fingerprint(&payload).to_le_bytes())?;
        writer.write_all(&payload)?;
        writer.flush()?;
        drop(writer);
        can_publish()?;
        fs::rename(&temp, file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn store_report(file: &Path, entry: &Entry<impl Serialize>) -> CacheStatus {
    match save(file, entry, || entry.stamp.validate(&entry.recipe.path)) {
        Ok(()) => CacheStatus::Stored,
        Err(err) => {
            log::debug!("could not store packet analysis cache: {err:#}");
            CacheStatus::Uncached
        }
    }
}

pub(in crate::engine) struct BitrateCacheWrite {
    recipe: Recipe,
    stamp: Stamp,
    file: PathBuf,
}

impl BitrateCacheWrite {
    pub(in crate::engine) fn prepare(path: &Path, stream: usize, directory: &Path) -> anyhow::Result<Self> {
        let path = path.canonicalize()?;
        let stamp = Stamp::read(&path)?;
        let recipe = Recipe::new(path, stream, Some(super::DEFAULT_BIN_MS));
        let file = recipe.file(directory)?;
        Ok(Self { recipe, stamp, file })
    }

    pub(in crate::engine) fn publish(self, report: BitrateReport, checkpoint: impl Fn() -> bool) -> anyhow::Result<()> {
        let entry = Entry { recipe: self.recipe, stamp: self.stamp, report };
        save(&self.file, &entry, || {
            anyhow::ensure!(checkpoint(), "packet analysis cancelled");
            anyhow::ensure!(Stamp::read(&entry.recipe.path)? == entry.stamp, "source changed during packet analysis");
            Ok(())
        })
    }
}

pub(crate) fn load_or_scan(
    path: &Path,
    stream: usize,
    width_ms: u32,
    directory: &Path,
    force: bool,
    checkpoint: impl Fn() -> bool,
) -> anyhow::Result<CachedReport> {
    validate_bin_width(width_ms)?;
    let recipe = Recipe::new(path.to_path_buf(), stream, Some(width_ms));
    let (report, status) = load_or_scan_report(
        recipe,
        directory,
        force,
        &checkpoint,
        |path| scan_bitrate(path, stream, width_ms, &checkpoint),
        |report| matches_bitrate(report, stream, width_ms),
    )?;
    Ok(CachedReport::new(report, status))
}

pub(crate) fn load_or_scan_streams(
    path: &Path,
    stream_indices: &[usize],
    width_ms: u32,
    directory: &Path,
    checkpoint: impl Fn() -> bool,
) -> anyhow::Result<Vec<CachedReport>> {
    validate_bin_width(width_ms)?;
    anyhow::ensure!(!stream_indices.is_empty(), "at least one bitrate stream is required");
    let mut seen = HashSet::new();
    for &stream in stream_indices {
        anyhow::ensure!(seen.insert(stream), "stream {stream} was requested more than once");
    }
    anyhow::ensure!(checkpoint(), "packet analysis cancelled");
    let path = path.canonicalize().context("resolve packet analysis source path")?;
    let Ok(stamp) = Stamp::read(&path) else {
        return Ok(scan_bitrate_streams(&path, stream_indices, width_ms, checkpoint)?
            .into_iter()
            .map(|report| CachedReport::new(report, CacheStatus::Uncached))
            .collect());
    };

    let mut missing = Vec::new();
    let mut entries = Vec::with_capacity(stream_indices.len());
    for &stream in stream_indices {
        anyhow::ensure!(checkpoint(), "packet analysis cancelled");
        let recipe = Recipe::new(path.clone(), stream, Some(width_ms));
        let file = recipe.file(directory)?;
        let cached = load_matching(&file, &recipe, &stamp, |report| matches_bitrate(report, stream, width_ms));
        if cached.is_none() {
            missing.push(stream);
        }
        entries.push((recipe, file, cached));
    }
    let mut scanned =
        if missing.is_empty() { Vec::new() } else { scan_bitrate_streams(&path, &missing, width_ms, &checkpoint)? }
            .into_iter();

    stamp.validate(&path)?;
    let mut reports = Vec::with_capacity(entries.len());
    for (recipe, file, cached) in entries {
        anyhow::ensure!(checkpoint(), "packet analysis cancelled");
        if let Some(report) = cached {
            touch(&file);
            reports.push(CachedReport::new(report, CacheStatus::Hit));
        } else {
            let report = scanned.next().context("missing report for a scanned bitrate stream")?;
            let entry = Entry { recipe, stamp: stamp.clone(), report };
            let status = store_report(&file, &entry);
            reports.push(CachedReport::new(entry.report, status));
        }
    }
    stamp.validate(&path)?;
    Ok(reports)
}

pub(crate) fn load_or_scan_keyframes(
    path: &Path,
    stream: usize,
    directory: &Path,
    checkpoint: impl Fn() -> bool,
) -> anyhow::Result<CachedKeyframeReport> {
    let recipe = Recipe::new(path.to_path_buf(), stream, None);
    let (report, cache_status) = load_or_scan_report(
        recipe,
        directory,
        false,
        &checkpoint,
        |path| scan_keyframes(path, stream, &checkpoint),
        |report| matches_keyframes(report, stream),
    )?;
    Ok(CachedKeyframeReport { report, cache_status })
}

fn load_or_scan_report<R: Serialize + DeserializeOwned>(
    mut recipe: Recipe,
    directory: &Path,
    force: bool,
    checkpoint: &impl Fn() -> bool,
    scan: impl FnOnce(&Path) -> anyhow::Result<R>,
    validate: impl FnOnce(&R) -> bool,
) -> anyhow::Result<(R, CacheStatus)> {
    anyhow::ensure!(checkpoint(), "packet analysis cancelled");
    recipe.path = recipe.path.canonicalize().context("resolve packet analysis source path")?;
    let path = recipe.path.clone();
    let Ok(stamp) = Stamp::read(&path) else {
        return Ok((scan(&path)?, CacheStatus::Uncached));
    };
    let file = recipe.file(directory)?;
    if !force && let Some(report) = load_matching(&file, &recipe, &stamp, validate) {
        anyhow::ensure!(checkpoint(), "packet analysis cancelled");
        stamp.validate(&path)?;
        touch(&file);
        return Ok((report, CacheStatus::Hit));
    }

    let report = scan(&path)?;
    let entry = Entry { recipe, stamp, report };
    anyhow::ensure!(checkpoint(), "packet analysis cancelled");
    entry.stamp.validate(&path)?;
    let cache_status = store_report(&file, &entry);
    entry.stamp.validate(&path)?;
    Ok((entry.report, cache_status))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_wav(path: &Path, frames: u32) -> std::io::Result<()> {
        let payload = frames * 2;
        let mut bytes = b"RIFF".to_vec();
        bytes.extend((36 + payload).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes()); // Linear PCM
        bytes.extend(1u16.to_le_bytes()); // Mono
        bytes.extend(8_000u32.to_le_bytes());
        bytes.extend(16_000u32.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(payload.to_le_bytes());
        bytes.resize(44 + payload as usize, 0);
        fs::write(path, bytes)
    }

    #[test]
    fn waveform_writes_the_same_bitrate_report_as_a_packet_scan() -> anyhow::Result<()> {
        use crate::engine::{EngineConfig, waveform};
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = std::env::temp_dir().join(format!("mavplayer-waveform-bitrate-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("source.wav");
            write_wav(&source, 16_000)?;
            let width = super::super::DEFAULT_BIN_MS;
            let expected = serde_json::to_value(scan_bitrate(&source, 0, width, || true)?)?;
            let generate = |progress: &waveform::Progress| {
                waveform::load_or_generate(
                    &source,
                    &EngineConfig::default(),
                    0,
                    &root,
                    false,
                    &AtomicBool::new(false),
                    progress,
                    &|| true,
                )
            };
            let report = || -> anyhow::Result<serde_json::Value> {
                Ok(serde_json::to_value(load_cached(&source, 0, width, &root)?.context("missing bitrate report")?)?)
            };
            let progress = waveform::Progress::default();
            let peaks = generate(&progress)?;
            assert!(progress.generating.load(Ordering::Relaxed));
            assert_eq!(report()?, expected);
            fs::remove_dir_all(root.join(DIRECTORY))?;
            let progress = waveform::Progress::default();
            assert_eq!(generate(&progress)?, peaks);
            assert!(!progress.generating.load(Ordering::Relaxed));
            assert_eq!(report()?, expected);
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&root);
        result?;
        cleanup?;
        Ok(())
    }

    #[test]
    fn combined_bitrate_reuses_only_complete_reports_on_the_container_axis() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mavplayer-combined-bitrate-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("source.wav");
            let width_ms = 1000;
            write_wav(&source, 16_000)?;
            let source = source.canonicalize()?;
            let read = |streams: &[usize]| load_total(&source, streams, width_ms, &root, || true);
            assert!(read(&[0])?.is_none());
            load_or_scan(&source, 0, width_ms, &root, false, || true)?;
            let cached = read(&[0])?.context("expected a cached aggregate")?;
            let scanned = super::super::scan_bitrate_total(&source, &[0], width_ms, || true)?;
            assert_eq!(serde_json::to_value(cached)?, serde_json::to_value(&scanned)?);
            assert!(read(&[0, 1])?.is_none());
            assert!(read(&[0, 0])?.is_none());
            assert!(load_total(&source, &[0], width_ms, &root, || false).is_err());

            // Model a second stream on the same axis, offset by three bins.
            let mut report = load_cached(&source, 0, width_ms, &root)?.context("missing source report")?;
            report.packets.stream_index = 1;
            for bin in &mut report.bins {
                bin.index += 3;
            }
            report.occupied_bin_range = report.occupied_bin_range.map(|range| range.map(|index| index + 3));
            let recipe = Recipe::new(source.clone(), 1, Some(width_ms));
            let file = recipe.file(&root)?;
            let mut entry = Entry { recipe, stamp: Stamp::read(&source)?, report };
            save(&file, &entry, || Ok(()))?;
            let combined = read(&[1, 0])?.context("expected both cached streams")?;
            assert_eq!(combined.stream_indices, vec![1, 0]);
            assert_eq!(combined.occupied_bin_range, Some([0, 4]));
            assert_eq!(combined.packet_count, 2 * scanned.packet_count);
            assert_eq!(combined.payload_bytes, 2 * scanned.payload_bytes);
            assert_eq!(combined.statistics.context("missing statistics")?.empty_interval_count, 1);
            let bins: Vec<_> = combined.bins.iter().map(|bin| (bin.index, bin.payload_bytes, bin.packets)).collect();
            let expected: Vec<_> = [0, 3]
                .into_iter()
                .flat_map(|offset| {
                    scanned.bins.iter().map(move |bin| (bin.index + offset, bin.payload_bytes, bin.packets))
                })
                .collect();
            assert_eq!(bins, expected);

            entry.report.origin = BinOrigin::StreamStart { ticks: 0 };
            save(&file, &entry, || Ok(()))?;
            assert!(read(&[0, 1])?.is_none());
            write_wav(&source, 8_000)?;
            assert!(read(&[0])?.is_none());
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&root);
        result?;
        cleanup?;
        Ok(())
    }

    #[test]
    fn bitrate_cache_reuses_invalidates_repairs_and_clears_reports() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mavplayer-bitrate-cache-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("source.wav");
            let cache = root.join("cache");
            write_wav(&source, 8_000)?;
            let audio_error = load_or_scan_keyframes(&source, 0, &cache, || true).err().unwrap().to_string();
            assert!(audio_error.contains("requires a non-cover video stream"));
            assert!(load_cached(&source, 0, 1000, &cache)?.is_none());
            assert!(load_or_scan_streams(&source, &[0, 1], 1000, &cache, || true).is_err());
            assert!(load_or_scan_streams(&source, &[0], 1000, &cache, || false).is_err());
            assert!(!cache.exists());
            let scan = |width_ms| load_or_scan(&source, 0, width_ms, &cache, false, || true);
            let [initial]: [CachedReport; 1] = load_or_scan_streams(&source, &[0], 1000, &cache, || true)?
                .try_into()
                .ok()
                .context("expected one report")?;
            assert!(initial.cache_status == CacheStatus::Stored);
            assert_eq!(initial.report.packets.counts.payload_bytes, 16_000);
            let hit = scan(1000)?;
            assert!(hit.cache_status == CacheStatus::Hit);
            assert!(load_or_scan_streams(&source, &[0, 0], 1000, &cache, || true).is_err());
            let forced = load_or_scan(&source, 0, 1000, &cache, true, || true)?;
            assert!(forced.cache_status == CacheStatus::Stored);
            assert!(scan(1000)?.cache_status == CacheStatus::Hit);
            let cached = load_cached(&source, 0, 1000, &cache)?.context("missing read-only cache result")?;
            assert_eq!(cached.playback_bins().collect::<Vec<_>>(), initial.report.playback_bins().collect::<Vec<_>>());
            assert_eq!(serde_json::to_value(&initial.statistics)?, serde_json::to_value(&hit.statistics)?);
            let stats = hit.statistics.context("missing statistics on cache hit")?;
            assert_eq!(stats.mean_bits_per_second, 128_000.0);
            assert_eq!(stats.peak_to_mean_ratio, Some(1.0));
            assert!(load_or_scan(&source, 0, 1000, &cache, false, || false).is_err());
            let file = fs::read_dir(cache.join(DIRECTORY))?.next().context("missing cached report")??.path();
            let mut damaged = fs::read(&file)?;
            *damaged.last_mut().expect("nonempty cache entry") ^= 1;
            fs::write(&file, damaged)?;
            assert!(scan(1000)?.cache_status == CacheStatus::Stored);
            assert!(scan(500)?.cache_status == CacheStatus::Stored);
            write_wav(&source, 16_000)?;
            assert!(load_cached(&source, 0, 1000, &cache)?.is_none());
            let changed = scan(1000)?;
            assert!(changed.cache_status == CacheStatus::Stored);
            assert_eq!(changed.report.packets.counts.payload_bytes, 32_000);

            use crate::engine::thumbnails::cache::{Policy, maintain};
            let policy = Policy { directory: cache, days: 0, mb: 0 };
            assert_eq!(maintain(&policy, false)?.count, 2);
            assert_eq!(maintain(&policy, true)?.count, 0);
            assert!(source.is_file());

            let unusable_cache = root.join("unusable-cache");
            fs::write(&unusable_cache, b"not a directory")?;
            let fallback = load_or_scan(&source, 0, 1000, &unusable_cache, false, || true)?;
            assert!(fallback.cache_status == CacheStatus::Uncached);
            assert_eq!(fallback.report.packets.counts.payload_bytes, 32_000);
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&root);
        result?;
        cleanup?;
        Ok(())
    }
}
