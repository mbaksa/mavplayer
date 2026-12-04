//! Shared timeline previews, backed by a cancellable local-file worker.

use super::background_tasks::{
    ControlStatus, GenerationQueue, PersistedGeneration, TaskControl, TaskId, TaskInfo, TaskKind, TaskRegistry,
    TaskState,
};
use crate::engine::thumbnails::FrameSampling;
use crate::engine::thumbnails::{
    GenerationProgress, Thumbnail, ThumbnailPolicy, ThumbnailSpec,
    barcode_cache::Barcode,
    cache::{GenerationControl, HoverCache, Policy, Stats, generate_compressed, maintain, with_compatible_cache},
};
use crate::engine::{MediaSource, PlaybackState, Player, Status, TrackId};
use crate::settings::{Settings, ThumbnailDisplaySettings, TimelineVisualization};
use gpui::{
    AnyElement, Bounds, ContentMask, Corners, Hsla, ImageId, RenderImage, canvas, div, point, prelude::*, px, relative,
    size,
};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};

#[derive(Clone, PartialEq, Eq)]
struct Request {
    policy: ThumbnailPolicy,
    path: PathBuf,
    spec: ThumbnailSpec,
    directory: PathBuf,
    decoded_budget: u64,
}

impl Request {
    fn from_state(st: &PlaybackState, settings: &Settings) -> Option<Self> {
        if !settings.timeline_thumbnails
            || (!settings.filmstrip_auto_playback
                && settings.playlist_thumbnails == crate::settings::PlaylistThumbnails::None
                && !settings.chapter_thumbnails
                && ![false, true].into_iter().any(|fullscreen| {
                    settings.timeline_visualization(fullscreen).uses_video()
                        || settings.timeline_hover_enabled(fullscreen)
                }))
        {
            return None;
        }
        Self::for_media(st, settings)
    }

    fn for_media(st: &PlaybackState, settings: &Settings) -> Option<Self> {
        if !settings.timeline_thumbnails || !matches!(st.status, Status::Playing | Status::Paused | Status::Ended) {
            return None;
        }
        let (Some(MediaSource::File(path)), Some(TrackId::Stream(stream)), Some(media)) =
            (&st.source, st.selected.video, &st.media)
        else {
            return None;
        };
        if !media.seekable
            || !media.duration.is_finite()
            || media.duration <= 0.0
            || !media.tracks.iter().any(|t| t.id == TrackId::Stream(stream) && !t.is_cover_art)
        {
            return None;
        }
        Some(Self {
            policy: settings.thumbnail_policy(),
            path: path.clone(),
            spec: settings.thumbnail_policy().spec(stream, media.duration).ok()?,
            directory: settings.thumbnail_cache_dir(),
            decoded_budget: settings.thumbnail_decoded_ram_bytes(),
        })
    }
}

struct Worker {
    control: Arc<TaskControl>,
    task_id: Option<TaskId>,
    request: Request,
    may_generate: bool,
    cancel: Arc<AtomicBool>,
    generating: Arc<AtomicBool>,
    progress: Arc<GenerationProgress>,
    result: Receiver<anyhow::Result<WorkerImages>>,
}

impl Worker {
    fn sync_task(&mut self, registry: &mut TaskRegistry) {
        if self.task_id.is_none() && self.generating.load(Ordering::Acquire) {
            let id = registry.insert(TaskInfo {
                kind: TaskKind::Filmstrip,
                path: self.request.path.clone(),
                stream: Some(self.request.spec.stream),
                cache_directory: self.request.directory.clone(),
                description: format!(
                    "Playback filmstrip ({} samples, {} x {})",
                    self.request.spec.count, self.request.spec.width, self.request.spec.height
                ),
            });
            registry.transition(id, TaskState::Running, None);
            self.task_id = Some(id);
            if matches!(self.control.status(), ControlStatus::Pausing | ControlStatus::Paused) {
                registry.transition(id, TaskState::Pausing, None);
            }
        }
        if let Some(id) = self.task_id {
            registry.progress(id, self.progress.snapshot().1 as u8);
            if self.cancel.load(Ordering::Relaxed) {
                registry.transition(id, TaskState::Cancelling, None);
            } else if self.control.status() == ControlStatus::Paused {
                registry.transition(id, TaskState::Paused, None);
            }
        }
    }

    fn finish_task(&mut self, registry: &mut TaskRegistry, result: &anyhow::Result<WorkerImages>) {
        // A fast extraction can finish between two UI ticks. Register it even then.
        self.sync_task(registry);
        if let Some(id) = self.task_id {
            let (state, error) = if self.cancel.load(Ordering::Relaxed) {
                (TaskState::Cancelled, None)
            } else if let Err(err) = result {
                (TaskState::Failed, Some(err.to_string()))
            } else {
                (TaskState::Completed, None)
            };
            registry.transition(id, state, error);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.control.cancel();
    }
}

enum WorkerSamples {
    Decoded(Vec<Thumbnail>),
    Compressed(HoverCache),
}

struct WorkerImages {
    samples: WorkerSamples,
    generated: bool,
}

#[derive(Clone)]
pub(super) struct Preview {
    pub(super) time: f64,
    pub(super) image: Arc<RenderImage>,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Preview {
    pub(super) fn from_bgra(t: Thumbnail) -> Self {
        let (width, height) = t.image.dimensions();
        Self {
            time: t.time,
            image: Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(t.image)])),
            width,
            height,
        }
    }

    /// A copy of the picture (BGRA, as extracted) for analysis.
    pub(super) fn sample(&self) -> Option<Thumbnail> {
        let bytes = self.image.as_bytes(0)?.to_vec();
        Some(Thumbnail { time: self.time, image: image::RgbaImage::from_raw(self.width, self.height, bytes)? })
    }

    pub(super) fn element(&self, width: f32, height: f32) -> AnyElement {
        let image = self.image.clone();
        let aspect = self.width as f32 / self.height as f32;
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let w = f32::from(bounds.size.width);
                let h = f32::from(bounds.size.height);
                let tw = w.min(h * aspect);
                let th = h.min(w / aspect);
                let target = Bounds::new(
                    point(bounds.origin.x + px((w - tw) * 0.5), bounds.origin.y + px((h - th) * 0.5)),
                    size(px(tw), px(th)),
                );
                let _ = window.paint_image(target, Corners::default(), image.clone(), 0, false);
            },
        )
        .w(px(width))
        .h(px(height))
        .flex_none()
        .into_any_element()
    }
}

/// The timeline cache publishes samples in strictly increasing time order.
/// Keep the earlier sample on an exact tie, as the previous linear scan did.
fn nearest_sorted_index<T>(samples: &[T], target: f64, time: impl Fn(&T) -> f64) -> Option<usize> {
    if samples.is_empty() || !target.is_finite() {
        return None;
    }
    let next = samples.partition_point(|sample| time(sample) < target);
    if next == 0 {
        return Some(0);
    }
    if next == samples.len() || target - time(&samples[next - 1]) <= time(&samples[next]) - target {
        Some(next - 1)
    } else {
        Some(next)
    }
}

fn chapter_sample_index<T>(samples: &[T], start: f64, end: f64, time: impl Fn(&T) -> f64) -> Option<usize> {
    if !start.is_finite() || !end.is_finite() || end <= start {
        return None;
    }
    let first = samples.partition_point(|sample| time(sample) < start);
    let last = samples.partition_point(|sample| time(sample) < end);
    let target = start + (end - start) * 0.25;
    nearest_sorted_index(&samples[first..last], target, time).map(|i| first + i)
}

type FilmstripSelection = Rc<RefCell<Option<(usize, f64, Vec<usize>)>>>;

// Only used when the full decoded timeline exceeds the chosen budget.
const ADAPTIVE_HOVER_LIMIT: usize = 16;
const ADAPTIVE_HOVER_RADIUS: usize = 2;

fn hover_decode_order(target: usize, len: usize) -> Vec<usize> {
    if target >= len {
        return Vec::new();
    }
    let mut order = vec![target];
    for distance in 1..=ADAPTIVE_HOVER_RADIUS {
        if let Some(index) = target.checked_sub(distance) {
            order.push(index);
        }
        if let Some(index) = target.checked_add(distance).filter(|&i| i < len) {
            order.push(index);
        }
    }
    order
}

#[derive(Default)]
struct AdaptiveHover {
    times: Vec<f64>,
    requested: Cell<Option<usize>>,
    decoded: RefCell<VecDeque<(usize, Preview)>>,
    failed: Vec<usize>,
    worker: Option<AdaptiveHoverWorker>,
}

struct AdaptiveHoverWorker {
    stop: Arc<AtomicBool>,
    result: Receiver<Vec<(usize, Option<Thumbnail>)>>,
    indices: Vec<usize>,
}

impl Drop for AdaptiveHoverWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl AdaptiveHover {
    fn preview(&self, time: f64) -> Option<Preview> {
        let index = nearest_sorted_index(&self.times, time, |time| *time)?;
        let mut decoded = self.decoded.borrow_mut();
        if let Some(position) = decoded.iter().position(|(i, _)| *i == index) {
            if self.requested.get() == Some(index) {
                self.requested.set(None);
            }
            let entry = decoded.remove(position)?;
            let preview = entry.1.clone();
            decoded.push_back(entry);
            return Some(preview);
        }
        if !self.failed.contains(&index) {
            self.requested.set(Some(index));
        }
        None
    }

