//! Manual bitrate jobs and automatic analysis for playback and the timeline.

use super::background_tasks::{
    ControlStatus, GenerationQueue, PersistedGeneration, TaskControl, TaskId, TaskInfo, TaskKind, TaskRegistry,
    TaskState,
};
use crate::{
    commands::{CommandContext, ScanBitrate, dispatch},
    engine::{
        MediaSource, PlaybackState, Status, TrackId, TrackKind,
        packet_analysis::{DEFAULT_BIN_MS, cache::CacheStatus},
    },
    settings::Settings,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, TryRecvError},
    },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub(super) path: PathBuf,
    pub(super) stream: usize,
    pub(super) directory: PathBuf,
}

impl Request {
    pub(super) fn for_playback(state: &PlaybackState, settings: &Settings) -> Option<Self> {
        if !settings.bitrate_auto_playback || !matches!(state.status, Status::Playing | Status::Paused | Status::Ended)
        {
            return None;
        }
        let Some(MediaSource::File(path)) = &state.source else { return None };
        let Some(TrackId::Stream(stream)) = state.selected.video else { return None };
        let media = state.media.as_ref()?;
        if !media.seekable || media.is_live || !media.duration.is_finite() || media.duration <= 0.0 {
            return None;
        }
        media
            .tracks
            .iter()
            .any(|track| track.id == TrackId::Stream(stream) && track.kind == TrackKind::Video && !track.is_cover_art)
            .then(|| Self { path: path.clone(), stream, directory: settings.thumbnail_cache_dir() })
    }

    fn scan(&self, force: bool, control: &TaskControl) -> anyhow::Result<CacheStatus> {
        let result = dispatch(
            &CommandContext { config: &crate::settings::config_dir() },
            ScanBitrate {
                path: &self.path,
                stream_index: self.stream,
                width_ms: DEFAULT_BIN_MS,
                cache_directory: &self.directory,
                force,
                checkpoint: &|| control.checkpoint(),
            },
        )?;
        match result.cache_status {
            status @ (CacheStatus::Hit | CacheStatus::Stored) => Ok(status),
            CacheStatus::Uncached => anyhow::bail!("Bitrate analysis could not be saved to the cache"),
        }
    }
}

struct Worker {
    id: TaskId,
    request: Request,
    manual: Option<bool>,
    control: Arc<TaskControl>,
    result: Receiver<anyhow::Result<CacheStatus>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

#[derive(Default)]
pub(super) struct BitrateGeneration {
    attempted: Vec<Request>,
    worker: Option<Worker>,
    pending: VecDeque<(TaskId, Request, bool)>,
    directory: PathBuf,
}

impl BitrateGeneration {
    pub(super) fn enqueue(&mut self, request: Request, force: bool, registry: &mut TaskRegistry) {
        if self.worker.as_ref().is_some_and(|worker| {
            worker.request == request
                && worker.manual == Some(force)
                && worker.control.status() != ControlStatus::Cancelled
        }) {
            return;
        }
        if let Some((_, _, pending_force)) = self.pending.iter_mut().find(|(_, pending, _)| pending == &request) {
            *pending_force |= force;
            return;
        }
        let id = Self::register(&request, registry);
        self.pending.push_back((id, request, force));
    }

    pub(super) fn checkpoint_jobs(&self, directory: &Path) -> Vec<PersistedGeneration> {
        let running = self.worker.iter().filter_map(|worker| {
            (worker.control.status() != ControlStatus::Cancelled).then_some(())?;
            Some((&worker.request, worker.manual?))
        });
        running
            .chain(self.pending.iter().map(|(_, request, force)| (request, *force)))
            .filter(|(request, _)| request.directory == directory)
            .map(|(request, force)| PersistedGeneration::Bitrate {
                path: request.path.clone(),
                stream: request.stream,
                force,
            })
            .collect()
    }

    pub(super) fn queued_ids(&self) -> impl Iterator<Item = TaskId> + '_ {
        self.pending.iter().map(|(id, _, _)| *id)
    }

    pub(super) fn prioritize(&mut self, id: TaskId) -> bool {
        let Some(index) = self.pending.iter().position(|(queued, _, _)| *queued == id) else { return false };
        let job = self.pending.remove(index).expect("located bitrate job");
        self.pending.push_front(job);
        true
    }

