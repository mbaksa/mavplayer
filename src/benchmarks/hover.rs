use super::{count_bytes, measured, optional_env, resources, select_stream};
use crate::engine::{EngineConfig, TrackId, TrackKind, probe, thumbnails};
use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, atomic::AtomicBool};

const STEPS: usize = 128;
const MIB: u64 = 1024 * 1024;
const BUDGETS_MIB: [u64; 3] = [256, 1024, 2048];

#[derive(Serialize)]
struct Step {
    target_seconds: f64,
    selected_seconds: f64,
    elapsed_ms: f64,
    action: &'static str,
    decoded_images: usize,
    retained_pixel_bytes: u64,
}

#[derive(Serialize)]
struct Trace {
    pattern: &'static str,
    budget_mib: u64,
    initial_ms: f64,
    steps: Vec<Step>,
}

fn targets(duration: f64, pattern: &str) -> Vec<f64> {
    let mut random = 0x7137_52a1u32;
    (0..STEPS)
        .map(|i| {
            let fraction = match pattern {
                "sequential" => (i as f64 + 0.5) / STEPS as f64,
                "random" => {
                    random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    f64::from(random) / (f64::from(u32::MAX) + 1.0)
                }
                "reversals" => {
                    if i % 2 == 0 {
                        0.1
                    } else {
                        0.9
                    }
                }
                _ => unreachable!(),
            };
            duration * fraction
        })
        .collect()
}