    fn update(&mut self, cache: &Arc<HoverCache>, retired: &mut Vec<ImageId>) -> bool {
        let mut changed = false;
        if let Some(worker) = &self.worker {
            match worker.result.try_recv() {
                Ok(results) => {
                    let decoded = self.decoded.get_mut();
                    for (index, image) in results {
                        if let Some(image) = image {
                            decoded.push_back((index, Preview::from_bgra(image)));
                        } else {
                            self.failed.push(index);
                        }
                    }
                    while decoded.len() > ADAPTIVE_HOVER_LIMIT {
                        if let Some((_, preview)) = decoded.pop_front() {
                            retired.push(preview.image.id);
                        }
                    }
                    changed = true;
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    self.failed.extend(worker.indices.iter().copied());
                    changed = true;
                }
            }
            self.worker = None;
        }
        if let Some(target) = self.requested.take() {
            let indices: Vec<_> = hover_decode_order(target, self.times.len())
                .into_iter()
                .filter(|i| !self.failed.contains(i) && !self.decoded.get_mut().iter().any(|(j, _)| j == i))
                .collect();
            if !indices.is_empty() {
                let cache = cache.clone();
                let stop = Arc::new(AtomicBool::new(false));
                let worker_stop = stop.clone();
                let work = indices.clone();
                let (tx, result) = std::sync::mpsc::channel();
                match std::thread::Builder::new().name("timeline-hover".into()).spawn(move || {
                    super::background_priority::lower();
                    let mut results = Vec::new();
                    for index in work {
                        if worker_stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let image = cache.decode_at(index, &worker_stop).ok().map(|mut image| {
                            let pixels: &mut [u8] = image.image.as_mut();
                            for pixel in pixels.as_chunks_mut::<4>().0 {
                                pixel.swap(0, 2);
                            }
                            image
                        });
                        results.push((index, image));
                    }
                    let _ = tx.send(results);
                }) {
                    Ok(_) => self.worker = Some(AdaptiveHoverWorker { stop, result, indices }),
                    Err(err) => {
                        log::debug!("could not start timeline hover worker: {err}");
                        self.failed.extend(indices);
                    }
                }
            }
        }
        changed
    }
}

// Filmstrip cells have a different lifetime from the transient hover preview.
// Keep their decoded images separate, so scrubbing cannot evict visible cells.
const ADAPTIVE_FILMSTRIP_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct FilmstripLayout {
    indices: Vec<usize>,
    width: u32,
    height: u32,
}

fn filmstrip_layout(times: &[f64], duration: f64, count: usize, width: u32, height: u32) -> FilmstripLayout {
    let indices: Vec<_> = (0..count)
        .filter_map(|i| nearest_sorted_index(times, (i as f64 + 0.5) / count as f64 * duration, |t| *t))
        .collect();
    let unique = indices.windows(2).filter(|pair| pair[0] != pair[1]).count() + usize::from(!indices.is_empty());
    let pixels = u64::from(width) * u64::from(height) * 4 * unique as u64;
    let scale =
        if pixels > ADAPTIVE_FILMSTRIP_BYTES { (ADAPTIVE_FILMSTRIP_BYTES as f64 / pixels as f64).sqrt() } else { 1.0 };
    FilmstripLayout {
        indices,
        width: ((width as f64 * scale).floor() as u32).max(1),
        height: ((height as f64 * scale).floor() as u32).max(1),
    }
}

#[derive(Default)]
struct AdaptiveFilmstripDisplay {
    requested: Option<FilmstripLayout>,
    ready: Option<FilmstripLayout>,
    decoded: Vec<(usize, Preview)>,
}

#[derive(Default)]
struct AdaptiveFilmstrip {
    display: Rc<RefCell<AdaptiveFilmstripDisplay>>,
    worker: Option<AdaptiveFilmstripWorker>,
}

struct AdaptiveFilmstripWorker {
    layout: FilmstripLayout,
    stop: Arc<AtomicBool>,
    result: Receiver<Vec<(usize, Thumbnail)>>,
}

impl Drop for AdaptiveFilmstripWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl AdaptiveFilmstrip {
    fn update(&mut self, cache: &Arc<HoverCache>, retired: &mut Vec<ImageId>) -> bool {
        let mut display = self.display.borrow_mut();
        let mut changed = false;
        if let Some(worker) = &self.worker {
            match worker.result.try_recv() {
                Ok(images) => {
                    if !worker.stop.load(Ordering::Relaxed) && display.requested.as_ref() == Some(&worker.layout) {
                        retired.extend(display.decoded.drain(..).map(|(_, p)| p.image.id));
                        display.decoded = images.into_iter().map(|(i, t)| (i, Preview::from_bgra(t))).collect();
                        display.ready = Some(worker.layout.clone());
                        changed = true;
                    }
                }
                Err(TryRecvError::Empty) => {
                    if display.requested.as_ref() != Some(&worker.layout) {
                        worker.stop.store(true, Ordering::Relaxed);
                    }
                    return false;
                }
                Err(TryRecvError::Disconnected) => {
                    if !worker.stop.load(Ordering::Relaxed) && display.requested.as_ref() == Some(&worker.layout) {
                        // Avoid retrying a failed worker on every UI tick.
                        display.ready = Some(worker.layout.clone());
                        retired.extend(display.decoded.drain(..).map(|(_, p)| p.image.id));
                        changed = true;
                    }
                }
            }
            self.worker = None;
        }
        let Some(layout) = display.requested.clone().filter(|l| display.ready.as_ref() != Some(l)) else {
            return changed;
        };
        let mut indices = layout.indices.clone();
        indices.dedup();
        let (width, height) = (layout.width, layout.height);
        let cache = cache.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (tx, result) = std::sync::mpsc::channel();
        match std::thread::Builder::new().name("timeline-filmstrip".into()).spawn(move || {
            super::background_priority::lower();
            let mut images = Vec::new();
            for index in indices {
                if worker_stop.load(Ordering::Relaxed) {
                    return;
                }
                if let Ok(mut thumbnail) = cache.decode_at(index, &worker_stop) {
                    let (w, h) = thumbnail.image.dimensions();
                    let scale = (width as f64 / w as f64).min(height as f64 / h as f64).min(1.0);
                    if scale < 1.0 {
                        thumbnail.image = image::imageops::resize(
                            &thumbnail.image,
                            ((w as f64 * scale).floor() as u32).max(1),
                            ((h as f64 * scale).floor() as u32).max(1),
                            image::imageops::FilterType::Triangle,
                        );
                    }
                    let pixels: &mut [u8] = thumbnail.image.as_mut();
                    for pixel in pixels.as_chunks_mut::<4>().0 {
                        pixel.swap(0, 2);
                    }
                    images.push((index, thumbnail));
                }
            }
            let _ = tx.send(images);
        }) {
            Ok(_) => self.worker = Some(AdaptiveFilmstripWorker { layout, stop, result }),
            Err(err) => {
                log::debug!("could not start timeline filmstrip worker: {err}");
                display.ready = Some(layout);
                retired.extend(display.decoded.drain(..).map(|(_, p)| p.image.id));
                changed = true;
            }
        }
        changed
    }
}

#[derive(Default)]
struct BarcodeDisplay {
    image: Option<(TimelineVisualization, u32, u32, Arc<RenderImage>)>,
    retired: Vec<ImageId>,
    idle_renders: u32,
    painted: bool,
}

impl BarcodeDisplay {
    fn invalidate(&mut self) {
        self.idle_renders = 0;
        self.painted = false;
        if let Some((_, _, _, image)) = self.image.take() {
            self.retired.push(image.id);
        }
    }

    // Keep the display raster through short control-bar transitions. The
    // underlying barcode analysis remains cached independently.
    // Call only from chrome renders, never from picture-only renders.
    fn age(&mut self) {
        if std::mem::take(&mut self.painted) || self.image.is_none() {
            self.idle_renders = 0;
        } else {
            self.idle_renders = self.idle_renders.saturating_add(1);
            if self.idle_renders >= 120 {
                self.invalidate();
            }
        }
    }
}

/// Source analysis has its own identity, independent of the filmstrip profile.
#[derive(Clone, PartialEq, Eq)]
struct SourceBarcodeRequest {
    path: PathBuf,
    stream: usize,
    directory: PathBuf,
    mode: TimelineVisualization,
    recipe: crate::settings::SourceBarcodeRecipe,
    frame_sampling: FrameSampling,
}

#[derive(Default)]
struct SourceBarcodeDisplay {
    request: Option<SourceBarcodeRequest>,
    receiver: Option<Receiver<Option<Barcode>>>,
    image: Option<Arc<Barcode>>,
    attempted: bool,
}