    pub(super) fn active_id(&self) -> Option<TaskId> {
        self.worker.as_ref().map(|worker| worker.id)
    }

    pub(super) fn is_running_for(&self, path: &Path, stream: usize, directory: &Path) -> bool {
        self.worker.as_ref().is_some_and(|worker| {
            let request = &worker.request;
            request.path == path && request.stream == stream && request.directory == directory
        })
    }

    pub(super) fn cancel(&mut self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        if let Some(index) = self.pending.iter().position(|(queued, _, _)| *queued == id) {
            registry.transition(id, TaskState::Cancelled, None);
            self.pending.remove(index);
            return true;
        }
        let Some(worker) = self.worker.as_ref().filter(|worker| worker.id == id) else { return false };
        worker.control.cancel();
        registry.transition(id, TaskState::Cancelling, None)
    }

    pub(super) fn cancel_automatic(&mut self, registry: &mut TaskRegistry) {
        if let Some(id) = self.worker.as_ref().filter(|worker| worker.manual.is_none()).map(|worker| worker.id) {
            self.cancel(id, registry);
        }
    }

    pub(super) fn cancel_all(&mut self, registry: &mut TaskRegistry) {
        registry.cancel_queued_batch(self.pending.drain(..).map(|(id, _, _)| id));
        if let Some(id) = self.active_id() {
            self.cancel(id, registry);
        }
    }

    pub(super) fn set_paused(&self, id: TaskId, paused: bool, registry: &mut TaskRegistry) -> bool {
        let Some(worker) = self.worker.as_ref().filter(|worker| worker.id == id) else { return false };
        if paused && worker.control.pause() {
            registry.transition(id, TaskState::Pausing, None)
        } else if !paused && worker.control.resume() {
            registry.transition(id, TaskState::Running, None)
        } else {
            false
        }
    }

    pub(super) fn update(
        &mut self,
        requests: [Option<Request>; 2],
        directory: &Path,
        manual_panel_open: bool,
        can_start_automatic: impl Fn(&Request) -> bool,
        registry: &mut TaskRegistry,
    ) -> Option<Request> {
        self.attempted.retain(|request| requests.iter().flatten().any(|wanted| wanted == request));
        if self.worker.as_ref().is_some_and(|worker| {
            worker.manual.is_none() && !requests.iter().flatten().any(|wanted| wanted == &worker.request)
        }) {
            self.cancel_automatic(registry);
        }

        if self.directory != directory {
            self.directory = directory.to_path_buf();
            self.pending.retain(|(id, request, _)| {
                let current = request.directory == directory;
                if !current {
                    registry.transition(*id, TaskState::Cancelled, None);
                }
                current
            });
            if let Some(worker) = &self.worker
                && worker.request.directory != directory
            {
                self.cancel(worker.id, registry);
            }
        }
        // A manual or import job for a requested stream already does the work.
        if let Some(worker) = &self.worker
            && worker.manual.is_some()
            && worker.control.status() != ControlStatus::Cancelled
            && requests.iter().flatten().any(|wanted| wanted == &worker.request)
            && !self.attempted.contains(&worker.request)
        {
            self.attempted.push(worker.request.clone());
        }
        let updated = self.poll(registry);
        if self.worker.is_none() && !registry.generation_pauses().is_paused(GenerationQueue::Bitrate) {
            if let Some((id, request, force)) = self.pending.pop_front() {
                self.start(id, request, Some(force), registry);
            } else if !manual_panel_open
                && let Some(request) = requests
                    .into_iter()
                    .flatten()
                    .find(|request| !self.attempted.contains(request) && can_start_automatic(request))
            {
                self.attempted.push(request.clone());
                let id = Self::register(&request, registry);
                self.start(id, request, None, registry);
            }
        }
        updated
    }

