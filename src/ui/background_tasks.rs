//! Common task identity and presentation state. Generator adapters own execution.
#![allow(dead_code)] // Connected to the existing queues in subsequent steps.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct TaskId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TaskKind {
    PlaylistThumbnail,
    Filmstrip,
    Waveform,
    SourceBarcodes,
    StreamBitrate,
}

impl TaskKind {
    pub(super) fn generation_queue(self) -> GenerationQueue {
        match self {
            Self::PlaylistThumbnail | Self::Filmstrip => GenerationQueue::Thumbnails,
            Self::Waveform => GenerationQueue::Waveforms,
            Self::SourceBarcodes => GenerationQueue::Barcodes,
            Self::StreamBitrate => GenerationQueue::Bitrate,
        }
    }
}

/// Thumbnail jobs share a dispatcher; waveform and barcode jobs have their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GenerationQueue {
    Thumbnails,
    Waveforms,
    Barcodes,
    Bitrate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct GenerationPauses {
    pub thumbnails: bool,
    pub waveforms: bool,
    pub barcodes: bool,
    pub bitrate: bool,
}

impl GenerationPauses {
    pub(super) fn all(paused: bool) -> Self {
        Self { thumbnails: paused, waveforms: paused, barcodes: paused, bitrate: paused }
    }

    pub(super) fn any(self) -> bool {
        self.thumbnails || self.waveforms || self.barcodes || self.bitrate
    }

    pub(super) fn is_paused(self, queue: GenerationQueue) -> bool {
        match queue {
            GenerationQueue::Thumbnails => self.thumbnails,
            GenerationQueue::Waveforms => self.waveforms,
            GenerationQueue::Barcodes => self.barcodes,
            GenerationQueue::Bitrate => self.bitrate,
        }
    }

