//! Streaming packet analysis with timestamps in the selected stream's time base.

use super::av::{self, FormatCtx, Packet, ff};
use super::demux;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

const MAX_BIN_SPAN: i128 = 100_000;
pub(crate) const DEFAULT_BIN_MS: u32 = 1000;

pub(crate) mod cache;
mod keyframes;
pub(crate) use keyframes::KeyframeSeekHints;
#[cfg(test)]
mod random_access;

#[derive(Clone, Copy)]
struct PacketSample {
    pts: Option<i64>,
    dts: Option<i64>,
    duration: Option<i64>,
    bytes: u64,
    flags: i32,
}

impl PacketSample {
    fn from_packet(packet: &Packet) -> Self {
        let timestamp = |ticks| (ticks != av::NOPTS).then_some(ticks);
        Self {
            pts: timestamp(packet.pts()),
            dts: timestamp(packet.dts()),
            duration: (packet.duration() > 0).then_some(packet.duration()),
            bytes: packet.size() as u64,
            flags: unsafe { (*packet.0).flags },
        }
    }

    fn timestamp(self) -> Option<i64> {
        self.pts.or(self.dts)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct PacketCounts {
    packets: u64,
    payload_bytes: u64,
    key_flagged_packets: u64,
    corrupt_flagged_packets: u64,
    packets_without_pts: u64,
    packets_without_dts: u64,
    packets_using_dts: u64,
    packets_without_timestamp: u64,
    bytes_without_timestamp: u64,
    packets_without_duration: u64,
    backward_pts_steps: u64,
    backward_dts_steps: u64,
    earliest_timestamp_ticks: Option<i64>,
    latest_timestamp_ticks: Option<i64>,
    latest_known_end_ticks: Option<i64>,
    shortest_duration_ticks: Option<i64>,
    longest_duration_ticks: Option<i64>,
    largest_forward_dts_gap_ticks: Option<i64>,
    #[serde(skip)]
    previous_pts: Option<i64>,
    #[serde(skip)]
    previous_dts: Option<i64>,
    #[serde(skip)]
    previous_packet_decode_end: Option<i64>,
}

impl PacketCounts {
    fn record(&mut self, sample: PacketSample) -> anyhow::Result<()> {
        self.payload_bytes = self.payload_bytes.checked_add(sample.bytes).context("packet byte count overflow")?;
        self.packets += 1;
        self.key_flagged_packets += u64::from(sample.flags & ff::AV_PKT_FLAG_KEY != 0);
        self.corrupt_flagged_packets += u64::from(sample.flags & ff::AV_PKT_FLAG_CORRUPT != 0);
        self.packets_without_pts += u64::from(sample.pts.is_none());
        self.packets_without_dts += u64::from(sample.dts.is_none());
        self.packets_using_dts += u64::from(sample.pts.is_none() && sample.dts.is_some());
        self.packets_without_duration += u64::from(sample.duration.is_none());
        if let Some(pts) = sample.pts {
            self.backward_pts_steps += u64::from(self.previous_pts.is_some_and(|previous| pts < previous));
            self.previous_pts = Some(pts);
        }
        if let Some(dts) = sample.dts {
            self.backward_dts_steps += u64::from(self.previous_dts.is_some_and(|previous| dts < previous));
            self.previous_dts = Some(dts);
        }
        if let (Some(dts), Some(end)) = (sample.dts, self.previous_packet_decode_end)
            && let Some(gap) = dts.checked_sub(end).filter(|&gap| gap > 0)
        {
            self.largest_forward_dts_gap_ticks =
                Some(self.largest_forward_dts_gap_ticks.map_or(gap, |old| old.max(gap)));
        }
        self.previous_packet_decode_end =
            sample.dts.zip(sample.duration).and_then(|(dts, duration)| dts.checked_add(duration));
        if let Some(duration) = sample.duration {
            self.shortest_duration_ticks = Some(self.shortest_duration_ticks.map_or(duration, |old| old.min(duration)));
            self.longest_duration_ticks = Some(self.longest_duration_ticks.map_or(duration, |old| old.max(duration)));
        }
        if let Some(time) = sample.timestamp() {
            self.earliest_timestamp_ticks = Some(self.earliest_timestamp_ticks.map_or(time, |old| old.min(time)));
            self.latest_timestamp_ticks = Some(self.latest_timestamp_ticks.map_or(time, |old| old.max(time)));
            if let Some(duration) = sample.duration {
                let end = time.checked_add(duration).context("packet timestamp overflow")?;
                self.latest_known_end_ticks = Some(self.latest_known_end_ticks.map_or(end, |old| old.max(end)));
            }
        } else {
            self.packets_without_timestamp += 1;
            self.bytes_without_timestamp += sample.bytes;
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum MediaKind {
    Audio,
    Video,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TimestampPolicy {
    PtsElseDts,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct PacketReport {
    schema_version: u32,
    stream_index: usize,
    stream_id: i32,
    media_type: MediaKind,
    codec: String,
    time_base: [i32; 2],
    container_start_us: Option<i64>,
    stream_start_ticks: Option<i64>,
    timestamp_policy: TimestampPolicy,
    counts: PacketCounts,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct KeyframeReport {
    schema_version: u32,
    packets: PacketReport,
    keyframe_index: keyframes::KeyframeIndex,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BinOrigin {
    ContainerStart { microseconds: i64 },
    StreamStart { ticks: i64 },
    Zero,
}

#[derive(Default)]
struct BinCounts {
    payload_bytes: u64,
    packets: u64,
}

struct BinAccumulator {
    width_ms: u32,
    time_base: [i32; 2],
    origin: BinOrigin,
    bins: BTreeMap<i64, BinCounts>,
}

impl BinAccumulator {
    fn new(report: &PacketReport, width_ms: u32) -> Self {
        let origin = if let Some(microseconds) = report.container_start_us {
            BinOrigin::ContainerStart { microseconds }
        } else if let Some(ticks) = report.stream_start_ticks {
            BinOrigin::StreamStart { ticks }
        } else {
            BinOrigin::Zero
        };
        Self { width_ms, time_base: report.time_base, origin, bins: BTreeMap::new() }
    }

    fn record(&mut self, packet: PacketSample) -> anyhow::Result<()> {
        let Some(timestamp) = packet.timestamp() else { return Ok(()) };
        let [num, den] = self.time_base.map(i128::from);
        let tick_scale = num * 1_000_000;
        let origin = match self.origin {
            BinOrigin::ContainerStart { microseconds } => i128::from(microseconds) * den,
            BinOrigin::StreamStart { ticks } => i128::from(ticks) * tick_scale,
            BinOrigin::Zero => 0,
        };
        let offset = i128::from(timestamp) * tick_scale - origin;
        let index = i64::try_from(offset.div_euclid(i128::from(self.width_ms) * 1000 * den))
            .context("packet time falls outside the supported bin index range")?;
        let first = self.bins.first_key_value().map_or(index, |(&first, _)| first.min(index));
        let last = self.bins.last_key_value().map_or(index, |(&last, _)| last.max(index));
        anyhow::ensure!(
            i128::from(last) - i128::from(first) < MAX_BIN_SPAN,
            "packet timeline exceeds {MAX_BIN_SPAN} bins at this width. Choose a wider interval"
        );
        let bin = self.bins.entry(index).or_default();
        bin.payload_bytes = bin.payload_bytes.checked_add(packet.bytes).context("bin byte count overflow")?;
        bin.packets += 1;
        Ok(())
    }

    fn finish(self, packets: PacketReport) -> BitrateReport {
        let width_ms = self.width_ms;
        let occupied_bin_range =
            self.bins.first_key_value().zip(self.bins.last_key_value()).map(|((&first, _), (&last, _))| [first, last]);
        let bins = self
            .bins
            .into_iter()
            .map(|(index, counts)| BitrateBin {
                index,
                payload_bytes: counts.payload_bytes,
                packets: counts.packets,
                bits_per_second: counts.payload_bytes as f64 * 8_000.0 / f64::from(width_ms),
            })
            .collect();
        BitrateReport { schema_version: 1, packets, width_ms, origin: self.origin, occupied_bin_range, bins }
    }
}

#[derive(Deserialize, Serialize)]
struct BitrateBin {
    index: i64,
    payload_bytes: u64,
    packets: u64,
    bits_per_second: f64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct BitrateReport {
    schema_version: u32,
    packets: PacketReport,
    width_ms: u32,
    origin: BinOrigin,
    occupied_bin_range: Option<[i64; 2]>,
    bins: Vec<BitrateBin>,
}

#[derive(Serialize)]
pub(crate) struct BitrateStatistics {
    interval_ms: u32,
    pub(crate) interval_count: usize,
    pub(crate) empty_interval_count: usize,
    total_encoded_bytes: u64,
    unplaced_bytes: u64,
    pub(crate) mean_bits_per_second: f64,
    pub(crate) min_bits_per_second: f64,
    pub(crate) median_bits_per_second: f64,
    pub(crate) max_bits_per_second: f64,
    pub(crate) p95_bits_per_second: f64,
    p99_bits_per_second: f64,
    population_std_dev_bits_per_second: f64,
    peak_to_mean_ratio: Option<f64>,
}

impl BitrateReport {
    /// Half-open bin intervals in the player's time coordinate.
    pub(crate) fn playback_bins(&self) -> impl Iterator<Item = (f64, f64, f64)> + '_ {
        let width = f64::from(self.width_ms) / 1000.0;
        let [num, den] = self.packets.time_base;
        let offset = match self.origin {
            BinOrigin::StreamStart { ticks } => ticks as f64 * f64::from(num) / f64::from(den),
            _ => 0.0,
        };
        self.bins.iter().map(move |bin| {
            let start = bin.index as f64 * width + offset;
            (start, start + width, bin.bits_per_second)
        })
    }

    fn statistics(&self) -> Option<BitrateStatistics> {
        let [first, last] = self.occupied_bin_range?;
        let span = i128::from(last) - i128::from(first) + 1;
        if !(1..=MAX_BIN_SPAN).contains(&span) || self.width_ms == 0 || self.bins.len() > span as usize {
            return None;
        }
        let interval_count = span as usize;
        let mut rates = vec![0.0; interval_count];
        for bin in &self.bins {
            let offset = usize::try_from(i128::from(bin.index) - i128::from(first)).ok()?;
            *rates.get_mut(offset)? = bin.payload_bytes as f64 * 8_000.0 / f64::from(self.width_ms);
        }
        let mean = rates.iter().sum::<f64>() / interval_count as f64;
        let variance = rates.iter().map(|rate| (rate - mean).powi(2)).sum::<f64>() / interval_count as f64;
        rates.sort_unstable_by(f64::total_cmp);
        let middle = interval_count / 2;
        let median = if interval_count % 2 == 0 { (rates[middle - 1] + rates[middle]) / 2.0 } else { rates[middle] };
        let nearest_rank = |percent: usize| rates[(interval_count * percent).div_ceil(100) - 1];
        let peak = rates[interval_count - 1];
        Some(BitrateStatistics {
            interval_ms: self.width_ms,
            interval_count,
            empty_interval_count: interval_count - self.bins.len(),
            total_encoded_bytes: self.packets.counts.payload_bytes,
            unplaced_bytes: self.packets.counts.bytes_without_timestamp,
            mean_bits_per_second: mean,
            min_bits_per_second: rates[0],
            median_bits_per_second: median,
            max_bits_per_second: peak,
            p95_bits_per_second: nearest_rank(95),
            p99_bits_per_second: nearest_rank(99),
            population_std_dev_bits_per_second: variance.sqrt(),
            peak_to_mean_ratio: (mean > 0.0).then(|| peak / mean),
        })
    }
}

pub(crate) fn scan(path: &Path, stream_index: usize, checkpoint: impl Fn() -> bool) -> anyhow::Result<PacketReport> {
    Ok(scan_impl(path, stream_index, None, None, checkpoint)?.0)
}

pub(crate) fn scan_bitrate(
    path: &Path,
    stream_index: usize,
    width_ms: u32,
    checkpoint: impl Fn() -> bool,
) -> anyhow::Result<BitrateReport> {
    validate_bin_width(width_ms)?;
    let (report, bins) = scan_impl(path, stream_index, Some(width_ms), None, checkpoint)?;
    Ok(bins.expect("bitrate bins requested").finish(report))
}

pub(crate) fn scan_keyframes(
    path: &Path,
    stream_index: usize,
    checkpoint: impl Fn() -> bool,
) -> anyhow::Result<KeyframeReport> {
    let mut collector = keyframes::KeyframeCollector::default();
    let (packets, _) = scan_impl(path, stream_index, None, Some(&mut collector), &checkpoint)?;
    let keyframe_index = collector.finish();
    anyhow::ensure!(checkpoint(), "packet analysis cancelled");
    Ok(KeyframeReport { schema_version: 1, packets, keyframe_index })
}

fn validate_bin_width(width_ms: u32) -> anyhow::Result<()> {
    anyhow::ensure!((1..=60_000).contains(&width_ms), "bin width must be 1 to 60000 milliseconds");
    Ok(())
}

fn packet_report(input: &FormatCtx, stream_index: usize) -> anyhow::Result<PacketReport> {
    anyhow::ensure!(stream_index < input.nb_streams(), "stream index {stream_index} is out of range");
    let stream = unsafe { &*input.stream(stream_index) };
    let params = unsafe { &*stream.codecpar };
    let media_type = match params.codec_type {
        ff::AVMediaType::AVMEDIA_TYPE_VIDEO if stream.disposition & ff::AV_DISPOSITION_ATTACHED_PIC == 0 => {
            MediaKind::Video
        }
        ff::AVMediaType::AVMEDIA_TYPE_AUDIO => MediaKind::Audio,
        _ => anyhow::bail!("stream {stream_index} must be audio or non-cover video"),
    };
    let tb = stream.time_base;
    anyhow::ensure!(tb.num > 0 && tb.den > 0, "invalid stream time base");
    let timestamp = |ticks| (ticks != av::NOPTS).then_some(ticks);
    Ok(PacketReport {
        schema_version: 1,
        stream_index,
        stream_id: stream.id,
        media_type,
        codec: av::codec_name(params.codec_id),
        time_base: [tb.num, tb.den],
        container_start_us: timestamp(input.get().start_time),
        stream_start_ticks: timestamp(stream.start_time),
        timestamp_policy: TimestampPolicy::PtsElseDts,
        counts: PacketCounts::default(),
    })
}

pub(super) struct BitrateAccumulator {
    report: PacketReport,
    bins: BinAccumulator,
}

impl BitrateAccumulator {
    pub(super) fn new(input: &FormatCtx, stream: usize) -> anyhow::Result<Self> {
        let report = packet_report(input, stream)?;
        let bins = BinAccumulator::new(&report, DEFAULT_BIN_MS);
        Ok(Self { report, bins })
    }

    pub(super) fn record(&mut self, packet: &Packet) -> anyhow::Result<()> {
        let sample = PacketSample::from_packet(packet);
        self.report.counts.record(sample)?;
        self.bins.record(sample)
    }

    pub(super) fn finish(self) -> anyhow::Result<BitrateReport> {
        anyhow::ensure!(self.report.counts.packets > 0, "no packets found for bitrate analysis");
        Ok(self.bins.finish(self.report))
    }
}

fn scan_impl(
    path: &Path,
    stream_index: usize,
    width_ms: Option<u32>,
    mut keyframes: Option<&mut keyframes::KeyframeCollector>,
    checkpoint: impl Fn() -> bool,
) -> anyhow::Result<(PacketReport, Option<BinAccumulator>)> {
    anyhow::ensure!(path.is_file(), "packet analysis requires a regular media file");
    anyhow::ensure!(checkpoint(), "packet analysis cancelled");
    let input = demux::open_packet_input(path)?;
    let mut report = packet_report(&input, stream_index)?;
    anyhow::ensure!(
        keyframes.is_none() || matches!(report.media_type, MediaKind::Video),
        "keyframe analysis requires a non-cover video stream"
    );
    let mut bins = width_ms.map(|width| BinAccumulator::new(&report, width));
    let mut packet = Packet::new();
    loop {
        anyhow::ensure!(checkpoint(), "packet analysis cancelled");
        let result = unsafe { ff::av_read_frame(input.0, packet.0) };
        if result == ff::AVERROR_EOF {
            break;
        }
        av::check(result, "read media packet")?;
        if packet.stream_index() as usize == stream_index {
            let sample = PacketSample::from_packet(&packet);
            report.counts.record(sample)?;
            if let Some(keyframes) = &mut keyframes {
                keyframes.record(sample);
            }
            if let Some(bins) = &mut bins {
                bins.record(sample)?;
            }
        }
        packet.unref();
    }
    anyhow::ensure!(checkpoint(), "packet analysis cancelled");
    anyhow::ensure!(report.counts.packets > 0, "no packets found for stream {stream_index}");
    Ok((report, bins))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_bins_preserve_boundaries_sparse_gaps_and_byte_counts() -> anyhow::Result<()> {
        let mut bins = BinAccumulator {
            width_ms: 10,
            time_base: [1, 30_000],
            origin: BinOrigin::ContainerStart { microseconds: 500 },
            bins: BTreeMap::new(),
        };
        let sample = |pts, dts, bytes| PacketSample { pts, dts, bytes, duration: None, flags: 0 };
        for packet in [
            sample(Some(315), Some(14), 20),
            sample(Some(14), None, 4),
            sample(None, Some(15), 8),
            sample(None, None, 5),
            sample(Some(915), None, 3),
            sample(Some(314), None, 12),
        ] {
            bins.record(packet)?;
        }
        let actual: Vec<_> = bins.bins.iter().map(|(&i, bin)| (i, bin.payload_bytes, bin.packets)).collect();
        assert_eq!(actual, [(-1, 4, 1), (0, 20, 2), (1, 20, 1), (3, 3, 1)]);
        assert!(bins.record(sample(Some(30_000_015), None, 1)).is_err());
        assert_eq!(bins.bins.len(), 4);
        let report = bins.finish(PacketReport {
            schema_version: 1,
            stream_index: 0,
            stream_id: 0,
            media_type: MediaKind::Video,
            codec: "synthetic".into(),
            time_base: [1, 30_000],
            container_start_us: Some(500),
            stream_start_ticks: None,
            timestamp_policy: TimestampPolicy::PtsElseDts,
            counts: PacketCounts { payload_bytes: 52, bytes_without_timestamp: 5, ..Default::default() },
        });
        let stats = report.statistics().context("missing bitrate statistics")?;
        assert_eq!((stats.interval_count, stats.empty_interval_count), (5, 1));
        assert_eq!((stats.total_encoded_bytes, stats.unplaced_bytes), (52, 5));
        assert_eq!(stats.mean_bits_per_second, 7520.0);
        assert_eq!(stats.min_bits_per_second, 0.0);
        assert_eq!(stats.median_bits_per_second, 3200.0);
        assert_eq!(stats.max_bits_per_second, 16_000.0);
        assert_eq!(stats.p95_bits_per_second, 16_000.0);
        assert_eq!(stats.p99_bits_per_second, 16_000.0);
        Ok(())
    }

    #[test]
    fn packet_analysis_reports_reordering_fallback_and_missing_timestamps() -> anyhow::Result<()> {
        let mut counts = PacketCounts::default();
        for (pts, dts, duration, bytes, flags) in [
            (Some(4), Some(-2), Some(2), 30, ff::AV_PKT_FLAG_KEY),
            (Some(0), Some(0), Some(1), 20, 0),
            (None, Some(2), None, 10, 0),
            (None, None, None, 5, ff::AV_PKT_FLAG_CORRUPT),
            (Some(10), Some(1), None, 8, 0),
        ] {
            counts.record(PacketSample { pts, dts, duration, bytes, flags })?;
        }
        assert_eq!((counts.packets, counts.payload_bytes), (5, 73));
        assert_eq!((counts.key_flagged_packets, counts.corrupt_flagged_packets), (1, 1));
        assert_eq!(
            (counts.packets_using_dts, counts.packets_without_timestamp, counts.bytes_without_timestamp),
            (1, 1, 5)
        );
        assert_eq!((counts.backward_pts_steps, counts.backward_dts_steps), (1, 1));
        assert_eq!((counts.shortest_duration_ticks, counts.longest_duration_ticks), (Some(1), Some(2)));
        assert_eq!(counts.largest_forward_dts_gap_ticks, Some(1));
        assert_eq!(
            (counts.earliest_timestamp_ticks, counts.latest_timestamp_ticks, counts.latest_known_end_ticks),
            (Some(0), Some(10), Some(6))
        );
        Ok(())
    }
}
