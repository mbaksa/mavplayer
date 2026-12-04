//! Waveform display and its independently cancellable analysis job.
use super::background_tasks::{
    ControlStatus, GenerationQueue, PersistedGeneration, TaskControl, TaskId, TaskInfo, TaskKind, TaskRegistry,
    TaskState,
};
use crate::engine::{
    MediaSource, PlaybackState, Player, Status, TrackId,
    waveform::{self, Peaks, Progress},
};
use crate::settings::Settings;
use gpui::{AnyElement, Corners, ImageId, RenderImage, canvas, prelude::*, px};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{Receiver, TryRecvError},
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    path: PathBuf,
    stream: Option<usize>,
    directory: PathBuf,
}
impl Request {
    fn media(st: &PlaybackState, settings: &Settings) -> Option<Self> {
        if !settings.timeline_waveform || !matches!(st.status, Status::Playing | Status::Paused | Status::Ended) {
            return None;
        }
        let (Some(MediaSource::File(path)), Some(TrackId::Stream(stream)), Some(media)) =
            (&st.source, st.selected.audio, &st.media)
        else {
            return None;
        };
        if !media.seekable || !media.duration.is_finite() || media.duration <= 0.0 {
            return None;
        }
        Some(Self { path: path.clone(), stream: Some(stream), directory: settings.thumbnail_cache_dir() })
    }
    fn wanted(st: &PlaybackState, settings: &Settings, fullscreen: bool) -> Option<Self> {
        let auto_audio = st.media.as_ref().is_some_and(|m| settings.waveform_on_playback(m.has_video()));
        if !auto_audio && !settings.timeline_visualization(fullscreen).uses_audio() {
            return None;
        }
        Self::media(st, settings)
    }
}
#[derive(Clone)]
struct Job {
    request: Request,
    force: bool,
    task_id: Option<TaskId>,
}
struct Worker {
    job: Job,
    manual: bool,
    stop: Arc<AtomicBool>,
    control: Arc<TaskControl>,
    progress: Arc<Progress>,
    result: Receiver<anyhow::Result<(Request, Peaks)>>,
}
impl Worker {
    fn cancel(&self) -> bool {
        let first = !self.stop.swap(true, Ordering::Relaxed);
        self.control.cancel();
        first
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) struct Activity {
    progress: Arc<Progress>,
    name: String,
    position: Option<usize>,
    total: Arc<AtomicUsize>,
}
impl Activity {
    pub(super) fn label(&self) -> String {
        let label = if self.progress.generating.load(Ordering::Relaxed) {
            format!("Generating audio waveform ({}% done)", self.progress.percent.load(Ordering::Relaxed))
        } else {
            "Checking audio waveform cache".into()
        };
        if let Some(x) = self.position {
            format!("{label}\n{} ({x}/{})", self.name, self.total.load(Ordering::Relaxed))
        } else {
            format!("{label}\n{}", self.name)
        }
    }
}

#[derive(Default)]
struct DisplayImage {
    image: Option<(usize, usize, Arc<RenderImage>)>,
    retired: Vec<ImageId>,
}
impl DisplayImage {
    fn invalidate(&mut self) {
        if let Some((_, _, image)) = self.image.take() {
            self.retired.push(image.id);
        }
    }
}

fn rasterize_peaks(peaks: &Peaks, columns: usize, height: usize) -> image::RgbaImage {
    let mut image = image::RgbaImage::new(columns as u32, height as u32);
    if height == 0 {
        return image;
    }
    let h = height as f32;
    for (x, peak) in reduce_peaks(peaks, columns).iter().enumerate() {
        let lo = peak[0] as f32 / 32768.0;
        let hi = peak[1] as f32 / 32768.0;
        let y = (h * (1.0 - hi) * 0.5).clamp(0.0, h - 1.0);
        let bottom = (h * (1.0 - lo) * 0.5).clamp(y, h);
        // GPUI RenderImage expects BGRA; transparent pixels preserve the background.
        for row in y.floor() as usize..(y + (bottom - y).max(1.0)).ceil().min(h) as usize {
            image.put_pixel(x as u32, row as u32, image::Rgba([0xce, 0xb8, 0x88, 255]));
        }
    }
    image
}

fn reduce_peaks(peaks: &Peaks, columns: usize) -> Peaks {
    if peaks.is_empty() || columns == 0 {
        return Vec::new();
    }
    (0..columns)
        .map(|x| {
            let from = x * peaks.len() / columns;
            let to = ((x + 1) * peaks.len() / columns).max(from + 1).min(peaks.len());
            let slice = &peaks[from..to];
            [slice.iter().map(|p| p[0]).min().unwrap_or(0), slice.iter().map(|p| p[1]).max().unwrap_or(0)]
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Waveform {
    request: Option<Request>,
    worker: Option<Worker>,
    playback_worker: Option<Worker>,
    cache_reader: Option<(Request, Receiver<anyhow::Result<Peaks>>)>,
    cache_read_attempt: Option<Request>,
    queue: std::collections::VecDeque<Job>,
    import_paths: std::collections::HashSet<PathBuf>,
    peaks: Option<Arc<Peaks>>,
    display_image: Rc<RefCell<DisplayImage>>,
    attempted: bool,
    maintenance: bool,
    completed: std::collections::VecDeque<(PathBuf, Option<usize>, bool)>,
    manual_done: usize,
    queue_total: Arc<AtomicUsize>,
    directory: Option<PathBuf>,
    queue_registry_dirty: bool,
    retired_task_ids: Vec<TaskId>,
    retiring_workers: Vec<Worker>,
}
impl Waveform {
    // Changing playback cancels automatic work, not explicitly queued work.
    pub(super) fn reset(&mut self) {
        if let Some(w) = &self.playback_worker {
            w.cancel();
        }
        self.request = None;
        self.cache_read_attempt = None;
        self.peaks = None;
        self.display_image.borrow_mut().invalidate();
        self.attempted = false;
    }
    pub(super) fn can_regenerate(&self, st: &PlaybackState, settings: &Settings) -> bool {
        Request::media(st, settings).is_some()
    }
    pub(super) fn regenerate(&mut self, player: &Player, settings: &Settings) {
        let Some(request) = player.with_state(|st| Request::media(st, settings)) else {
            return;
        };
        self.enqueue(request.path, request.stream, settings, true);
        // The regular player update registers and starts the queued job.
    }
    pub(super) fn enqueue(&mut self, path: PathBuf, stream: Option<usize>, settings: &Settings, force: bool) {
        let request = Request { path, stream, directory: settings.thumbnail_cache_dir() };
        if let Some(job) = self.queue.iter_mut().find(|j| j.request == request) {
            job.force |= force;
            return;
        }
        if let Some(w) = &mut self.worker
            && !w.stop.load(Ordering::Relaxed)
            && w.job.request == request
            && (!force || w.job.force || w.progress.generating.load(Ordering::Relaxed))
        {
            // An explicit request for work already running must survive a media change.
            if !w.manual {
                if self.queue.is_empty() {
                    self.manual_done = 0;
                }
                w.manual = true;
                self.queue_total.store(self.manual_done + self.queue.len() + 1, Ordering::Relaxed);
            }
            return;
        }
        if self.queue.is_empty() && !self.worker.as_ref().is_some_and(|w| w.manual && !w.stop.load(Ordering::Relaxed)) {
            self.manual_done = 0;
        }
        self.queue.push_back(Job { request, force, task_id: None });
        self.queue_registry_dirty = true;
        self.queue_total.store(
            self.manual_done
                + self.queue.len()
                + usize::from(self.worker.as_ref().is_some_and(|w| w.manual && !w.stop.load(Ordering::Relaxed))),
            Ordering::Relaxed,
        );
    }
    pub(super) fn protect_import_generation(&mut self, path: &std::path::Path) {
        self.import_paths.insert(path.to_path_buf());
    }
    pub(super) fn has_generation(&self) -> bool {
        self.worker.is_some() || self.playback_worker.is_some() || !self.queue.is_empty()
    }
    pub(super) fn retain_generation(&mut self, keep: impl Fn(&std::path::Path) -> bool) -> bool {
        self.import_paths.retain(|path| {
            self.queue.iter().any(|job| &job.request.path == path)
                || self.worker.as_ref().is_some_and(|w| &w.job.request.path == path && !w.stop.load(Ordering::Relaxed))
        });
        let imports = &self.import_paths;
        let keep = |path: &std::path::Path| imports.contains(path) || keep(path);
        let before = self.queue.len();
        let retired = &mut self.retired_task_ids;
        self.queue.retain(|job| {
            if keep(&job.request.path) {
                return true;
            }
            retired.extend(job.task_id);
            false
        });
        let cancelled = self.worker.as_ref().is_some_and(|w| !keep(&w.job.request.path) && w.cancel());
        if cancelled || before != self.queue.len() {
            self.queue_total.store(
                self.manual_done
                    + self.queue.len()
                    + usize::from(self.worker.as_ref().is_some_and(|w| w.manual && !w.stop.load(Ordering::Relaxed))),
                Ordering::Relaxed,
            );
        }
        cancelled || before != self.queue.len()
    }
    /// Also cover workers that have not yet registered their generation phase.
    pub(super) fn set_generation_paused(&mut self, paused: bool, registry: &mut TaskRegistry) {
        self.sync_generation_tasks(registry);
        for worker in self.worker.iter().chain(self.playback_worker.iter()) {
            if worker.stop.load(Ordering::Relaxed) {
                continue;
            }
            let changed = if paused { worker.control.pause() } else { worker.control.resume() };
            if changed && let Some(id) = worker.job.task_id {
                registry.transition(id, if paused { TaskState::Pausing } else { TaskState::Running }, None);
            }
        }
    }

    pub(super) fn pause_generation_task(&self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some(worker) = self.worker.iter().chain(self.playback_worker.iter()).find(|w| w.job.task_id == Some(id))
        else {
            return false;
        };
        if worker.job.task_id != Some(id) || worker.stop.load(Ordering::Relaxed) {
            return false;
        }
        if !registry.transition(id, TaskState::Pausing, None) {
            return false;
        }
        worker.control.pause()
    }

    pub(super) fn resume_generation_task(&self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some(worker) = self.worker.iter().chain(self.playback_worker.iter()).find(|w| w.job.task_id == Some(id))
        else {
            return false;
        };
        if worker.job.task_id != Some(id) || worker.stop.load(Ordering::Relaxed) {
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

    /// Cancel only the selected request, retaining the running slot until acknowledgement.
    pub(super) fn generation_checkpoint_jobs(&self, directory: &std::path::Path) -> Vec<PersistedGeneration> {
        let encode = |job: &Job| PersistedGeneration::Waveform {
            path: job.request.path.clone(),
            stream: job.request.stream,
            force: job.force,
        };
        let mut jobs = Vec::new();
        for worker in self.worker.iter().chain(self.playback_worker.iter()) {
            if !worker.stop.load(Ordering::Relaxed)
                && worker.job.request.directory == directory
                && (worker.manual || worker.progress.generating.load(Ordering::Relaxed))
            {
                jobs.push(encode(&worker.job));
            }
        }
        jobs.extend(self.queue.iter().filter(|job| job.request.directory == directory).map(encode));
        jobs
    }

    pub(super) fn generation_queue_ids(&self) -> impl Iterator<Item = (usize, TaskId)> + '_ {
        self.queue.iter().enumerate().filter_map(|(index, job)| job.task_id.map(|id| (index, id)))
    }

    pub(super) fn prioritize_generation_task(&mut self, id: TaskId) -> bool {
        let Some(index) = self.queue.iter().position(|job| job.task_id == Some(id)) else {
            return false;
        };
        if index != 0 {
            let job = self.queue.remove(index).expect("located waveform job");
            self.queue.push_front(job);
        }
        true
    }

    pub(super) fn cancel_generation_task(&mut self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let request = if let Some(worker) =
            self.worker.iter().chain(self.playback_worker.iter()).find(|w| w.job.task_id == Some(id))
        {
            if !worker.cancel() {
                return false;
            }
            registry.transition(id, TaskState::Cancelling, None);
            worker.job.request.clone()
        } else if let Some(index) = self.queue.iter().position(|job| job.task_id == Some(id)) {
            let job = self.queue.remove(index).expect("located waveform job");
            registry.transition(id, TaskState::Cancelled, None);
            job.request
        } else {
            return false;
        };
        // Do not immediately replace the cancelled job with playback generation.
        if self.request.as_ref().is_some_and(|current| {
            current.path == request.path
                && current.directory == request.directory
                && (request.stream.is_none() || current.stream == request.stream)
        }) {
            self.attempted = true;
        }
        if !self.queue.iter().any(|job| job.request.path == request.path)
            && !self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.job.request.path == request.path && !worker.stop.load(Ordering::Relaxed))
        {
            self.import_paths.remove(&request.path);
        }
        self.queue_total.store(
            self.manual_done
                + self.queue.len()
                + usize::from(
                    self.worker.as_ref().is_some_and(|worker| worker.manual && !worker.stop.load(Ordering::Relaxed)),
                ),
            Ordering::Relaxed,
        );
        true
    }

    pub(super) fn cancel_all_generation_tasks(&mut self, registry: &mut TaskRegistry) {
        self.sync_generation_tasks(registry);
        registry.cancel_queued_batch(self.queue.drain(..).filter_map(|job| job.task_id));
        self.queue_registry_dirty = false;
        let ids: Vec<_> = self.worker.iter().chain(self.playback_worker.iter()).filter_map(|w| w.job.task_id).collect();
        for id in ids {
            self.cancel_generation_task(id, registry);
        }
        // A playback cache lookup can still become generation after this tick.
        for worker in self.worker.iter().chain(self.playback_worker.iter()) {
            worker.cancel();
        }
        self.queue_total.store(self.manual_done, Ordering::Relaxed);
        self.import_paths.clear();
        self.attempted = true;
    }

    pub(super) fn clear_pending(&mut self) {
        for worker in [self.worker.take(), self.playback_worker.take()].into_iter().flatten() {
            worker.cancel();
            self.retiring_workers.push(worker);
        }
        self.retired_task_ids.extend(self.queue.drain(..).filter_map(|job| job.task_id));
        self.queue_registry_dirty = false;
        self.import_paths.clear();
        self.manual_done = 0;
        self.queue_total.store(0, Ordering::Relaxed);
        self.attempted = true;
    }
    pub(super) fn take_completed(&mut self) -> Option<(PathBuf, Option<usize>, bool)> {
        self.completed.pop_front()
    }
    pub(super) fn take_maintenance(&mut self) -> bool {
        std::mem::take(&mut self.maintenance)
    }
    pub(super) fn progress(&self) -> Option<Activity> {
        let w =
            self.playback_worker.iter().chain(self.worker.iter()).find(|w| {
                !w.stop.load(Ordering::Relaxed) && (w.manual || w.progress.generating.load(Ordering::Relaxed))
            })?;
        if w.stop.load(Ordering::Relaxed) {
            return None;
        }
        if !w.manual && !w.progress.generating.load(Ordering::Relaxed) {
            return None;
        }
        let name =
            w.job.request.path.file_name().unwrap_or(w.job.request.path.as_os_str()).to_string_lossy().into_owned();
        Some(Activity {
            progress: w.progress.clone(),
            name,
            position: w.manual.then_some(self.manual_done + 1),
            total: self.queue_total.clone(),
        })
    }
    fn sync_directory(&mut self, directory: PathBuf) {
        if self.directory.as_ref().is_some_and(|d| d != &directory) {
            self.clear_pending();
            self.reset();
        }
        self.directory = Some(directory);
    }
    fn sync_generation_tasks(&mut self, registry: &mut TaskRegistry) {
        for id in self.retired_task_ids.drain(..) {
            registry.transition(id, TaskState::Cancelled, None);
        }
        self.retiring_workers.retain(|worker| {
            if let Some(id) = worker.job.task_id {
                registry.transition(id, TaskState::Cancelling, None);
            }
            if matches!(worker.result.try_recv(), Err(TryRecvError::Empty)) {
                true
            } else {
                if let Some(id) = worker.job.task_id {
                    registry.transition(id, TaskState::Cancelled, None);
                }
                false
            }
        });
        if std::mem::take(&mut self.queue_registry_dirty) {
            for job in &mut self.queue {
                if job.task_id.is_none() {
                    job.task_id = Some(Self::register_job(&job.request, registry));
                }
            }
        }
        for worker in self.worker.iter_mut().chain(self.playback_worker.iter_mut()) {
            // Playback cache reads are not tasks. Register once analysis begins,
            // or when an explicit request promotes the worker to manual work.
            if worker.job.task_id.is_none() && (worker.manual || worker.progress.generating.load(Ordering::Relaxed)) {
                let id = Self::register_job(&worker.job.request, registry);
                registry.transition(id, TaskState::Running, None);
                worker.job.task_id = Some(id);
                if matches!(worker.control.status(), ControlStatus::Pausing | ControlStatus::Paused) {
                    registry.transition(id, TaskState::Pausing, None);
                }
            }
            if let Some(id) = worker.job.task_id {
                if worker.stop.load(Ordering::Relaxed) {
                    registry.transition(id, TaskState::Cancelling, None);
                } else if worker.control.status() == ControlStatus::Paused {
                    registry.transition(id, TaskState::Paused, None);
                }
                if worker.progress.generating.load(Ordering::Relaxed) {
                    registry.progress(id, worker.progress.percent.load(Ordering::Relaxed) as u8);
                }
            }
        }
    }

    fn register_job(request: &Request, registry: &mut TaskRegistry) -> TaskId {
        registry.insert(TaskInfo {
            kind: TaskKind::Waveform,
            path: request.path.clone(),
            stream: request.stream,
            cache_directory: request.directory.clone(),
            description: "Audio waveform".into(),
        })
    }

    // A read-only slot is independent of queued or paused generation. Keep at
    // most one read in flight, and never replace a newer displayed result.
    fn poll_cache_reader(&mut self) -> bool {
        let Some((request, receiver)) = &self.cache_reader else { return false };
        let result = match receiver.try_recv() {
            Err(TryRecvError::Empty) => return false,
            result => result,
        };
        let matches = self.request.as_ref() == Some(request) && self.cache_read_attempt.as_ref() == Some(request);
        self.cache_reader = None;
        if matches
            && self.peaks.is_none()
            && let Ok(Ok(peaks)) = result
        {
            self.peaks = Some(Arc::new(peaks));
            self.display_image.borrow_mut().invalidate();
            self.attempted = true;
            return true;
        }
        false
    }

    fn start_cache_reader(&mut self, request: &Request) {
        if self.cache_reader.is_some() || self.peaks.is_some() || self.cache_read_attempt.as_ref() == Some(request) {
            return;
        }
        let Some(stream) = request.stream else { return };
        let work = request.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.cache_read_attempt = Some(request.clone());
        match std::thread::Builder::new().name("waveform-cache-reader".into()).spawn(move || {
            super::background_priority::lower();
            let _ = tx.send(waveform::load_cached(&work.path, stream, &work.directory));
        }) {
            Ok(_) => self.cache_reader = Some((request.clone(), rx)),
            Err(e) => log::debug!("could not start waveform cache reader: {e}"),
        }
    }

    fn poll_worker(&mut self, slot: &mut Option<Worker>, registry: &mut TaskRegistry) -> bool {
        let mut changed = false;
        if let Some(worker) = slot.as_ref() {
            match worker.result.try_recv() {
                Ok(result) => {
                    if let Some(id) = worker.job.task_id {
                        let (state, error) = if worker.stop.load(Ordering::Relaxed) {
                            (TaskState::Cancelled, None)
                        } else {
                            match &result {
                                Ok(_) => (TaskState::Completed, None),
                                Err(e) => (TaskState::Failed, Some(format!("{e:#}"))),
                            }
                        };
                        registry.transition(id, state, error);
                    }
                    if !worker.stop.load(Ordering::Relaxed) {
                        match result {
                            Ok((request, peaks)) => {
                                self.completed.push_back((
                                    request.path.clone(),
                                    request.stream,
                                    worker.progress.generating.load(Ordering::Relaxed),
                                ));
                                if self.request.as_ref() == Some(&request) {
                                    self.peaks = Some(Arc::new(peaks));
                                    self.display_image.borrow_mut().invalidate();
                                    self.attempted = true;
                                }
                                self.maintenance = true;
                            }
                            Err(e) => log::debug!("waveform: {e}"),
                        }
                        if worker.manual {
                            self.manual_done += 1;
                        }
                    } else {
                        self.maintenance = true;
                    }
                    *slot = None;
                    changed = true;
                }
                Err(TryRecvError::Disconnected) => {
                    if let Some(id) = worker.job.task_id {
                        if worker.stop.load(Ordering::Relaxed) {
                            registry.transition(id, TaskState::Cancelled, None);
                        } else {
                            registry.transition(id, TaskState::Failed, Some("Waveform worker disconnected".into()));
                        }
                    }
                    if worker.manual && !worker.stop.load(Ordering::Relaxed) {
                        self.manual_done += 1;
                    }
                    *slot = None;
                    changed = true;
                }
                Err(TryRecvError::Empty) => {
                    return changed;
                }
            }
        }
        changed
    }

    fn start_worker(
        &mut self,
        job: Job,
        manual: bool,
        settings: &Settings,
        registry: &mut TaskRegistry,
    ) -> Option<Worker> {
        let work = job.clone();
        let cfg = settings.engine_config();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let control = Arc::new(TaskControl::default());
        let worker_control = control.clone();
        let progress = Arc::new(Progress::default());
        let progress_copy = progress.clone();
        let (tx, result) = std::sync::mpsc::channel();
        match std::thread::Builder::new().name("audio-waveform".into()).spawn(move || {
            super::background_priority::lower();
            let output = (|| -> anyhow::Result<(Request, Peaks)> {
                anyhow::ensure!(!cancel.load(Ordering::Relaxed), "waveform generation cancelled");
                let mut request = work.request;
                let stream = request
                    .stream
                    .or_else(|| {
                        crate::engine::probe::probe(&MediaSource::File(request.path.clone()), &cfg)
                            .and_then(|p| p.audio_stream)
                    })
                    .ok_or_else(|| anyhow::anyhow!("no audio stream"))?;
                request.stream = Some(stream);
                let peaks = waveform::load_or_generate(
                    &request.path,
                    &cfg,
                    stream,
                    &request.directory,
                    work.force,
                    &cancel,
                    &progress_copy,
                    &|| worker_control.checkpoint(),
                )?;
                Ok((request, peaks))
            })();
            let _ = tx.send(output);
        }) {
            Ok(_) => {
                if let Some(id) = job.task_id {
                    registry.transition(id, TaskState::Running, None);
                }
                return Some(Worker { job, manual, stop, control, progress, result });
            }
            Err(e) => {
                if let Some(id) = job.task_id {
                    registry.transition(id, TaskState::Failed, Some(e.to_string()));
                }
                log::debug!("could not start waveform worker: {e}");
                if manual {
                    self.manual_done += 1;
                }
            }
        }
        None
    }

    fn requests_overlap(a: &Request, b: &Request) -> bool {
        a.path == b.path
            && a.directory == b.directory
            && (a.stream.is_none() || b.stream.is_none() || a.stream == b.stream)
    }

    fn playback_eligible(&self, request: &Request) -> bool {
        !self.attempted
            && self.peaks.is_none()
            && !self.cache_reader.as_ref().is_some_and(|(reading, _)| reading == request)
            && self.playback_worker.is_none()
            && !self.worker.as_ref().is_some_and(|w| Self::requests_overlap(&w.job.request, request))
            && !self.retiring_workers.iter().any(|w| Self::requests_overlap(&w.job.request, request))
    }

    pub(super) fn update(
        &mut self,
        player: &Player,
        settings: &Settings,
        fullscreen: bool,
        registry: &mut TaskRegistry,
    ) -> bool {
        let directory = settings.thumbnail_cache_dir();
        self.sync_directory(directory);
        // Request::media and Request::wanted still gate playback/display work.
        // Explicit and import jobs remain eligible even with the display off.
        let media = player.with_state(|st| Request::media(st, settings));
        let wanted = player.with_state(|st| Request::wanted(st, settings, fullscreen));
        let mut changed = media != self.request;
        if changed {
            if let Some(w) = &self.playback_worker {
                w.cancel();
            }
            self.peaks = None;
            self.display_image.borrow_mut().invalidate();
            self.attempted = false;
            self.cache_read_attempt = None;
            self.request = media;
        }
        if wanted.is_none()
            && let Some(w) = &self.playback_worker
            && w.cancel()
        {
            self.attempted = false;
            changed = true;
        }
        changed |= self.poll_cache_reader();
        self.sync_generation_tasks(registry);
        let mut background = self.worker.take();
        let mut playback = self.playback_worker.take();
        changed |= self.poll_worker(&mut background, registry);
        changed |= self.poll_worker(&mut playback, registry);
        self.worker = background;
        self.playback_worker = playback;
        if let Some(request) = wanted.as_ref() {
            self.start_cache_reader(request);
        }
        if player.with_state(|st| st.status == Status::Loading) {
            return changed;
        }
        if registry.generation_pauses().is_paused(GenerationQueue::Waveforms) {
            return changed || self.progress().is_some();
        }
        // A playback request and a queued request may use different slots,
        // but must not generate the same media/stream concurrently.
        if self.worker.is_none() {
            let eligible = |job: &Job| {
                !self
                    .playback_worker
                    .iter()
                    .chain(self.retiring_workers.iter())
                    .any(|w| Self::requests_overlap(&w.job.request, &job.request))
            };
            let preferred = self.request.as_ref().and_then(|request| {
                self.queue.iter().position(|job| eligible(job) && Self::requests_overlap(&job.request, request))
            });
            let next = preferred.or_else(|| self.queue.iter().position(eligible));
            if let Some(job) = next.and_then(|i| self.queue.remove(i)) {
                self.worker = self.start_worker(job, true, settings, registry);
                changed = true;
            }
        }
        if let Some(request) = wanted {
            if self.playback_eligible(&request) {
                self.attempted = true;
                self.playback_worker =
                    self.start_worker(Job { request, force: false, task_id: None }, false, settings, registry);
                changed = true;
            }
        }
        changed || self.progress().is_some()
    }
    pub(super) fn ready(&self, st: &PlaybackState, settings: &Settings) -> bool {
        self.peaks.is_some() && self.request == Request::media(st, settings)
    }

    pub(super) fn reserves_bitrate(
        &self,
        bitrate: &super::bitrate_generation::Request,
        st: &PlaybackState,
        settings: &Settings,
        fullscreen: bool,
    ) -> bool {
        let selected_audio = match st.selected.audio {
            Some(TrackId::Stream(stream)) => Some(stream),
            _ => None,
        };
        let matches = |request: &Request| {
            request.path == bitrate.path
                && request.directory == bitrate.directory
                && request.stream.or(selected_audio) == Some(bitrate.stream)
        };
        if let Some(worker) =
            self.worker.iter().chain(self.playback_worker.iter()).find(|worker| matches(&worker.job.request))
        {
            return !worker.stop.load(Ordering::Relaxed) && worker.control.status() == ControlStatus::Running;
        }
        !self.attempted
            && self.peaks.is_none()
            && Request::wanted(st, settings, fullscreen).as_ref().is_some_and(matches)
    }

    pub(super) fn pending(&self, st: &PlaybackState, settings: &Settings, fullscreen: bool) -> bool {
        let Some(request) = Request::wanted(st, settings, fullscreen) else {
            return false;
        };
        let matches = |job: &Job| {
            job.request.path == request.path
                && job.request.directory == request.directory
                && (job.request.stream.is_none() || job.request.stream == request.stream)
        };
        self.request.as_ref() != Some(&request)
            || !self.attempted
            || self.queue.iter().any(matches)
            || self
                .worker
                .iter()
                .chain(self.playback_worker.iter())
                .any(|w| !w.stop.load(Ordering::Relaxed) && matches(&w.job))
    }
    pub(super) fn take_retired_images(&self) -> Vec<ImageId> {
        std::mem::take(&mut self.display_image.borrow_mut().retired)
    }
    pub(super) fn element(&self, height: f32, top: f32, resizing: bool) -> AnyElement {
        let peaks = self.peaks.clone();
        let display_image = self.display_image.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let Some(peaks) = &peaks else {
                    return;
                };
                let w = f32::from(bounds.size.width);
                let h = f32::from(bounds.size.height);
                if w <= 0.0 || h <= 0.0 || peaks.is_empty() {
                    return;
                }
                let columns = (w.ceil() as usize).clamp(1, 4096);
                let rows = (h.ceil() as usize).clamp(1, 1024);
                let mut display = display_image.borrow_mut();
                if display.image.as_ref().is_none_or(|(c, r, _)| !resizing && (*c != columns || *r != rows)) {
                    display.invalidate();
                    let image = rasterize_peaks(peaks, columns, rows);
                    display.image = Some((
                        columns,
                        rows,
                        Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(image)])),
                    ));
                }
                if let Some((_, _, image)) = &display.image {
                    let _ = window.paint_image(bounds, Corners::default(), image.clone(), 0, false);
                }
            },
        )
        .absolute()
        .top(px(top))
        .left_0()
        .w_full()
        .h(px(height))
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_tasks_waveform_independent_playback_slot() {
        let mut state = Waveform::default();
        let mut registry = TaskRegistry::default();
        let settings = Settings::default();
        state.enqueue("a.mp3".into(), None, &settings, false);
        state.sync_generation_tasks(&mut registry);
        let job = state.queue.pop_front().unwrap();
        let id = job.task_id.unwrap();
        let same = Request { stream: Some(0), ..job.request.clone() };
        let other = Request { path: "b.mp3".into(), ..same.clone() };
        let (_tx, result) = std::sync::mpsc::channel();
        registry.transition(id, TaskState::Running, None);
        state.worker = Some(Worker {
            job,
            manual: true,
            stop: Arc::new(AtomicBool::new(false)),
            control: Arc::new(TaskControl::default()),
            progress: Arc::new(Progress::default()),
            result,
        });
        assert!(state.pause_generation_task(id, &mut registry));
        assert!(!state.playback_eligible(&same));
        assert!(state.playback_eligible(&other));
        let playback_id = Waveform::register_job(&other, &mut registry);
        registry.transition(playback_id, TaskState::Running, None);
        let (_tx2, result) = std::sync::mpsc::channel();
        state.playback_worker = Some(Worker {
            job: Job { request: other, force: false, task_id: Some(playback_id) },
            manual: false,
            stop: Arc::new(AtomicBool::new(false)),
            control: Arc::new(TaskControl::default()),
            progress: Arc::new(Progress::default()),
            result,
        });
        state.set_generation_paused(true, &mut registry);
        assert_eq!(state.playback_worker.as_ref().unwrap().control.status(), ControlStatus::Pausing);
        state.cancel_all_generation_tasks(&mut registry);
        assert!(state.worker.as_ref().unwrap().stop.load(Ordering::Relaxed));
        assert!(state.playback_worker.as_ref().unwrap().stop.load(Ordering::Relaxed));
    }

