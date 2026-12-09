use super::{BitrateRange, BitrateTimeline, MAX_BIN_SPAN};

const HISTOGRAM_BANDS: usize = 16;

pub(crate) struct BitrateCharts {
    histogram: [usize; HISTOGRAM_BANDS],
    pub(crate) max_bits_per_second: f64,
    pub(crate) interval_seconds: f64,
    pub(crate) total_bytes: u64,
    cumulative: Vec<(f64, u64)>,
}

impl BitrateCharts {
    pub(crate) fn histogram(&self) -> &[usize] {
        if self.max_bits_per_second == 0.0 { &self.histogram[..1] } else { &self.histogram }
    }

    pub(crate) fn cumulative_at(&self, seconds: f64) -> u64 {
        let end = self.cumulative.partition_point(|&(time, _)| time <= seconds);
        end.checked_sub(1).map_or(0, |index| self.cumulative[index].1)
    }
}

impl BitrateTimeline {
    pub(crate) fn charts(&self, range: Option<&BitrateRange>) -> Option<BitrateCharts> {
        let [first, last] = self.bin_indices(range)?;
        let span = i128::from(last) - i128::from(first) + 1;
        if !(1..=MAX_BIN_SPAN).contains(&span) || self.width_ms == 0 {
            return None;
        }
        let from = self.bins.partition_point(|bin| bin.index < first);
        let to = self.bins.partition_point(|bin| bin.index <= last);
        let bins = &self.bins[from..to];
        let peak_bytes = bins.iter().map(|bin| bin.payload_bytes).max().unwrap_or(0);
        let mut histogram = [0; HISTOGRAM_BANDS];
        histogram[0] = (span as usize).checked_sub(bins.len())?;
        let interval_seconds = f64::from(self.width_ms) / 1000.0;
        let mut cumulative = Vec::with_capacity(bins.len());
        let mut total_bytes = 0u64;
        for bin in bins {
            let band = (u128::from(bin.payload_bytes) * HISTOGRAM_BANDS as u128 / u128::from(peak_bytes.max(1)))
                .min((HISTOGRAM_BANDS - 1) as u128) as usize;
            histogram[band] += 1;
            total_bytes = total_bytes.checked_add(bin.payload_bytes)?;
            let end = self.offset + (bin.index as f64 + 1.0) * interval_seconds;
            cumulative.push((end, total_bytes));
        }
        Some(BitrateCharts {
            histogram,
            max_bits_per_second: peak_bytes as f64 * 8_000.0 / f64::from(self.width_ms),
            interval_seconds,
            total_bytes,
            cumulative,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::packet_analysis::BitrateBin;
    use anyhow::Context;

    #[test]
    fn bitrate_charts_count_gaps_and_restart_the_sum_at_the_selected_range() -> anyhow::Result<()> {
        let bin = |index, payload_bytes| BitrateBin { index, payload_bytes, packets: 1, bits_per_second: 0.0 };
        let timeline = BitrateTimeline {
            width_ms: 1000,
            offset: 0.25,
            bins: vec![bin(-1, 200), bin(1, 800), bin(2, 400), bin(4, 800)],
        };
        let charts = timeline.charts(None).context("missing whole-report charts")?;
        let histogram = charts.histogram();
        assert_eq!(histogram.iter().sum::<usize>(), 6);
        assert_eq!((histogram[0], histogram[4], histogram[8], histogram[15]), (2, 1, 1, 2));
        assert_eq!(charts.max_bits_per_second, 6400.0);
        assert_eq!(charts.total_bytes, 2200);
        assert_eq!(charts.cumulative_at(0.249), 0);
        assert_eq!(charts.cumulative_at(0.25), 200);
        assert_eq!(charts.cumulative_at(2.249), 200);
        assert_eq!(charts.cumulative_at(2.25), 1000);
        assert_eq!(charts.cumulative_at(5.25), 2200);

        let selection = timeline.range(0.9, 3.25).context("missing range")?;
        let charts = timeline.charts(Some(&selection)).context("missing selected charts")?;
        assert_eq!(charts.histogram().iter().sum::<usize>(), 3);
        assert_eq!((charts.histogram()[0], charts.histogram()[8], charts.histogram()[15]), (1, 1, 1));
        assert_eq!(charts.total_bytes, 1200);
        assert_eq!(charts.cumulative_at(1.25), 0);
        assert_eq!(charts.cumulative_at(2.25), 800);
        assert_eq!(charts.cumulative_at(3.25), 1200);

        let gap = timeline.range(3.25, 4.25).context("missing gap range")?;
        let charts = timeline.charts(Some(&gap)).context("missing gap charts")?;
        assert_eq!(charts.histogram(), [1]);
        assert_eq!(charts.total_bytes, 0);
        assert_eq!(charts.cumulative_at(4.25), 0);
        Ok(())
    }
}