impl SourceBarcodeDisplay {
    fn update(&mut self, request: Option<SourceBarcodeRequest>) -> bool {
        let mut changed = self.request != request;
        if changed {
            *self = Self { request, ..Self::default() };
        }
        if let Some(receiver) = &self.receiver {
            match receiver.try_recv() {
                Ok(image) => {
                    self.image = image.map(Arc::new);
                    self.receiver = None;
                    changed = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.receiver = None;
                    changed = true;
                }
                Err(TryRecvError::Empty) => return changed,
            }
        }
        if !self.attempted
            && let Some(request) = self.request.clone()
        {
            self.attempted = true;
            let (tx, rx) = std::sync::mpsc::channel();
            if std::thread::Builder::new()
                .name("source-barcode-display".into())
                .spawn(move || {
                    super::background_priority::lower();
                    use crate::engine::thumbnails::barcode_cache::{SourceKey, load_source};
                    let image = SourceKey::for_recipe(
                        &request.path,
                        request.stream,
                        request.mode,
                        request.recipe,
                        request.frame_sampling,
                    )
                    .and_then(|key| load_source(&request.directory, &key))
                    .ok()
                    .map(|mut barcode| {
                        // Source analysis is RGBA; GPUI expects BGRA.
                        for pixel in barcode.image.pixels_mut() {
                            pixel.0.swap(0, 2);
                        }
                        barcode
                    });
                    let _ = tx.send(image);
                })
                .is_ok()
            {
                self.receiver = Some(rx);
            }
        }
        changed
    }

    fn image_for(&self, mode: TimelineVisualization) -> Option<Arc<Barcode>> {
        self.request.as_ref().filter(|r| r.mode == mode)?;
        self.image.clone()
    }
}

#[derive(Default)]
pub(super) struct TimelineThumbnails {
    pub(super) waveform: super::waveform::Waveform,
    pub(super) bitrate: super::bitrate_timeline::TimelineBitrate,
    request: Option<Request>,
    worker: Option<Worker>,
    attempted: bool,
    deferred_generation: bool,
    previews: Arc<Vec<Preview>>,
    compressed: Option<Arc<HoverCache>>,
    adaptive_hover: AdaptiveHover,
    adaptive_filmstrip: AdaptiveFilmstrip,
    adaptive_chapters: AdaptiveFilmstrip,
    filmstrip_selection: FilmstripSelection,
    barcodes: Vec<(TimelineVisualization, Arc<Barcode>)>,
    barcode_display: Rc<RefCell<BarcodeDisplay>>,
    source_barcode: SourceBarcodeDisplay,
    barcode_worker: Option<(TimelineVisualization, Arc<AtomicBool>, Receiver<Barcode>)>,
    barcode_fingerprint: Arc<OnceLock<u64>>,
    barcode_failed: Vec<TimelineVisualization>,
    barcode_requested: Option<TimelineVisualization>,
    displayed: [Cell<Option<TimelineVisualization>>; 2],
    policy: Option<Policy>,
    maintenance: Option<Receiver<anyhow::Result<Stats>>>,
    maintenance_pending: bool,
    clear_pending: Option<Policy>,
    maintenance_error: bool,
    stats: Option<Stats>,
    completed_path: Option<(PathBuf, bool)>,
}

fn display_during_transition(
    available: TimelineVisualization,
    previous: TimelineVisualization,
    pending: bool,
) -> TimelineVisualization {
    if pending && previous != TimelineVisualization::None { previous } else { available }
}

impl TimelineThumbnails {
    pub(super) fn decoded_preview_bytes(&self) -> u64 {
        self.previews.iter().map(|p| u64::from(p.width) * u64::from(p.height) * 4).sum::<u64>()
            + self
                .adaptive_hover
                .decoded
                .borrow()
                .iter()
                .map(|(_, p)| u64::from(p.width) * u64::from(p.height) * 4)
                .sum::<u64>()
            + self
                .adaptive_filmstrip
                .display
                .borrow()
                .decoded
                .iter()
                .map(|(_, p)| u64::from(p.width) * u64::from(p.height) * 4)
                .sum::<u64>()
            + self
                .adaptive_chapters
                .display
                .borrow()
                .decoded
                .iter()
                .map(|(_, p)| u64::from(p.width) * u64::from(p.height) * 4)
                .sum::<u64>()
    }

