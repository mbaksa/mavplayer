//! Opt-in release benchmarks using the same generators as the player.
//! No benchmark runs in the normal test suite or CI matrix.

use crate::engine::{EngineConfig, MediaInfo, Track, TrackId, TrackKind, av, probe, thumbnails, waveform};
use crate::settings::{BarcodeImportRules, SourceBarcodeProfiles, TimelineVisualization};
use anyhow::Context;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

mod bitrate;
mod hover;
mod resources;

const SCHEMA_VERSION: u32 = 6;

#[derive(Serialize)]
struct Run {
    iteration: u32,
    warmup: bool,
    cache_state: &'static str,
    elapsed_ms: f64,
    cpu_time_ms: Option<f64>,
    process_peak_rss_bytes: Option<u64>,
    output_bytes: u64,
    samples: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    sample_times_seconds: Option<Vec<f64>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    barcode_sample_counts: Vec<usize>,
    extraction: Option<thumbnails::metrics::ExtractionMetrics>,
    cache_metrics: Option<thumbnails::metrics::CacheMetrics>,
}

#[derive(Serialize)]
struct Summary {
    median_ms: f64,
    p95_ms: Option<f64>,
    min_ms: f64,
    max_ms: f64,
}

#[derive(Serialize)]
struct Report {
    schema_version: u32,
    benchmark: &'static str,
    fixture_label: String,
    fixture_kind: String,
    source_bytes: u64,
    duration_seconds: f64,
    probed_duration_seconds: f64,
    duration_overridden: bool,
    stream_overridden: bool,
    stream_index: usize,
    profile: String,
    cache_path: &'static str,
    requested_samples: Option<u32>,
    requested_target_times_seconds: Option<Vec<f64>>,
    thumbnail_dimensions: Option<[u32; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    barcode_outputs: Option<Vec<BarcodeOutput>>,
    cache_hit_policy: &'static str,
    build_profile: &'static str,
    commit: Option<String>,
    working_tree_dirty: Option<bool>,
    os: &'static str,
    architecture: &'static str,
    cpu: Option<String>,
    logical_cpus_available: Option<usize>,
    cpu_source: Option<&'static str>,
    gpu: Option<String>,
    ffmpeg_version: Option<String>,
    codec: Option<String>,
    source_resolution: Option<String>,
    cache_storage: Option<String>,
    cache_location: &'static str,
    os_page_cache: &'static str,
    cpu_time_ms: Option<f64>,
    peak_rss_bytes: Option<u64>,
    gpu_memory_bytes: Option<u64>,
    cpu_time_scope: &'static str,
    peak_rss_scope: &'static str,
    peak_rss_before_runs_bytes: Option<u64>,
    warmup_count: u32,
    measured_runs: u32,
    cache_miss: Summary,
    cache_hit: Summary,
    failures: u32,
    cancellations: u32,
    runs: Vec<Run>,
}

fn optional_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn select_stream(
    info: &MediaInfo,
    kind: TrackKind,
    preferred: Option<usize>,
    explicit: Option<usize>,
) -> anyhow::Result<&Track> {
    let eligible = |track: &&Track| track.kind == kind && !track.is_cover_art;
    if let Some(index) = explicit {
        return info
            .tracks
            .iter()
            .filter(eligible)
            .find(|t| t.id == TrackId::Stream(index))
            .ok_or_else(|| anyhow::anyhow!("stream {index} is not an eligible {kind:?} stream"));
    }
    let mut tracks = info.tracks.iter().filter(eligible);
    preferred
        .and_then(|index| tracks.clone().find(|t| t.id == TrackId::Stream(index)))
        .or_else(|| tracks.next())
        .ok_or_else(|| anyhow::anyhow!("no eligible {kind:?} stream in fixture"))
}

fn count_bytes(directory: &Path) -> std::io::Result<u64> {
    fn walk(path: &Path, total: &mut u64) -> std::io::Result<()> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk(&entry.path(), total)?;
            } else if kind.is_file() {
                *total = total.saturating_add(entry.metadata()?.len());
            }
        }
        Ok(())
    }
    let mut total = 0;
    walk(directory, &mut total)?;
    Ok(total)
}