    pub(super) fn set(&mut self, queue: GenerationQueue, paused: bool) {
        match queue {
            GenerationQueue::Thumbnails => self.thumbnails = paused,
            GenerationQueue::Waveforms => self.waveforms = paused,
            GenerationQueue::Barcodes => self.barcodes = paused,
            GenerationQueue::Bitrate => self.bitrate = paused,
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            thumbnails: self.thumbnails || other.thumbnails,
            waveforms: self.waveforms || other.waveforms,
            barcodes: self.barcodes || other.barcodes,
            bitrate: self.bitrate || other.bitrate,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TaskState {
    Queued,
    Running,
    Pausing,
    Paused,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}

impl TaskState {
    pub(super) fn terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }

    fn active(self) -> bool {
        matches!(self, Self::Running | Self::Pausing | Self::Cancelling)
    }

    fn allows(self, next: Self) -> bool {
        use TaskState::*;
        matches!(
            (self, next),
            (Queued, Running | Paused | Cancelled | Failed)
                | (Running, Pausing | Cancelling | Completed | Failed | Cancelled)
                | (Pausing, Paused | Running | Cancelling | Completed | Failed | Cancelled)
                | (Paused, Queued | Running | Cancelling | Cancelled | Failed)
                | (Cancelling, Cancelled | Completed | Failed)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TaskInfo {
    pub kind: TaskKind,
    pub path: PathBuf,
    pub stream: Option<usize>,
    pub cache_directory: PathBuf,
    pub description: String,
}

#[derive(Clone, Debug)]
pub(super) struct TaskSnapshot {
    pub id: TaskId,
    pub info: TaskInfo,
    pub state: TaskState,
    /// None means the amount of work is not yet known.
    pub percent: Option<u8>,
    pub error: Option<String>,
}

#[derive(Default)]
pub(super) struct TaskRegistry {
    revision: u64,
    generation_pauses: GenerationPauses,
    next_id: u64,
    unfinished: usize,
    active: usize,
    tasks: BTreeMap<TaskId, TaskSnapshot>,
}

const FINISHED_HISTORY_LIMIT: usize = 100;

impl TaskRegistry {
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn unfinished_count(&self) -> usize {
        self.unfinished
    }

    pub(super) fn has_active_work(&self) -> bool {
        self.active > 0
    }

    pub(super) fn generation_paused(&self) -> bool {
        self.generation_pauses.any()
    }

    pub(super) fn set_generation_paused(&mut self, paused: bool) {
        self.set_generation_pauses(GenerationPauses::all(paused));
    }

    pub(super) fn generation_pauses(&self) -> GenerationPauses {
        self.generation_pauses
    }

    pub(super) fn set_generation_pauses(&mut self, pauses: GenerationPauses) {
        if self.generation_pauses != pauses {
            self.generation_pauses = pauses;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub(super) fn insert(&mut self, info: TaskInfo) -> TaskId {
        self.next_id = self.next_id.checked_add(1).expect("background task ID exhausted");
        let id = TaskId(self.next_id);
        self.revision = self.revision.wrapping_add(1);
        self.unfinished += 1;
        self.tasks.insert(id, TaskSnapshot { id, info, state: TaskState::Queued, percent: None, error: None });
        id
    }

    pub(super) fn set_description(&mut self, id: TaskId, description: String) {
        if let Some(task) = self.tasks.get_mut(&id)
            && task.info.description != description
        {
            task.info.description = description;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub(super) fn transition(&mut self, id: TaskId, next: TaskState, error: Option<String>) -> bool {
        let Some(task) = self.tasks.get_mut(&id) else { return false };
        if !task.state.allows(next) || (next == TaskState::Failed) != error.is_some() {
            return false;
        }
        self.revision = self.revision.wrapping_add(1);
        if next.terminal() {
            self.unfinished -= 1;
        }
        self.active = self.active - usize::from(task.state.active()) + usize::from(next.active());
        task.state = next;
        task.error = error;
        if next == TaskState::Completed {
            task.percent = Some(100);
        }
        if next.terminal() {
            self.trim_finished();
        }
        true
    }

    /// Cancel a batch of waiting requests, trimming history only once.
    pub(super) fn cancel_queued_batch(&mut self, ids: impl IntoIterator<Item = TaskId>) {
        let mut changed = false;
        for id in ids {
            let Some(task) = self.tasks.get_mut(&id) else { continue };
            if task.state != TaskState::Queued {
                continue;
            }
            task.state = TaskState::Cancelled;
            task.error = None;
            self.unfinished -= 1;
            changed = true;
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
            self.trim_finished();
        }
    }

    fn trim_finished(&mut self) {
        let excess: Vec<_> = self
            .tasks
            .iter()
            .rev()
            .filter(|(_, task)| task.state.terminal())
            .skip(FINISHED_HISTORY_LIMIT)
            .map(|(id, _)| *id)
            .collect();
        for id in excess {
            self.tasks.remove(&id);
        }
    }

    pub(super) fn progress(&mut self, id: TaskId, percent: u8) -> bool {
        let Some(task) = self.tasks.get_mut(&id) else { return false };
        if !matches!(task.state, TaskState::Running | TaskState::Pausing | TaskState::Cancelling) {
            return false;
        }
        let next = Some(percent.min(99).max(task.percent.unwrap_or(0)));
        if task.percent != next {
            task.percent = next;
            self.revision = self.revision.wrapping_add(1);
        }
        true
    }

    pub(super) fn snapshots(&self) -> impl Iterator<Item = &TaskSnapshot> {
        self.tasks.values()
    }

    pub(super) fn clear_finished(&mut self) {
        let before = self.tasks.len();
        self.tasks.retain(|_, task| !task.state.terminal());
        if self.tasks.len() != before {
            self.revision = self.revision.wrapping_add(1);
        }
    }
}

/// Cooperative control shared by the UI and one worker. Cancellation is sticky.
/// The worker calls checkpoint only at safe boundaries, without holding other locks.
#[derive(Default)]
pub(super) struct TaskControl {
    state: Mutex<ControlState>,
    wake: Condvar,
}

#[derive(Default)]
struct ControlState {
    pause_requested: bool,
    waiting: bool,
    cancelled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ControlStatus {
    Running,
    Pausing,
    Paused,
    Cancelled,
}

impl TaskControl {
    pub(super) fn pause(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.cancelled || state.pause_requested {
            return false;
        }
        state.pause_requested = true;
        true
    }

    pub(super) fn resume(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.cancelled || !state.pause_requested {
            return false;
        }
        state.pause_requested = false;
        self.wake.notify_all();
        true
    }

    pub(super) fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        state.cancelled = true;
        self.wake.notify_all();
    }

    /// Cancelled means cancellation was requested, not that the worker exited.
    pub(super) fn status(&self) -> ControlStatus {
        let state = self.state.lock().unwrap();
        if state.cancelled {
            ControlStatus::Cancelled
        } else if state.pause_requested && state.waiting {
            ControlStatus::Paused
        } else if state.pause_requested {
            ControlStatus::Pausing
        } else {
            ControlStatus::Running
        }
    }

    /// Returns false on cancellation. Spurious wakeups cannot resume work.
    pub(super) fn checkpoint(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        while state.pause_requested && !state.cancelled {
            state.waiting = true;
            state = self.wake.wait(state).unwrap();
        }
        state.waiting = false;
        !state.cancelled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_tasks_control_resume_and_cancel() {
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        for cancel in [false, true] {
            let control = Arc::new(TaskControl::default());
            assert!(control.pause());
            assert_eq!(control.status(), ControlStatus::Pausing);
            let worker_control = Arc::clone(&control);
            let (tx, rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                tx.send(worker_control.checkpoint()).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while control.status() != ControlStatus::Paused && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let paused = control.status() == ControlStatus::Paused;
            let blocked = rx.try_recv().is_err();
            if cancel {
                control.cancel();
            } else {
                control.resume();
            }
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), !cancel);
            worker.join().unwrap();
            assert!(paused && blocked);
            if cancel {
                assert!(!control.resume());
                assert!(!control.pause());
                assert!(!control.checkpoint());
            } else {
                assert_eq!(control.status(), ControlStatus::Running);
                assert!(control.checkpoint());
            }
        }
    }

    #[test]
    fn background_tasks_control_resume_before_checkpoint() {
        let control = TaskControl::default();
        assert!(control.pause());
        assert!(!control.pause());
        assert!(control.resume());
        assert!(!control.resume());
        assert!(control.checkpoint());
        control.cancel();
        assert!(!control.checkpoint());
    }

    #[test]
    fn background_tasks_control_repeated_pause_resume_then_cancel() {
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        let timeout = Duration::from_secs(5);
        let control = Arc::new(TaskControl::default());
        let (step_tx, step_rx) = mpsc::channel::<()>();
        let (result_tx, result_rx) = mpsc::channel();
        let worker_control = Arc::clone(&control);
        let worker = std::thread::spawn(move || {
            while step_rx.recv().is_ok() {
                let running = worker_control.checkpoint();
                result_tx.send(running).unwrap();
                if !running {
                    break;
                }
            }
        });

        for round in 0..17 {
            assert!(control.pause());
            assert!(!control.pause());
            step_tx.send(()).unwrap();
            let deadline = Instant::now() + timeout;
            while control.status() != ControlStatus::Paused && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let paused = control.status() == ControlStatus::Paused;
            let blocked = result_rx.try_recv().is_err();
            if !paused || !blocked || round == 16 {
                control.cancel();
            } else {
                assert!(control.resume());
                assert!(!control.resume());
            }
            assert!(paused && blocked, "worker did not pause in round {round}");
            assert_eq!(result_rx.recv_timeout(timeout).unwrap(), round != 16);
        }
        worker.join().unwrap();
        assert_eq!(control.status(), ControlStatus::Cancelled);
        assert!(!control.resume());
        assert!(!control.checkpoint());
    }

    #[test]
    fn background_tasks_control_cancel_races_with_resume() {
        use std::sync::{Arc, Barrier, mpsc};
        use std::time::{Duration, Instant};

        let timeout = Duration::from_secs(5);
        for _ in 0..16 {
            let control = Arc::new(TaskControl::default());
            assert!(control.pause());
            let (tx, rx) = mpsc::channel();
            let worker_control = Arc::clone(&control);
            let worker = std::thread::spawn(move || {
                // The first checkpoint may succeed if resume wins the race.
                let first = worker_control.checkpoint();
                tx.send(first).unwrap();
            });
            let deadline = Instant::now() + timeout;
            while control.status() != ControlStatus::Paused && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let paused = control.status() == ControlStatus::Paused;
            let barrier = Arc::new(Barrier::new(3));
            let resume_control = Arc::clone(&control);
            let resume_barrier = Arc::clone(&barrier);
            let resume = std::thread::spawn(move || {
                resume_barrier.wait();
                resume_control.resume();
            });
            let cancel_control = Arc::clone(&control);
            let cancel_barrier = Arc::clone(&barrier);
            let cancel = std::thread::spawn(move || {
                cancel_barrier.wait();
                cancel_control.cancel();
            });
            barrier.wait();
            let _ = rx.recv_timeout(timeout).unwrap();
            resume.join().unwrap();
            cancel.join().unwrap();
            worker.join().unwrap();
            assert!(paused);
            assert_eq!(control.status(), ControlStatus::Cancelled);
            assert!(!control.pause());
            assert!(!control.resume());
            assert!(!control.checkpoint());
            control.cancel();
            assert!(!control.checkpoint());
        }
    }

    #[test]
    fn background_tasks_global_pause_preserves_queue() {
        let mut registry = TaskRegistry::default();
        let first = registry.insert(info());
        registry.set_generation_paused(true);
        let second = registry.insert(info());
        assert!(registry.generation_paused());
        assert!(registry.snapshots().all(|task| task.state == TaskState::Queued));
        registry.set_generation_paused(false);
        assert!(!registry.generation_paused());
        assert!(registry.transition(first, TaskState::Running, None));
        assert!(registry.transition(second, TaskState::Cancelled, None));
    }

    fn info() -> TaskInfo {
        TaskInfo {
            kind: TaskKind::SourceBarcodes,
            path: "video.mp4".into(),
            stream: Some(0),
            cache_directory: "cache".into(),
            description: "Average color".into(),
        }
    }

    #[test]
    fn background_tasks_identity_and_lifecycle() {
        let mut registry = TaskRegistry::default();
        let a = registry.insert(info());
        let b = registry.insert(info());
        assert_ne!(a, b);
        assert_eq!(registry.unfinished_count(), 2);
        assert!(!registry.has_active_work());
        assert!(!registry.transition(a, TaskState::Completed, None));
        assert!(registry.transition(a, TaskState::Running, None));
        assert!(registry.has_active_work());
        assert!(registry.progress(a, 70));
        assert!(registry.progress(a, 20));
        assert_eq!(registry.snapshots().next().unwrap().percent, Some(70));
        assert!(registry.transition(a, TaskState::Pausing, None));
        assert!(registry.has_active_work());
        assert!(registry.transition(a, TaskState::Paused, None));
        assert!(!registry.has_active_work());
        assert!(registry.transition(a, TaskState::Running, None));
        assert!(registry.has_active_work());
        assert!(registry.progress(a, 100));
        assert_eq!(registry.snapshots().next().unwrap().percent, Some(99));
        assert!(registry.transition(a, TaskState::Completed, None));
        assert!(!registry.has_active_work());
        assert_eq!(registry.snapshots().next().unwrap().percent, Some(100));
        assert!(!registry.transition(a, TaskState::Running, None));
        assert_eq!(registry.unfinished_count(), 1);
        registry.clear_finished();
        assert_eq!(registry.unfinished_count(), 1);
        assert_eq!(registry.snapshots().next().unwrap().id, b);
        let c = registry.insert(info());
        assert!(c > b);
        assert!(registry.transition(b, TaskState::Running, None));
        assert!(registry.transition(c, TaskState::Running, None));
        assert!(registry.transition(b, TaskState::Cancelling, None));
        assert!(registry.transition(c, TaskState::Completed, None));
        assert!(registry.has_active_work());
        assert!(registry.transition(b, TaskState::Cancelled, None));
        assert!(!registry.has_active_work());
    }

    #[test]
    fn background_tasks_history_limit_preserves_unfinished() {
        let mut registry = TaskRegistry::default();
        let active = registry.insert(info());
        assert!(registry.transition(active, TaskState::Running, None));
        let queued = registry.insert(info());
        let oldest = registry.insert(info());
        assert!(registry.transition(oldest, TaskState::Cancelled, None));
        for _ in 0..FINISHED_HISTORY_LIMIT {
            let id = registry.insert(info());
            assert!(registry.transition(id, TaskState::Cancelled, None));
        }
        assert_eq!(registry.snapshots().count(), FINISHED_HISTORY_LIMIT + 2);
        assert!(!registry.snapshots().any(|task| task.id == oldest));
        registry.clear_finished();
        assert_eq!(registry.unfinished_count(), 2);
        assert_eq!(registry.snapshots().map(|task| task.id).collect::<Vec<_>>(), vec![active, queued]);
    }

    #[test]
    fn background_tasks_bulk_cancel_preserves_active_and_history_limit() {
        let mut registry = TaskRegistry::default();
        let active = registry.insert(info());
        assert!(registry.transition(active, TaskState::Running, None));
        let ids: Vec<_> = (0..1000).map(|_| registry.insert(info())).collect();
        registry.cancel_queued_batch(ids.iter().copied().chain([active, ids[999]]));
        assert_eq!(registry.unfinished_count(), 1);
        assert_eq!(registry.snapshots().count(), FINISHED_HISTORY_LIMIT + 1);
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Running);
        assert!(registry.snapshots().skip(1).all(|task| task.state == TaskState::Cancelled));
        let revision = registry.revision();
        registry.cancel_queued_batch(ids);
        assert_eq!(registry.revision(), revision);
    }

    #[test]
    fn background_tasks_cancel_and_failure() {
        let mut registry = TaskRegistry::default();
        let a = registry.insert(info());
        assert!(registry.transition(a, TaskState::Cancelled, None));
        assert!(!registry.progress(a, 50));
        let b = registry.insert(info());
        assert!(registry.transition(b, TaskState::Running, None));
        assert!(registry.transition(b, TaskState::Cancelling, None));
        assert!(!registry.transition(b, TaskState::Failed, None));
        assert!(registry.transition(b, TaskState::Failed, Some("Read failed".into())));
        assert_eq!(registry.snapshots().last().unwrap().error.as_deref(), Some("Read failed"));
        assert_eq!(registry.unfinished_count(), 0);
    }
}

/// Restartable generation requests, not presentation snapshots. The order of
/// each kind in `jobs` is its queue order; running jobs may be saved first.
/// The caller must exclusively own the checkpoint path for its lifetime.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum PersistedGeneration {
    Thumbnail {
        path: PathBuf,
        stream: Option<usize>,
        single: bool,
        missing_only: bool,
        policy: crate::engine::thumbnails::ThumbnailPolicy,
    },
    Waveform {
        path: PathBuf,
        stream: Option<usize>,
        force: bool,
    },
    SourceBarcodes {
        path: PathBuf,
        stream: usize,
        rules: crate::settings::BarcodeImportRules,
        profiles: crate::settings::SourceBarcodeProfiles,
        force: bool,
    },
    Bitrate {
        path: PathBuf,
        stream: usize,
        force: bool,
    },
}

const GENERATION_CHECKPOINT_VERSION: u32 = 1;
const MAX_GENERATION_CHECKPOINT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct GenerationCheckpoint {
    version: u32,
    pub cache_directory: PathBuf,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue_pauses: Option<GenerationPauses>,
    pub jobs: Vec<PersistedGeneration>,
}

impl GenerationCheckpoint {
    pub(super) fn new(cache_directory: PathBuf, paused: bool, jobs: Vec<PersistedGeneration>) -> Self {
        Self { version: GENERATION_CHECKPOINT_VERSION, cache_directory, paused, queue_pauses: None, jobs }
    }

    pub(super) fn generation_pauses(&self) -> GenerationPauses {
        self.queue_pauses.unwrap_or_else(|| GenerationPauses::all(self.paused))
    }

    pub(super) fn set_generation_pauses(&mut self, pauses: GenerationPauses) {
        // Older versions conservatively pause all if any queue is paused.
        self.paused = pauses.any();
        self.queue_pauses = if pauses == GenerationPauses::all(self.paused) { None } else { Some(pauses) };
    }

    fn validate(&self) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        if self.version != GENERATION_CHECKPOINT_VERSION {
            return Err(Error::new(ErrorKind::InvalidData, "Unsupported generation queue version"));
        }
        if self.cache_directory.as_os_str().is_empty() {
            return Err(Error::new(ErrorKind::InvalidData, "Missing generation cache directory"));
        }
        for job in &self.jobs {
            let path = match job {
                PersistedGeneration::Thumbnail { path, .. }
                | PersistedGeneration::Waveform { path, .. }
                | PersistedGeneration::Bitrate { path, .. } => path,
                PersistedGeneration::SourceBarcodes { path, rules, .. } => {
                    if rules.enabled_modes().next().is_none() {
                        return Err(Error::new(ErrorKind::InvalidData, "Empty barcode generation request"));
                    }
                    path
                }
            };
            if !path.is_absolute() {
                return Err(Error::new(ErrorKind::InvalidData, "Generation request requires an absolute media path"));
            }
        }
        Ok(())
    }

    pub(super) fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_GENERATION_CHECKPOINT_BYTES {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "Generation queue is too large"));
        }
        crate::playlist::collections::storage::write_atomic(path, &bytes)
    }

    /// A missing checkpoint is normal. Invalid data is an error, never an
    /// empty queue: callers must not overwrite an unreadable checkpoint.
    pub(super) fn load(path: &std::path::Path) -> std::io::Result<Option<Self>> {
        use std::io::{Error, ErrorKind, Read};
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut bytes = Vec::new();
        file.take(MAX_GENERATION_CHECKPOINT_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_GENERATION_CHECKPOINT_BYTES {
            return Err(Error::new(ErrorKind::InvalidData, "Generation queue is too large"));
        }
        let checkpoint: Self = serde_json::from_slice(&bytes)?;
        checkpoint.validate()?;
        Ok(Some(checkpoint))
    }
}

/// Each window owns a unique checkpoint and keeps its OS lock open for its
/// lifetime. Recovery must acquire the same lock before reading or claiming it.
pub(super) struct GenerationCheckpointOwner {
    path: PathBuf,
    _lock: std::fs::File,
    saved: Option<GenerationCheckpoint>,
}

impl GenerationCheckpointOwner {
    pub(super) fn create(config: &std::path::Path) -> std::io::Result<Self> {
        let root = config.join("generation-queues");
        std::fs::create_dir_all(&root)?;
        let id = uuid::Uuid::new_v4();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(root.join(format!("{id}.lock")))?;
        lock.try_lock().map_err(|err| std::io::Error::other(format!("Generation queue lock unavailable: {err}")))?;
        Ok(Self { path: root.join(format!("{id}.json")), _lock: lock, saved: None })
    }

    /// Claim one abandoned queue without moving or deleting its durable data.
    /// Keep the original lock until the restored queue has finished.
    pub(super) fn recover_one(
        config: &std::path::Path,
        cache_directory: &std::path::Path,
    ) -> std::io::Result<Option<(Self, GenerationCheckpoint)>> {
        let root = config.join("generation-queues");
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_file()
                && path.extension().and_then(|v| v.to_str()) == Some("json")
                && path.file_stem().and_then(|v| v.to_str()).is_some_and(|v| uuid::Uuid::parse_str(v).is_ok())
            {
                paths.push(path);
            }
        }
        paths.sort();
        for path in paths {
            // Never unlink lock files: other processes may have an open handle.
            let lock = match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.with_extension("lock"))
            {
                Ok(lock) => lock,
                Err(err) => {
                    log::warn!("Could not open generation queue lock: {err}");
                    continue;
                }
            };
            if lock.try_lock().is_err() {
                continue;
            }
            let checkpoint = match GenerationCheckpoint::load(&path) {
                Ok(Some(checkpoint)) => checkpoint,
                Ok(None) => continue,
                Err(err) => {
                    log::warn!("Could not recover generation queue {}: {err}", path.display());
                    continue;
                }
            };
            if checkpoint.cache_directory != cache_directory {
                continue;
            }
            let owner = Self { path, _lock: lock, saved: Some(checkpoint.clone()) };
            return Ok(Some((owner, checkpoint)));
        }
        Ok(None)
    }

    /// Serialize recovery across windows. Claim all compatible abandoned queues,
    /// save their union before retiring any source, and dispatch only after retirement.
    /// If interrupted between writes, the next recovery merges the union again.
    pub(super) fn recover_many(
        config: &std::path::Path,
        cache_directory: &std::path::Path,
    ) -> std::io::Result<Option<(Self, GenerationCheckpoint)>> {
        let root = config.join("generation-queues");
        if !root.exists() {
            return Ok(None);
        }
        let recovery_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("recovery.lock"))?;
        if recovery_lock.try_lock().is_err() {
            return Ok(None);
        }
        let Some((mut primary, mut merged)) = Self::recover_one(config, cache_directory)? else {
            return Ok(None);
        };
        let mut sources = Vec::new();
        while let Some((owner, checkpoint)) = Self::recover_one(config, cache_directory)? {
            merged.set_generation_pauses(merged.generation_pauses().union(checkpoint.generation_pauses()));
            merged.jobs.extend(checkpoint.jobs);
            sources.push(owner);
        }
        if !sources.is_empty() {
            // Exact requests may already be present in a previously interrupted
            // merge. Keep the first occurrence and preserve its queue order.
            let mut seen = std::collections::HashSet::new();
            let mut unique = Vec::with_capacity(merged.jobs.len());
            for job in merged.jobs.drain(..) {
                if seen.insert(serde_json::to_vec(&job)?) {
                    unique.push(job);
                }
            }
            merged.jobs = unique;
            primary.save(merged.clone())?;
            for source in &mut sources {
                source.save(GenerationCheckpoint::new(cache_directory.to_path_buf(), false, vec![]))?;
            }
        }
        Ok(Some((primary, merged)))
    }

    pub(super) fn save(&mut self, checkpoint: GenerationCheckpoint) -> std::io::Result<()> {
        if self.saved.as_ref() == Some(&checkpoint) {
            return Ok(());
        }
        if checkpoint.jobs.is_empty() && !checkpoint.generation_pauses().any() {
            match std::fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        } else {
            checkpoint.save(&self.path)?;
        }
        self.saved = Some(checkpoint);
        Ok(())
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    #[test]
    fn background_tasks_checkpoint_owners_are_independent() {
        let root = std::env::temp_dir().join(format!("mav-generation-owners-{}", uuid::Uuid::new_v4()));
        let mut a = GenerationCheckpointOwner::create(&root).unwrap();
        let mut b = GenerationCheckpointOwner::create(&root).unwrap();
        assert_ne!(a.path, b.path);
        let paused = GenerationCheckpoint::new(root.join("cache"), true, vec![]);
        a.save(paused.clone()).unwrap();
        b.save(paused.clone()).unwrap();
        let contender = std::fs::OpenOptions::new().read(true).write(true).open(a.path.with_extension("lock")).unwrap();
        assert!(contender.try_lock().is_err());
        drop(contender);
        a.save(GenerationCheckpoint::new(root.join("cache"), false, vec![])).unwrap();
        assert!(!a.path.exists());
        assert_eq!(GenerationCheckpoint::load(&b.path).unwrap(), Some(paused));
        drop(a);
        drop(b);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_tasks_checkpoint_recovery_exclusive_and_cache_scoped() {
        let root = std::env::temp_dir().join(format!("mav-generation-recover-{}", uuid::Uuid::new_v4()));
        let cache = root.join("cache");
        let checkpoint = GenerationCheckpoint::new(cache.clone(), true, vec![]);
        let mut owner = GenerationCheckpointOwner::create(&root).unwrap();
        owner.save(checkpoint.clone()).unwrap();
        let path = owner.path.clone();
        assert!(GenerationCheckpointOwner::recover_one(&root, &cache).unwrap().is_none());
        drop(owner);
        assert!(GenerationCheckpointOwner::recover_one(&root, &root.join("other")).unwrap().is_none());
        let (mut recovered, loaded) = GenerationCheckpointOwner::recover_one(&root, &cache).unwrap().unwrap();
        assert_eq!(loaded, checkpoint);
        assert_eq!(recovered.path, path);
        assert!(GenerationCheckpointOwner::recover_one(&root, &cache).unwrap().is_none());
        drop(recovered);
        let (owner, loaded) = GenerationCheckpointOwner::recover_one(&root, &cache).unwrap().unwrap();
        recovered = owner;
        assert_eq!(loaded, checkpoint);
        recovered.save(GenerationCheckpoint::new(cache.clone(), false, vec![])).unwrap();
        drop(recovered);
        assert!(GenerationCheckpointOwner::recover_one(&root, &cache).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_tasks_checkpoint_cache_switch_does_not_restore_cancelled_jobs() {
        let root = std::env::temp_dir().join(format!("mav-generation-switch-{}", uuid::Uuid::new_v4()));
        let old_cache = root.join("old");
        let new_cache = root.join("new");
        let job = PersistedGeneration::Waveform { path: root.join("video.mp4"), stream: Some(0), force: true };
        let mut owner = GenerationCheckpointOwner::create(&root).unwrap();
        owner.save(GenerationCheckpoint::new(old_cache.clone(), true, vec![job])).unwrap();
        // Cancel before changing the directory; retain the global pause.
        owner.save(GenerationCheckpoint::new(old_cache.clone(), true, vec![])).unwrap();
        owner.save(GenerationCheckpoint::new(new_cache.clone(), true, vec![])).unwrap();
        drop(owner);
        assert!(GenerationCheckpointOwner::recover_many(&root, &old_cache).unwrap().is_none());
        let (mut owner, restored) = GenerationCheckpointOwner::recover_many(&root, &new_cache).unwrap().unwrap();
        assert!(restored.paused);
        assert!(restored.jobs.is_empty());
        owner.save(GenerationCheckpoint::new(new_cache.clone(), false, vec![])).unwrap();
        drop(owner);
        assert!(GenerationCheckpointOwner::recover_many(&root, &new_cache).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_tasks_checkpoint_merge_abandoned_queues() {
        let root = std::env::temp_dir().join(format!("mav-generation-merge-{}", uuid::Uuid::new_v4()));
        let cache = root.join("cache");
        let first = PersistedGeneration::Waveform { path: root.join("first.mp4"), stream: Some(0), force: false };
        let second = PersistedGeneration::Waveform { path: root.join("second.mp4"), stream: Some(0), force: true };
        let mut a = GenerationCheckpointOwner::create(&root).unwrap();
        let mut b = GenerationCheckpointOwner::create(&root).unwrap();
        let mut active = GenerationCheckpointOwner::create(&root).unwrap();
        let mut other = GenerationCheckpointOwner::create(&root).unwrap();
        // Simulate interruption after the union was saved but before the
        // redundant source was removed.
        a.save(GenerationCheckpoint::new(cache.clone(), true, vec![first.clone(), second.clone()])).unwrap();
        b.save(GenerationCheckpoint::new(cache.clone(), false, vec![second.clone()])).unwrap();
        active.save(GenerationCheckpoint::new(cache.clone(), true, vec![])).unwrap();
        other.save(GenerationCheckpoint::new(root.join("other-cache"), true, vec![])).unwrap();
        let active_path = active.path.clone();
        let other_path = other.path.clone();
        drop(a);
        drop(b);
        drop(other);
        let (mut owner, checkpoint) = GenerationCheckpointOwner::recover_many(&root, &cache).unwrap().unwrap();
        assert!(checkpoint.paused);
        assert_eq!(checkpoint.jobs.len(), 2);
        assert!(checkpoint.jobs.contains(&first));
        assert!(checkpoint.jobs.contains(&second));
        assert_eq!(GenerationCheckpoint::load(&owner.path).unwrap(), Some(checkpoint));
        assert!(active_path.exists());
        assert!(other_path.exists());
        assert!(GenerationCheckpointOwner::recover_many(&root, &cache).unwrap().is_none());
        owner.save(GenerationCheckpoint::new(cache.clone(), false, vec![])).unwrap();
        drop(owner);
        drop(active);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_tasks_checkpoint_roundtrip_and_replacement() {
        use crate::engine::thumbnails::{ThumbnailFrequency, ThumbnailPolicy, ThumbnailResolution};
        use crate::settings::{BarcodeImportRules, SourceBarcodeProfiles, SourceBarcodeSampling};
        let root = std::env::temp_dir().join(format!("mavplayer-generation-test-{}", uuid::Uuid::new_v4()));
        let file = root.join("generation.json");
        let media = root.join("video.mp4");
        let policy = ThumbnailPolicy {
            frequency: ThumbnailFrequency::High,
            resolution: ThumbnailResolution::Ultra,
            ..ThumbnailPolicy::default()
        };
        let mut profiles = SourceBarcodeProfiles::default();
        profiles.default.sampling = SourceBarcodeSampling::Ultra;
        let jobs = vec![
            PersistedGeneration::Thumbnail {
                path: media.clone(),
                stream: Some(1),
                single: false,
                missing_only: true,
                policy,
            },
            PersistedGeneration::Waveform { path: media.clone(), stream: Some(2), force: true },
            PersistedGeneration::SourceBarcodes {
                path: media,
                stream: 1,
                rules: BarcodeImportRules { frame_difference: true, ..Default::default() },
                profiles,
                force: false,
            },
        ];
        assert_eq!(GenerationCheckpoint::load(&file).unwrap(), None);
        let mut checkpoint = GenerationCheckpoint::new(root.join("cache"), true, jobs);
        checkpoint.save(&file).unwrap();
        assert_eq!(GenerationCheckpoint::load(&file).unwrap(), Some(checkpoint.clone()));
        checkpoint.jobs.remove(0);
        checkpoint.paused = false;
        checkpoint.save(&file).unwrap();
        assert_eq!(GenerationCheckpoint::load(&file).unwrap(), Some(checkpoint.clone()));
        checkpoint.version += 1;
        assert!(checkpoint.save(&file).is_err());
        assert_eq!(GenerationCheckpoint::load(&file).unwrap().unwrap().jobs, checkpoint.jobs);
        std::fs::write(&file, b"{invalid").unwrap();
        assert!(GenerationCheckpoint::load(&file).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod queue_pause_tests {
    use super::*;

    #[test]
    fn background_tasks_queue_pauses_legacy_and_partial_roundtrip() {
        let root = std::env::temp_dir().join(format!("mavplayer-queue-pauses-{}", uuid::Uuid::new_v4()));
        let path = root.join("queue.json");
        let mut checkpoint = GenerationCheckpoint::new(root.join("cache"), true, vec![]);
        checkpoint.save(&path).unwrap();
        let mut restored = GenerationCheckpoint::load(&path).unwrap().unwrap();
        assert_eq!(restored.generation_pauses(), GenerationPauses::all(true));
        let mut pauses = restored.generation_pauses();
        pauses.set(GenerationQueue::Waveforms, false);
        restored.set_generation_pauses(pauses);
        restored.save(&path).unwrap();
        checkpoint = GenerationCheckpoint::load(&path).unwrap().unwrap();
        assert_eq!(checkpoint.generation_pauses(), pauses);
        assert!(checkpoint.paused);
        assert!(!pauses.is_paused(GenerationQueue::Waveforms));
        assert!(pauses.is_paused(GenerationQueue::Thumbnails));
        assert!(pauses.is_paused(GenerationQueue::Barcodes));
        assert_eq!(pauses.union(GenerationPauses::all(true)), GenerationPauses::all(true));
        let mut registry = TaskRegistry::default();
        registry.set_generation_pauses(pauses);
        assert_eq!(registry.generation_pauses(), pauses);
        registry.set_generation_paused(false);
        assert!(!registry.generation_paused());
        std::fs::remove_dir_all(root).unwrap();
    }
}