    pub(super) fn reset(&mut self) -> Vec<ImageId> {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Relaxed);
            worker.control.cancel();
        }
        // Keep the worker until it acknowledges cancellation, so the playlist
        // queue cannot start a second extractor for the same file and stream.
        self.request = None;
        self.bitrate.reset();
        self.source_barcode = SourceBarcodeDisplay::default();
        self.attempted = false;
        self.deferred_generation = false;
        for mode in &self.displayed {
            mode.set(None);
        }
        self.take_images()
    }

    fn take_images(&mut self) -> Vec<ImageId> {
        let mut retired: Vec<_> = self.previews.iter().map(|p| p.image.id).collect();
        self.previews = Arc::default();
        self.compressed = None;
        retired.extend(self.adaptive_hover.decoded.get_mut().drain(..).map(|(_, p)| p.image.id));
        self.adaptive_hover = AdaptiveHover::default();
        retired.extend(self.adaptive_filmstrip.display.borrow_mut().decoded.drain(..).map(|(_, p)| p.image.id));
        self.adaptive_filmstrip = AdaptiveFilmstrip::default();
        retired.extend(self.adaptive_chapters.display.borrow_mut().decoded.drain(..).map(|(_, p)| p.image.id));
        self.adaptive_chapters = AdaptiveFilmstrip::default();
        self.filmstrip_selection = Rc::default();
        if let Some((_, stop, _)) = self.barcode_worker.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.barcode_fingerprint = Arc::default();
        self.barcodes.clear();
        self.barcode_failed.clear();
        self.barcode_requested = None;
        self.barcode_display.borrow_mut().invalidate();
        retired.extend(self.take_retired_barcode_images());
        retired
    }

    /// Also cover workers that have not yet registered their generation phase.
    pub(super) fn set_generation_paused(&mut self, paused: bool, registry: &mut TaskRegistry) {
        if let Some(worker) = &mut self.worker {
            worker.sync_task(registry);
        }
        let Some(worker) = &self.worker else { return };
        if worker.cancel.load(Ordering::Relaxed) {
            return;
        }
        let changed = if paused { worker.control.pause() } else { worker.control.resume() };
        if changed && let Some(id) = worker.task_id {
            registry.transition(id, if paused { TaskState::Pausing } else { TaskState::Running }, None);
        }
    }

    /// Persist only actual playback generation, never a cache-read worker.
    pub(super) fn generation_checkpoint_job(&self, directory: &std::path::Path) -> Option<PersistedGeneration> {
        let worker = self.worker.as_ref()?;
        if worker.cancel.load(Ordering::Relaxed)
            || !worker.generating.load(Ordering::Acquire)
            || worker.request.directory != directory
        {
            return None;
        }
        Some(PersistedGeneration::Thumbnail {
            path: worker.request.path.clone(),
            stream: Some(worker.request.spec.stream),
            single: false,
            missing_only: true,
            policy: worker.request.policy,
        })
    }

    pub(super) fn pause_generation_task(&self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some(worker) = &self.worker else { return false };
        if worker.task_id != Some(id) || worker.cancel.load(Ordering::Relaxed) {
            return false;
        }
        if !registry.transition(id, TaskState::Pausing, None) {
            return false;
        }
        worker.control.pause()
    }

    pub(super) fn resume_generation_task(&self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some(worker) = &self.worker else { return false };
        if worker.task_id != Some(id) || worker.cancel.load(Ordering::Relaxed) {
            return false;
        }
        if !matches!(worker.control.status(), ControlStatus::Pausing | ControlStatus::Paused) {
            return false;
        }
        if !registry.transition(id, TaskState::Running, None) {
            return false;
        }
        worker.control.resume()
    }

    /// Keep the current request attempted so the playback tick does not
    /// restart generation immediately after a user cancellation.
    pub(super) fn cancel_generation_task(&mut self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some(worker) = &self.worker else { return false };
        if worker.task_id != Some(id) || worker.cancel.swap(true, Ordering::Relaxed) {
            return false;
        }
        worker.control.cancel();
        if self.request.as_ref() == Some(&worker.request) {
            self.attempted = true;
            self.deferred_generation = false;
        }
        registry.transition(id, TaskState::Cancelling, None);
        true
    }

    pub(super) fn cancel_all_generation_tasks(&mut self, registry: &mut TaskRegistry) {
        // A cache lookup may not yet have reached its generation branch.
        // Suppress that branch as well as already registered generation.
        if let Some(worker) = &mut self.worker {
            worker.sync_task(registry);
            if worker.may_generate || worker.task_id.is_some() {
                worker.cancel.store(true, Ordering::Relaxed);
                worker.control.cancel();
                if let Some(id) = worker.task_id {
                    registry.transition(id, TaskState::Cancelling, None);
                }
            }
        }
        self.attempted = true;
        self.deferred_generation = false;
    }

    pub(super) fn progress(&self) -> Option<Arc<GenerationProgress>> {
        self.worker.as_ref().filter(|_| self.generating()).map(|w| w.progress.clone())
    }

    pub(super) fn cache_read_idle(&self) -> bool {
        self.worker.is_none()
    }

    pub(super) fn generating(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.generating.load(Ordering::Relaxed) && !w.cancel.load(Ordering::Relaxed))
    }

    pub(super) fn can_regenerate(&self, st: &PlaybackState, settings: &Settings) -> bool {
        Request::for_media(st, settings).is_some()
    }

    pub(super) fn busy_for(&self, path: &std::path::Path, stream: Option<usize>) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|w| w.request.path.as_path() == path && stream.is_none_or(|s| s == w.request.spec.stream))
    }

    fn retry_deferred_generation(&mut self, generation_blocked: bool) {
        if !generation_blocked
            && std::mem::take(&mut self.deferred_generation)
            && self.previews.is_empty()
            && self.compressed.is_none()
        {
            self.attempted = false;
        }
    }

    /// Called from the existing UI tick and engine events. Never blocks on extraction.
    pub(super) fn update(
        &mut self,
        player: &Player,
        settings: &Settings,
        fullscreen: bool,
        playlist_busy: bool,
        registry: &mut TaskRegistry,
    ) -> (bool, Vec<ImageId>) {
        let mut changed = self.update_cache(settings);
        let request = player.with_state(|st| Request::from_state(st, settings));
        let request_changed = self.request != request;
        changed |= request_changed;
        let mut retired = if request_changed {
            // Selecting a video visualization can start a new thumbnail request
            // while the current audio waveform is already visible and valid.
            let keep_waveform = player.with_state(|st| self.waveform.ready(st, settings));
            let previous = self.displayed.each_ref().map(|mode| mode.get());
            let retired = self.reset();
            if keep_waveform {
                for (slot, old) in self.displayed.iter().zip(previous) {
                    if old.is_some_and(TimelineVisualization::uses_audio) {
                        slot.set(Some(TimelineVisualization::Waveform));
                    }
                }
            }
            self.request = request;
            retired
        } else {
            Vec::new()
        };
        changed |= if settings.timeline_visualization(fullscreen) == TimelineVisualization::Bitrate {
            player.with_state(|state| self.bitrate.update(Some((state, settings))))
        } else {
            self.bitrate.update(None)
        };
        let source_request = self.request.as_ref().and_then(|request| {
            let mode = settings.timeline_visualization(fullscreen);
            Some(SourceBarcodeRequest {
                path: request.path.clone(),
                stream: request.spec.stream,
                directory: request.directory.clone(),
                mode,
                recipe: settings.source_barcode_profiles.recipe_for(mode)?,
                frame_sampling: request.spec.frame_sampling,
            })
        });
        if self.source_barcode.update(source_request) {
            self.barcode_display.borrow_mut().invalidate();
            retired.extend(self.take_retired_barcode_images());
            changed = true;
        }
        if let Some(worker) = &mut self.worker {
            worker.sync_task(registry);
            let result = match worker.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return (changed || self.generating(), retired),
                Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("thumbnail worker disconnected")),
            };
            worker.finish_task(registry, &result);
            if !worker.cancel.load(Ordering::Relaxed) {
                match result {
                    Ok(images) => {
                        retired.extend(self.take_images());
                        match images.samples {
                            WorkerSamples::Decoded(mut thumbnails) => {
                                thumbnails.sort_by(|a, b| a.time.total_cmp(&b.time));
                                self.previews = Arc::new(thumbnails.into_iter().map(Preview::from_bgra).collect());
                            }
                            WorkerSamples::Compressed(cache) => {
                                // Retain every JPEG for the adaptive preview consumer.
                                self.adaptive_hover.times = cache.sample_times().collect();
                                self.compressed = Some(Arc::new(cache));
                            }
                        }
                        self.maintenance_pending = true;
                        self.completed_path = self.request.as_ref().map(|r| (r.path.clone(), images.generated));
                    }
                    Err(err) => log::debug!("timeline thumbnails: {err}"),
                }
            }
            self.worker = None;
            changed = true;
        }
        let paused = registry.generation_pauses().is_paused(GenerationQueue::Thumbnails);
        let filmstrip_selected = matches!(
            settings.timeline_visualization(fullscreen),
            TimelineVisualization::Filmstrip | TimelineVisualization::FilmstripWaveform
        );
        let auto_generate = (settings.filmstrip_auto_playback || filmstrip_selected) && !paused && !playlist_busy;
        self.retry_deferred_generation(!auto_generate);
        if let Some(request) = &self.request
            && !self.attempted
        {
            self.attempted = true;
            let request = request.clone();
            let worker_request = request.clone();
            let config = settings.engine_config();
            let cancel = Arc::new(AtomicBool::new(false));
            let stop = cancel.clone();
            let task_control = Arc::new(TaskControl::default());
            let worker_control = task_control.clone();
            let generating = Arc::new(AtomicBool::new(false));
            let generation_flag = generating.clone();
            let progress = Arc::new(GenerationProgress::new(request.spec.count));
            let generation_progress = progress.clone();
            let (tx, result) = std::sync::mpsc::channel();
            // A cache-only miss can be retried once the active mode requests
            // generation or a matching playlist job or pause releases it.
            self.deferred_generation = !auto_generate;
            match std::thread::Builder::new().name("timeline-thumbnails".into()).spawn(move || {
                super::background_priority::lower();
                let spec = request.spec;
                // Choose using the actual indexed count and dimensions, not
                // the requested recipe: a compatible cache may be much richer.
                let prepare = |cache: HoverCache| {
                    if cache.fits_decoded_budget(request.decoded_budget) {
                        cache.into_decoded(&stop, request.decoded_budget).map(WorkerSamples::Decoded)
                    } else {
                        Ok(WorkerSamples::Compressed(cache))
                    }
                };
                let control = GenerationControl {
                    stop: &stop,
                    generating: &generation_flag,
                    progress: &generation_progress,
                    checkpoint: &|| worker_control.checkpoint(),
                };
                let samples = with_compatible_cache(&request.path, spec, &request.directory, &stop, |actual| {
                    prepare(HoverCache::load(&request.path, actual, &request.directory, &stop)?)
                })
                .or_else(|err| {
                    if !auto_generate || stop.load(Ordering::Relaxed) {
                        return Err(err);
                    }
                    generate_compressed(&request.path, &config, spec, &request.directory, control).and_then(prepare)
                })
                .and_then(|mut samples| {
                    if let WorkerSamples::Decoded(thumbnails) = &mut samples {
                        // Extracted and cached images are RGBA; GPUI's RenderImage expects BGRA.
                        for thumbnail in thumbnails {
                            anyhow::ensure!(!stop.load(Ordering::Relaxed), "thumbnail loading cancelled");
                            let pixels: &mut [u8] = thumbnail.image.as_mut();
                            for pixel in pixels.as_chunks_mut::<4>().0 {
                                pixel.swap(0, 2);
                            }
                        }
                    }
                    anyhow::ensure!(!stop.load(Ordering::Relaxed), "thumbnail loading cancelled");
                    Ok(WorkerImages { samples, generated: generation_flag.load(Ordering::Relaxed) })
                });
                let _ = tx.send(samples);
            }) {
                Ok(_) => {
                    self.worker = Some(Worker {
                        control: task_control,
                        task_id: None,
                        request: worker_request,
                        may_generate: auto_generate,
                        cancel,
                        generating,
                        progress,
                        result,
                    })
                }
                Err(err) => {
                    log::debug!("could not start thumbnail worker: {err}");
                    changed = true;
                }
            }
        }
        let duration = player.with_state(|st| st.media.as_ref().map_or(0.0, |m| m.duration));
        if let Some(cache) = &self.compressed {
            changed |= self.adaptive_hover.update(cache, &mut retired);
            changed |= self.adaptive_filmstrip.update(cache, &mut retired);
            changed |= self.adaptive_chapters.update(cache, &mut retired);
        }
        changed |= self.update_barcodes(settings, duration, fullscreen);
        (changed || self.generating(), retired)
    }

    fn update_barcodes(&mut self, settings: &Settings, duration: f64, fullscreen: bool) -> bool {
        let mut changed = false;
        let mode = settings.timeline_visualization(fullscreen);
        if self.barcode_requested != Some(mode) {
            self.barcode_requested = Some(mode);
            self.barcode_failed.retain(|m| *m != mode);
        }
        if let Some((mode, _, receiver)) = &self.barcode_worker {
            match receiver.try_recv() {
                Ok(image) => {
                    self.barcodes.push((*mode, Arc::new(image)));
                    self.barcode_worker = None;
                    self.maintenance_pending = true;
                    changed = true;
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    self.barcode_failed.push(*mode);
                    self.barcode_worker = None;
                    changed = true;
                }
            }
        }
        // Analyze only the currently selected visualization, not the hidden
        // windowed/fullscreen preference. Never redo an analysis during playback.
        if (!self.previews.is_empty() || self.compressed.is_some())
            && self.source_barcode.receiver.is_none()
            && self.source_barcode.image_for(mode).is_none()
            && !self.barcode_failed.contains(&mode)
            && !matches!(
                mode,
                TimelineVisualization::None
                    | TimelineVisualization::Filmstrip
                    | TimelineVisualization::Waveform
                    | TimelineVisualization::FilmstripWaveform
                    | TimelineVisualization::Bitrate
            )
            && !self.barcodes.iter().any(|(existing, _)| *existing == mode)
        {
            let previews = self.previews.clone();
            let compressed = self.compressed.clone();
            let fingerprint = self.barcode_fingerprint.clone();
            let directory = settings.thumbnail_cache_dir();
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            if std::thread::Builder::new()
                .name("timeline-barcode".into())
                .spawn(move || {
                    super::background_priority::lower();
                    use crate::engine::thumbnails::barcode_cache;
                    let bytes = || {
                        previews.iter().filter_map(|p| {
                            let bytes = p.image.as_bytes(0)?;
                            (bytes.len() == p.width as usize * p.height as usize * 4)
                                .then_some((p.time, p.width, p.height, bytes))
                        })
                    };
                    let id = if let Some(id) = fingerprint.get() {
                        *id
                    } else {
                        let id = if let Some(cache) = &compressed {
                            barcode_cache::fingerprint_decoded_samples(
                                cache.sample_times().len(),
                                cache.barcode_samples(&worker_stop),
                                &worker_stop,
                            )
                        } else {
                            barcode_cache::fingerprint_bytes(bytes().count(), bytes(), &worker_stop)
                        };
                        let Some(id) = id else { return };
                        let _ = fingerprint.set(id);
                        id
                    };
                    let Some(key) = super::barcode::cache_key(mode, id, duration) else {
                        return;
                    };
                    let cached = barcode_cache::load(&directory, &key).ok();
                    let image = match cached {
                        Some(image) if image.analysis.is_some() => image,
                        legacy => {
                            let image = if let Some(cache) = &compressed {
                                super::barcode::build_incremental_checked(
                                    mode,
                                    cache.barcode_samples(&worker_stop),
                                    duration,
                                    &worker_stop,
                                )
                            } else {
                                super::barcode::build_incremental(
                                    mode,
                                    previews.iter().filter_map(Preview::sample),
                                    duration,
                                    &worker_stop,
                                )
                            };
                            if let Some(image) = image {
                                if !worker_stop.load(Ordering::Relaxed)
                                    && let Err(err) = barcode_cache::save(&directory, &key, &image, &worker_stop)
                                {
                                    log::debug!("barcode cache: {err}");
                                }
                                image
                            } else if let Some(legacy) = legacy {
                                legacy
                            } else {
                                return;
                            }
                        }
                    };
                    if worker_stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = tx.send(image);
                })
                .is_ok()
            {
                self.barcode_worker = Some((mode, stop, rx));
            } else {
                self.barcode_failed.push(mode);
                changed = true;
            }
        }
        changed
    }

    fn update_cache(&mut self, settings: &Settings) -> bool {
        let policy = Policy {
            directory: settings.thumbnail_cache_dir(),
            days: settings.thumbnail_cache_days,
            mb: settings.thumbnail_cache_mb,
        };
        let mut changed = false;
        if self.policy.as_ref() != Some(&policy) {
            self.policy = Some(policy.clone());
            self.stats = None;
            self.maintenance_error = false;
            self.maintenance_pending = true;
            changed = true;
        }
        if let Some(receiver) = &self.maintenance {
            match receiver.try_recv() {
                Ok(result) => {
                    self.maintenance = None;
                    match result {
                        Ok(stats) if !self.maintenance_pending => {
                            self.stats = Some(stats);
                            self.maintenance_error = false;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            self.maintenance_error = true;
                            log::debug!("thumbnail cache maintenance: {err}");
                        }
                    }
                    changed = true;
                }
                Err(TryRecvError::Empty) => return changed,
                Err(TryRecvError::Disconnected) => {
                    self.maintenance = None;
                    self.maintenance_error = true;
                    changed = true;
                }
            }
        }
        if self.maintenance_pending {
            self.maintenance_pending = false;
            let clear = self.clear_pending.take();
            let clear_requested = clear.is_some();
            let job_policy = clear.unwrap_or_else(|| policy.clone());
            if job_policy != policy {
                self.maintenance_pending = true;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            match std::thread::Builder::new().name("thumbnail-cache".into()).spawn(move || {
                let _ = tx.send(maintain(&job_policy, clear_requested));
            }) {
                Ok(_) => self.maintenance = Some(rx),
                Err(err) => {
                    self.maintenance_error = true;
                    log::debug!("could not start cache maintenance: {err}");
                }
            }
        }
        changed
    }

    pub(super) fn take_completed_path(&mut self) -> Option<(PathBuf, bool)> {
        self.completed_path.take()
    }

    /// Recheck a previously missing source barcode when its producer finishes.
    pub(super) fn source_barcodes_completed(
        &mut self,
        path: &std::path::Path,
        stream: usize,
        directory: &std::path::Path,
    ) {
        if self
            .source_barcode
            .request
            .as_ref()
            .is_some_and(|r| r.path.as_path() == path && r.stream == stream && r.directory.as_path() == directory)
        {
            self.source_barcode.receiver = None;
            self.source_barcode.attempted = false;
        }
        self.maintenance_pending = true;
    }

    pub(super) fn refresh_cache_stats(&mut self) {
        self.maintenance_pending = true;
    }

    pub(super) fn clear_cache(&mut self, settings: &Settings) {
        self.waveform.clear_pending();
        if let Some((_, stop, _)) = &self.barcode_worker {
            stop.store(true, Ordering::Relaxed);
        }
        self.clear_pending = Some(Policy {
            directory: settings.thumbnail_cache_dir(),
            days: settings.thumbnail_cache_days,
            mb: settings.thumbnail_cache_mb,
        });
        // Keep already loaded images; prevent an in-flight extraction from
        // writing the entry back after the user clears the cache.
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Relaxed);
            worker.control.cancel();
        }
        self.maintenance_error = false;
        self.maintenance_pending = true;
        self.stats = None;
    }

    pub(super) fn cache_label(&self) -> String {
        if self.maintenance_error {
            "Cache unavailable".into()
        } else if let Some(stats) = self.stats {
            format!("{:.1} MB · {} cached entries", stats.bytes as f64 / (1024.0 * 1024.0), stats.count)
        } else {
            "Calculating…".into()
        }
    }

    pub(super) fn available_visualization(
        &self,
        st: &PlaybackState,
        settings: &Settings,
        fullscreen: bool,
    ) -> TimelineVisualization {
        let mode = settings.timeline_visualization(fullscreen);
        let displayed = &self.displayed[usize::from(fullscreen)];
        if mode == TimelineVisualization::Bitrate {
            displayed.set(None);
            return if self.bitrate.ready(st, settings) { mode } else { TimelineVisualization::None };
        }
        if mode == TimelineVisualization::None {
            displayed.set(None);
            return mode;
        }
        let request = Request::from_state(st, settings);
        let samples_ready =
            request.is_some() && self.request == request && (!self.previews.is_empty() || self.compressed.is_some());
        let video_ready = |mode| {
            (request.is_some() && self.request == request && self.source_barcode.image_for(mode).is_some())
                || (samples_ready
                    && (matches!(mode, TimelineVisualization::Filmstrip | TimelineVisualization::FilmstripWaveform)
                        || self.barcodes.iter().any(|(m, _)| *m == mode)))
        };
        let audio = self.waveform.ready(st, settings);
        let video = video_ready(mode);
        let available = if mode.uses_video()
            && !video
            && audio
            && settings.waveform_on_playback(false)
            && st.media.as_ref().is_some_and(|m| !m.has_video())
        {
            TimelineVisualization::Waveform
        } else {
            mode.available(video, audio)
        };
        let video_pending = mode.uses_video()
            && !video
            && request.as_ref().is_some_and(|request| {
                if self.source_barcode.receiver.is_some() {
                    true
                } else if samples_ready {
                    !self.barcode_failed.contains(&mode)
                } else {
                    self.request.as_ref() != Some(request)
                        || !self.attempted
                        || self
                            .worker
                            .as_ref()
                            .is_some_and(|w| &w.request == request && !w.cancel.load(Ordering::Relaxed))
                }
            });
        let audio_pending = mode.uses_audio() && !audio && self.waveform.pending(st, settings, fullscreen);
        // Keep the last usable visualization while the new one is being loaded.
        // Revalidate its data against the current media and enabled settings.
        let previous =
            displayed.get().map_or(TimelineVisualization::None, |old| old.available(video_ready(old), audio));
        let visible = display_during_transition(available, previous, video_pending || audio_pending);
        displayed.set((visible != TimelineVisualization::None).then_some(visible));
        visible
    }

    pub(super) fn has_previews(&self, st: &PlaybackState, settings: &Settings, fullscreen: bool) -> bool {
        self.available_visualization(st, settings, fullscreen) != TimelineVisualization::None
    }

    pub(super) fn age_barcode_display(&self) {
        self.barcode_display.borrow_mut().age();
    }

    pub(super) fn take_retired_barcode_images(&self) -> Vec<ImageId> {
        std::mem::take(&mut self.barcode_display.borrow_mut().retired)
    }

    fn barcode_for(&self, mode: TimelineVisualization) -> Option<(Arc<Barcode>, bool)> {
        self.source_barcode.image_for(mode).map(|barcode| (barcode, true)).or_else(|| {
            self.barcodes.iter().find(|(existing, _)| *existing == mode).map(|(_, barcode)| (barcode.clone(), false))
        })
    }

    pub(super) fn current_barcode(
        &self,
        mode: TimelineVisualization,
        state: &PlaybackState,
        settings: &Settings,
    ) -> Option<(Arc<Barcode>, bool)> {
        let request = Request::from_state(state, settings)?;
        (self.request.as_ref() == Some(&request)).then(|| self.barcode_for(mode)).flatten()
    }

    pub(super) fn visualization(
        &self,
        mode: TimelineVisualization,
        duration: f64,
        height: f32,
        resizing: bool,
        barcode_bars: Option<super::theme::Theme>,
    ) -> AnyElement {
        match mode {
            TimelineVisualization::Filmstrip => self.filmstrip(duration, height),
            TimelineVisualization::Waveform => self.waveform.element(height, 0.0, resizing),
            TimelineVisualization::FilmstripWaveform => div()
                .absolute()
                .size_full()
                .child(self.filmstrip(duration, height * 0.6))
                .child(self.waveform.element(height * 0.4, height * 0.6, resizing))
                .into_any_element(),
            TimelineVisualization::None | TimelineVisualization::Bitrate => div().into_any_element(),
            _ => {
                let barcode = self.barcode_for(mode).map(|(barcode, _)| barcode);
                if let Some(theme) = barcode_bars
                    && mode.is_single_row_barcode()
                    && let Some(barcode) = barcode.as_ref().filter(|barcode| barcode.image.height() == 1)
                {
                    return super::barcode::bar_graph(
                        barcode.clone(),
                        height,
                        mode == TimelineVisualization::BarcodeAverage,
                        theme,
                    );
                }
                let display = self.barcode_display.clone();
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let Some(source) = &barcode else {
                            return;
                        };
                        let w = f32::from(bounds.size.width);
                        let h = f32::from(bounds.size.height);
                        if w <= 0.0 || h <= 0.0 {
                            return;
                        }
                        let scale = window.scale_factor();
                        let width = (w * scale).round().clamp(1.0, 4096.0) as u32;
                        let height = (h * scale).round().clamp(1.0, 1024.0) as u32;
                        let mut display = display.borrow_mut();
                        // Stretch the existing texture during panel drags; rebuild at
                        // the final physical size when the slider is released.
                        if display
                            .image
                            .as_ref()
                            .is_none_or(|(m, w, h, _)| *m != mode || (!resizing && (*w != width || *h != height)))
                        {
                            display.invalidate();
                            let raster = super::barcode::display_raster(&source.image, width, height);
                            display.image = Some((
                                mode,
                                width,
                                height,
                                Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(raster)])),
                            ));
                        }
                        if let Some((_, _, _, image)) = &display.image {
                            let _ = window.paint_image(bounds, Corners::default(), image.clone(), 0, false);
                            display.painted = true;
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .h(px(height))
                .into_any_element()
            }
        }
    }

    fn filmstrip(&self, duration: f64, filmstrip_height: f32) -> AnyElement {
        if let Some(cache) = &self.compressed {
            let cache = cache.clone();
            let display = self.adaptive_filmstrip.display.clone();
            return canvas(
                |_, _, _| (),
                move |clip, _, window, _| {
                    let width = f32::from(clip.size.width);
                    let height = f32::from(clip.size.height);
                    if width <= 0.0 || height <= 0.0 {
                        return;
                    }
                    let (source_width, source_height) = cache.dimensions();
                    let aspect = source_width as f32 / source_height as f32;
                    let count = ((width / (height * aspect)).round() as usize).clamp(1, 1024);
                    let cell = width / count as f32;
                    let physical_scale = window.scale_factor();
                    let target_width = (cell * physical_scale).ceil().clamp(1.0, source_width as f32) as u32;
                    let target_height = (height * physical_scale).ceil().clamp(1.0, source_height as f32) as u32;
                    let times: Vec<_> = cache.sample_times().collect();
                    let layout = filmstrip_layout(&times, duration, count, target_width, target_height);
                    let mut display = display.borrow_mut();
                    display.requested = Some(layout);
                    // Keep the previous layout visible while the replacement is decoded.
                    let Some(ready) = &display.ready else {
                        return;
                    };
                    if ready.indices.is_empty() {
                        return;
                    }
                    let cell = width / ready.indices.len() as f32;
                    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                        for (i, index) in ready.indices.iter().enumerate() {
                            let Ok(position) = display.decoded.binary_search_by_key(index, |(j, _)| *j) else {
                                continue;
                            };
                            let preview = &display.decoded[position].1;
                            let scale =
                                ((cell - 1.0).max(0.0) / preview.width as f32).min(height / preview.height as f32);
                            let w = preview.width as f32 * scale;
                            let h = preview.height as f32 * scale;
                            let target = Bounds::new(
                                point(
                                    clip.origin.x + px(i as f32 * cell + (cell - w) * 0.5),
                                    clip.origin.y + px((height - h) * 0.5),
                                ),
                                size(px(w), px(h)),
                            );
                            let _ = window.paint_image(target, Corners::default(), preview.image.clone(), 0, false);
                        }
                    });
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .w_full()
            .h(px(filmstrip_height))
            .into_any_element();
        }
        let previews = self.previews.clone();
        let selection = self.filmstrip_selection.clone();
        canvas(
            |_, _, _| (),
            move |clip, _, window, _| {
                let bounds = clip;
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);
                if width <= 0.0 || height <= 0.0 || previews.is_empty() {
                    return;
                }
                window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                    let aspect = previews[0].width as f32 / previews[0].height as f32;
                    let count = ((width / (height * aspect)).round() as usize).clamp(1, 1024);
                    let cell = width / count as f32;
                    let mut selection = selection.borrow_mut();
                    if selection.as_ref().is_none_or(|(n, d, _)| *n != count || *d != duration) {
                        let indices = (0..count)
                            .filter_map(|i| {
                                let time = (i as f64 + 0.5) / count as f64 * duration;
                                nearest_sorted_index(previews.as_slice(), time, |preview| preview.time)
                            })
                            .collect();
                        *selection = Some((count, duration, indices));
                    }
                    let Some((_, _, indices)) = selection.as_ref() else {
                        return;
                    };
                    for (i, &index) in indices.iter().enumerate() {
                        let preview = &previews[index];
                        let scale = ((cell - 1.0).max(0.0) / preview.width as f32).min(height / preview.height as f32);
                        let w = preview.width as f32 * scale;
                        let h = preview.height as f32 * scale;
                        let target = Bounds::new(
                            point(
                                bounds.origin.x + px(i as f32 * cell + (cell - w) * 0.5),
                                bounds.origin.y + px((height - h) * 0.5),
                            ),
                            size(px(w), px(h)),
                        );
                        if target.intersect(&clip).size.width > px(0.) {
                            let _ = window.paint_image(target, Corners::default(), preview.image.clone(), 0, false);
                        }
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .h(px(filmstrip_height))
        .into_any_element()
    }

    pub(super) fn has_playlist_samples(&self, path: &std::path::Path, spec: ThumbnailSpec) -> bool {
        self.request.as_ref().is_some_and(|request| request.path.as_path() == path && request.spec == spec)
            && (!self.previews.is_empty() || self.compressed.is_some())
    }

    pub(super) fn scrub_playlist(&self, path: &std::path::Path, spec: ThumbnailSpec, time: f64) -> Option<Preview> {
        if !self.has_playlist_samples(path, spec) {
            return None;
        }
        if self.compressed.is_some() {
            return self.adaptive_hover.preview(time);
        }
        self.for_playlist(path, spec, time).cloned()
    }

    pub(super) fn prepare_chapters(&self, st: &PlaybackState, settings: &Settings) {
        if !settings.chapter_thumbnails || self.request != Request::from_state(st, settings) {
            return;
        }
        let (Some(cache), Some(media)) = (&self.compressed, &st.media) else { return };
        let times = &self.adaptive_hover.times;
        let mut indices: Vec<_> =
            media.chapters.iter().filter_map(|c| chapter_sample_index(times, c.start, c.end, |time| *time)).collect();
        indices.sort_unstable();
        indices.dedup();
        let (width, height) = cache.dimensions();
        // Chapter menu images are small display rasters, not scrubbing images.
        let bytes = u64::from(width) * u64::from(height) * 4 * indices.len().max(1) as u64;
        let scale = (176.0 / f64::from(width))
            .min(100.0 / f64::from(height))
            .min((ADAPTIVE_FILMSTRIP_BYTES as f64 / bytes as f64).sqrt())
            .min(1.0);
        let layout = FilmstripLayout {
            indices,
            width: (f64::from(width) * scale).floor().max(1.0) as u32,
            height: (f64::from(height) * scale).floor().max(1.0) as u32,
        };
        self.adaptive_chapters.display.borrow_mut().requested = Some(layout);
    }

    pub(super) fn chapter_has_sample(&self, st: &PlaybackState, settings: &Settings, start: f64, end: f64) -> bool {
        if !settings.timeline_thumbnails
            || !settings.chapter_thumbnails
            || self.request != Request::from_state(st, settings)
        {
            return false;
        }
        if self.compressed.is_some() {
            chapter_sample_index(&self.adaptive_hover.times, start, end, |time| *time).is_some()
        } else {
            self.for_chapter(st, settings, start, end).is_some()
        }
    }

    pub(super) fn chapter_preview(
        &self,
        st: &PlaybackState,
        settings: &Settings,
        start: f64,
        end: f64,
    ) -> Option<Preview> {
        if !settings.timeline_thumbnails
            || !settings.chapter_thumbnails
            || self.request != Request::from_state(st, settings)
        {
            return None;
        }
        if self.compressed.is_some() {
            let index = chapter_sample_index(&self.adaptive_hover.times, start, end, |time| *time)?;
            return self
                .adaptive_chapters
                .display
                .borrow()
                .decoded
                .iter()
                .find(|(i, _)| *i == index)
                .map(|(_, p)| p.clone());
        }
        self.for_chapter(st, settings, start, end).cloned()
    }

    pub(super) fn nearest_sample_time(&self, st: &PlaybackState, settings: &Settings, time: f64) -> Option<f64> {
        if !settings.timeline_thumbnails || self.request != Request::from_state(st, settings) {
            return None;
        }
        if self.compressed.is_some() {
            let times = &self.adaptive_hover.times;
            return nearest_sorted_index(times, time, |t| *t).map(|i| times[i]);
        }
        self.nearest_sample(st, settings, time).map(|p| p.time)
    }

    pub(super) fn for_playlist(&self, path: &std::path::Path, spec: ThumbnailSpec, time: f64) -> Option<&Preview> {
        let request = self.request.as_ref()?;
        if request.path.as_path() != path || request.spec != spec {
            return None;
        }
        nearest_sorted_index(self.previews.as_slice(), time, |preview| preview.time).map(|index| &self.previews[index])
    }

    pub(super) fn for_chapter(
        &self,
        st: &PlaybackState,
        settings: &Settings,
        start: f64,
        end: f64,
    ) -> Option<&Preview> {
        if !settings.timeline_thumbnails
            || !settings.chapter_thumbnails
            || self.request != Request::from_state(st, settings)
        {
            return None;
        }
        let target = start + (end - start) * 0.25;
        self.previews
            .iter()
            .filter(|p| p.time >= start && p.time < end)
            .min_by(|a, b| (a.time - target).abs().total_cmp(&(b.time - target).abs()))
    }

    pub(super) fn nearest(
        &self,
        st: &PlaybackState,
        settings: &Settings,
        time: f64,
        fullscreen: bool,
    ) -> Option<Preview> {
        if !settings.timeline_hover_enabled(fullscreen) {
            return None;
        }
        if !settings.timeline_thumbnails || self.request != Request::from_state(st, settings) {
            return None;
        }
        if self.compressed.is_some() {
            return self.adaptive_hover.preview(time);
        }
        self.nearest_sample(st, settings, time).cloned()
    }

    pub(super) fn nearest_sample(&self, st: &PlaybackState, settings: &Settings, time: f64) -> Option<&Preview> {
        // Do not show the previous file's preview before the next UI tick.
        if !settings.timeline_thumbnails || self.request != Request::from_state(st, settings) {
            return None;
        }
        nearest_sorted_index(self.previews.as_slice(), time, |preview| preview.time).map(|index| &self.previews[index])
    }
}

pub(super) fn filmstrip_height(
    settings: &Settings,
    window: &gpui::Window,
    cx: &mut gpui::Context<super::player::PlayerView>,
) -> f32 {
    let max = settings.visualization_height(window.is_fullscreen()) as f32;
    let min = settings.timeline_filmstrip_min_height.clamp(12, max as u32) as f32;
    if !settings.timeline_adaptive || window.is_fullscreen() {
        return max;
    }
    let Some(display) = window.display(cx).or_else(|| cx.primary_display()) else {
        return max;
    };
    let width = f32::from(display.bounds().size.width);
    if width <= 0.0 {
        return max;
    }
    let ratio = f32::from(window.viewport_size().width) / width;
    min + (max - min) * ((ratio - 0.25) / 0.5).clamp(0.0, 1.0)
}

const HOVER_PREVIEW_DETAIL_HEIGHT: f32 = 18.0;

// Reserve frame padding and the captions below the image before sizing it.
pub(super) fn hover_preview_dimensions(
    settings: ThumbnailDisplaySettings,
    image: (u32, u32),
    available: (f32, f32),
    detail: bool,
) -> Option<(f32, f32)> {
    let caption_height = if detail { 32.0 + HOVER_PREVIEW_DETAIL_HEIGHT } else { 32.0 };
    settings.fitted_dimensions(image, (available.0 - 4.0, available.1 - caption_height))
}

pub(super) fn hover_preview(
    fraction: f32,
    preview: &Preview,
    dimensions: (f32, f32),
    background: Hsla,
    extra: f32,
    label: String,
    detail: Option<&str>,
) -> AnyElement {
    let image = preview.image.clone();
    let (w, h) = dimensions;
    div()
        .absolute()
        .bottom(px(22. + extra))
        .left(relative(fraction))
        .ml(px(-(w + 4.) * fraction))
        .p(px(2.))
        .w(px(w + 4.))
        .flex()
        .flex_col()
        .items_center()
        .bg(background)
        .rounded(px(4.))
        .child(
            canvas(
                |bounds, _, _| bounds,
                move |bounds, _, window, _| {
                    let _ = window.paint_image(bounds, Corners::default(), image.clone(), 0, false);
                },
            )
            .w(px(w))
            .h(px(h)),
        )
        .child(
            div()
                .w_full()
                .h(px(24.))
                .px_1()
                .py(px(3.))
                .truncate()
                .text_center()
                .text_size(px(12.))
                .text_color(gpui::white())
                .child(label),
        )
        .when_some(detail, |frame, detail| {
            frame.child(
                div()
                    .w_full()
                    .h(px(HOVER_PREVIEW_DETAIL_HEIGHT))
                    .px_1()
                    .truncate()
                    .text_center()
                    .text_size(px(11.))
                    .text_color(gpui::white())
                    .child(detail.to_owned()),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_hover_display_fits_image_and_caption() {
        let settings = ThumbnailDisplaySettings::default();
        for image in [(160, 90), (640, 360)] {
            assert_eq!(hover_preview_dimensions(settings, image, (800.0, 500.0), false), Some((240.0, 135.0)));
        }
        assert_eq!(hover_preview_dimensions(settings, (640, 360), (164.0, 500.0), false), Some((160.0, 90.0)));
        assert_eq!(hover_preview_dimensions(settings, (640, 360), (800.0, 122.0), false), Some((160.0, 90.0)));
        assert_eq!(hover_preview_dimensions(settings, (640, 360), (800.0, 140.0), true), Some((160.0, 90.0)));
        assert_eq!(hover_preview_dimensions(settings, (640, 360), (800.0, 32.0), false), None);
    }

    #[test]
    fn barcode_display_retires_only_after_idle_renders() {
        let image = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(image::RgbaImage::new(1, 1))]));
        let id = image.id;
        let mut display =
            BarcodeDisplay { image: Some((TimelineVisualization::BarcodeAverage, 1, 1, image)), ..Default::default() };
        for _ in 0..119 {
            display.age();
        }
        assert!(display.image.is_some());
        display.painted = true;
        display.age();
        assert_eq!(display.idle_renders, 0);
        for _ in 0..120 {
            display.age();
        }
        assert!(display.image.is_none());
        assert_eq!(display.retired, vec![id]);
        display.age();
        assert_eq!(display.retired.len(), 1);
    }

    #[test]
    fn adaptive_filmstrip_layout_bounds_memory_and_preserves_order() {
        let times: Vec<_> = (0..960).map(|i| i as f64).collect();
        let layout = filmstrip_layout(&times, 960.0, 1024, 640, 360);
        assert_eq!(layout.indices.len(), 1024);
        assert!(layout.indices.windows(2).all(|p| p[0] <= p[1]));
        let unique = layout.indices.windows(2).filter(|p| p[0] != p[1]).count() + 1;
        assert!(u64::from(layout.width) * u64::from(layout.height) * 4 * unique as u64 <= ADAPTIVE_FILMSTRIP_BYTES);
        let small = filmstrip_layout(&times, 960.0, 12, 240, 135);
        assert_eq!((small.width, small.height), (240, 135));
    }

    #[test]
    fn adaptive_chapter_selection_respects_boundaries() {
        let times = [0.0, 1.0, 2.0, 4.0, 8.0];
        assert_eq!(chapter_sample_index(&times, 1.0, 4.0, |t| *t), Some(2));
        assert_eq!(chapter_sample_index(&times, 2.1, 4.0, |t| *t), None);
        assert_eq!(chapter_sample_index(&times, 4.0, 8.0, |t| *t), Some(3));
        assert_eq!(chapter_sample_index(&times, 8.0, 8.0, |t| *t), None);
        assert_eq!(chapter_sample_index(&times, f64::NAN, 8.0, |t| *t), None);
        assert_eq!(chapter_sample_index(&times, 0.0, 4.0, |t| *t), Some(1));
    }

    #[test]
    fn adaptive_hover_prioritizes_target_and_bounds_neighbors() {
        assert_eq!(hover_decode_order(4, 10), vec![4, 3, 5, 2, 6]);
        assert_eq!(hover_decode_order(0, 3), vec![0, 1, 2]);
        assert_eq!(hover_decode_order(2, 3), vec![2, 1, 0]);
        assert!(hover_decode_order(3, 3).is_empty());
        let hover = AdaptiveHover { times: vec![0.0, 1.0, 2.0], ..Default::default() };
        assert!(hover.preview(0.1).is_none());
        assert_eq!(hover.requested.get(), Some(0));
        assert!(hover.preview(1.9).is_none());
        assert_eq!(hover.requested.get(), Some(2));
    }

    #[test]
    fn timeline_nearest_sample_matches_linear_selection() {
        let times = [0.0_f64, 0.25, 2.0, 7.5, 10.0, 90.0];
        for step in -10..=1000 {
            let target = f64::from(step) / 10.0;
            let expected = times
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| (**a - target).abs().total_cmp(&(**b - target).abs()))
                .map(|(index, _)| index);
            assert_eq!(nearest_sorted_index(&times, target, |time| *time), expected);
        }
        assert_eq!(nearest_sorted_index(&times, 1.125, |time| *time), Some(1));
        assert_eq!(nearest_sorted_index(&times, f64::NAN, |time| *time), None);
        assert_eq!(nearest_sorted_index(&[] as &[f64], 0.0, |time| *time), None);
        assert_eq!(nearest_sorted_index(&[2.0], 5.0, |time| *time), Some(0));
    }

    #[test]
    fn visualization_transition_keeps_previous_until_ready_or_failed() {
        use TimelineVisualization::{BarcodeAverage, Filmstrip, FilmstripWaveform, None};
        assert_eq!(display_during_transition(None, Filmstrip, true), Filmstrip);
        assert_eq!(display_during_transition(BarcodeAverage, Filmstrip, false), BarcodeAverage);
        assert_eq!(display_during_transition(None, Filmstrip, false), None);
        assert_eq!(display_during_transition(None, None, true), None);
        assert_eq!(display_during_transition(Filmstrip, BarcodeAverage, true), BarcodeAverage);
        assert_eq!(display_during_transition(FilmstripWaveform, BarcodeAverage, false), FilmstripWaveform);
    }

    #[test]
    fn source_barcode_display_discards_stale_results() {
        let mode = TimelineVisualization::BarcodeAverage;
        let request = SourceBarcodeRequest {
            path: PathBuf::from("old.mp4"),
            stream: 0,
            directory: PathBuf::from("cache"),
            mode,
            recipe: Default::default(),
            frame_sampling: FrameSampling::Fast,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let mut display =
            SourceBarcodeDisplay { request: Some(request.clone()), receiver: Some(rx), attempted: true, image: None };
        tx.send(Some(Barcode { image: image::RgbaImage::new(1, 1), analysis: None })).unwrap();
        assert!(display.update(Some(request)));
        assert!(display.image_for(mode).is_some());
        assert!(display.image_for(TimelineVisualization::Luma).is_none());
        let (stale_tx, stale_rx) = std::sync::mpsc::channel();
        display.receiver = Some(stale_rx);
        assert!(display.update(None));
        assert!(display.image_for(mode).is_none());
        assert!(stale_tx.send(Some(Barcode { image: image::RgbaImage::new(1, 1), analysis: None })).is_err());
    }

    #[test]
    fn disconnected_barcode_worker_is_not_retried_until_reselection() {
        let mode = TimelineVisualization::BarcodeAverage;
        let mut settings = Settings::default();
        settings.set_timeline_visualization(false, mode);
        let (tx, rx) = std::sync::mpsc::channel();
        drop(tx);
        let mut timeline = TimelineThumbnails {
            barcode_worker: Some((mode, Arc::new(AtomicBool::new(false)), rx)),
            barcode_requested: Some(mode),
            ..Default::default()
        };
        assert!(timeline.update_barcodes(&settings, 10.0, false));
        assert!(timeline.barcode_failed.contains(&mode));
        assert!(!timeline.update_barcodes(&settings, 10.0, false));
        assert!(timeline.barcode_failed.contains(&mode));
        settings.set_timeline_visualization(false, TimelineVisualization::Filmstrip);
        timeline.update_barcodes(&settings, 10.0, false);
        settings.set_timeline_visualization(false, mode);
        timeline.update_barcodes(&settings, 10.0, false);
        assert!(!timeline.barcode_failed.contains(&mode));
    }

    #[test]
    fn timeline_playlist_identity_includes_resolution() {
        let spec = ThumbnailSpec::standard(0, 20);
        let request = Request {
            policy: ThumbnailPolicy::default(),
            path: "movie.mp4".into(),
            spec,
            directory: "cache".into(),
            decoded_budget: 256 * 1024 * 1024,
        };
        let mut timeline = TimelineThumbnails { request: Some(request.clone()), ..Default::default() };
        Arc::make_mut(&mut timeline.previews)
            .push(Preview::from_bgra(Thumbnail { time: 1.0, image: image::RgbaImage::new(1, 1) }));
        assert!(timeline.has_playlist_samples(&request.path, spec));
        assert!(timeline.for_playlist(&request.path, spec, 1.0).is_some());
        let other = ThumbnailSpec { width: 640, height: 360, ..spec };
        assert!(!timeline.has_playlist_samples(&request.path, other));
        assert!(timeline.scrub_playlist(&request.path, other, 1.0).is_none());
        assert!(timeline.for_playlist(&request.path, other, 1.0).is_none());
    }

    #[test]
    fn background_tasks_timeline_generation_not_cache_reads() {
        let (_tx, result) = std::sync::mpsc::channel();
        let mut worker = Worker {
            control: Arc::new(TaskControl::default()),
            task_id: None,
            request: Request {
                policy: ThumbnailPolicy::default(),
                path: "movie.mp4".into(),
                spec: ThumbnailSpec::standard(0, 20),
                directory: "cache".into(),
                decoded_budget: 256 * 1024 * 1024,
            },
            may_generate: true,
            cancel: Arc::new(AtomicBool::new(false)),
            generating: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(GenerationProgress::new(20)),
            result,
        };
        let mut registry = TaskRegistry::default();
        worker.sync_task(&mut registry);
        assert_eq!(registry.snapshots().count(), 0);
        worker.generating.store(true, Ordering::Relaxed);
        worker.sync_task(&mut registry);
        worker.sync_task(&mut registry);
        assert_eq!(registry.snapshots().count(), 1);
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Running);
        worker.cancel.store(true, Ordering::Relaxed);
        worker.control.cancel();
        worker.sync_task(&mut registry);
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Cancelling);
        worker.finish_task(&mut registry, &Err(anyhow::anyhow!("cancelled")));
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Cancelled);
    }

    #[test]
    fn background_tasks_timeline_user_cancel_keeps_attempted() {
        let request = Request {
            policy: ThumbnailPolicy::default(),
            path: "movie.mp4".into(),
            spec: ThumbnailSpec::standard(0, 20),
            directory: "cache".into(),
            decoded_budget: 256 * 1024 * 1024,
        };
        let (_tx, result) = std::sync::mpsc::channel();
        let mut registry = TaskRegistry::default();
        let mut worker = Worker {
            control: Arc::new(TaskControl::default()),
            task_id: None,
            request: request.clone(),
            may_generate: true,
            cancel: Arc::new(AtomicBool::new(false)),
            generating: Arc::new(AtomicBool::new(true)),
            progress: Arc::new(GenerationProgress::new(20)),
            result,
        };
        worker.sync_task(&mut registry);
        let id = worker.task_id.unwrap();
        let mut timeline =
            TimelineThumbnails { request: Some(request.clone()), worker: Some(worker), ..Default::default() };
        assert!(timeline.pause_generation_task(id, &mut registry));
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Pausing);
        assert!(timeline.resume_generation_task(id, &mut registry));
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Running);
        assert!(timeline.pause_generation_task(id, &mut registry));
        assert!(timeline.cancel_generation_task(id, &mut registry));
        assert_eq!(timeline.worker.as_ref().unwrap().control.status(), ControlStatus::Cancelled);
        assert!(timeline.attempted);
        assert!(timeline.busy_for(&request.path, Some(0)));
        assert!(!timeline.cancel_generation_task(id, &mut registry));
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Cancelling);
    }

    #[test]
    fn background_tasks_timeline_deferred_generation_waits_without_repeated_reads() {
        let mut timeline = TimelineThumbnails { attempted: true, deferred_generation: true, ..Default::default() };
        for _ in 0..3 {
            timeline.retry_deferred_generation(true);
            assert!(timeline.attempted);
            assert!(timeline.deferred_generation);
        }
        timeline.retry_deferred_generation(false);
        assert!(!timeline.attempted);
        assert!(!timeline.deferred_generation);

        // A successful cache-only read needs no subsequent generation.
        timeline.attempted = true;
        timeline.deferred_generation = true;
        Arc::make_mut(&mut timeline.previews)
            .push(Preview::from_bgra(Thumbnail { time: 1.0, image: image::RgbaImage::new(1, 1) }));
        timeline.retry_deferred_generation(false);
        assert!(timeline.attempted);
        assert!(!timeline.deferred_generation);
    }

    #[test]
    fn cancelling_timeline_worker_keeps_its_media_reserved() {
        let request = Request {
            policy: ThumbnailPolicy::default(),
            path: "movie.mp4".into(),
            spec: ThumbnailSpec::standard(0, 20),
            directory: "cache".into(),
            decoded_budget: 256 * 1024 * 1024,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, result) = std::sync::mpsc::channel();
        let mut timeline = TimelineThumbnails {
            request: Some(request.clone()),
            worker: Some(Worker {
                control: Arc::new(TaskControl::default()),
                task_id: None,
                request: request.clone(),
                may_generate: false,
                cancel: cancel.clone(),
                generating: Arc::new(AtomicBool::new(true)),
                progress: Arc::new(GenerationProgress::new(20)),
                result,
            }),
            ..Default::default()
        };
        assert!(timeline.reset().is_empty());
        assert!(cancel.load(Ordering::Relaxed));
        assert!(timeline.busy_for(&request.path, Some(0)));
        assert!(!timeline.busy_for(&request.path, Some(1)));
        assert!(!timeline.generating());
    }
}
