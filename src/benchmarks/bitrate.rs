use crate::{
    commands::{CommandContext, ScanBitrate, dispatch},
    engine::packet_analysis::{DEFAULT_BIN_MS, cache::CacheStatus},
};
use anyhow::{Context, ensure};
use serde::Serialize;
use std::{
    cell::Cell,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const REPEATS: usize = 12;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Anchor {
    BeforeOpen,
    BeforePacketLoop,
}

impl Anchor {
    fn checkpoint(self) -> usize {
        // The cached command checks once before source metadata, then the
        // scanner checks before FFmpeg open/probe and before each packet read.
        match self {
            Self::BeforeOpen => 2,
            Self::BeforePacketLoop => 3,
        }
    }

    fn delay(self) -> Duration {
        Duration::from_millis(match self {
            Self::BeforeOpen => 1,
            Self::BeforePacketLoop => 20,
        })
    }
}

#[derive(Serialize)]
struct Sample {
    source: &'static str,
    anchor: Anchor,
    requested_delay_ms: u128,
    actual_delay_ms: f64,
    return_after_cancel_ms: f64,
}

fn scan(path: &Path, stream_index: usize, root: &Path, checkpoint: &dyn Fn() -> bool) -> anyhow::Result<CacheStatus> {
    let report = dispatch(
        &CommandContext { config: root },
        ScanBitrate {
            path,
            stream_index,
            width_ms: DEFAULT_BIN_MS,
            cache_directory: &root.join("cache"),
            force: false,
            checkpoint,
        },
    )?;
    Ok(report.cache_status)
}

fn measure(source: &'static str, path: &Path, stream: usize, root: &Path, anchor: Anchor) -> anyhow::Result<Sample> {
    let stop = AtomicBool::new(false);
    let (ready, wait_for_anchor) = mpsc::sync_channel(1);
    thread::scope(|scope| {
        let worker_stop = &stop;
        let worker = scope.spawn(move || {
            let checkpoints = Cell::new(0);
            let result = scan(path, stream, root, &|| {
                let count = checkpoints.get() + 1;
                checkpoints.set(count);
                if count == anchor.checkpoint() {
                    let _ = ready.send(Instant::now());
                }
                !worker_stop.load(Ordering::Relaxed)
            });
            (Instant::now(), result)
        });
        let anchor_at = wait_for_anchor.recv_timeout(Duration::from_secs(30));
        if anchor_at.is_ok() {
            thread::sleep(anchor.delay());
        }
        let cancel_at = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let (returned_at, result) = worker.join().expect("join bitrate benchmark worker");
        let anchor_at = anchor_at.context("wait for bitrate scan checkpoint")?;
        let Err(error) = result else {
            anyhow::bail!("scan finished before cancellation; use a larger source");
        };
        ensure!(error.root_cause().to_string() == "packet analysis cancelled", "expected cancellation, got {error:#}");
        ensure!(!root.join("cache").exists(), "cancelled scan created a cache");
        Ok(Sample {
            source,
            anchor,
            requested_delay_ms: anchor.delay().as_millis(),
            actual_delay_ms: (cancel_at - anchor_at).as_secs_f64() * 1000.,
            return_after_cancel_ms: (returned_at - cancel_at).as_secs_f64() * 1000.,
        })
    })
}

fn run(sources: &[(&'static str, PathBuf)], stream: usize, root: &Path) -> anyhow::Result<Vec<Sample>> {
    let mut samples = Vec::new();
    for iteration in 0..REPEATS {
        for offset in 0..sources.len() {
            let (label, path) = &sources[(offset + iteration) % sources.len()];
            for anchor in [Anchor::BeforeOpen, Anchor::BeforePacketLoop] {
                samples.push(measure(label, path, stream, root, anchor)?);
            }
        }
    }
    for (_, path) in sources {
        ensure!(scan(path, stream, root, &|| true)? == CacheStatus::Stored, "retry did not publish the report");
        ensure!(scan(path, stream, root, &|| true)? == CacheStatus::Hit, "retry report was not reusable");
    }
    Ok(samples)
}

#[test]
#[ignore = "requires MAV_BENCH_MEDIA and MAV_BENCH_OUTPUT; run explicitly in release mode"]
fn benchmark_bitrate_cancellation() -> anyhow::Result<()> {
    let media = PathBuf::from(std::env::var_os("MAV_BENCH_MEDIA").context("set MAV_BENCH_MEDIA")?);
    let output = PathBuf::from(std::env::var_os("MAV_BENCH_OUTPUT").context("set MAV_BENCH_OUTPUT")?);
    ensure!(!output.exists(), "benchmark output already exists");
    let stream = super::optional_env("MAV_BENCH_STREAM").map(|value| value.parse()).transpose()?.unwrap_or(0);
    let mut sources = vec![("primary", media)];
    if let Some(path) = std::env::var_os("MAV_BENCH_COMPARE_MEDIA") {
        sources.push(("comparison", path.into()));
    }
    crate::engine::init(false);
    let root = std::env::temp_dir().join(format!("mavplayer-bitrate-cancel-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root)?;
    let samples = run(&sources, stream, &root);
    let cleanup = fs::remove_dir_all(&root);
    let samples = samples?;
    cleanup?;

    let report = serde_json::json!({
        "schema_version": 1,
        "benchmark": "bitrate_cancellation",
        "stream_index": stream,
        "bin_width_ms": DEFAULT_BIN_MS,
        "retry_cache_verified": true,
        "samples": samples,
    });
    let mut file = OpenOptions::new().write(true).create_new(true).open(output)?;
    serde_json::to_writer_pretty(&mut file, &report)?;
    writeln!(file)?;
    Ok(())
}
