//! Candidate keyframe positions from demuxer packet flags.

use super::{PacketSample, ff};
use serde::{Deserialize, Serialize};

const MAX_INDEX_ENTRIES: usize = 100_000;

#[derive(Serialize, Deserialize)]
pub(super) struct KeyPacket {
    pub(super) pts_ticks: Option<i64>,
    pub(super) dts_ticks: Option<i64>,
    pub(super) corrupt: bool,
}

impl KeyPacket {
    fn timestamp(&self) -> Option<i64> {
        self.pts_ticks.or(self.dts_ticks)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct GapStatistics {
    gap_count: usize,
    min_ticks: u64,
    max_ticks: u64,
    mean_ticks: f64,
    median_ticks: f64,
}

#[derive(Serialize, Deserialize)]
pub(super) struct KeyframeIndex {
    key_packets_without_timestamp: u64,
    omitted_key_packets: u64,
    distinct_timestamps: usize,
    gap_statistics: Option<GapStatistics>,
    pub(super) key_packets: Vec<KeyPacket>,
}

impl KeyframeIndex {
    pub(super) fn matches_count(&self, count: u64) -> bool {
        self.key_packets.len() <= MAX_INDEX_ENTRIES
            && self.key_packets.iter().all(|packet| packet.timestamp().is_some())
            && self
                .key_packets_without_timestamp
                .checked_add(self.omitted_key_packets)
                .and_then(|total| total.checked_add(self.key_packets.len() as u64))
                == Some(count)
    }

    pub(super) fn seek_hints(&self, time_base: [i32; 2]) -> Option<KeyframeSeekHints> {
        if self.omitted_key_packets != 0 || self.key_packets_without_timestamp != 0 {
            return None;
        }
        let mut previous: Option<i64> = None;
        let mut windows = Vec::new();
        for packet in &self.key_packets {
            let pts = packet.pts_ticks?;
            if packet.corrupt || previous.is_some_and(|earlier| earlier >= pts) {
                return None;
            }
            if let (Some(anchor), Some(dts)) = (previous, packet.dts_ticks)
                && let Some(start) = anchor.checked_add(1).map(|start| start.max(dts))
                && start < pts
            {
                windows.push(LeadingWindow { start, end: pts, anchor });
            }
            previous = Some(pts);
        }
        (!windows.is_empty()).then_some(KeyframeSeekHints { time_base, windows })
    }
}

struct LeadingWindow {
    start: i64,
    end: i64,
    anchor: i64,
}

/// A PTS-DTS interval is a conservative hint that leading pictures could be
/// lost on a cold seek. It does not classify the codec's recovery points.
pub(crate) struct KeyframeSeekHints {
    time_base: [i32; 2],
    windows: Vec<LeadingWindow>,
}

impl KeyframeSeekHints {
    pub(crate) fn earlier_seek_ticks(&self, target: i64, time_base: [i32; 2]) -> Option<i64> {
        if self.time_base != time_base {
            return None;
        }
        let index = self.windows.partition_point(|window| window.end <= target);
        let window = self.windows.get(index)?;
        (target >= window.start).then_some(window.anchor)
    }
}

pub(super) struct KeyframeCollector {
    entries: Vec<KeyPacket>,
    without_timestamp: u64,
    omitted: u64,
    limit: usize,
}

impl Default for KeyframeCollector {
    fn default() -> Self {
        Self { entries: Vec::new(), without_timestamp: 0, omitted: 0, limit: MAX_INDEX_ENTRIES }
    }
}

impl KeyframeCollector {
    pub(super) fn record(&mut self, packet: PacketSample) {
        if packet.flags & ff::AV_PKT_FLAG_KEY == 0 {
            return;
        }
        if packet.timestamp().is_none() {
            self.without_timestamp += 1;
            return;
        }
        if self.entries.len() == self.limit {
            self.omitted += 1;
            return;
        }
        self.entries.push(KeyPacket {
            pts_ticks: packet.pts,
            dts_ticks: packet.dts,
            corrupt: packet.flags & ff::AV_PKT_FLAG_CORRUPT != 0,
        });
    }

    pub(super) fn finish(self) -> KeyframeIndex {
        let mut timestamps: Vec<_> = self.entries.iter().filter_map(KeyPacket::timestamp).collect();
        timestamps.sort_unstable();
        timestamps.dedup();
        let mut gaps: Vec<_> = timestamps.windows(2).map(|pair| pair[1].abs_diff(pair[0])).collect();
        gaps.sort_unstable();
        let count = gaps.len();
        let gap_statistics = gaps.first().map(|&min_ticks| GapStatistics {
            gap_count: count,
            min_ticks,
            max_ticks: gaps[count - 1],
            mean_ticks: (gaps.iter().map(|&gap| u128::from(gap)).sum::<u128>()) as f64 / count as f64,
            median_ticks: (gaps[(count - 1) / 2] as f64 + gaps[count / 2] as f64) / 2.0,
        });
        KeyframeIndex {
            key_packets_without_timestamp: self.without_timestamp,
            omitted_key_packets: self.omitted,
            distinct_timestamps: timestamps.len(),
            gap_statistics,
            key_packets: self.entries,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_hints_cover_only_the_leading_interval_for_a_complete_ordered_index() {
        let packet =
            |pts, dts| PacketSample { pts: Some(pts), dts, flags: ff::AV_PKT_FLAG_KEY, duration: None, bytes: 1 };
        let mut collector = KeyframeCollector::default();
        for point in [packet(0, None), packet(100, Some(80)), packet(110, Some(75)), packet(300, None)] {
            collector.record(point);
        }
        let mut index = collector.finish();
        let time_base = [1, 1000];
        let hints = index.seek_hints(time_base).unwrap();
        for (target, anchor) in
            [(79, None), (80, Some(0)), (99, Some(0)), (100, None), (101, Some(100)), (110, None), (299, None)]
        {
            assert_eq!(hints.earlier_seek_ticks(target, time_base), anchor);
        }
        assert_eq!(hints.earlier_seek_ticks(80, [1, 100]), None);
        index.omitted_key_packets = 1;
        assert!(index.seek_hints(time_base).is_none());
        index.omitted_key_packets = 0;
        index.key_packets[2].pts_ticks = Some(100);
        assert!(index.seek_hints(time_base).is_none());
        index.key_packets[2].pts_ticks = None;
        assert!(index.seek_hints(time_base).is_none());
    }

    #[test]
    fn keyframe_index_preserves_packet_order_and_measures_sorted_distinct_times() {
        let mut collector = KeyframeCollector { limit: 4, ..Default::default() };
        let key = ff::AV_PKT_FLAG_KEY;
        for (pts, dts, flags) in [
            (Some(20), Some(5), key),
            (Some(1), Some(1), 0),
            (None, Some(-5), key | ff::AV_PKT_FLAG_CORRUPT),
            (Some(20), Some(6), key),
            (Some(4), Some(-1), key),
            (Some(44), Some(30), key),
            (None, None, key),
        ] {
            collector.record(PacketSample { pts, dts, flags, duration: None, bytes: 1 });
        }
        let index = collector.finish();
        let times: Vec<_> = index.key_packets.iter().map(KeyPacket::timestamp).collect();
        assert_eq!(times, [Some(20), Some(-5), Some(20), Some(4)]);
        assert_eq!(index.key_packets[0].dts_ticks, Some(5));
        assert!(index.key_packets[1].corrupt);
        assert_eq!(
            (index.key_packets_without_timestamp, index.omitted_key_packets, index.distinct_timestamps),
            (1, 1, 3)
        );
        let stats = index.gap_statistics.unwrap();
        assert_eq!((stats.gap_count, stats.min_ticks, stats.max_ticks), (2, 9, 16));
        assert_eq!((stats.mean_ticks, stats.median_ticks), (12.5, 12.5));
        assert!(KeyframeCollector::default().finish().gap_statistics.is_none());
    }
}