fn execute() -> anyhow::Result<()> {
    use thumbnails::cache::{self, HoverCache};
    let path =
        PathBuf::from(std::env::var_os("MAV_BENCH_MEDIA").ok_or_else(|| anyhow::anyhow!("set MAV_BENCH_MEDIA"))?);
    let output =
        PathBuf::from(std::env::var_os("MAV_BENCH_OUTPUT").ok_or_else(|| anyhow::anyhow!("set MAV_BENCH_OUTPUT"))?);
    let cfg = EngineConfig::default();
    let reuse = optional_env("MAV_BENCH_HOVER_REUSE").map(|v| v.parse::<bool>()).transpose()?.unwrap_or(true);
    let (info, video, _) = probe::benchmark_media_info(&path, &cfg)?;
    let explicit = optional_env("MAV_BENCH_STREAM").map(|v| v.parse()).transpose()?;
    let TrackId::Stream(stream) = select_stream(&info, TrackKind::Video, video, explicit)?.id else {
        anyhow::bail!("expected embedded video stream");
    };
    let stored = thumbnails::ThumbnailPolicy {
        frequency: thumbnails::ThumbnailFrequency::Ultra,
        resolution: thumbnails::ThumbnailResolution::Ultra,
        ..thumbnails::ThumbnailPolicy::default()
    }
    .spec(stream, info.duration)?;
    let requested = thumbnails::ThumbnailPolicy::default().spec(stream, info.duration)?;
    let root = std::env::temp_dir().join(format!("mavplayer-hover-benchmark-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root)?;
    let stop = AtomicBool::new(false);
    let result = (|| -> anyhow::Result<_> {
        cache::generate_compressed(
            &path,
            &cfg,
            stored,
            &root,
            cache::GenerationControl {
                stop: &stop,
                generating: &AtomicBool::new(false),
                progress: &thumbnails::GenerationProgress::new(stored.count),
                checkpoint: &|| true,
            },
        )?;
        thumbnails::metrics::begin();
        let load = measured(|| HoverCache::load(&path, stored, &root, &stop));
        let load_metrics = thumbnails::metrics::finish().expect("metrics active").cache;
        let (load_ms, cache) = load?;
        let cache = Arc::new(cache);
        let (lookup_ms, chosen) = measured(|| cache::compatible_cached_spec(&path, requested, &root, &stop))?;
        anyhow::ensure!(chosen == stored, "unexpected compatible recipe");
        let sample_count = cache.sample_times().len();
        let mut jpeg_calls = Vec::with_capacity(STEPS);
        for time in targets(info.duration, "random") {
            let (read_ms, (timestamp, jpeg)) = measured(|| cache::representative_jpeg(&path, stored, &root, time))?;
            let (decode_ms, _) = measured(|| cache::decode_representative(jpeg, stored, timestamp))?;
            jpeg_calls.push(serde_json::json!({ "read_ms": read_ms, "decode_ms": decode_ms }));
        }
        let mut traces = Vec::new();
        let pixel_bytes = u64::from(stored.width) * u64::from(stored.height) * 4;
        for budget_mib in BUDGETS_MIB {
            let budget = budget_mib * MIB;
            for pattern in ["sequential", "random", "reversals"] {
                let targets = targets(info.duration, pattern);
                let (initial_ms, first) = measured(|| cache.window(targets[0], &stop, true, budget))?;
                let mut lower = first.lower;
                let mut upper = first.upper;
                let mut images: Vec<_> = first.images.into_iter().map(Arc::new).collect();
                let mut steps = Vec::with_capacity(STEPS);
                for target in targets {
                    let covered = target > lower && target <= upper;
                    let full = lower == f64::NEG_INFINITY && upper == f64::INFINITY;
                    let refill = !covered || (!full && cache.fits_decoded_budget(budget));
                    let (elapsed_ms, (selected_seconds, decoded_images)) = measured(|| {
                        let mut decoded = 0;
                        if refill {
                            let previous = if reuse { images.as_slice() } else { &[] };
                            let window = cache.window_reusing(
                                target,
                                &stop,
                                budget,
                                previous,
                                |image| image.time,
                                |image| {
                                    decoded += 1;
                                    Arc::new(image)
                                },
                            )?;
                            (lower, upper, images) = (window.lower, window.upper, window.images);
                        }
                        let selected = images
                            .iter()
                            .min_by(|a, b| (a.time - target).abs().total_cmp(&(b.time - target).abs()))
                            .ok_or_else(|| anyhow::anyhow!("empty hover window"))?;
                        Ok((selected.time, decoded))
                    })?;
                    steps.push(Step {
                        target_seconds: target,
                        selected_seconds,
                        elapsed_ms,
                        action: if refill { "refill" } else { "retained" },
                        decoded_images,
                        retained_pixel_bytes: images.len() as u64 * pixel_bytes,
                    });
                }
                traces.push(Trace { pattern, budget_mib, initial_ms, steps });
            }
        }
        Ok(serde_json::json!({
            "schema_version": 1,
            "benchmark": "playlist_hover_cpu",
            "reuse_decoded_images": reuse,
            "fixture_label": optional_env("MAV_BENCH_LABEL"),
            "commit": optional_env("MAV_BENCH_COMMIT"),
            "working_tree_dirty": optional_env("MAV_BENCH_DIRTY"),
            "os": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
            "cpu": resources::cpu_name(),
            "duration_seconds": info.duration,
            "source_bytes": path.metadata()?.len(),
            "stream_index": stream,
            "requested": [requested.count, requested.width, requested.height],
            "stored": [stored.count, stored.width, stored.height],
            "available_images": sample_count,
            "cache_bytes": count_bytes(&root)?,
            "peak_rss_bytes": resources::snapshot().peak_rss_bytes,
            "compatible_lookup_ms": lookup_ms,
            "compressed_load_ms": load_ms,
            "compressed_load_metrics": load_metrics,
            "random_disk_jpeg": jpeg_calls,
            "traces": traces
        }))
    })();
    let cleanup = std::fs::remove_dir_all(&root);
    let report = result?;
    cleanup?;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(output)?;
    serde_json::to_writer_pretty(&mut file, &report)?;
    writeln!(file)?;
    Ok(())
}

#[test]
#[ignore = "requires MAV_BENCH_MEDIA and MAV_BENCH_OUTPUT; run explicitly in release mode"]
fn benchmark_hover_cache() {
    execute().expect("hover benchmark failed");
}
