use super::{BitrateRange, BitrateStatistics, BitrateTimeline};
use serde::Serialize;
use std::{io::Write, path::Path};

#[derive(Clone, Copy)]
pub(crate) enum ExportFormat {
    Csv,
    Json,
}

impl ExportFormat {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }
}

pub(crate) struct BitrateExport<'a> {
    pub(crate) source: &'a Path,
    pub(crate) stream_indices: &'a [usize],
    pub(crate) combined: bool,
    pub(crate) timeline: &'a BitrateTimeline,
    pub(crate) full_statistics: &'a BitrateStatistics,
    pub(crate) range: Option<&'a BitrateRange>,
}

#[derive(Serialize)]
struct ExportBin {
    index: i64,
    start_seconds: f64,
    end_seconds: f64,
    packet_count: u64,
    payload_bytes: u64,
    bits_per_second: f64,
}

impl BitrateExport<'_> {
    fn bins(&self) -> impl Iterator<Item = ExportBin> + '_ {
        let timeline = self.timeline;
        let indices = timeline.bin_indices(self.range);
        let width = f64::from(timeline.width_ms) / 1000.0;
        indices.into_iter().flat_map(move |[first, last]| {
            let start = timeline.bins.partition_point(|bin| bin.index < first);
            let mut occupied = timeline.bins[start..].iter().peekable();
            (first..=last).map(move |index| {
                let (packet_count, payload_bytes) =
                    occupied.next_if(|bin| bin.index == index).map_or((0, 0), |bin| (bin.packets, bin.payload_bytes));
                let start_seconds = index as f64 * width + timeline.offset;
                ExportBin {
                    index,
                    start_seconds,
                    end_seconds: start_seconds + width,
                    packet_count,
                    payload_bytes,
                    bits_per_second: payload_bytes as f64 * 8_000.0 / f64::from(timeline.width_ms),
                }
            })
        })
    }

    pub(crate) fn encode(&self, format: ExportFormat) -> anyhow::Result<Vec<u8>> {
        let mode = if self.combined { "combined" } else { "single_stream" };
        let scope = if self.range.is_some() { "selected_range" } else { "whole_report" };
        let width_ms = self.timeline.width_ms;
        let mut bytes = Vec::new();
        match format {
            ExportFormat::Csv => {
                let streams = self.stream_indices.iter().map(usize::to_string).collect::<Vec<_>>().join("|");
                writeln!(
                    bytes,
                    "mode,scope,stream_indices,bin_width_ms,index,start_seconds,end_seconds,packet_count,payload_bytes,bits_per_second\r"
                )?;
                for bin in self.bins() {
                    writeln!(
                        bytes,
                        "{mode},{scope},{streams},{width_ms},{},{},{},{},{},{}\r",
                        bin.index,
                        bin.start_seconds,
                        bin.end_seconds,
                        bin.packet_count,
                        bin.payload_bytes,
                        bin.bits_per_second,
                    )?;
                }
            }
            ExportFormat::Json => {
                #[derive(Serialize)]
                struct Report<'a> {
                    schema_version: u32,
                    source_name: String,
                    mode: &'static str,
                    scope: &'static str,
                    stream_indices: &'a [usize],
                    bin_width_ms: u32,
                    bin_zero_seconds: f64,
                    timestamp_policy: &'static str,
                    selected_range_seconds: Option<[f64; 2]>,
                    statistics: &'a BitrateStatistics,
                    bins: Vec<ExportBin>,
                }
                let source_name = self.source.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let report = Report {
                    schema_version: 1,
                    source_name,
                    mode,
                    scope,
                    stream_indices: self.stream_indices,
                    bin_width_ms: width_ms,
                    bin_zero_seconds: self.timeline.offset,
                    timestamp_policy: "pts_else_dts",
                    selected_range_seconds: self.range.map(|range| [range.start, range.end]),
                    statistics: self.range.map_or(self.full_statistics, |range| &range.statistics),
                    bins: self.bins().collect(),
                };
                serde_json::to_writer_pretty(&mut bytes, &report)?;
                writeln!(bytes)?;
            }
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{CommandContext, ExportBitrate, dispatch};

    #[test]
    fn bitrate_export_keeps_the_range_scope_and_zero_fills_gaps() -> anyhow::Result<()> {
        use super::super::{BitrateBin, bitrate_statistics};
        use anyhow::Context;
        use std::fs;

        let root = std::env::temp_dir().join(format!("mavplayer-bitrate-export-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let source = root.join("source, clip.mkv");
            fs::write(&source, b"source data")?;
            let timeline = BitrateTimeline {
                width_ms: 1000,
                offset: 0.25,
                bins: vec![
                    BitrateBin { index: -1, payload_bytes: 10, packets: 1, bits_per_second: 80.0 },
                    BitrateBin { index: 1, payload_bytes: 30, packets: 2, bits_per_second: 240.0 },
                    BitrateBin { index: 2, payload_bytes: 100, packets: 1, bits_per_second: 800.0 },
                ],
            };
            let full_statistics = bitrate_statistics(1000, Some([-1, 2]), &timeline.bins, 145, 5)
                .context("missing full report statistics")?;
            let range = timeline.range(-0.2, 1.6).context("missing selected range")?;
            let report = |range| BitrateExport {
                source: &source,
                stream_indices: &[2, 0],
                combined: true,
                timeline: &timeline,
                full_statistics: &full_statistics,
                range,
            };
            let selected = report(Some(&range));
            let csv = String::from_utf8(selected.encode(ExportFormat::Csv)?)?;
            assert_eq!(
                csv.lines().skip(1).collect::<Vec<_>>(),
                [
                    "combined,selected_range,2|0,1000,-1,-0.75,0.25,1,10,80",
                    "combined,selected_range,2|0,1000,0,0.25,1.25,0,0,0",
                    "combined,selected_range,2|0,1000,1,1.25,2.25,2,30,240",
                ]
            );
            let context = CommandContext { config: &root };
            let output = root.join("bitrate.json");
            dispatch(&context, ExportBitrate { destination: &output, format: ExportFormat::Json, report: selected })?;
            let json: serde_json::Value = serde_json::from_slice(&fs::read(output)?)?;
            assert_eq!(json["source_name"], "source, clip.mkv");
            assert_eq!(json["stream_indices"], serde_json::json!([2, 0]));
            assert_eq!(json["selected_range_seconds"], serde_json::json!([-0.75, 2.25]));
            assert_eq!(json["statistics"]["total_encoded_bytes"], 40);
            assert_eq!(json["bins"][1]["payload_bytes"], 0);
            let whole: serde_json::Value = serde_json::from_slice(&report(None).encode(ExportFormat::Json)?)?;
            assert_eq!(whole["scope"], "whole_report");
            assert_eq!(whole["statistics"]["unplaced_bytes"], 5);
            assert_eq!(whole["bins"].as_array().context("missing exported bins")?.len(), 4);
            assert!(
                dispatch(
                    &context,
                    ExportBitrate { destination: &source, format: ExportFormat::Csv, report: report(None) },
                )
                .is_err()
            );
            assert_eq!(fs::read(&source)?, b"source data");
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&root);
        result?;
        cleanup?;
        Ok(())
    }
}
