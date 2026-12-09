//! Application commands shared by input adapters.
//!
//! The caller resolves the workspace explicitly. Commands operate on it
//! through the library and return data independent of presentation.

use crate::{
    engine::packet_analysis::{
        self, PacketReport, TotalBitrateReport,
        cache::{CachedKeyframeReport, CachedReport},
        export::{BitrateExport, ExportFormat},
    },
    playlist::{
        collections::CollectionId,
        session::{CollectionListItem, Library},
    },
};
use anyhow::Context;
use std::path::Path;

pub(crate) struct CommandContext<'a> {
    pub config: &'a Path,
}

pub(crate) trait Command {
    const ID: &'static str;
    type Output;

    fn execute(self, context: &CommandContext<'_>) -> anyhow::Result<Self::Output>;
}

pub(crate) fn dispatch<C: Command>(context: &CommandContext<'_>, command: C) -> anyhow::Result<C::Output> {
    command.execute(context).with_context(|| format!("Command {} failed", C::ID))
}

pub(crate) struct CreateCollection<'a> {
    pub name: &'a str,
}

impl Command for CreateCollection<'_> {
    const ID: &'static str = "collections.create";
    type Output = CollectionId;

    fn execute(self, context: &CommandContext<'_>) -> anyhow::Result<Self::Output> {
        Ok(Library::create_collection(context.config, self.name)?)
    }
}

pub(crate) struct ListCollections;

impl Command for ListCollections {
    const ID: &'static str = "collections.list";
    type Output = Vec<CollectionListItem>;

    fn execute(self, context: &CommandContext<'_>) -> anyhow::Result<Self::Output> {
        Ok(Library::list_collections(context.config)?)
    }
}

pub(crate) struct ScanPackets<'a> {
    pub path: &'a Path,
    pub stream_index: usize,
}

impl Command for ScanPackets<'_> {
    const ID: &'static str = "analysis.packets.scan";
    type Output = PacketReport;

    fn execute(self, _: &CommandContext<'_>) -> anyhow::Result<Self::Output> {
        packet_analysis::scan(self.path, self.stream_index, || true)
    }
}

pub(crate) struct ScanKeyframes<'a> {
    pub path: &'a Path,
    pub stream_index: usize,
    pub cache_directory: &'a Path,
    pub checkpoint: &'a dyn Fn() -> bool,
}

impl Command for ScanKeyframes<'_> {
    const ID: &'static str = "analysis.keyframes.scan";
    type Output = CachedKeyframeReport;

    fn execute(self, _: &CommandContext<'_>) -> anyhow::Result<Self::Output> {
        packet_analysis::cache::load_or_scan_keyframes(
            self.path,
            self.stream_index,
            self.cache_directory,
            self.checkpoint,
        )
    }
}

pub(crate) struct ScanBitrate<'a> {
    pub path: &'a Path,
    pub stream_index: usize,
    pub width_ms: u32,
    pub cache_directory: &'a Path,
    pub force: bool,
    pub checkpoint: &'a dyn Fn() -> bool,
}

impl Command for ScanBitrate<'_> {
    const ID: &'static str = "analysis.bitrate.generate";
    type Output = CachedReport;

    fn execute(self, _: &CommandContext<'_>) -> anyhow::Result<Self::Output> {
        packet_analysis::cache::load_or_scan(
            self.path,
            self.stream_index,
            self.width_ms,
            self.cache_directory,
            self.force,
            self.checkpoint,
        )
    }
}

pub(crate) struct ScanBitrateStreams<'a> {
    pub path: &'a Path,
    pub stream_indices: &'a [usize],
    pub width_ms: u32,
    pub cache_directory: &'a Path,
}

impl Command for ScanBitrateStreams<'_> {
    const ID: &'static str = "analysis.bitrate.scan_streams";
    type Output = Vec<CachedReport>;

    fn execute(self, _: &CommandContext<'_>) -> anyhow::Result<Self::Output> {
        packet_analysis::cache::load_or_scan_streams(
            self.path,
            self.stream_indices,
            self.width_ms,
            self.cache_directory,
            || true,
        )
    }
}

pub(crate) struct ScanBitrateTotal<'a> {
    pub path: &'a Path,
    pub stream_indices: &'a [usize],
    pub width_ms: u32,
    pub cache_directory: Option<&'a Path>,
    pub checkpoint: &'a dyn Fn() -> bool,
}

impl Command for ScanBitrateTotal<'_> {
    const ID: &'static str = "analysis.bitrate.scan_total";
    type Output = TotalBitrateReport;

    fn execute(self, _: &CommandContext<'_>) -> anyhow::Result<Self::Output> {
        if let Some(directory) = self.cache_directory
            && let Some(report) = packet_analysis::cache::load_total(
                self.path,
                self.stream_indices,
                self.width_ms,
                directory,
                self.checkpoint,
            )?
        {
            return Ok(report);
        }
        packet_analysis::scan_bitrate_total(self.path, self.stream_indices, self.width_ms, self.checkpoint)
    }
}

pub(crate) struct ExportBitrate<'a> {
    pub destination: &'a Path,
    pub format: ExportFormat,
    pub report: BitrateExport<'a>,
}

impl Command for ExportBitrate<'_> {
    const ID: &'static str = "analysis.bitrate.export";
    type Output = ();

    fn execute(self, _: &CommandContext<'_>) -> anyhow::Result<()> {
        if let Ok(source) = self.report.source.canonicalize() {
            anyhow::ensure!(
                !self.destination.canonicalize().is_ok_and(|path| path == source),
                "The export cannot replace the media being analyzed"
            );
        }
        let bytes = self.report.encode(self.format)?;
        crate::playlist::collections::storage::write_atomic(self.destination, &bytes)?;
        Ok(())
    }
}
