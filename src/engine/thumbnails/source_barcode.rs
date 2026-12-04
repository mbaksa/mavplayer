//! Incremental source-resolution analysis. Each accumulator owns only its
//! output columns and (for frame difference) one preceding RGBA frame.
#![allow(dead_code)] // Worker integration follows in C.5.6b.

use super::barcode_cache::{Analysis, Barcode, Sample, brightness};
use super::{FrameSampling, GenerationProgress, Thumbnail, ThumbnailSpec, cancelled};
use crate::settings::{SourceBarcodeRecipe, TimelineVisualization as Mode};
use image::{Rgba, RgbaImage};
use std::sync::atomic::AtomicBool;

fn luma(p: &Rgba<u8>) -> u8 {
    brightness([p[0], p[1], p[2]])
}

fn gray(v: u8) -> Rgba<u8> {
    Rgba([v, v, v, 255])
}

fn color(sum: [u64; 3], n: u64) -> Rgba<u8> {
    Rgba([(sum[0] / n.max(1)) as u8, (sum[1] / n.max(1)) as u8, (sum[2] / n.max(1)) as u8, 255])
}

fn percentile(hist: &[u64; 256], n: u64, percent: u64) -> u8 {
    let rank = (n - 1) * percent / 100;
    let mut sum = 0;
    for (i, count) in hist.iter().enumerate() {
        sum += count;
        if sum > rank {
            return i as u8;
        }
    }
    255
}

fn column(
    mode: Mode,
    frame: &RgbaImage,
    previous: Option<&RgbaImage>,
    height: u32,
    stop: &AtomicBool,
) -> anyhow::Result<Vec<Rgba<u8>>> {
    cancelled(stop)?;
    let (w, h) = frame.dimensions();
    anyhow::ensure!(w > 0 && h > 0, "empty source frame");
    let n = u64::from(w) * u64::from(h);
    let mut out = vec![gray(0); height as usize];
    let mut rgb = [0u64; 3];
    let mut scalar = 0u64;
    let mut edges = 0u64;
    let mut hist = [0u64; 256];
    let mut buckets = [(0u64, [0u64; 3]); 512];
    let mut bands = vec![(0u64, [0u64; 3]); height as usize];
    let previous = previous.filter(|p| p.dimensions() == (w, h));
    for y in 0..h {
        cancelled(stop)?;
        for x in 0..w {
            let p = frame.get_pixel(x, y);
            match mode {
                Mode::BarcodeAverage => {
                    for c in 0..3 {
                        rgb[c] += u64::from(p[c]);
                    }
                }
                Mode::BarcodeCompressed => {
                    // Area-weighted vertical bands, including fractional row boundaries.
                    let start = u64::from(y) * u64::from(height);
                    let end = start + u64::from(height);
                    let divisor = u64::from(h);
                    for band in start / divisor..=(end - 1) / divisor {
                        let weight = end.min((band + 1) * divisor) - start.max(band * divisor);
                        let (count, sum) = &mut bands[band as usize];
                        *count += weight;
                        for c in 0..3 {
                            sum[c] += u64::from(p[c]) * weight;
                        }
                    }
                }
                Mode::Luma => scalar += u64::from(luma(p)),
                Mode::LumaRange => hist[luma(p) as usize] += 1,
                Mode::Saturation => {
                    let max = p[0].max(p[1]).max(p[2]);
                    let min = p[0].min(p[1]).min(p[2]);
                    if max != 0 {
                        scalar += 255 * u64::from(max - min) / u64::from(max);
                    }
                }
                Mode::DominantColors => {
                    let i = ((p[0] as usize >> 5) << 6) | ((p[1] as usize >> 5) << 3) | (p[2] as usize >> 5);
                    buckets[i].0 += 1;
                    for c in 0..3 {
                        buckets[i].1[c] += u64::from(p[c]);
                    }
                }
                Mode::VisualComplexity => {
                    let v = luma(p);
                    if x + 1 < w {
                        scalar += u64::from(v.abs_diff(luma(frame.get_pixel(x + 1, y))));
                        edges += 1;
                    }
                    if y + 1 < h {
                        scalar += u64::from(v.abs_diff(luma(frame.get_pixel(x, y + 1))));
                        edges += 1;
                    }
                }
                Mode::FrameDifference => {
                    if let Some(prev) = previous {
                        let q = prev.get_pixel(x, y);
                        for c in 0..3 {
                            scalar += u64::from(p[c].abs_diff(q[c]));
                        }
                    }
                }
                _ => anyhow::bail!("invalid source barcode mode"),
            }
        }
    }
    match mode {
        Mode::BarcodeAverage => out[0] = color(rgb, n),
        Mode::BarcodeCompressed => {
            for (p, (count, sum)) in out.iter_mut().zip(bands) {
                *p = color(sum, count);
            }
        }
        Mode::Luma | Mode::Saturation => out[0] = gray((scalar / n) as u8),
        Mode::LumaRange => {
            let (lo, mid, hi) = (percentile(&hist, n, 5), percentile(&hist, n, 50), percentile(&hist, n, 95));
            for (y, p) in out.iter_mut().enumerate() {
                let level = ((height - 1 - y as u32) * 255 / (height - 1).max(1)) as u8;
                *p = gray(if level.abs_diff(mid) <= 4 {
                    255
                } else if level >= lo && level <= hi {
                    145
                } else {
                    20
                });
            }
        }
        Mode::DominantColors => {
            // Stable ties in quantized RGB order.
            buckets.sort_by_key(|b| std::cmp::Reverse(b.0));
            let total: u64 = buckets[..4].iter().map(|b| b.0).sum();
            for (y, p) in out.iter_mut().enumerate() {
                let target = y as u64 * total / u64::from(height);
                let mut sum = 0;
                for (count, colors) in &buckets[..4] {
                    sum += count;
                    if sum > target {
                        *p = color(*colors, *count);
                        break;
                    }
                }
            }
        }
        Mode::VisualComplexity => out[0] = gray((scalar * 4 / edges.max(1)).min(255) as u8),
        Mode::FrameDifference => out[0] = gray((scalar / (n * 3)) as u8),
        _ => anyhow::bail!("invalid source barcode mode"),
    }
    Ok(out)
}