    fn poll(&mut self, registry: &mut TaskRegistry) -> Option<Request> {
        let worker = self.worker.as_ref()?;
        let result = match worker.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("Bitrate worker disconnected")),
            Err(TryRecvError::Empty) => {
                if worker.control.status() == ControlStatus::Paused {
                    registry.transition(worker.id, TaskState::Paused, None);
                }
                return None;
            }
        };
        let worker = self.worker.take().expect("polled bitrate worker");
        match result {
            Ok(_) => {
                if worker.control.status() == ControlStatus::Paused {
                    registry.transition(worker.id, TaskState::Running, None);
                }
                registry.transition(worker.id, TaskState::Completed, None);
                Some(worker.request.clone())
            }
            Err(_) if worker.control.status() == ControlStatus::Cancelled => {
                registry.transition(worker.id, TaskState::Cancelled, None);
                None
            }
            Err(err) => {
                registry.transition(worker.id, TaskState::Failed, Some(format!("{err:#}")));
                None
            }
        }
    }

    fn register(request: &Request, registry: &mut TaskRegistry) -> TaskId {
        registry.insert(TaskInfo {
            kind: TaskKind::StreamBitrate,
            path: request.path.clone(),
            stream: Some(request.stream),
            cache_directory: request.directory.clone(),
            description: String::new(),
        })
    }

    fn start(&mut self, id: TaskId, request: Request, manual: Option<bool>, registry: &mut TaskRegistry) {
        let control = Arc::new(TaskControl::default());
        let (worker_control, work) = (control.clone(), request.clone());
        let (tx, result) = std::sync::mpsc::channel();
        match std::thread::Builder::new().name("bitrate-generation".into()).spawn(move || {
            super::background_priority::lower();
            let _ = tx.send(work.scan(manual.unwrap_or(false), &worker_control));
        }) {
            Ok(_) => {
                registry.transition(id, TaskState::Running, None);
                self.worker = Some(Worker { id, request, manual, control, result });
            }
            Err(err) => {
                registry.transition(id, TaskState::Failed, Some(err.to_string()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_video_bitrate_waits_for_cancellation_when_disabled() {
        let request = Request { path: "video.mkv".into(), stream: 0, directory: "cache".into() };
        let mut registry = TaskRegistry::default();
        let id = registry.insert(TaskInfo {
            kind: TaskKind::StreamBitrate,
            path: request.path.clone(),
            stream: Some(request.stream),
            cache_directory: request.directory.clone(),
            description: String::new(),
        });
        registry.transition(id, TaskState::Running, None);
        let control = Arc::new(TaskControl::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let mut generation = BitrateGeneration {
            attempted: vec![request.clone()],
            worker: Some(Worker { id, request, manual: None, control: control.clone(), result: rx }),
            ..Default::default()
        };

        assert!(generation.update([None, None], Path::new("cache"), false, |_| true, &mut registry).is_none());
        assert_eq!(generation.active_id(), Some(id));
        assert!(!control.checkpoint());
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Cancelling);
        tx.send(Err(anyhow::anyhow!("cancelled"))).unwrap();
        assert!(generation.update([None, None], Path::new("cache"), false, |_| true, &mut registry).is_none());
        assert!(generation.active_id().is_none());
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Cancelled);
    }

    #[test]
    fn manual_bitrate_job_survives_automatic_request_changes() {
        let request = Request { path: "video.mkv".into(), stream: 1, directory: "cache".into() };
        let mut registry = TaskRegistry::default();
        let id = BitrateGeneration::register(&request, &mut registry);
        registry.transition(id, TaskState::Running, None);
        let control = Arc::new(TaskControl::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let mut generation = BitrateGeneration {
            worker: Some(Worker {
                id,
                request: request.clone(),
                manual: Some(true),
                control: control.clone(),
                result: rx,
            }),
            ..Default::default()
        };
        generation.cancel_automatic(&mut registry);
        assert!(generation.update([None, None], Path::new("cache"), false, |_| true, &mut registry).is_none());
        assert!(control.checkpoint());
        assert_eq!(
            generation.checkpoint_jobs(Path::new("cache")),
            vec![PersistedGeneration::Bitrate { path: request.path.clone(), stream: request.stream, force: true }]
        );
        tx.send(Ok(CacheStatus::Stored)).unwrap();
        assert_eq!(generation.update([None, None], Path::new("cache"), false, |_| true, &mut registry), Some(request));
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Completed);
    }
}