fn summarize(runs: &[Run], state: &str) -> Summary {
    let mut values: Vec<f64> =
        runs.iter().filter(|r| !r.warmup && r.cache_state == state).map(|r| r.elapsed_ms).collect();
    values.sort_by(f64::total_cmp);
    let n = values.len();
    assert!(n > 0);
    let median = if n % 2 == 0 { (values[n / 2 - 1] + values[n / 2]) / 2.0 } else { values[n / 2] };
    // Do not report a misleading tail percentile from very few observations.
    let p95 = (n >= 20).then(|| values[((n as f64 * 0.95).ceil() as usize).saturating_sub(1)]);
    Summary { median_ms: median, p95_ms: p95, min_ms: values[0], max_ms: values[n - 1] }
}

fn measured<T>(f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<(f64, T)> {
    let start = Instant::now();
    let value = f()?;
    Ok((start.elapsed().as_secs_f64() * 1000.0, value))
}

#[derive(Serialize)]
struct BarcodeOutput {
    mode: TimelineVisualization,
    requested_samples: u32,
    dimensions: [u32; 2],
}

struct BarcodeBenchmark {
    selection: String,
    batches: Vec<BarcodeImportRules>,
    profiles: SourceBarcodeProfiles,
    outputs: Vec<BarcodeOutput>,
}

impl BarcodeBenchmark {
    fn from_env() -> anyhow::Result<Self> {
        let selection = optional_env("MAV_BENCH_BARCODE_MODE").unwrap_or_else(|| "BarcodeAverage".into());
        let profiles: SourceBarcodeProfiles = optional_env("MAV_BENCH_BARCODE_PROFILES")
            .map(|json| serde_json::from_str(&json).context("invalid MAV_BENCH_BARCODE_PROFILES JSON"))
            .transpose()?
            .unwrap_or_default();
        let modes = if matches!(selection.as_str(), "all" | "separate") {
            BarcodeImportRules::MODES.to_vec()
        } else {
            let mode: TimelineVisualization =
                serde_json::from_value(selection.clone().into()).context("unknown MAV_BENCH_BARCODE_MODE")?;
            anyhow::ensure!(BarcodeImportRules::MODES.contains(&mode), "expected a source barcode mode");
            vec![mode]
        };
        let rules_for = |modes: &[TimelineVisualization]| {
            let mut rules = BarcodeImportRules::default();
            for &mode in modes {
                rules.set_enabled(mode, true);
            }
            rules
        };
        let batches = if selection == "separate" {
            modes.iter().map(|mode| rules_for(std::slice::from_ref(mode))).collect()
        } else {
            vec![rules_for(&modes)]
        };
        let outputs = modes
            .into_iter()
            .map(|mode| {
                let recipe = profiles.recipe_for(mode).expect("supported mode has a recipe");
                let (width, height) = recipe.dimensions(mode).expect("supported mode has dimensions");
                BarcodeOutput { mode, requested_samples: recipe.sampling.count(), dimensions: [width, height] }
            })
            .collect();
        Ok(Self { selection, batches, profiles, outputs })
    }
}

fn execute() -> anyhow::Result<Report> {
    let path = PathBuf::from(
        std::env::var_os("MAV_BENCH_MEDIA")
            .ok_or_else(|| anyhow::anyhow!("set MAV_BENCH_MEDIA to an existing local media fixture"))?,
    );
    anyhow::ensure!(path.is_file(), "benchmark fixture must be a local regular file");
    let kind = std::env::var("MAV_BENCH_KIND").unwrap_or_else(|_| "filmstrip".into());
    anyhow::ensure!(
        matches!(kind.as_str(), "filmstrip" | "waveform" | "barcode"),
        "MAV_BENCH_KIND must be filmstrip, waveform, or barcode"
    );
    let include_non_keyframes =
        optional_env("MAV_BENCH_INCLUDE_NON_KEYFRAMES").map(|v| v.parse::<bool>()).transpose()?.unwrap_or(false);
    use thumbnails::FrameSampling;
    let frame_sampling = match optional_env("MAV_BENCH_FRAME_SAMPLING").as_deref() {
        Some("auto") => FrameSampling::Auto,
        Some("on") => FrameSampling::BetweenKeyframes,
        Some("off") => FrameSampling::Fast,
        None if include_non_keyframes => FrameSampling::BetweenKeyframes,
        None => FrameSampling::Fast,
        Some(_) => anyhow::bail!("MAV_BENCH_FRAME_SAMPLING must be off, auto, or on"),
    };
    let mut barcode = (kind == "barcode").then(BarcodeBenchmark::from_env).transpose()?;
    if let Some(case) = &mut barcode {
        case.profiles.frame_sampling = frame_sampling;
    }
    let repetitions: u32 = std::env::var("MAV_BENCH_RUNS").unwrap_or_else(|_| "5".into()).parse()?;
    let warmup: u32 = std::env::var("MAV_BENCH_WARMUP").unwrap_or_else(|_| "1".into()).parse()?;
    anyhow::ensure!((1..=100).contains(&repetitions) && warmup <= 20, "invalid run/warmup count");

    // Probe once outside the timed interval, without the user's metadata cache.
    let cfg = EngineConfig::default();
    let (info, video, audio) = probe::benchmark_media_info(&path, &cfg)?;
    anyhow::ensure!(info.duration.is_finite() && info.duration > 0.0, "fixture has no known positive duration");
    let duration_override = optional_env("MAV_BENCH_DURATION");
    anyhow::ensure!(barcode.is_none() || duration_override.is_none(), "barcode uses the source duration");
    let duration = duration_override.as_ref().map(|v| v.parse::<f64>()).transpose()?.unwrap_or(info.duration);
    anyhow::ensure!(duration.is_finite() && duration > 0.0, "invalid fixture duration");
    let explicit = optional_env("MAV_BENCH_STREAM").map(|v| v.parse::<usize>()).transpose()?;
    let (track_kind, preferred) =
        if kind == "waveform" { (TrackKind::Audio, audio) } else { (TrackKind::Video, video) };
    let track = select_stream(&info, track_kind, preferred, explicit)?;
    let TrackId::Stream(stream) = track.id else { anyhow::bail!("expected embedded stream") };
    let codec = Some(track.codec.clone());
    let source_resolution = (track_kind == TrackKind::Video && track.width > 0 && track.height > 0)
        .then(|| format!("{}x{}", track.width, track.height));
    let ffmpeg_version = unsafe { av::from_cstr(av::ff::av_version_info()) };
    let fixture_kind = optional_env("MAV_BENCH_FIXTURE_KIND").unwrap_or_else(|| "real_media".into());
    anyhow::ensure!(matches!(fixture_kind.as_str(), "real_media" | "synthetic"), "invalid fixture kind");
    let working_tree_dirty = optional_env("MAV_BENCH_DIRTY").map(|v| v.parse::<bool>()).transpose()?;
    let profile = std::env::var("MAV_BENCH_PROFILE").unwrap_or_else(|_| "standard".into());
    let frequency = match profile.as_str() {
        "low" => thumbnails::ThumbnailFrequency::Low,
        "standard" => thumbnails::ThumbnailFrequency::Standard,
        "high" => thumbnails::ThumbnailFrequency::High,
        "very_high" => thumbnails::ThumbnailFrequency::VeryHigh,
        "ultra" => thumbnails::ThumbnailFrequency::Ultra,
        _ => anyhow::bail!("unknown MAV_BENCH_PROFILE"),
    };
    let resolution = match std::env::var("MAV_BENCH_RESOLUTION").unwrap_or_else(|_| "standard".into()).as_str() {
        "low" => thumbnails::ThumbnailResolution::Low,
        "standard" => thumbnails::ThumbnailResolution::Standard,
        "high" => thumbnails::ThumbnailResolution::High,
        "very_high" => thumbnails::ThumbnailResolution::VeryHigh,
        "ultra" => thumbnails::ThumbnailResolution::Ultra,
        _ => anyhow::bail!("unknown MAV_BENCH_RESOLUTION"),
    };
    let spec = thumbnails::ThumbnailPolicy { frequency, resolution, frame_sampling }.spec(stream, duration)?;
    let cache_path = optional_env("MAV_BENCH_CACHE_PATH").unwrap_or_else(|| "decoded".into());
    anyhow::ensure!(matches!(cache_path.as_str(), "decoded" | "compressed"), "unknown MAV_BENCH_CACHE_PATH");
    anyhow::ensure!(kind == "filmstrip" || cache_path == "decoded", "compressed path is only supported for filmstrip");
    let compressed = cache_path == "compressed";
    let stop = AtomicBool::new(false);
    let barcode_keys = barcode
        .iter()
        .flat_map(|case| case.outputs.iter().map(move |output| (case, output)))
        .map(|(case, output)| {
            let recipe = case.profiles.recipe_for(output.mode).expect("supported mode has a recipe");
            thumbnails::barcode_cache::SourceKey::for_recipe(&path, stream, output.mode, recipe, frame_sampling)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let generating = AtomicBool::new(false);
    let progress = thumbnails::GenerationProgress::new(spec.count);
    let wave_progress = waveform::Progress::default();
    let root = std::env::temp_dir().join(format!("mavplayer-benchmark-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root)?;
    let before_runs = resources::snapshot();
    let result = (|| -> anyhow::Result<Vec<Run>> {
        let mut runs = Vec::new();
        for iteration in 0..(warmup + repetitions) {
            let directory = root.join(format!("run-{iteration}"));
            std::fs::create_dir(&directory)?;
            let mut measure = |hit: bool| -> anyhow::Result<()> {
                let before = resources::snapshot();
                let mut sample_times_seconds = Vec::new();
                let mut barcode_sample_counts = Vec::new();
                if kind == "filmstrip" || (barcode.is_some() && !hit) {
                    thumbnails::metrics::begin();
                }
                let measurement = measured(|| {
                    if kind == "filmstrip" {
                        if compressed {
                            let cache = if hit {
                                thumbnails::cache::HoverCache::load(&path, spec, &directory, &stop)?
                            } else {
                                thumbnails::cache::generate_compressed(
                                    &path,
                                    &cfg,
                                    spec,
                                    &directory,
                                    thumbnails::cache::GenerationControl {
                                        stop: &stop,
                                        generating: &generating,
                                        progress: &progress,
                                        checkpoint: &|| true,
                                    },
                                )?
                            };
                            sample_times_seconds = cache.sample_times().collect();
                            Ok(sample_times_seconds.len())
                        } else {
                            let images = if hit {
                                thumbnails::cache::load_cached_cancellable(&path, spec, &directory, None, &stop)?
                            } else {
                                thumbnails::cache::load_or_generate(
                                    &path,
                                    &cfg,
                                    spec,
                                    &directory,
                                    false,
                                    thumbnails::cache::GenerationControl {
                                        stop: &stop,
                                        generating: &generating,
                                        progress: &progress,
                                        checkpoint: &|| true,
                                    },
                                )?
                            };
                            sample_times_seconds = images.iter().map(|image| image.time).collect();
                            Ok(sample_times_seconds.len())
                        }
                    } else if let Some(case) = &barcode {
                        if hit {
                            for key in &barcode_keys {
                                let barcode = thumbnails::barcode_cache::load_source(&directory, key)?;
                                let analysis = barcode.analysis.context("barcode cache is missing sample data")?;
                                barcode_sample_counts.push(analysis.samples.len());
                            }
                        } else {
                            for &rules in &case.batches {
                                thumbnails::source_barcode::generate_cached(
                                    &path,
                                    &directory,
                                    &cfg,
                                    stream,
                                    rules,
                                    case.profiles,
                                    false,
                                    &stop,
                                    &progress,
                                    || true,
                                )?;
                            }
                        }
                        Ok(case.outputs.len())
                    } else if hit {
                        Ok(waveform::load_cached(&path, stream, &directory)?.len())
                    } else {
                        Ok(waveform::load_or_generate(
                            &path,
                            &cfg,
                            stream,
                            &directory,
                            false,
                            &stop,
                            &wave_progress,
                            &|| true,
                        )?
                        .len())
                    }
                });
                let mut extraction = thumbnails::metrics::finish();
                let cache_metrics =
                    if kind == "filmstrip" { extraction.as_mut().map(|m| std::mem::take(&mut m.cache)) } else { None };
                if hit {
                    extraction = None;
                }
                let (elapsed_ms, samples) = measurement?;
                if let Some(m) = &extraction
                    && kind == "filmstrip"
                    && frame_sampling != FrameSampling::Auto
                {
                    anyhow::ensure!(m.published_frames == samples as u64, "extraction sample count mismatch");
                }
                let after = resources::snapshot();
                let output_bytes = count_bytes(&directory)?;
                anyhow::ensure!(samples > 0 && output_bytes > 0, "empty benchmark cache or sample set");
                if hit {
                    let miss: &Run = runs.last().expect("cache miss precedes hit");
                    anyhow::ensure!(
                        miss.samples == samples && miss.output_bytes == output_bytes,
                        "cache hit differs from generated result"
                    );
                }
                runs.push(Run {
                    iteration: iteration - iteration.min(warmup),
                    warmup: iteration < warmup,
                    cache_state: if hit { "hit" } else { "miss" },
                    elapsed_ms,
                    cpu_time_ms: after.cpu_since(&before),
                    process_peak_rss_bytes: after.peak_rss_bytes,
                    output_bytes,
                    samples,
                    sample_times_seconds: (!hit && kind == "filmstrip").then_some(sample_times_seconds),
                    barcode_sample_counts,
                    extraction,
                    cache_metrics,
                });
                Ok(())
            };
            measure(false)?;
            measure(true)?;
        }
        Ok(runs)
    })();
    let after_runs = resources::snapshot();
    // Only the uniquely owned temporary directory is removed, never user caches.
    let cleanup = std::fs::remove_dir_all(&root);
    let runs = result?;
    cleanup?;
    let manual_cpu = optional_env("MAV_BENCH_CPU");
    let cpu_source = if manual_cpu.is_some() { Some("manual") } else { None };
    let cpu = manual_cpu.or_else(resources::cpu_name);
    let cpu_source = cpu_source.or_else(|| cpu.as_ref().map(|_| "os"));
    let cpu_time_ms = runs.iter().filter(|r| !r.warmup).map(|r| r.cpu_time_ms).sum::<Option<f64>>();
    let sampling = match frame_sampling {
        FrameSampling::Fast => "",
        FrameSampling::BetweenKeyframes => ",sampling=non_keyframes",
        FrameSampling::Auto => ",sampling=auto",
    };
    Ok(Report {
        schema_version: SCHEMA_VERSION,
        benchmark: match kind.as_str() {
            "barcode" => "source_barcode_generator",
            "filmstrip" => "filmstrip_generator",
            _ => "waveform_generator",
        },
        fixture_label: std::env::var("MAV_BENCH_LABEL").unwrap_or_else(|_| "unlabeled".into()),
        fixture_kind,
        source_bytes: path.metadata()?.len(),
        duration_seconds: duration,
        probed_duration_seconds: info.duration,
        duration_overridden: duration_override.is_some(),
        stream_overridden: explicit.is_some(),
        stream_index: stream,
        profile: if kind == "filmstrip" {
            format!("frequency={profile},resolution={resolution:?}{sampling}")
        } else if let Some(case) = &barcode {
            format!("{}{sampling}", case.selection)
        } else {
            "waveform-v1".into()
        },
        cache_path: if kind == "waveform" {
            "waveform"
        } else if barcode.is_some() {
            "source_barcode"
        } else if compressed {
            "compressed"
        } else {
            "decoded"
        },
        requested_samples: (kind == "filmstrip").then_some(spec.count),
        requested_target_times_seconds: (kind == "filmstrip")
            .then(|| (0..spec.count).map(|i| duration * (f64::from(i) + 0.5) / f64::from(spec.count)).collect()),
        thumbnail_dimensions: (kind == "filmstrip").then_some([spec.width, spec.height]),
        barcode_outputs: barcode.map(|case| case.outputs),
        cache_hit_policy: "cache_only",
        build_profile: if cfg!(debug_assertions) { "debug" } else { "release" },
        commit: optional_env("MAV_BENCH_COMMIT"),
        working_tree_dirty,
        os: std::env::consts::OS,
        architecture: std::env::consts::ARCH,
        cpu,
        logical_cpus_available: std::thread::available_parallelism().ok().map(|n| n.get()),
        cpu_source,
        gpu: optional_env("MAV_BENCH_GPU"),
        ffmpeg_version,
        codec,
        source_resolution,
        cache_storage: optional_env("MAV_BENCH_CACHE_STORAGE"),
        cache_location: "isolated_system_temp",
        os_page_cache: "uncontrolled",
        cpu_time_ms,
        peak_rss_bytes: after_runs.peak_rss_bytes,
        cpu_time_scope: "sum_of_measured_process_cpu_deltas_excludes_warmup",
        peak_rss_scope: "process_lifetime_high_water_at_end_of_runs_includes_warmup",
        peak_rss_before_runs_bytes: before_runs.peak_rss_bytes,
        gpu_memory_bytes: None,
        warmup_count: warmup,
        measured_runs: repetitions,
        cache_miss: summarize(&runs, "miss"),
        cache_hit: summarize(&runs, "hit"),
        failures: 0,
        cancellations: 0,
        runs,
    })
}

#[test]
#[ignore = "requires MAV_BENCH_MEDIA; run explicitly in release mode"]
fn benchmark_media_cache() {
    let report = execute().expect("benchmark failed");
    let json = serde_json::to_string_pretty(&report).expect("serialize benchmark report");
    if let Some(path) = std::env::var_os("MAV_BENCH_OUTPUT") {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .expect("create benchmark report (output must not already exist)");
        file.write_all(json.as_bytes()).expect("write benchmark report");
    }
    println!(
        "\n{}: miss median {:.2} ms, hit median {:.2} ms ({} measured runs, {} warmups)\n{}",
        report.benchmark,
        report.cache_miss.median_ms,
        report.cache_hit.median_ms,
        report.measured_runs,
        report.warmup_count,
        json
    );
}

#[test]
fn benchmark_statistics_schema_smoke() {
    let runs: Vec<Run> = (0..5)
        .map(|i| Run {
            iteration: i,
            warmup: false,
            cache_state: "miss",
            elapsed_ms: (i + 1) as f64,
            cpu_time_ms: None,
            process_peak_rss_bytes: None,
            output_bytes: 10,
            samples: 2,
            sample_times_seconds: None,
            barcode_sample_counts: Vec::new(),
            extraction: None,
            cache_metrics: None,
        })
        .collect();
    let s = summarize(&runs, "miss");
    assert_eq!(s.median_ms, 3.0);
    assert_eq!(s.min_ms, 1.0);
    assert_eq!(s.max_ms, 5.0);
    assert!(s.p95_ms.is_none());
    let json = serde_json::to_value(&s).unwrap();
    assert!(json.get("median_ms").is_some());
    assert!(json.get("p95_ms").unwrap().is_null());
}

#[test]
fn benchmark_stream_selection_smoke() {
    fn track(index: usize, kind: TrackKind, cover: bool) -> Track {
        Track {
            id: TrackId::Stream(index),
            kind,
            codec: "test".into(),
            language: None,
            title: None,
            default: false,
            forced: false,
            hearing_impaired: false,
            width: 0,
            height: 0,
            fps: 0.0,
            is_cover_art: cover,
            channels: 0,
            channel_layout: String::new(),
            sample_rate: 0,
            bitrate: 0,
            external_path: None,
        }
    }
    let info = MediaInfo {
        tracks: vec![
            track(0, TrackKind::Video, true),
            track(1, TrackKind::Audio, false),
            track(2, TrackKind::Video, false),
            track(3, TrackKind::Video, false),
        ],
        ..Default::default()
    };
    assert_eq!(select_stream(&info, TrackKind::Video, Some(0), None).unwrap().id, TrackId::Stream(2));
    assert_eq!(select_stream(&info, TrackKind::Video, Some(3), None).unwrap().id, TrackId::Stream(3));
    assert_eq!(select_stream(&info, TrackKind::Video, Some(3), Some(2)).unwrap().id, TrackId::Stream(2));
    assert_eq!(select_stream(&info, TrackKind::Audio, None, None).unwrap().id, TrackId::Stream(1));
    assert!(select_stream(&info, TrackKind::Video, None, Some(0)).is_err());
    assert!(select_stream(&info, TrackKind::Video, None, Some(1)).is_err());
    assert!(select_stream(&info, TrackKind::Audio, None, Some(99)).is_err());
}