pub(crate) struct SourceAnalysis {
    mode: Mode,
    width: u32,
    height: u32,
    max_samples: usize,
    columns: Vec<(f64, Vec<Rgba<u8>>)>,
    samples: Vec<Sample>,
    previous: Option<RgbaImage>,
}

impl SourceAnalysis {
    pub(crate) fn new(mode: Mode, recipe: SourceBarcodeRecipe) -> anyhow::Result<Self> {
        let (width, height) = recipe.dimensions(mode).ok_or_else(|| anyhow::anyhow!("invalid source barcode mode"))?;
        Ok(Self {
            mode,
            width,
            height,
            max_samples: recipe.sampling.count() as usize,
            columns: Vec::new(),
            samples: Vec::new(),
            previous: None,
        })
    }

    pub(crate) fn push(&mut self, sample: &Thumbnail, stop: &AtomicBool) -> anyhow::Result<()> {
        cancelled(stop)?;
        anyhow::ensure!(sample.time.is_finite() && sample.time >= 0.0, "invalid sample timestamp");
        anyhow::ensure!(self.columns.len() < self.max_samples, "too many source samples");
        anyhow::ensure!(self.columns.last().is_none_or(|(t, _)| *t < sample.time), "source samples out of order");
        let pixels = column(self.mode, &sample.image, self.previous.as_ref(), self.height, stop)?;
        cancelled(stop)?;
        let [r, g, b, _] = pixels[0].0;
        let has_comparison =
            self.previous.as_ref().is_some_and(|previous| previous.dimensions() == sample.image.dimensions());
        self.samples.push(Sample::from_pixel(self.mode, sample.time, [r, g, b], has_comparison));
        if self.mode == Mode::FrameDifference {
            if let Some(previous) = &mut self.previous {
                previous.clone_from(&sample.image);
            } else {
                self.previous = Some(sample.image.clone());
            }
        }
        self.columns.push((sample.time, pixels));
        Ok(())
    }

