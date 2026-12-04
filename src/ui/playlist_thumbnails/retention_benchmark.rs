use super::{Key, PlaylistPreviews, Preview, to_bgra};
use crate::engine::{EngineConfig, TrackId, TrackKind, probe, thumbnails};
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

const MIB: u64 = 1024 * 1024;

fn execute(directory: &Path) -> anyhow::Result<serde_json::Value> {
    use thumbnails::cache::{GenerationControl, HoverCache, generate_compressed};
    let paths = std::env::var_os("MAV_BENCH_MEDIA_LIST")
        .ok_or_else(|| anyhow::anyhow!("set MAV_BENCH_MEDIA_LIST to three paths"))?;
    let paths = std::env::split_paths(&paths).map(|p| p.canonicalize()).collect::<std::io::Result<Vec<_>>>()?;
    anyhow::ensure!(paths.len() == 3, "expected three paths");
    anyhow::ensure!(paths[0] != paths[1] && paths[0] != paths[2] && paths[1] != paths[2], "expected distinct paths");
    let cfg = EngineConfig::default();
    let stop = AtomicBool::new(false);
    let mut fixtures = Vec::new();
    for path in paths {
        let (info, video, _) = probe::benchmark_media_info(&path, &cfg)?;
        let stream = video.ok_or_else(|| anyhow::anyhow!("no preferred video stream"))?;
        anyhow::ensure!(
            info.tracks
                .iter()
                .any(|t| t.id == TrackId::Stream(stream) && t.kind == TrackKind::Video && !t.is_cover_art),
            "expected a non-cover video stream"
        );
        let stored = thumbnails::ThumbnailPolicy {
            frequency: thumbnails::ThumbnailFrequency::Ultra,
            resolution: thumbnails::ThumbnailResolution::Ultra,
            ..thumbnails::ThumbnailPolicy::default()
        }
        .spec(stream, info.duration)?;
        let key = Key::from_policy(path, stream, info.duration, directory.into(), Default::default())
            .ok_or_else(|| anyhow::anyhow!("invalid preview key"))?;
        let generated = generate_compressed(
            &key.path,
            &cfg,
            stored,
            directory,
            GenerationControl {
                stop: &stop,
                generating: &AtomicBool::new(false),
                progress: &thumbnails::GenerationProgress::new(stored.count),
                checkpoint: &|| true,
            },
        )?;
        fixtures.push((key, info.duration, generated.sample_times().len(), generated.dimensions()));
    }

    let mut traces = Vec::new();
    for budget_mib in [256, 1024, 2048] {
        let budget = budget_mib * MIB;
        let mut previews = PlaylistPreviews { retained_budget: Some(budget), ..Default::default() };
        let mut steps = Vec::new();
        for (index, item) in [0, 1, 2, 0, 1, 2, 0, 1, 2].into_iter().enumerate() {
            let (key, duration, _, _) = &fixtures[item];
            let target = duration * [0.1, 0.5, 0.9][index / 3];
            // A playlist item change drops the transient window and its compressed set.
            previews.cancel_hover();
            let start = Instant::now();
            previews.promote_recent(key);
            let mut index_reads = 0;
            let mut jpeg_reads = 0;
            let mut first_preview_ms = None;
            let action = if previews.full_scrub(key, target).is_some() {
                "retained"
            } else {
                thumbnails::metrics::begin();
                let window = HoverCache::compatible_window(&key.path, key.spec(), directory, target, &stop, budget);
                let metrics = thumbnails::metrics::finish().expect("metrics active").cache;
                index_reads = metrics.index_read_calls;
                jpeg_reads = metrics.payload_read_calls;
                let window = window?;
                previews.publish_hover_images(
                    key.clone(),
                    window.lower,
                    window.upper,
                    window.images.into_iter().map(|image| Preview::from_bgra(to_bgra(image))).collect(),
                );
                first_preview_ms = Some(start.elapsed().as_secs_f64() * 1000.0);
                // Allow the same follow-up prefetch that a subsequent UI update can start.
                let full = window.cache.fits_decoded_budget(budget);
                if full {
                    let (_, _, _, previous) = previews.hover_window.as_ref().expect("initial window published");
                    let expanded = window.cache.window_reusing(
                        target,
                        &stop,
                        budget,
                        previous,
                        |p| p.time,
                        |image| Preview::from_bgra(to_bgra(image)),
                    );
                    let expanded = expanded?;
                    previews.publish_hover_images(key.clone(), expanded.lower, expanded.upper, expanded.images);
                    let (_, _, _, images) = previews.hover_window.take().expect("expanded window published");
                    previews.replace_full(key.clone(), images);
                    "read_full"
                } else {
                    previews.hover_cache = Some(window.cache);
                    "read_window"
                }
            };
            let selected_seconds = previews.scrub(key, target).ok_or_else(|| anyhow::anyhow!("no preview"))?.time;
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            let retained_pixel_bytes = previews
                .full
                .iter()
                .chain(previews.recent.iter())
                .map(|(_, images)| PlaylistPreviews::decoded_bytes(images))
                .sum::<u64>();
            let active_window_pixel_bytes = previews.active_window_bytes();
            anyhow::ensure!(
                retained_pixel_bytes <= budget.saturating_sub(active_window_pixel_bytes),
                "full sets exceeded the budget remaining after the active window"
            );
            steps.push(json!({
                "item": item, "target_seconds": target, "selected_seconds": selected_seconds,
                "elapsed_ms": elapsed_ms, "first_preview_ms": first_preview_ms,
                "action": action, "retained_pixel_bytes": retained_pixel_bytes,
                "active_window_pixel_bytes": active_window_pixel_bytes,
                "total_managed_pixel_bytes": retained_pixel_bytes + active_window_pixel_bytes,
                "retired_image_ids": previews.retired.len(), "index_reads": index_reads, "jpeg_reads": jpeg_reads
            }));
            previews.retired.clear();
        }
        traces.push(json!({"budget_mib": budget_mib, "steps": steps}));
    }
    Ok(json!({
        "schema_version": 1,
        "benchmark": "playlist_retention_cpu",
        "os": std::env::consts::OS,
        "architecture": std::env::consts::ARCH,
        "fixtures": fixtures.iter().map(|(_, duration, images, dimensions)|
            json!({"duration_seconds": duration, "images": images, "dimensions": dimensions})
        ).collect::<Vec<_>>(),
        "traces": traces
    }))
}

#[test]
#[ignore = "requires MAV_BENCH_MEDIA_LIST and MAV_BENCH_OUTPUT; run explicitly in release mode"]
fn benchmark_playlist_retention() -> anyhow::Result<()> {
    let output = std::env::var_os("MAV_BENCH_OUTPUT").ok_or_else(|| anyhow::anyhow!("set MAV_BENCH_OUTPUT"))?;
    let directory = std::env::temp_dir().join(format!("mavplayer-retention-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory)?;
    let report = execute(&directory);
    let cleanup = std::fs::remove_dir_all(&directory);
    let report = report?;
    cleanup?;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(output)?;
    serde_json::to_writer_pretty(&mut file, &report)?;
    writeln!(file)?;
    Ok(())
}