    #[test]
    fn background_tasks_waveform_independent_cache_reader() {
        let mut state = Waveform::default();
        let request = Request { path: "a.mp4".into(), stream: Some(0), directory: "cache".into() };
        state.request = Some(request.clone());
        state.cache_read_attempt = Some(request.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        state.cache_reader = Some((request.clone(), rx));
        assert!(!state.playback_eligible(&request));
        assert!(!state.poll_cache_reader());
        tx.send(Ok(vec![[-2, 4]])).unwrap();
        assert!(state.poll_cache_reader());
        assert_eq!(state.peaks.as_deref(), Some(&vec![[-2, 4]]));
        assert!(state.attempted);

        // A late read cannot overwrite a result already accepted from generation.
        let (tx, rx) = std::sync::mpsc::channel();
        state.cache_reader = Some((request.clone(), rx));
        tx.send(Ok(vec![[-8, 9]])).unwrap();
        assert!(!state.poll_cache_reader());
        assert_eq!(state.peaks.as_deref(), Some(&vec![[-2, 4]]));

        // A media change invalidates an outstanding read.
        let (tx, rx) = std::sync::mpsc::channel();
        state.cache_reader = Some((request, rx));
        state.reset();
        tx.send(Ok(vec![[-8, 9]])).unwrap();
        assert!(!state.poll_cache_reader());
        assert!(state.peaks.is_none());
    }

    #[test]
    fn display_peaks_preserve_extrema_and_support_upsampling() {
        let peaks = vec![[-2, 4], [-8, 3], [-1, 9], [-5, 6]];
        assert_eq!(reduce_peaks(&peaks, 2), vec![[-8, 4], [-5, 9]]);
        assert_eq!(reduce_peaks(&vec![[-2, 4]], 3), vec![[-2, 4]; 3]);
        assert!(reduce_peaks(&peaks, 0).is_empty());
        assert!(reduce_peaks(&Vec::new(), 2).is_empty());
    }

    #[test]
    fn waveform_raster_preserves_transparency_and_extrema() {
        let image = rasterize_peaks(&vec![[i16::MIN, i16::MAX], [0, 0]], 2, 8);
        assert_eq!(image.dimensions(), (2, 8));
        for y in 0..8 {
            assert_eq!(image.get_pixel(0, y).0, [0xce, 0xb8, 0x88, 255]);
        }
        assert_eq!(image.get_pixel(1, 4).0, [0xce, 0xb8, 0x88, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [0, 0, 0, 0]);
        assert_eq!(image.get_pixel(1, 7).0, [0, 0, 0, 0]);
    }

    #[test]
    fn background_tasks_waveform_queue_and_cancel_acknowledgement() {
        let mut state = Waveform::default();
        let mut registry = TaskRegistry::default();
        let settings = Settings::default();
        state.enqueue("a.mp3".into(), Some(0), &settings, false);
        state.enqueue("b.mp3".into(), Some(0), &settings, false);
        state.sync_generation_tasks(&mut registry);
        assert_eq!(registry.snapshots().count(), 2);
        state.enqueue("a.mp3".into(), Some(0), &settings, true);
        state.sync_generation_tasks(&mut registry);
        assert_eq!(registry.snapshots().count(), 2);
        let job = state.queue.pop_front().unwrap();
        let id = job.task_id.unwrap();
        registry.transition(id, TaskState::Running, None);
        let (tx, result) = std::sync::mpsc::channel();
        state.worker = Some(Worker {
            job,
            manual: true,
            stop: Arc::new(AtomicBool::new(false)),
            control: Arc::new(TaskControl::default()),
            progress: Arc::new(Progress::default()),
            result,
        });
        state.clear_pending();
        state.sync_generation_tasks(&mut registry);
        assert_eq!(
            registry.snapshots().map(|t| t.state).collect::<Vec<_>>(),
            vec![TaskState::Cancelling, TaskState::Cancelled]
        );
        drop(tx);
        state.sync_generation_tasks(&mut registry);
        assert!(registry.snapshots().all(|t| t.state == TaskState::Cancelled));
    }

    #[test]
    fn background_tasks_waveform_cancel_selected() {
        let mut state = Waveform::default();
        let mut registry = TaskRegistry::default();
        let settings = Settings::default();
        state.enqueue("a.mp3".into(), Some(0), &settings, false);
        state.enqueue("b.mp3".into(), None, &settings, false);
        state.enqueue("c.mp3".into(), Some(0), &settings, false);
        state.sync_generation_tasks(&mut registry);
        let job = state.queue.pop_front().unwrap();
        let active = job.task_id.unwrap();
        let queued = state.queue[0].task_id.unwrap();
        let remaining = state.queue[1].task_id.unwrap();
        state.request =
            Some(Request { path: "b.mp3".into(), stream: Some(0), directory: settings.thumbnail_cache_dir() });
        registry.transition(active, TaskState::Running, None);
        let (tx, result) = std::sync::mpsc::channel();
        state.worker = Some(Worker {
            job,
            manual: true,
            stop: Arc::new(AtomicBool::new(false)),
            control: Arc::new(TaskControl::default()),
            progress: Arc::new(Progress::default()),
            result,
        });
        state.protect_import_generation(std::path::Path::new("b.mp3"));
        assert!(state.cancel_generation_task(queued, &mut registry));
        assert!(state.attempted);
        assert!(!state.import_paths.contains(std::path::Path::new("b.mp3")));
        assert_eq!(state.queue[0].task_id, Some(remaining));
        assert_eq!(state.queue_total.load(Ordering::Relaxed), 2);
        assert!(state.pause_generation_task(active, &mut registry));
        assert!(state.resume_generation_task(active, &mut registry));
        assert!(state.pause_generation_task(active, &mut registry));
        assert!(state.cancel_generation_task(active, &mut registry));
        assert_eq!(state.worker.as_ref().unwrap().control.status(), ControlStatus::Cancelled);
        assert!(!state.cancel_generation_task(active, &mut registry));
        assert!(state.worker.as_ref().unwrap().stop.load(Ordering::Relaxed));
        assert_eq!(state.queue_total.load(Ordering::Relaxed), 1);
        assert_eq!(
            registry.snapshots().map(|task| task.state).collect::<Vec<_>>(),
            vec![TaskState::Cancelling, TaskState::Cancelled, TaskState::Queued]
        );
        drop(tx);
    }

    #[test]
    fn import_generation_survives_collection_filter() {
        let mut state = Waveform::default();
        let mut settings = Settings::default();
        settings.timeline_waveform = true;
        let import = PathBuf::from("import.mp3");
        state.enqueue(import.clone(), Some(0), &settings, false);
        state.protect_import_generation(&import);
        state.enqueue(PathBuf::from("manual.mp3"), Some(0), &settings, false);
        assert!(state.retain_generation(|_| false));
        assert_eq!(state.queue.len(), 1);
        let job = state.queue.pop_front().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (_tx, result) = std::sync::mpsc::channel();
        state.worker = Some(Worker {
            job,
            manual: true,
            stop: stop.clone(),
            control: Arc::new(TaskControl::default()),
            progress: Arc::new(Progress::default()),
            result,
        });
        assert!(!state.retain_generation(|_| false));
        assert!(!stop.load(Ordering::Relaxed));
        state.clear_pending();
        assert!(state.import_paths.is_empty());
    }

    #[test]
    fn removing_media_prunes_waveform_jobs_and_cancels_worker() {
        let mut state = Waveform::default();
        let settings = Settings::default();
        let a = PathBuf::from("a.mp3");
        let b = PathBuf::from("b.mp3");
        state.enqueue(a.clone(), Some(0), &settings, false);
        let job = state.queue.pop_front().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (_tx, result) = std::sync::mpsc::channel();
        state.worker = Some(Worker {
            job,
            manual: true,
            stop: stop.clone(),
            control: Arc::new(TaskControl::default()),
            progress: Arc::new(Progress::default()),
            result,
        });
        state.enqueue(b.clone(), Some(0), &settings, false);
        assert!(state.retain_generation(|p| p == b.as_path()));
        assert!(stop.load(Ordering::Relaxed));
        assert!(state.worker.is_some());
        assert!(state.progress().is_none());
        assert_eq!(state.queue_total.load(Ordering::Relaxed), 1);
        state.enqueue(a, Some(0), &settings, false);
        assert_eq!(state.queue.len(), 2);
        assert_eq!(state.queue_total.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn import_waveform_queue_is_independent_of_display() {
        let mut state = Waveform::default();
        let mut settings = Settings::default();
        settings.timeline_waveform = false;
        let path = PathBuf::from("import.mp3");
        state.enqueue(path.clone(), Some(0), &settings, false);
        state.protect_import_generation(&path);
        state.sync_directory(settings.thumbnail_cache_dir());
        state.reset();
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue[0].request.path, path);
        assert!(Request::wanted(&PlaybackState::default(), &settings, false).is_none());
        state.sync_directory(settings.thumbnail_cache_dir().join("different"));
        assert!(state.queue.is_empty());
    }

    #[test]
    fn waveform_queue_keeps_order_and_upgrades_missing_requests() {
        let mut state = Waveform::default();
        let settings = Settings::default();
        state.enqueue(PathBuf::from("a.mp3"), Some(0), &settings, false);
        state.enqueue(PathBuf::from("b.mp3"), Some(0), &settings, true);
        state.enqueue(PathBuf::from("a.mp3"), Some(0), &settings, true);
        state.reset();
        assert_eq!(state.queue.len(), 2);
        assert_eq!(state.queue_total.load(Ordering::Relaxed), 2);
        let first = state.queue.pop_front().unwrap();
        assert_eq!(first.request.path, PathBuf::from("a.mp3"));
        assert!(first.force);
        assert_eq!(state.queue.pop_front().unwrap().request.path, PathBuf::from("b.mp3"));
        state.clear_pending();
        assert!(state.queue.is_empty());
    }
}