    pub(crate) fn finish(self, duration: f64, stop: &AtomicBool) -> anyhow::Result<Barcode> {
        cancelled(stop)?;
        anyhow::ensure!(
            duration.is_finite() && duration > 0.0 && !self.columns.is_empty(),
            "invalid source barcode duration or empty samples"
        );
        let mut out = RgbaImage::new(self.width, self.height);
        let mut i = 0;
        for x in 0..self.width {
            cancelled(stop)?;
            let time = duration * (f64::from(x) + 0.5) / f64::from(self.width);
            // Strict comparison preserves the earlier sample at equal distance.
            while i + 1 < self.columns.len() && (self.columns[i + 1].0 - time).abs() < (self.columns[i].0 - time).abs()
            {
                i += 1;
            }
            for (y, p) in self.columns[i].1.iter().enumerate() {
                out.put_pixel(x, y as u32, *p);
            }
        }
        Ok(Barcode { image: out, analysis: Some(Analysis::new(self.samples)) })
    }
}

/// All supported midpoint grids fit exactly on a 1920-part rational grid.
/// Keep the target ownership separate from actual decoded timestamps.
fn sampling_plan(counts: &[u32]) -> anyhow::Result<Vec<(f64, Vec<usize>)>> {
    let mut grid = std::collections::BTreeMap::<u32, Vec<usize>>::new();
    for (owner, &count) in counts.iter().enumerate() {
        anyhow::ensure!([120, 240, 480, 960].contains(&count), "invalid source sampling profile");
        for i in 0..count {
            let tick = (2 * i + 1) * (960 / count);
            grid.entry(tick).or_default().push(owner);
        }
    }
    Ok(grid.into_iter().map(|(tick, owners)| (f64::from(tick) / 1920.0, owners)).collect())
}

fn sample_analyses(
    path: &std::path::Path,
    directory: &std::path::Path,
    cfg: &crate::engine::EngineConfig,
    spec: ThumbnailSpec,
    analyses: &mut [SourceAnalysis],
    stop: &AtomicBool,
    progress: &GenerationProgress,
    checkpoint: &mut impl FnMut() -> bool,
) -> anyhow::Result<f64> {
    let counts: Vec<_> = analyses.iter().map(|analysis| analysis.max_samples as u32).collect();
    let plan = sampling_plan(&counts)?;
    let fractions: Vec<_> = plan.iter().map(|(fraction, _)| *fraction).collect();
    let hints = super::cached_seek_hints(path, spec, directory);
    super::generate_source_targets(path, cfg, spec, &fractions, hints.as_ref(), stop, progress, |index, sample| {
        for &owner in &plan[index].1 {
            anyhow::ensure!(checkpoint(), "source barcode generation cancelled");
            let analysis = &mut analyses[owner];
            // Short clips may map multiple targets to one frame. Do not compare
            // a frame to itself or consume extra capacity in this recipe.
            if analysis.columns.last().is_some_and(|(t, _)| sample.time <= *t + 0.000_001) {
                continue;
            }
            analysis.push(&sample, stop)?;
        }
        Ok(())
    })
}

/// Generate only missing requested barcodes (or explicitly regenerate them).
/// Completed outputs are individually committed; cancellation never publishes
/// an incomplete image. No playlist state is needed by this worker.
pub(crate) fn generate_cached(
    path: &std::path::Path,
    directory: &std::path::Path,
    cfg: &crate::engine::EngineConfig,
    stream: usize,
    rules: crate::settings::BarcodeImportRules,
    profiles: crate::settings::SourceBarcodeProfiles,
    force: bool,
    stop: &AtomicBool,
    progress: &super::GenerationProgress,
    mut checkpoint: impl FnMut() -> bool,
) -> anyhow::Result<()> {
    use super::barcode_cache::{SourceKey, load_source, save_source};
    cancelled(stop)?;
    anyhow::ensure!(checkpoint(), "source barcode generation cancelled");
    let mut keys = Vec::new();
    let mut analyses = Vec::new();
    for mode in rules.enabled_modes() {
        anyhow::ensure!(checkpoint(), "source barcode generation cancelled");
        cancelled(stop)?;
        let recipe = profiles.recipe_for(mode).ok_or_else(|| anyhow::anyhow!("invalid source barcode mode"))?;
        let key = SourceKey::for_recipe(path, stream, mode, recipe, profiles.frame_sampling)?;
        if !force && load_source(directory, &key).is_ok_and(|barcode| barcode.analysis.is_some()) {
            continue;
        }
        keys.push(key);
        analyses.push(SourceAnalysis::new(mode, recipe)?);
    }
    if keys.is_empty() {
        return Ok(());
    }
    let spec = ThumbnailSpec {
        frame_sampling: profiles.frame_sampling,
        ..ThumbnailSpec::standard(stream, super::MAX_THUMBNAILS)
    };
    progress.start_sampling(spec.frame_sampling);
    let duration = sample_analyses(path, directory, cfg, spec, &mut analyses, stop, progress, &mut checkpoint)?;
    let mut retry_indices = Vec::new();
    let mut retries = Vec::new();
    for (index, analysis) in analyses.iter_mut().enumerate() {
        // The first pass has finished, so it no longer needs its last decoded frame.
        analysis.previous = None;
        if spec.frame_sampling.should_retry(analysis.max_samples as u32, analysis.samples.len()) {
            let recipe = profiles.recipe_for(analysis.mode).expect("recipe selected for initial analysis");
            retry_indices.push(index);
            retries.push(SourceAnalysis::new(analysis.mode, recipe)?);
        }
    }
    if !retries.is_empty() {
        cancelled(stop)?;
        anyhow::ensure!(checkpoint(), "source barcode generation cancelled");
        progress.start_retry();
        let precise = ThumbnailSpec { frame_sampling: FrameSampling::BetweenKeyframes, ..spec };
        let result = sample_analyses(path, directory, cfg, precise, &mut retries, stop, progress, &mut checkpoint);
        cancelled(stop)?;
        anyhow::ensure!(checkpoint(), "source barcode generation cancelled");
        match result {
            Ok(_) => {
                for (index, retry) in retry_indices.into_iter().zip(retries) {
                    if retry.samples.len() > analyses[index].samples.len() {
                        analyses[index] = retry;
                    }
                }
            }
            Err(err) if retry_indices.iter().any(|&index| analyses[index].samples.is_empty()) => return Err(err),
            Err(err) => log::debug!("source barcode sampling retry: {err:#}"),
        }
    }
    progress.finish_sampling();
    for (key, analysis) in keys.into_iter().zip(analyses) {
        anyhow::ensure!(checkpoint(), "source barcode generation cancelled");
        cancelled(stop)?;
        #[cfg(test)]
        let finalize_started = super::metrics::start();
        let barcode = analysis.finish(duration, stop)?;
        #[cfg(test)]
        super::metrics::record(|m| {
            *m.barcode_finalize_ms.get_or_insert(0.0) += super::metrics::elapsed_ms(finalize_started);
        });
        #[cfg(test)]
        let write_started = super::metrics::start();
        save_source(directory, &key, &barcode, stop)?;
        #[cfg(test)]
        super::metrics::record(|m| {
            *m.barcode_write_ms.get_or_insert(0.0) += super::metrics::elapsed_ms(write_started);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::BarcodeImportRules;

    #[test]
    fn source_barcode_shared_sampling_plan() {
        let counts = [120, 240, 480, 960, 240];
        let plan = sampling_plan(&counts).unwrap();
        assert_eq!(plan.len(), 1800);
        assert!(plan.windows(2).all(|w| w[0].0 < w[1].0));
        for (owner, count) in counts.into_iter().enumerate() {
            let actual: Vec<_> = plan.iter().filter(|(_, owners)| owners.contains(&owner)).map(|(f, _)| *f).collect();
            assert_eq!(actual.len(), count as usize);
            for (i, fraction) in actual.into_iter().enumerate() {
                assert!((fraction - (i as f64 + 0.5) / f64::from(count)).abs() < 1e-12);
            }
        }
        assert!(sampling_plan(&[121]).is_err());
        assert!(sampling_plan(&[]).unwrap().is_empty());
    }

    #[test]
    fn source_barcode_analysis_native_pixels() {
        let stop = AtomicBool::new(false);
        let red = RgbaImage::from_pixel(2, 2, Rgba([255, 0, 0, 255]));
        let blue = RgbaImage::from_pixel(2, 2, Rgba([0, 0, 255, 255]));
        assert_eq!(column(Mode::Luma, &red, None, 1, &stop).unwrap(), vec![gray(54)]);
        assert_eq!(column(Mode::Luma, &blue, None, 1, &stop).unwrap(), vec![gray(18)]);
        assert_eq!(column(Mode::FrameDifference, &red, Some(&blue), 1, &stop).unwrap(), vec![gray(170)]);
        assert_eq!(column(Mode::VisualComplexity, &red, None, 1, &stop).unwrap(), vec![gray(0)]);
        let stripes = RgbaImage::from_fn(2, 2, |_, y| if y == 0 { gray(0) } else { gray(255) });
        assert_eq!(
            column(Mode::BarcodeCompressed, &stripes, None, 3, &stop).unwrap(),
            vec![gray(0), gray(127), gray(255)]
        );
        assert_eq!(column(Mode::VisualComplexity, &stripes, None, 1, &stop).unwrap(), vec![gray(255)]);
    }

    #[test]
    fn frame_difference_keeps_latest_pixels_and_handles_dimension_changes() -> anyhow::Result<()> {
        let stop = AtomicBool::new(false);
        let mut analysis = SourceAnalysis::new(Mode::FrameDifference, SourceBarcodeRecipe::default())?;
        for (index, (width, level)) in [(2, 0), (2, 100), (2, 60), (3, 40), (3, 220)].into_iter().enumerate() {
            let image = RgbaImage::from_pixel(width, 2, gray(level));
            analysis.push(&Thumbnail { time: index as f64 + 0.5, image }, &stop)?;
        }
        let barcode = analysis.finish(5.0, &stop)?;
        for (index, expected) in [0, 100, 40, 0, 180].into_iter().enumerate() {
            let x = (2 * index as u32 + 1) * barcode.image.width() / 10;
            assert_eq!(*barcode.image.get_pixel(x, 0), gray(expected));
        }
        let samples = barcode.analysis.unwrap();
        assert_eq!(samples.samples.len(), 5);
        assert_eq!(
            samples.samples.iter().map(|sample| sample.value).collect::<Vec<_>>(),
            [None, Some(100), Some(40), None, Some(180)]
        );
        let stats = samples.statistics.unwrap();
        assert_eq!((stats.count, stats.min, stats.max, stats.median), (3, 40, 180, 100.0));
        Ok(())
    }

    #[test]
    fn source_barcode_analysis_all_modes_and_cancellation() {
        let stop = AtomicBool::new(false);
        let recipe = SourceBarcodeRecipe::default();
        let a = Thumbnail { time: 0.0, image: RgbaImage::from_pixel(3, 2, gray(0)) };
        let b = Thumbnail { time: 1.0, image: RgbaImage::from_pixel(3, 2, gray(255)) };
        for mode in BarcodeImportRules::MODES {
            let mut analysis = SourceAnalysis::new(mode, recipe).unwrap();
            analysis.push(&a, &stop).unwrap();
            analysis.push(&b, &stop).unwrap();
            assert!(analysis.push(&a, &stop).is_err());
            let result = analysis.finish(1.0, &stop).unwrap();
            assert_eq!(result.image.dimensions(), recipe.dimensions(mode).unwrap());
            assert!(result.image.pixels().all(|p| p[3] == 255));
            assert_eq!(result.analysis.unwrap().samples.len(), 2);
        }
        let mut analysis = SourceAnalysis::new(Mode::Luma, recipe).unwrap();
        let stopped = AtomicBool::new(true);
        assert!(analysis.push(&a, &stopped).is_err());
        assert!(analysis.finish(1.0, &stop).is_err());
    }
}
