//! The main window view: state, playback logic and action handlers.
//! Rendering lives in `render.rs`, dialogs in `dialogs.rs`, menus in `menus.rs`.

use super::actions::*;
use super::background_tasks::{
    ControlStatus, GenerationCheckpoint, GenerationCheckpointOwner, GenerationQueue, PersistedGeneration, TaskControl,
    TaskId, TaskInfo, TaskKind, TaskRegistry, TaskState,
};
use super::dialogs::Dialog;
use super::menu::OpenMenu;
use super::text_input::{InputEvent, TextInput};
use super::theme::Theme;
use super::tray::{TrayEvent, TrayState};
use crate::app_name::APP_DISPLAY_NAME;
use crate::engine::disc::{self, DvdTitle};
use crate::engine::thumbnails::FrameSampling;
use crate::engine::{
    self, Deinterlace, DvdCommand, DvdDomain, DvdMenu, HwDecode, LoadOptions, MediaSource, Player, PlayerEvent,
    Rotation, Status, SubEvent, TrackId, TrackKind, VideoAdjust,
};
use crate::icons;
use crate::playlist::{
    self, Playlist,
    session::{Library as PlaylistLibrary, Snapshot as PlaylistSnapshot},
};
use crate::settings::{RepeatMode, ResumeStore, Settings};
use futures::StreamExt;
use gpui::{
    App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, ImageId, MouseButton, MouseMoveEvent,
    PathPromptOptions, Pixels, Point, RenderImage, Subscription, Window, px, size,
};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Capture import eligibility by runtime row ID before asynchronous probing.
/// Duplicate sources may share a probe but not import eligibility.
fn take_playlist_probe_jobs(
    playlist: &mut Playlist,
    imported: std::ops::Range<usize>,
) -> (Vec<(u64, MediaSource)>, std::collections::HashSet<u64>) {
    let mut imported_ids = std::collections::HashSet::new();
    let todo = playlist
        .items
        .iter_mut()
        .enumerate()
        .filter(|(_, item)| !item.probed && matches!(item.source, MediaSource::File(_)))
        .map(|(index, item)| {
            item.probed = true;
            if imported.contains(&index) {
                imported_ids.insert(item.id);
            }
            (item.id, item.source.clone())
        })
        .collect();
    (todo, imported_ids)
}

/// A reactivated playlist can assign new runtime IDs to the same durable rows.
/// Never redirect a probe to a different occurrence of the same source.
fn imported_runtime_id(
    playlist: &Playlist,
    persistent: playlist::collections::PlaylistItemId,
    source: &MediaSource,
) -> Option<u64> {
    playlist.items.iter().find(|item| item.persistent_id == persistent && &item.source == source).map(|item| item.id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HistoryScope {
    Playlist,
    Collection,
}

/// A history owner is selected by chronology, never by its availability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GlobalHistoryTarget {
    Active,
    Collection,
    Parked(playlist::collections::PlaylistId),
}

fn choose_global_history(
    candidates: impl Iterator<Item = (u64, GlobalHistoryTarget)>,
    redo: bool,
) -> Option<GlobalHistoryTarget> {
    let selected = if redo {
        candidates.min_by_key(|(sequence, _)| *sequence)
    } else {
        candidates.max_by_key(|(sequence, _)| *sequence)
    };
    selected.map(|(_, target)| target)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HistoryUnavailable {
    ReadOnly,
    Empty,
    Changed,
    OrderLocked,
    Storage,
    Destination,
    Pending,
}

impl HistoryUnavailable {
    fn message(self, redo: bool) -> &'static str {
        match self {
            Self::ReadOnly => "This collection is read-only",
            Self::Pending => "Undo or Redo is waiting for confirmation from the other collection",
            Self::Empty => {
                if redo {
                    "Nothing to redo"
                } else {
                    "Nothing to undo"
                }
            }
            Self::Changed => "The playlist contents or order have changed; this history is no longer available",
            Self::OrderLocked => "Unlock the order to undo or redo reordering",
            Self::Destination => "The destination playlist is not available for this Undo or Redo operation",
            Self::Storage => {
                "This change cannot be undone or redone in the current collection or Autosave mode. History was kept"
            }
        }
    }
}

/// A deleted playlist is selectable as one object, never as individual items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TrashSelection {
    Playlist,
    Items(Vec<playlist::collections::PlaylistItemId>),
}

impl TrashSelection {
    pub(super) fn count(&self) -> usize {
        match self {
            Self::Playlist => 1,
            Self::Items(ids) => ids.len(),
        }
    }

    pub(super) fn intersection_count(&self, visible: &Self) -> usize {
        match (self, visible) {
            (Self::Playlist, Self::Playlist) => 1,
            (Self::Items(selected), Self::Items(ids)) => {
                let selected: std::collections::HashSet<_> = selected.iter().copied().collect();
                ids.iter().filter(|id| selected.contains(*id)).count()
            }
            _ => 0,
        }
    }

    pub(super) fn merge(&mut self, visible: &Self) {
        match (self, visible) {
            (Self::Items(selected), Self::Items(ids)) => {
                let mut known: std::collections::HashSet<_> = selected.iter().copied().collect();
                selected.extend(ids.iter().copied().filter(|id| known.insert(*id)));
            }
            (current, visible) => *current = visible.clone(),
        }
    }

    pub(super) fn remove_visible(&mut self, visible: &Self) -> bool {
        match (self, visible) {
            (Self::Playlist, Self::Playlist) => true,
            (Self::Items(selected), Self::Items(ids)) => {
                let visible: std::collections::HashSet<_> = ids.iter().copied().collect();
                selected.retain(|id| !visible.contains(id));
                selected.is_empty()
            }
            _ => false,
        }
    }
}

pub(super) type TrashBatch = Vec<(uuid::Uuid, TrashSelection)>;

#[derive(Clone, Debug)]
pub(super) enum TrashBatchTarget {
    Original,
    Playlist(playlist::collections::PlaylistId),
    Collection {
        id: playlist::collections::CollectionId,
        name: String,
    },
    CollectionPlaylist {
        collection: playlist::collections::CollectionId,
        collection_name: String,
        playlist: playlist::collections::PlaylistId,
        playlist_name: String,
    },
}

/// Restore destination, retained across refreshes only while a name conflict
/// needs user input. A picker never switches the live collection.
#[derive(Clone)]
pub(super) struct TrashRestoreDestination {
    pub deletion: uuid::Uuid,
    pub selected: Option<Vec<playlist::collections::PlaylistItemId>>,
    pub collection: playlist::collections::CollectionId,
    pub collection_name: String,
    pub playlist: Option<(playlist::collections::PlaylistId, String)>,
}

/// Called with a slider's new value (0..1).
pub type SliderFn = Rc<dyn Fn(&mut PlayerView, f32, &mut Window, &mut Context<PlayerView>)>;

pub const SPEEDS: &[f64] = &[0.25, 0.5, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Aspect {
    Auto,
    Ratio(f64, &'static str),
    Stretch,
    Fill,
}

pub const ASPECTS: &[Aspect] = &[
    Aspect::Auto,
    Aspect::Ratio(16.0 / 9.0, "16:9"),
    Aspect::Ratio(4.0 / 3.0, "4:3"),
    Aspect::Ratio(2.35, "2.35:1"),
    Aspect::Ratio(2.39, "2.39:1"),
    Aspect::Ratio(1.85, "1.85:1"),
    Aspect::Ratio(16.0 / 10.0, "16:10"),
    Aspect::Ratio(5.0 / 4.0, "5:4"),
    Aspect::Ratio(1.0, "1:1"),
    Aspect::Fill,
    Aspect::Stretch,
];

impl Aspect {
    pub fn label(&self) -> &'static str {
        match self {
            Aspect::Auto => "Default",
            Aspect::Ratio(_, l) => l,
            Aspect::Stretch => "Stretch to window",
            Aspect::Fill => "Fill window (crop)",
        }
    }
}

/// The progress bar being dragged.
pub struct Scrub {
    /// Where the bar is held (0..1). While the pointer moves the bar is
    /// drawn here, so it follows the pointer exactly; once playback has
    /// landed here it follows playback again.
    pub frac: f32,
    /// The last position actually sought to, and whether that was exact.
    sought: Option<(f32, bool)>,
    last_seek: Instant,
    /// A delayed seek is scheduled (seeks are throttled while dragging).
    seek_scheduled: bool,
    last_move: Instant,
    /// An exact seek is scheduled for when the pointer comes to rest.
    settle_scheduled: bool,
    /// Playback was paused for the drag and resumes on release.
    resume: bool,
}

/// Renders a replaced texture is kept for before it is freed. GPUI's draw
/// ends by waiting for the GPU to finish the draw before it, so two renders
/// on, nothing can still be reading it. (Each extra one kept a whole frame,
/// 8 MB at 1080p and 33 MB at 4K, in video memory.)
const RETIRE_AFTER: u8 = 2;
// Finite backoff for optional cache transfers; no permanent retry task.
const CACHE_TRANSFER_RETRY_MS: [u64; 7] = [100, 200, 400, 800, 1600, 3200, 3200];

/// Minimum time between seeks while the progress bar is dragged.
const SCRUB_INTERVAL: Duration = Duration::from_millis(60);
/// How long the pointer must rest on the bar before an exact seek there.
const SCRUB_SETTLE: Duration = Duration::from_millis(150);

/// An active slider drag.
pub struct Drag {
    pub bounds: Rc<Cell<Bounds<Pixels>>>,
    pub vertical: bool,
    pub on_change: SliderFn,
    pub on_release: Option<SliderFn>,
    pub last: f32,
}

/// Snapshot used while dragging a modal by its title bar.
#[derive(Clone, Copy)]
pub struct ModalDragOrigin {
    pub start: Point<Pixels>,
    pub initial: (f32, f32),
    pub limits: (f32, f32, f32, f32),
}

type ParkedPlaylistHistoryEntry =
    (playlist::collections::PlaylistId, String, PlaylistSnapshot, playlist::ParkedPlaylistHistory);
struct ImportPackTarget {
    collection: Option<playlist::collections::CollectionId>,
    playlist: playlist::collections::PlaylistId,
    item: playlist::collections::PlaylistItemId,
    path: PathBuf,
    stream: usize,
    policy: engine::thumbnails::ThumbnailPolicy,
    directory: PathBuf,
    ready_duration: Option<f64>,
}

type ParkedPlaylistHistories = VecDeque<ParkedPlaylistHistoryEntry>;

struct ClosedCollectionHistory {
    collection: playlist::session::ParkedCollectionHistory,
    playlists: ParkedPlaylistHistories,
}

impl ClosedCollectionHistory {
    fn estimated_bytes(&self) -> usize {
        self.collection.estimated_bytes()
            + self.playlists.capacity() * std::mem::size_of::<ParkedPlaylistHistoryEntry>()
            + self
                .playlists
                .iter()
                .map(|(_, name, snapshot, history)| {
                    name.capacity() + snapshot.history_bytes() + history.estimated_bytes()
                })
                .sum::<usize>()
    }

    fn clear_redo(&mut self) {
        self.collection.clear_redo();
        for (_, _, _, history) in &mut self.playlists {
            history.clear_redo_history();
        }
        self.playlists.retain(|(_, _, _, history)| !history.is_empty());
    }

    fn is_empty(&self) -> bool {
        self.collection.is_empty() && self.playlists.is_empty()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct SourceBarcodeImportJob {
    path: PathBuf,
    stream: usize,
    directory: PathBuf,
    rules: crate::settings::BarcodeImportRules,
    profiles: crate::settings::SourceBarcodeProfiles,
    force: bool,
}

impl SourceBarcodeImportJob {
    fn description(&self) -> String {
        let count = self.rules.enabled_modes().count();
        let action = if self.force { "Regenerate" } else { "Generate missing" };
        format!("{action} {count} barcode type(s)")
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct VisualizationSelection {
    pub(super) barcodes: crate::settings::BarcodeImportRules,
    pub(super) filmstrip: bool,
    pub(super) waveform: bool,
    pub(super) bitrate_video: bool,
    pub(super) bitrate_audio: bool,
}

impl VisualizationSelection {
    pub(super) fn any(self) -> bool {
        self.barcodes.enabled_modes().next().is_some()
            || self.filmstrip
            || self.waveform
            || self.bitrate_video
            || self.bitrate_audio
    }

    fn bitrate_streams(self, [video, audio]: [Option<usize>; 2]) -> impl Iterator<Item = usize> {
        [video.filter(|_| self.bitrate_video), audio.filter(|_| self.bitrate_audio && !self.waveform)]
            .into_iter()
            .flatten()
    }

    fn needs_bitrate_scan(self) -> bool {
        self.bitrate_video || (self.bitrate_audio && !self.waveform)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct VisualizationSource {
    pub(super) path: PathBuf,
    video: Option<usize>,
    audio: Option<usize>,
}

impl VisualizationSource {
    fn for_playback(state: &engine::PlaybackState) -> Option<Self> {
        if !matches!(state.status, Status::Playing | Status::Paused | Status::Ended) {
            return None;
        }
        let Some(MediaSource::File(path)) = &state.source else { return None };
        let media = state.media.as_ref()?;
        if !media.seekable || media.is_live || !media.duration.is_finite() || media.duration <= 0.0 {
            return None;
        }
        let stream = |selected: Option<TrackId>| {
            let TrackId::Stream(index) = selected? else { return None };
            media.tracks.iter().any(|track| track.id == TrackId::Stream(index) && !track.is_cover_art).then_some(index)
        };
        let (video, audio) = (stream(state.selected.video), stream(state.selected.audio));
        (video.is_some() || audio.is_some()).then(|| Self { path: path.clone(), video, audio })
    }

    fn streams(&self) -> [Option<usize>; 2] {
        [self.video, self.audio]
    }
}

#[derive(Clone)]
pub(super) enum VisualizationTarget {
    Playback(VisualizationSource),
    PlaylistItems {
        owner: Option<playlist::collections::CollectionId>,
        playlist: Option<playlist::collections::PlaylistId>,
        ids: Vec<u64>,
    },
    InactivePlaylist {
        owner: Option<playlist::collections::CollectionId>,
        playlist: playlist::collections::PlaylistId,
    },
}

#[derive(Default)]
struct SourceBarcodeImportQueue {
    pending: VecDeque<(TaskId, SourceBarcodeImportJob)>,
    running: Option<(
        TaskId,
        SourceBarcodeImportJob,
        Arc<AtomicBool>,
        Arc<engine::thumbnails::GenerationProgress>,
        Arc<TaskControl>,
    )>,
}

/// Rehydrate source-level requests through the same enqueue paths as live work.
/// No media probing, playlist activation or cache writes are performed here.
fn restore_generation_jobs(
    checkpoint: GenerationCheckpoint,
    settings: &Settings,
    previews: &mut super::playlist_thumbnails::PlaylistPreviews,
    waveform: &mut super::waveform::Waveform,
    barcodes: &mut SourceBarcodeImportQueue,
    bitrate: &mut super::bitrate_generation::BitrateGeneration,
    registry: &mut TaskRegistry,
) -> std::io::Result<()> {
    let directory = settings.thumbnail_cache_dir();
    if checkpoint.cache_directory != directory {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Generation queue belongs to another cache directory",
        ));
    }
    for job in checkpoint.jobs {
        match job {
            PersistedGeneration::Thumbnail { path, stream, single, missing_only, policy } => {
                previews.restore_generation(path, stream, single, missing_only, policy);
            }
            PersistedGeneration::Waveform { path, stream, force } => {
                waveform.protect_import_generation(&path);
                waveform.enqueue(path, stream, settings, force);
            }
            PersistedGeneration::SourceBarcodes { path, stream, rules, profiles, force } => {
                barcodes.enqueue(
                    SourceBarcodeImportJob { path, stream, directory: directory.clone(), rules, profiles, force },
                    registry,
                );
            }
            PersistedGeneration::Bitrate { path, stream, force } => {
                bitrate.enqueue(
                    super::bitrate_generation::Request { path, stream, directory: directory.clone() },
                    force,
                    registry,
                );
            }
        }
    }
    Ok(())
}

impl SourceBarcodeImportQueue {
    fn enqueue(&mut self, job: SourceBarcodeImportJob, registry: &mut TaskRegistry) {
        if job.rules.enabled_modes().next().is_none()
            || self
                .running
                .as_ref()
                .is_some_and(|(_, active, stop, _, _)| active == &job && !stop.load(Ordering::Relaxed))
        {
            return;
        }
        if let Some((id, pending)) = self.pending.iter_mut().find(|(_, pending)| {
            pending.path == job.path
                && pending.stream == job.stream
                && pending.directory == job.directory
                && pending.profiles == job.profiles
                && pending.force == job.force
        }) {
            for mode in job.rules.enabled_modes() {
                pending.rules.set_enabled(mode, true);
            }
            registry.set_description(*id, pending.description());
            return;
        }
        let id = registry.insert(TaskInfo {
            kind: TaskKind::SourceBarcodes,
            path: job.path.clone(),
            stream: Some(job.stream),
            cache_directory: job.directory.clone(),
            description: job.description(),
        });
        self.pending.push_back((id, job));
    }

    fn generation_checkpoint_jobs(&self, directory: &Path) -> Vec<PersistedGeneration> {
        let encode = |job: &SourceBarcodeImportJob| PersistedGeneration::SourceBarcodes {
            path: job.path.clone(),
            stream: job.stream,
            rules: job.rules.clone(),
            profiles: job.profiles.clone(),
            force: job.force,
        };
        let mut jobs = Vec::new();
        if let Some((_, job, stop, _, _)) = &self.running
            && !stop.load(Ordering::Relaxed)
            && job.directory == directory
        {
            jobs.push(encode(job));
        }
        jobs.extend(self.pending.iter().filter(|(_, job)| job.directory == directory).map(|(_, job)| encode(job)));
        jobs
    }

    fn prioritize(&mut self, id: TaskId) -> bool {
        let Some(index) = self.pending.iter().position(|(task, _)| *task == id) else {
            return false;
        };
        if index != 0 {
            let job = self.pending.remove(index).expect("located barcode job");
            self.pending.push_front(job);
        }
        true
    }

    fn retain_directory(&mut self, directory: &Path, registry: &mut TaskRegistry) {
        self.pending.retain(|(id, job)| {
            if job.directory == directory {
                return true;
            }
            registry.transition(*id, TaskState::Cancelled, None);
            false
        });
        if let Some((id, job, stop, _, control)) = &self.running
            && job.directory != directory
        {
            registry.transition(*id, TaskState::Cancelling, None);
            stop.store(true, Ordering::Relaxed);
            control.cancel();
        }
    }

    fn cancel(&mut self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        if let Some(index) = self.pending.iter().position(|(queued, _)| *queued == id) {
            if !registry.transition(id, TaskState::Cancelled, None) {
                return false;
            }
            self.pending.remove(index);
            return true;
        }
        if let Some((running, _, stop, _, control)) = &self.running
            && *running == id
            && registry.transition(id, TaskState::Cancelling, None)
        {
            stop.store(true, Ordering::Relaxed);
            control.cancel();
            return true;
        }
        false
    }

    fn cancel_all(&mut self, registry: &mut TaskRegistry) -> bool {
        let mut changed = !self.pending.is_empty();
        registry.cancel_queued_batch(self.pending.drain(..).map(|(id, _)| id));
        if let Some(id) = self.running.as_ref().map(|(id, _, _, _, _)| *id) {
            changed |= self.cancel(id, registry);
        }
        changed
    }

    fn pause(&self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some((active, _, _, _, control)) = &self.running else { return false };
        if *active != id || !registry.transition(id, TaskState::Pausing, None) {
            return false;
        }
        control.pause()
    }

    fn resume(&self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some((active, _, _, _, control)) = &self.running else { return false };
        if *active != id || !registry.transition(id, TaskState::Running, None) {
            return false;
        }
        control.resume()
    }

    fn poll_progress(&self, registry: &mut TaskRegistry) {
        if let Some((id, _, _, progress, control)) = &self.running {
            registry.progress(*id, progress.snapshot().1 as u8);
            if control.status() == ControlStatus::Paused {
                registry.transition(*id, TaskState::Paused, None);
            }
        }
    }
}

impl Drop for SourceBarcodeImportQueue {
    fn drop(&mut self) {
        if let Some((_, _, stop, _, control)) = &self.running {
            stop.store(true, Ordering::Relaxed);
            control.cancel();
        }
    }
}

pub struct PlayerView {
    pub player: Player,
    display_idle: super::display_idle::DisplayIdle,
    pub settings: Settings,
    pub resume: ResumeStore,
    pub playlist: Playlist,
    parked_playlist_history: ParkedPlaylistHistories,
    closed_collection_history: VecDeque<(playlist::collections::CollectionId, ClosedCollectionHistory)>,
    last_history_edit: u64,
    pub(super) playlist_library: PlaylistLibrary,
    pub(super) playlist_artwork_preview: super::playlist_settings::ArtworkPreviewCache,
    pub(super) playlist_artwork_request: u64,
    playlist_save_at: Instant,
    inbox_poll_at: Instant,
    generation_poll_at: Instant,
    generation_poll_pending: bool,
    generation_seen: Option<(PathBuf, Option<uuid::Uuid>)>,
    generation_timeline_pending: bool,
    last_transfer_notice: Option<String>,
    pub theme: Theme,
    pub focus: FocusHandle,
    pub(super) playlist_focus: FocusHandle,
    pub(super) collection_panel: super::collection_panel::CollectionPanel,
    wake_pending: Arc<AtomicBool>,

    // Picture
    pub frame: Option<Arc<RenderImage>>,
    pub(super) frame_session: u64,
    pub frame_size: (u32, u32),
    /// Textures to free a few frames from now (`retire_textures`). Only the
    /// ID is kept: holding the image would keep its pixels (8 MB for a 1080p
    /// frame) alive after GPUI has uploaded and let go of them.
    retired: VecDeque<(ImageId, u8)>,
    pub sub_images: HashMap<u64, (Arc<RenderImage>, u32)>,
    /// Experimental Cosmic Text subtitle textures, width, height and age.
    pub outlined_sub_images: HashMap<u64, (Arc<RenderImage>, u32, u32, u32)>,
    pub subs: Vec<SubEvent>,
    pub video_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) control_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) seek_preview_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) playlist_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) playlist_row_bounds: Rc<RefCell<Vec<(u64, Bounds<Pixels>)>>>,
    pub(super) playlist_scrub_bounds: Rc<RefCell<Vec<(u64, Bounds<Pixels>)>>>,
    pub(super) playlist_bitrate: super::playlist_bitrate::PlaylistBitrate,
    /// Last measured video-area geometry, including display scale.
    last_subtitle_geometry: Option<(f32, f32, f32, f32, f32)>,
    /// The menu bar row, left uncovered by an open menu-bar menu's backdrop
    /// so hovering another title switches menus.
    pub menubar_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Draws the picture; a new frame notifies only it (see `picture`).
    pub picture: Entity<super::picture::Picture>,
    /// Everything else, made on the first render.
    pub chrome: Option<Entity<super::picture::Chrome>>,
    /// The subtitles last shown, to redraw the chrome when they change.
    subs_signature: u64,
    /// Pause state just before the last single-click pause toggle, so the
    /// second click of a double-click can put it back.
    pub click_pause: Option<(bool, Instant)>,
    /// `load_counter` when the left button last went down on the video. A
    /// click that started before the current file loaded (on the start
    /// screen's Recent list, say) mustn't count as a click on the video.
    pub click_origin: u64,
    /// Start position of a left-button press on the video area.
    pub window_move_origin: Option<Point<Pixels>>,
    /// A window drag started; suppress the corresponding video click.
    pub window_move_started: bool,
    /// Volume and mute as last written to the settings file, and a change
    /// waiting to be written (saved once it stops changing).
    saved_volume: (f64, bool),
    volume_change: Option<((f64, bool), Instant)>,

    // Interface state
    pub last_activity: Instant,
    pub pointer_over_controls: bool,
    pub osd: Option<(String, Instant)>,
    pub menu: Option<OpenMenu>,
    pub media_keys: Option<super::media_keys::MediaKeys>,
    pub(super) web_remote: super::web_remote::WebRemote,
    pub dialog: Option<Dialog>,
    pub(super) bitrate_panel: Option<super::bitrate_panel::BitratePanel>,
    pub(super) visualization_target: Option<VisualizationTarget>,
    pub(super) visualization_selection: VisualizationSelection,
    pub(super) transaction_rows: Vec<super::menu::MenuItem>,
    pub(super) transaction_refresh_at: Instant,
    pub(super) trash_selection: HashMap<uuid::Uuid, TrashSelection>,
    pub(super) trash_previews: super::trash_previews::TrashPreviews,
    pub(super) trash_records: Vec<playlist::collections::trash::TrashRecord>,
    pub(super) trash_destination: Option<TrashRestoreDestination>,
    pub(super) trash_requests: Vec<playlist::session::RestoreRequestRow>,
    pub(super) trash_request_error: Option<String>,
    pub(super) trash_message: Option<String>,
    pub(super) trash_purge_confirmation: Option<TrashBatch>,
    /// Offset from the centered position of the current modal (logical pixels).
    pub modal_offset: (f32, f32),
    /// Pointer position and modal offset when title-bar dragging began.
    pub modal_drag_origin: Option<ModalDragOrigin>,
    /// Actual bounds of the modal, updated after layout.
    pub modal_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub drag: Option<Drag>,
    pub(super) timeline_edge_drag: bool,
    pub seek_hover: Option<f32>,
    pub(super) thumbnails: super::thumbnails::TimelineThumbnails,
    pub(super) playlist_previews: super::playlist_thumbnails::PlaylistPreviews,
    import_pack_targets: Vec<ImportPackTarget>,
    generation_request_epoch: u64,
    source_barcode_import: SourceBarcodeImportQueue,
    pub(super) bitrate_generation: super::bitrate_generation::BitrateGeneration,
    pub(super) background_tasks: TaskRegistry,
    generation_checkpoint_owner: Option<GenerationCheckpointOwner>,
    generation_checkpoint_at: Instant,
    pub(super) background_cancel_confirmation: bool,
    pub(super) background_kind_filter: Option<TaskKind>,
    pub(super) background_state_filter: Option<TaskState>,
    pub(super) cache_badges: super::cache_badges::CacheBadges,
    pub scrub: Option<Scrub>,
    /// The playlist beside the video in a window (saved in settings).
    pub show_playlist: bool,
    pub(super) playlist_autohide_open: bool,
    /// Runtime fullscreen visibility, reset to the fullscreen preference on entry.
    pub fs_playlist: bool,
    /// Fullscreen as of the last render.
    pub in_fullscreen: bool,
    pub playlist_selection: playlist::Selection,
    pub playlist_hovered: Option<u64>,
    pub playlist_filter_open: bool,
    playlist_filter_cache: RefCell<playlist::FilterCache>,
    pub ab_loop: (Option<f64>, Option<f64>),
    pub loop_file: bool,
    /// The playlist item queued in the engine to follow the current one.
    armed: Option<(usize, MediaSource)>,
    pub aspect: Aspect,
    pub zoom: f32,
    pub video_adjust: VideoAdjust,
    pub sub_delay: f64,
    /// The Keyboard Shortcuts page is waiting for the keystroke to add to this command.
    pub capturing_key: Option<&'static str>,
    /// What the last change on the Keyboard Shortcuts page did (shown there).
    pub shortcut_note: Option<String>,
    /// Scroll positions of the dialog areas that draw a scrollbar.
    pub modal_scroll: gpui::ScrollHandle,
    pub options_scroll: gpui::ScrollHandle,
    pub dvd_titles: Option<(String, Vec<DvdTitle>)>,
    /// What the Open Disc dialog found in the selected drive or image
    /// (`None` while it is being read).
    pub disc_scan: Option<(String, Option<disc::DiscContent>)>,
    pub reading_disc: bool,
    pub fitted_for: Option<u64>,
    /// A requested window size and how many more times to re-apply it if
    /// the compositor's configure overrode it.
    pub pending_fit: Option<(gpui::Size<Pixels>, u8)>,
    pub load_counter: u64,
    pub last_status: Status,
    pub was_fullscreen: bool,
    pub inputs: HashMap<&'static str, Entity<TextInput>>,
    pub audio_devices: Vec<String>,
    pub dropping: bool,
    /// Insertion point (0..=len) shown while something is dragged over the playlist.
    pub pl_drop: Option<usize>,
    pub(super) playlist_pan: Option<(MouseButton, Point<Pixels>, Instant, f32, bool)>,
    pub(super) playlist_pan_suppress_click: bool,
    // The existing kinetic scroll controller can target either list.
    playlist_pan_collection: bool,
    pub(super) collection_pan_inertial: bool,
    pub(super) playlist_inertia: u64,
    pub(super) playlist_dragging: bool,
    pub pl_scroll: gpui::UniformListScrollHandle,
    /// The volume percentage is being edited as text.
    pub editing_volume: bool,
    volume_blur: Option<Subscription>,
    /// Frames received from the engine and renders since `ui_stats.2`, for
    /// the once-a-second `-v` report.
    pub ui_stats: (u32, u32, Instant),
    /// The window has been rendered once (for the startup timings).
    pub rendered: bool,
    /// The window surface is currently declared non-opaque (see
    /// [`PlayerView::avoid_direct_scanout`]).
    surface_translucent: bool,
    /// Border around `frame` beyond its `frame_size` picture (see
    /// `PresentedFrame::pad`).
    pub frame_pad: u32,
    /// The current frame has been drawn (has a GPU texture to free later).
    pub frame_painted: bool,
    last_render: Instant,
    /// Frames keep arriving but the window isn't drawn (minimised, on
    /// another desktop): the engine skips converting pictures for it.
    video_hidden: bool,
    /// The window is hidden in the tray ("Play in the background").
    pub hidden_to_tray: bool,
    /// When the window last lost the focus (see `in_front`).
    deactivated_at: Option<Instant>,
    _subs: Vec<Subscription>,
}

impl Focusable for PlayerView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Everything that can start before the window exists. `main` creates this
/// before GPUI sets up the GPU (which takes 100–200 ms on some drivers), so
/// the first file is already opening, decoding and finding its audio device
/// by the time the window appears. A MavPlayer waiting in the tray makes a
/// new one each time it opens its window again (see `shell`).
pub struct Boot {
    pub settings: Settings,
    player: Player,
    wake_pending: Arc<AtomicBool>,
    wake_rx: futures::channel::mpsc::UnboundedReceiver<()>,
    /// The desktop icon theme has been resolved (first window only).
    icons_rx: Option<futures::channel::mpsc::UnboundedReceiver<()>>,
    /// This process is the one later launches hand media to.
    primary: bool,
    resume: ResumeStore,
    sources: Vec<MediaSource>,
    playlist_library: PlaylistLibrary,
    start_index: Option<usize>,
    restored_position: Option<Option<f64>>,
    /// The selected startup item is already loading.
    started: bool,
}

impl Boot {
    pub fn start(
        settings: Settings,
        mut sources: Vec<MediaSource>,
        primary: bool,
        collection: crate::playlist::session::CollectionRequest,
    ) -> Self {
        icons::set_use_system_theme(settings.icon_theme == crate::settings::IconTheme::System);
        // Icons from the desktop theme are resolved off the UI thread, once per process.
        static ICONS: std::sync::Once = std::sync::Once::new();
        let mut icons_rx = None;
        ICONS.call_once(|| {
            let (itx, irx) = futures::channel::mpsc::unbounded::<()>();
            icons::init_system_icons(move || {
                let _ = itx.unbounded_send(());
            });
            icons_rx = Some(irx);
        });

        let wake_pending = Arc::new(AtomicBool::new(false));
        let (tx, wake_rx) = futures::channel::mpsc::unbounded::<()>();
        let wp = wake_pending.clone();
        // Wake-ups sent before the view exists queue up in the channel.
        let mut player = Player::new(settings.engine_config(), move || {
            if !wp.swap(true, Ordering::AcqRel) {
                let _ = tx.unbounded_send(());
            }
        });
        player.set_volume(settings.volume);
        player.set_muted(settings.muted);
        player.set_audio_fx(settings.audio_fx.clone());
        let resume = ResumeStore::load();
        let mut playlist_library = PlaylistLibrary::load(collection);
        let (start_index, restored_position) = if sources.is_empty() {
            let snapshot = playlist_library.snapshot();
            sources = snapshot.sources.clone();
            (snapshot.current, Some(snapshot.position))
        } else {
            playlist_library.start_launch_playlist();
            (Some(0), None)
        };
        // A whole DVD (title 0) needs its titles probed first; that runs in the view.
        let dvd_menus = engine::dvd_menus_available();
        let open_saved = restored_position.is_none() || settings.startup_playlist_playback.paused().is_some();
        let started = match start_index.filter(|_| open_saved).and_then(|i| sources.get(i)) {
            Some(MediaSource::Dvd { title: 0, .. }) if !dvd_menus => false,
            Some(MediaSource::Cd { track: 0, .. }) | None => false,
            Some(src) => {
                let start_at = restored_position
                    .unwrap_or_else(|| if settings.resume_playback { resume.get(&src.key()) } else { None });
                // Paused until the window exists, so sound doesn't start
                // before there is anything to see.
                player.load(src.clone(), LoadOptions { start_at, start_paused: true, ..Default::default() });
                log::debug!("startup: first file loading at {:.0} ms", crate::ms_since_start());
                true
            }
        };
        Self {
            settings,
            player,
            wake_pending,
            wake_rx,
            icons_rx,
            primary,
            resume,
            sources,
            playlist_library,
            start_index,
            restored_position,
            started,
        }
    }
}

impl PlayerView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, boot: Boot) -> Self {
        let Boot {
            settings,
            player,
            wake_pending,
            wake_rx: mut rx,
            icons_rx,
            primary,
            resume,
            sources,
            playlist_library,
            start_index,
            restored_position,
            started,
        } = boot;
        log::debug!("startup: creating player view at {:.0} ms", crate::ms_since_start());
        // Engine → UI wake-ups. The engine sends one only after the previous
        // one was handled (`wake_pending`), so a wake-up that fails to reach
        // the view must be retried: dropping it would freeze the picture for
        // good while audio plays on.
        cx.spawn_in(window, async move |this, cx| {
            while rx.next().await.is_some() {
                loop {
                    if this.update_in(cx, |v, window, cx| v.on_engine_wake(window, cx)).is_ok() {
                        break;
                    }
                    if this.upgrade().is_none() {
                        return;
                    }
                    log::debug!("engine wake-up could not reach the window; retrying");
                    cx.background_executor().timer(Duration::from_millis(16)).await;
                }
            }
        })
        .detach();
        // Media keys and the desktop's player controls.
        let (mtx, mut media_rx) = futures::channel::mpsc::unbounded();
        let media_keys = super::media_keys::MediaKeys::new(window, primary, move |ev| {
            let _ = mtx.unbounded_send(ev);
        });
        cx.spawn_in(window, async move |this, cx| {
            while let Some(ev) = media_rx.next().await {
                if this.update_in(cx, |v, window, cx| v.on_media_event(ev, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // Cache previews wake the UI as soon as data is available.
        let (preview_tx, mut preview_rx) = futures::channel::mpsc::unbounded();
        cx.spawn_in(window, async move |this, cx| {
            while preview_rx.next().await.is_some() {
                while preview_rx.try_recv().is_ok() {}
                if this
                    .update_in(cx, |v, window, cx| {
                        v.refresh_playlist_hover(cx);
                        let visible = v.playlist_shown()
                            && (v.settings.playlist_thumbnails.inline()
                                || v.menu.as_ref().is_some_and(|m| m.playlist_item.is_some()));
                        let mut changed = v.playlist_previews.update_inline(visible);
                        changed |= v.update_playlist_bitrate(window, cx);
                        v.flush_import_pack_targets();
                        changed |= v.cache_badges.update(
                            v.playlist_shown(),
                            v.playlist_library.active_playlist_id(),
                            v.playlist_previews.pack.clone(),
                        );
                        if changed {
                            cx.notify();
                        }
                    })
                    .is_err()
                    && this.upgrade().is_none()
                {
                    break;
                }
            }
        })
        .detach();
        // Smooth playback position even when no mouse events arrive. Keep the
        // expensive housekeeping tick separate, and avoid redraws when hidden.
        // While nothing plays, check four times a second rather than 30: the
        // 200 ms tick redraws for anything else, and an idle player shouldn't
        // wake the CPU for nothing.
        cx.spawn_in(window, async move |this, cx| {
            let mut wait = Duration::from_millis(33);
            loop {
                cx.background_executor().timer(wait).await;
                match this.update_in(cx, |v, window, cx| {
                    let playing = !v.player.paused() && v.player.with_state(|s| s.status == Status::Playing);
                    if playing && (!window.is_fullscreen() || v.controls_visible()) {
                        cx.notify();
                    }
                    playing
                }) {
                    Ok(playing) => wait = Duration::from_millis(if playing { 33 } else { 250 }),
                    Err(_) if this.upgrade().is_none() => break,
                    Err(_) => {}
                }
            }
        })
        .detach();
        // Periodic UI refresh (time display, auto-hide, A-B loop, OSD expiry).
        // Like the wake-ups, it only stops once the view is gone.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                if this.update_in(cx, |v, window, cx| v.tick(window, cx)).is_err() && this.upgrade().is_none() {
                    break;
                }
            }
        })
        .detach();

        let mut subs = vec![];
        // The Keyboard Shortcuts page records the next keystroke before any binding
        // can act on it.
        let me = cx.entity().downgrade();
        let wid = window.window_handle().window_id();
        subs.push(cx.intercept_keystrokes(move |ev, window, cx| {
            if window.window_handle().window_id() != wid || super::keymap::is_modifier_only(&ev.keystroke) {
                return;
            }
            let Some(me) = me.upgrade() else { return };
            if me.read(cx).dialog == Some(Dialog::BackgroundTasks) && me.read(cx).background_cancel_confirmation {
                // Keep shortcuts away from the underlying panel and playback.
                // Escape and Enter both choose the safe default (Keep tasks).
                cx.stop_propagation();
                if matches!(ev.keystroke.key.as_str(), "escape" | "enter") {
                    me.update(cx, |v, cx| v.close_dialog(window, cx));
                }
                return;
            }
            if ev.keystroke.key == "a"
                && ev.keystroke.modifiers.control
                && !ev.keystroke.modifiers.alt
                && !ev.keystroke.modifiers.shift
                && !ev.keystroke.modifiers.platform
                && me.read(cx).dialog == Some(Dialog::RecycleBin)
                && me.read(cx).menu.is_none()
                && !me.read(cx).inputs.values().any(|input| input.focus_handle(cx).is_focused(window))
            {
                cx.stop_propagation();
                me.update(cx, |v, cx| v.trash_select_all_visible(cx));
                return;
            }
            if ev.keystroke.key == "escape"
                && cx.has_active_drag()
                && (me.read(cx).playlist_dragging
                    || me.read(cx).collection_panel.dragging
                    || me.read(cx).collection_keyboard_focused(window, cx))
            {
                cx.stop_active_drag(window);
                cx.stop_propagation();
                me.update(cx, |v, cx| {
                    v.playlist_dragging = false;
                    v.pl_drop = None;
                    v.collection_panel.clear_order_drag();
                    cx.notify();
                });
                return;
            }
            if me.read(cx).capturing_key.is_none()
                && me.read(cx).browse_keyboard_focused(window, cx)
                && !ev.keystroke.modifiers.alt
                && !ev.keystroke.modifiers.control
                && !ev.keystroke.modifiers.platform
            {
                let key = ev.keystroke.key.clone();
                if matches!(
                    key.as_str(),
                    "up" | "down" | "pageup" | "pagedown" | "home" | "end" | "enter" | "escape" | "tab"
                ) {
                    cx.stop_propagation();
                    me.update(cx, |v, cx| v.browse_key(&key, window, cx));
                    return;
                }
            }
            if me.read(cx).capturing_key.is_none()
                && me.read(cx).collection_keyboard_focused(window, cx)
                && !ev.keystroke.modifiers.alt
                && !ev.keystroke.modifiers.control
                && !ev.keystroke.modifiers.platform
            {
                let key = ev.keystroke.key.clone();
                if matches!(
                    key.as_str(),
                    "up" | "down" | "pageup" | "pagedown" | "home" | "end" | "enter" | "escape" | "tab"
                ) {
                    cx.stop_propagation();
                    me.update(cx, |v, cx| v.collection_key(&key, window, cx));
                    return;
                }
            }
            if me.read(cx).capturing_key.is_none() {
                return;
            }
            cx.stop_propagation();
            let ks = ev.keystroke.clone();
            me.update(cx, |v, cx| v.capture_keystroke(&ks, cx));
        }));
        subs.push(cx.observe_window_activation(window, |v, window, _| {
            if !window.is_window_active() {
                v.deactivated_at = Some(Instant::now());
            }
        }));
        subs.push(cx.observe_window_appearance(window, |v, window, cx| {
            v.theme = Theme::resolve(v.settings.theme, window);
            cx.notify();
        }));
        subs.push(cx.on_app_quit(|v, _| {
            v.close_state();
            async {}
        }));
        // Closing from the window frame (the compositor's close button,
        // Alt+F4) drops this view before the app quits: save first. With
        // "Play in the background", a window with a file open hides instead.
        let me = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            me.update(cx, |v, cx| {
                if v.hide_on_close(cx) {
                    v.hide_to_tray(window, cx);
                    return false;
                }
                v.close_state();
                true
            })
            .unwrap_or(true)
        });

        // Repaint once the desktop icon theme has been resolved.
        if let Some(mut irx) = icons_rx {
            cx.spawn_in(window, async move |this, cx| {
                if irx.next().await.is_some() {
                    let _ = this.update(cx, |_, cx| cx.notify());
                }
            })
            .detach();
        }

        let theme = Theme::resolve(settings.theme, window);
        let focus = cx.focus_handle();
        let playlist_focus = cx.focus_handle();
        let collection_focus = cx.focus_handle();
        let browse_focus = cx.focus_handle();
        subs.push(cx.on_focus(&browse_focus, window, |_, _, cx| cx.notify()));
        subs.push(cx.on_blur(&browse_focus, window, |_, _, cx| cx.notify()));
        subs.push(cx.on_focus(&collection_focus, window, |_, _, cx| cx.notify()));
        subs.push(cx.on_blur(&collection_focus, window, |_, _, cx| cx.notify()));
        subs.push(cx.on_focus(&playlist_focus, window, |_, _, cx| cx.notify()));
        subs.push(cx.on_blur(&playlist_focus, window, |_, _, cx| cx.notify()));
        window.focus(&focus);
        let video_bounds = Rc::new(Cell::new(Bounds::default()));
        let picture = cx.new(|_| super::picture::Picture {
            frame: None,
            size: (0, 0),
            pad: 0,
            aspect: Aspect::Auto,
            zoom: 1.0,
            area: video_bounds.clone(),
        });
        let mut v = Self {
            playlist: Playlist::new(settings.repeat, settings.shuffle),
            parked_playlist_history: VecDeque::new(),
            closed_collection_history: VecDeque::new(),
            last_history_edit: 0,
            playlist_library,
            playlist_save_at: Instant::now(),
            inbox_poll_at: Instant::now(),
            generation_poll_at: Instant::now(),
            generation_poll_pending: false,
            generation_seen: None,
            generation_timeline_pending: false,
            last_transfer_notice: None,
            show_playlist: settings.show_playlist,
            playlist_autohide_open: false,
            fs_playlist: settings.fullscreen_playlist_initially_visible(),
            in_fullscreen: window.is_fullscreen(),
            player,
            resume,
            theme,
            focus,
            playlist_focus,
            collection_panel: super::collection_panel::CollectionPanel::new(collection_focus, browse_focus),
            wake_pending,
            frame: None,
            frame_session: 0,
            frame_size: (0, 0),
            retired: VecDeque::new(),
            sub_images: HashMap::new(),
            outlined_sub_images: HashMap::new(),
            subs: Vec::new(),
            video_bounds,
            control_bounds: Rc::new(Cell::new(Bounds::default())),
            seek_preview_bounds: Default::default(),
            playlist_bounds: Rc::new(Cell::new(Bounds::default())),
            playlist_row_bounds: Default::default(),
            playlist_scrub_bounds: Default::default(),
            playlist_bitrate: super::playlist_bitrate::PlaylistBitrate::new(preview_tx.clone()),
            last_subtitle_geometry: None,
            menubar_bounds: Default::default(),
            picture,
            chrome: None,
            subs_signature: 0,
            click_pause: None,
            click_origin: 0,
            window_move_origin: None,
            window_move_started: false,
            saved_volume: (settings.volume, settings.muted),
            volume_change: None,
            last_activity: Instant::now(),
            pointer_over_controls: false,
            osd: None,
            menu: None,
            media_keys,
            web_remote: super::web_remote::WebRemote::new(primary),
            dialog: None,
            bitrate_panel: None,
            visualization_target: None,
            visualization_selection: Default::default(),
            transaction_rows: Vec::new(),
            transaction_refresh_at: Instant::now(),
            trash_selection: HashMap::new(),
            trash_previews: super::trash_previews::TrashPreviews::default(),
            trash_records: Vec::new(),
            trash_destination: None,
            trash_requests: Vec::new(),
            trash_request_error: None,
            trash_message: None,
            trash_purge_confirmation: None,
            modal_offset: (0.0, 0.0),
            modal_drag_origin: None,
            modal_bounds: Rc::new(Cell::new(Bounds::default())),
            drag: None,
            timeline_edge_drag: false,
            seek_hover: None,
            thumbnails: Default::default(),
            playlist_previews: super::playlist_thumbnails::PlaylistPreviews::with_wake(preview_tx.clone()),
            import_pack_targets: Vec::new(),
            generation_request_epoch: 0,
            source_barcode_import: SourceBarcodeImportQueue::default(),
            bitrate_generation: Default::default(),
            background_tasks: TaskRegistry::default(),
            generation_checkpoint_owner: None,
            generation_checkpoint_at: Instant::now(),
            background_cancel_confirmation: false,
            background_kind_filter: None,
            background_state_filter: None,
            cache_badges: super::cache_badges::CacheBadges::with_wake(preview_tx),
            playlist_artwork_preview: Default::default(),
            playlist_artwork_request: 0,
            scrub: None,
            playlist_selection: Default::default(),
            playlist_hovered: None,
            playlist_filter_open: false,
            playlist_filter_cache: Default::default(),
            ab_loop: (None, None),
            loop_file: false,
            armed: None,
            aspect: Aspect::Auto,
            zoom: 1.0,
            video_adjust: VideoAdjust::default(),
            sub_delay: 0.0,
            capturing_key: None,
            shortcut_note: None,
            modal_scroll: gpui::ScrollHandle::new(),
            options_scroll: gpui::ScrollHandle::new(),
            dvd_titles: None,
            disc_scan: None,
            reading_disc: false,
            fitted_for: None,
            pending_fit: None,
            load_counter: 0,
            last_status: Status::Idle,
            display_idle: Default::default(),
            was_fullscreen: false,
            inputs: HashMap::new(),
            audio_devices: Vec::new(),
            dropping: false,
            pl_drop: None,
            playlist_pan: None,
            playlist_pan_suppress_click: false,
            playlist_pan_collection: false,
            collection_pan_inertial: false,
            playlist_inertia: 0,
            playlist_dragging: false,
            pl_scroll: gpui::UniformListScrollHandle::new(),
            editing_volume: false,
            volume_blur: None,
            ui_stats: (0, 0, Instant::now()),
            rendered: false,
            surface_translucent: false,
            frame_pad: 0,
            frame_painted: false,
            last_render: Instant::now(),
            video_hidden: false,
            hidden_to_tray: false,
            deactivated_at: None,
            settings,
            _subs: subs,
        };
        v.refresh_collection_thumbnail_quality();
        v.recover_generation_checkpoint_on_startup();
        window.set_window_title(APP_DISPLAY_NAME);
        if !sources.is_empty() {
            let range = v.playlist.add(sources);
            if restored_position.is_some() {
                for (item, id) in v.playlist.items.iter_mut().zip(&v.playlist_library.snapshot().ids) {
                    item.persistent_id = *id;
                }
                for (i, item) in v.playlist.items.iter_mut().enumerate() {
                    item.thumbnail_selection = v.playlist_library.snapshot().thumbnail_selections.get(&i).copied();
                }
                for (&i, title) in &v.playlist_library.snapshot().custom_titles {
                    if let Some(item) = v.playlist.items.get_mut(i) {
                        item.custom_title = Some(title.clone());
                    }
                }
            }
            if restored_position.is_some() {
                v.probe_playlist(cx);
            } else {
                v.probe_playlist_import(range, cx);
            }
            if let Some(index) = start_index.filter(|&i| i < v.playlist.items.len()) {
                let paused = if restored_position.is_some() {
                    v.settings.startup_playlist_playback.paused()
                } else {
                    Some(v.settings.start_paused)
                };
                if let Some(paused) = paused {
                    v.start_item_at(index, !started, paused, restored_position, window, cx);
                    if started && !paused {
                        v.player.set_paused(false);
                    }
                } else {
                    // Retain the saved item and position even without a decoder session.
                    v.playlist.current = Some(index);
                }
            }
        }
        if v.settings.start_fullscreen && !window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        #[cfg(target_os = "linux")]
        if crate::integration::is_appimage()
            && !crate::integration::is_integrated()
            && !crate::integration::prompt_marker().exists()
        {
            v.dialog = Some(Dialog::Integrate);
        }
        v.autostart_web_remote(window, cx);
        v
    }

    // ───────────────────────── engine plumbing ─────────────────────────

    fn on_engine_wake(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.wake_pending.store(false, Ordering::Release);
        // A new frame redraws the picture; the rest of the window (the
        // chrome, see `picture`) only when what it shows changed.
        let mut chrome = false;
        if let Some(f) = self.player.take_frame() {
            // The placeholder screen goes, or subtitles move with the size.
            chrome |= self.frame.is_none() || (f.width, f.height) != self.frame_size;
            if self.frame.is_none()
                && let Some(t0) = crate::launch_instant()
            {
                log::info!(
                    "first video frame {}x{} at {:.0} ms after launch",
                    f.width,
                    f.height,
                    t0.elapsed().as_secs_f64() * 1000.0
                );
            }
            self.frame_size = (f.width, f.height);
            self.ui_stats.0 += 1;
            self.frame_pad = f.pad;
            if let Some(buf) = image::RgbaImage::from_raw(f.width + 2 * f.pad, f.height + 2 * f.pad, f.bgra) {
                self.frame_session = f.session_id;
                let img = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(buf)]));
                // A frame that was never drawn has no texture: just drop it.
                // (Retiring those would pile up while the window isn't drawn.)
                let old = self.frame.replace(img);
                self.retire_frame(old);
            }
            self.picture.update(cx, |_, cx| cx.notify());
            let subs = self.subtitle_signature();
            if subs != self.subs_signature {
                self.subs_signature = subs;
                chrome = true;
            }
            // Pictures arrive but nothing is drawn: the compositor isn't
            // showing the window. Stop converting frames for it until it is.
            if !self.video_hidden && self.last_render.elapsed() > Duration::from_millis(500) {
                self.video_hidden = true;
                self.player.set_video_hidden(true);
                log::debug!("ui: window not being drawn; pausing picture conversion");
            }
        }
        let events = self.player.drain_events();
        chrome |= !events.is_empty();
        for ev in events {
            match ev {
                PlayerEvent::Loaded => self.on_loaded(window, cx),
                PlayerEvent::EndOfFile => self.on_end_of_file(window, cx),
                PlayerEvent::Advanced(src) => self.on_advanced(src, window, cx),
                PlayerEvent::Error(e) => {
                    if let Some(i) = self.playlist.current
                        && let Some(it) = self.playlist.items.get_mut(i)
                    {
                        it.failed = true;
                    }
                    self.osd(format!("⚠ {e}"), cx);
                    log::error!("{e}");
                    // Skip unplayable items, but don't loop forever over a broken list.
                    let all_failed = self.playlist.items.iter().all(|i| i.failed);
                    if !all_failed
                        && let Some(n) = self.playlist.next_index(true)
                        && Some(n) != self.playlist.current
                    {
                        self.continue_to(n, window, cx);
                    }
                }
                PlayerEvent::Warning(w) => self.osd(w, cx),
                PlayerEvent::TracksChanged => self.ensure_subtitle(),
                PlayerEvent::SubtitlesChanged => {}
                PlayerEvent::ScreenshotSaved(p) => self.osd(format!("Screenshot saved: {}", p.display()), cx),
            }
        }
        if chrome {
            self.update_thumbnails(self.in_fullscreen);
            cx.notify();
        }
    }

    fn on_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let st = self.player.state();
        let Some(media) = st.media.clone() else { return };
        if let Some(MediaSource::File(path)) = &st.source {
            self.playlist_previews.invalidate(path);
        }
        let title = self
            .playlist
            .current
            .and_then(|i| self.playlist.items.get(i))
            .and_then(|item| item.custom_title.clone())
            .or_else(|| media.title.clone().filter(|t| !t.trim().is_empty()))
            .unwrap_or_else(|| media.source_name.clone());
        window.set_window_title(&super::media_window_title(title));
        if let Some(i) = self.playlist.current
            && let Some(it) = self.playlist.items.get_mut(i)
        {
            it.duration = Some(media.duration).filter(|d| *d > 0.0);
            it.has_subtitles |= media.tracks.iter().any(|t| t.kind == TrackKind::Subtitle);
            it.audio_stream = match st.selected.audio {
                Some(TrackId::Stream(i)) if media.seekable => Some(i),
                _ => None,
            };
            it.video_stream = match st.selected.video {
                Some(TrackId::Stream(i))
                    if media.seekable && media.tracks.iter().any(|t| t.id == TrackId::Stream(i) && !t.is_cover_art) =>
                {
                    Some(i)
                }
                _ => None,
            };
            if matches!(it.source, MediaSource::File(_)) || it.title.is_none() {
                it.title = media.title.clone();
                it.artist = media.artist.clone();
            }
            it.failed = false;
        }
        if let Some(src) = &st.source
            && let Some(pos) = self.resume.get(&src.key()).filter(|_| self.settings.resume_playback)
        {
            self.osd(format!("Resumed at {}", super::widgets::format_time(pos)), cx);
        }
        self.ensure_subtitle();
        self.fit_window_if_needed(window, cx);
    }

    fn on_end_of_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(src) = self.player.with_state(|s| s.source.clone()) {
            self.resume.forget(&src.key());
        }
        if self.loop_file {
            self.player.seek(0.0, false, true);
            self.player.set_paused(false);
            return;
        }
        if !self.settings.auto_play_next && self.playlist.repeat != RepeatMode::One {
            return;
        }
        if let Some(n) = self.playlist.next_index(false) {
            self.continue_to(n, window, cx);
        } else if self.is_fullscreen(window) {
            // Playlist finished: leave fullscreen like most players do.
            window.toggle_fullscreen();
        }
    }

    /// What should play when the current item ends, for gapless playback.
    fn desired_next(&self) -> Option<(usize, MediaSource)> {
        if !self.player.is_active() {
            return None;
        }
        let cur = self.playlist.current?;
        let n = if self.loop_file {
            cur
        } else if !self.settings.auto_play_next && self.playlist.repeat != RepeatMode::One {
            return None;
        } else {
            self.playlist.next_index(false)?
        };
        let item = self.playlist.items.get(n)?;
        // Discs pick their title interactively; broken items are skipped.
        if item.failed || matches!(item.source, MediaSource::Dvd { title: 0, .. }) {
            return None;
        }
        Some((n, item.source.clone()))
    }

    /// Tells the engine what follows the current item whenever that changes
    /// (playlist edits, repeat, shuffle, loop).
    fn update_next(&mut self) {
        let want = self.desired_next();
        // Loads (including reloads) clear the engine's queue behind our back.
        if want == self.armed && self.player.queued_next() == want.as_ref().map(|(_, s)| s.clone()) {
            return;
        }
        let next = want.as_ref().map(|(n, src)| {
            let start_at = (Some(*n) != self.playlist.current && self.settings.resume_playback)
                .then(|| self.resume.get(&src.key()))
                .flatten();
            (src.clone(), LoadOptions { start_at, ..Default::default() })
        });
        self.player.set_next(next);
        self.armed = want;
    }

    /// The queued item took over from the one that just finished.
    fn on_advanced(&mut self, src: MediaSource, window: &mut Window, cx: &mut Context<Self>) {
        self.thumbnails.waveform.reset();
        let prev = self.playlist.current;
        if let Some(it) = prev.and_then(|i| self.playlist.items.get(i)) {
            self.resume.forget(&it.source.key());
        }
        let idx = match self.armed.take() {
            Some((i, s)) if s == src && self.playlist.items.get(i).is_some_and(|it| it.source == src) => Some(i),
            _ => self.playlist.items.iter().position(|it| it.source == src),
        };
        self.playlist.current = idx;
        if let Some(i) = idx
            && let Some(it) = self.playlist.items.get_mut(i)
        {
            let st = self.player.state();
            if let Some(media) = st.media.as_ref() {
                if matches!(it.source, MediaSource::File(_)) {
                    it.title = media.title.clone();
                    it.artist = media.artist.clone();
                }
                it.duration = Some(media.duration).filter(|d| *d > 0.0);
                it.has_subtitles |= media.tracks.iter().any(|t| t.kind == TrackKind::Subtitle);
                it.audio_stream = match st.selected.audio {
                    Some(TrackId::Stream(i)) if media.seekable => Some(i),
                    _ => None,
                };
                it.video_stream = match st.selected.video {
                    Some(TrackId::Stream(i))
                        if media.seekable
                            && media.tracks.iter().any(|t| t.id == TrackId::Stream(i) && !t.is_cover_art) =>
                    {
                        Some(i)
                    }
                    _ => None,
                };
            }
        }
        if let MediaSource::File(path) = &src {
            self.playlist_previews.invalidate(path);
        }
        if idx != prev {
            if let Some(i) = idx {
                self.playlist_selection.select_if_empty(&self.playlist.items, i);
            }
            self.ab_loop = (None, None);
            self.sub_delay = 0.0;
            self.load_counter += 1;
            self.settings.add_recent(&src);
            if let Some(it) = idx.and_then(|i| self.playlist.items.get(i)) {
                window.set_window_title(&super::media_window_title(it.display_title()));
            }
        }
        // Keep the last picture for a seamless cut, unless nothing will replace it.
        if self.player.with_state(|s| s.video.is_none()) {
            let old = self.frame.take();
            self.retire_frame(old);
        }
        self.subs.clear();
        self.update_next();
        cx.notify();
    }

    pub(super) fn refresh_playlist_hover(&mut self, cx: &mut Context<Self>) {
        let visible = self.playlist_shown();
        let panel_item = self.menu.as_ref().and_then(|m| m.playlist_item);
        if self.playlist_previews.update_hover(&self.settings, visible, panel_item, &self.thumbnails) {
            cx.notify();
        }
    }

    fn poll_generation_epoch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.generation_poll_pending || self.generation_poll_at.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.generation_poll_at = Instant::now();
        self.generation_poll_pending = true;
        let directory = self.settings.thumbnail_cache_dir();
        let task = cx.background_executor().spawn({
            let directory = directory.clone();
            async move { engine::thumbnails::cache::generation_epoch(&directory) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |v, _, cx| {
                v.generation_poll_pending = false;
                if v.settings.thumbnail_cache_dir() != directory {
                    return;
                }
                let Ok(epoch) = result else {
                    return;
                };
                let next = (directory, epoch);
                let changed = match &v.generation_seen {
                    Some(previous) => previous != &next,
                    // A regeneration might have completed before the first poll.
                    None => epoch.is_some(),
                };
                v.generation_seen = Some(next);
                if changed {
                    v.playlist_previews.invalidate_read_cache();
                    v.cache_badges.invalidate_read_cache();
                    v.collection_panel.invalidate_media_previews();
                    v.trash_previews.clear();
                    v.generation_timeline_pending = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task_revision = self.background_tasks.revision();
        let task_count = self.background_tasks.unfinished_count();
        let task_active = self.background_tasks.has_active_work();
        self.update_playlist_autohide(window, cx);
        self.poll_generation_epoch(window, cx);
        self.start_source_barcode_import(cx);
        self.update_trash_previews(window, cx);
        // Do not cancel a running extraction just because another window changed
        // the cache. Refresh the current timeline once its workers are idle.
        let refresh_timeline = self.generation_timeline_pending
            && self.thumbnails.cache_read_idle()
            && !self.thumbnails.waveform.has_generation()
            && !self.playlist_previews.has_generation();
        if refresh_timeline {
            self.generation_timeline_pending = false;
            self.reset_thumbnails();
            self.thumbnails.waveform.reset();
        }
        let mut changed = self.update_thumbnails(window.is_fullscreen()) | refresh_timeline;
        self.resume_deferred_bitrate_panel(cx);
        changed |= self.update_playlist_bitrate(window, cx);
        let current = self.player.state();
        let watching_video = !self.video_hidden
            && !self.player.paused()
            && current.status == Status::Playing
            && current.video.is_some()
            && current.media.as_ref().is_some_and(|media| {
                media
                    .tracks_of(TrackKind::Video)
                    .any(|track| Some(track.id) == current.selected.video && !track.is_cover_art)
            });
        self.display_idle.update(watching_video, cx.background_executor());
        let playlist_shown = self.playlist_shown();
        changed |= self.cache_badges.update(
            playlist_shown,
            self.playlist_library.active_playlist_id(),
            self.playlist_previews.pack.clone(),
        );
        let panel_item = self.menu.as_ref().and_then(|m| m.playlist_item);
        // An occluding popup can prevent delivery of the row's mouse-exit event.
        if panel_item.is_some()
            && self
                .playlist_previews
                .hover
                .as_ref()
                .is_some_and(|h| !window.is_window_hovered() || !h.bounds.contains(&window.mouse_position()))
        {
            self.clear_playlist_panel_scrub(cx);
        }
        if let Some(item) = panel_item.and_then(|id| self.playlist.items.iter().find(|it| it.id == id))
            && let Some(key) = super::playlist_thumbnails::Key::new(item, &self.settings)
        {
            let duration = item.duration.unwrap_or_default();
            let target = key.representative_time(&self.settings, duration, item.thumbnail_selection);
            let default = duration * crate::engine::thumbnails::representative_fraction(&key.path);
            if self.thumbnails.for_playlist(&key.path, key.spec(), target).is_none()
                && self.playlist_previews.cached_representative(&key, target, default).is_none()
            {
                let _ = self.playlist_previews.inline_pair(&key, target, default);
            }
        }
        let (playlist_changed, retired) = self.playlist_previews.update(
            &self.settings,
            playlist_shown,
            panel_item,
            &self.thumbnails,
            &current,
            &mut self.background_tasks,
        );
        self.retired.extend(retired.into_iter().map(|id| (id, RETIRE_AFTER)));
        changed |= playlist_changed;
        if let Some(message) = self.playlist_previews.take_message() {
            self.osd(message, cx);
        }
        if self.playlist_previews.take_maintenance() {
            self.thumbnails.refresh_cache_stats();
            self.cache_badges.invalidate();
        }
        if let Some((key, duration)) = self.playlist_previews.take_completed() {
            for (index, it) in self.playlist.items.iter_mut().enumerate() {
                if matches!(&it.source, MediaSource::File(path) if path == &key.path) {
                    it.duration = Some(duration);
                    if self.playlist.current != Some(index)
                        || current.selected.video == Some(TrackId::Stream(key.stream))
                    {
                        it.video_stream = Some(key.stream);
                    }
                }
            }
            if matches!(&current.source, Some(MediaSource::File(path)) if path == &key.path)
                && current.selected.video == Some(TrackId::Stream(key.stream))
            {
                self.reset_thumbnails();
                self.update_thumbnails(window.is_fullscreen());
            }
            changed = true;
        }
        if let Some((key, duration, regenerated)) = self.playlist_previews.take_pack_refresh() {
            let rows = self
                .playlist
                .items
                .iter_mut()
                .filter_map(|it| {
                    if !matches!(&it.source, MediaSource::File(path) if path == &key.path) {
                        return None;
                    }
                    if it.duration.is_none() && duration.is_finite() && duration > 0.0 {
                        it.duration = Some(duration);
                    }
                    if it.video_stream.is_none() {
                        it.video_stream = Some(key.stream);
                    }
                    super::playlist_thumbnails::RepresentativeRow::new(it, &self.settings)
                })
                .collect();
            self.playlist_previews.refresh_pack_rows(&key.path, rows, regenerated);
            self.finish_import_pack_targets(&key, duration);
            if regenerated {
                self.collection_panel.refresh_media_previews(&key.path);
                self.cache_badges.invalidate_media(&key.path);
                changed = true;
            }
        }
        if !self.playlist_previews.has_generation() {
            self.import_pack_targets.retain(|target| target.ready_duration.is_some());
        }
        self.flush_import_pack_targets();
        // A regeneration can finish while the pointer is stationary over a playlist.
        changed |= self.validate_collection_scrub(window, cx);
        self.request_collection_scrub(window, cx);
        // `video_bounds` is updated during GPUI layout, after subtitle elements
        // have been built. A fullscreen/resize frame may therefore use the
        // *previous* video size. Request one more render when the measured
        // layout differs, including the final compositor-assigned size.
        let bounds = self.video_bounds.get();
        let geometry = (
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            window.scale_factor(),
        );
        if self.last_subtitle_geometry != Some(geometry) {
            self.last_subtitle_geometry = Some(geometry);
            changed = true;
        }
        self.save_volume_soon();
        if self.generation_checkpoint_at.elapsed() >= Duration::from_secs(2) {
            self.generation_checkpoint_at = Instant::now();
            self.save_generation_checkpoint();
        }
        if self.playlist_save_at.elapsed() >= Duration::from_secs(1) {
            self.playlist_save_at = Instant::now();
            if self.playlist_library.autosave() || self.playlist_library.is_temporary() {
                self.save_playlist_session(false, false);
            }
        }
        // Recycle Bin can receive confirmations without changing any live
        // playlist. Defer applying new destination writes and ordinary moves/
        // copies until it closes, so the user can review or reject requests.
        if self.dialog == Some(Dialog::RecycleBin)
            && self.menu.is_none()
            && self.pl_drop.is_none()
            && self.playlist_library.transfer_wakeup(self.inbox_poll_at.elapsed() >= Duration::from_secs(2))
        {
            self.inbox_poll_at = Instant::now();
            self.refresh_trash_after_transfer(cx);
        }
        // A filesystem notification schedules transfer work on this existing
        // tick. Keep selectors and drag operations stable until they close.
        if self.menu.is_none()
            && (self.dialog.is_none() || matches!(self.dialog, Some(Dialog::Transactions(_))))
            && self.pl_drop.is_none()
            && self.playlist_library.transfer_wakeup(self.inbox_poll_at.elapsed() >= Duration::from_secs(2))
        {
            self.inbox_poll_at = Instant::now();
            let mut active_added = Vec::new();
            let copied = self.playlist_library.poll_inbox(&mut active_added);
            if !active_added.is_empty() {
                self.append_inbox_items(active_added, cx);
                changed = true;
            }
            let mut restores = playlist::session::RestoreProgress::default();
            let restored = if copied.is_ok() {
                let live = self.playlist_snapshot();
                self.playlist_library.poll_queued_restores(&live, &mut restores)
            } else {
                Ok(())
            };
            self.transfer_restored_cache(std::mem::take(&mut restores.cache_transfers), cx);
            if !restores.history_changed_playlists.is_empty() {
                for id in std::mem::take(&mut restores.history_changed_playlists) {
                    self.invalidate_parked_playlist_history(id);
                }
                self.enforce_history_budget();
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                changed = true;
            }
            if restores.active_reconciled {
                let snapshot = self.playlist_library.snapshot().clone();
                self.reconcile_active_transfer_snapshot(&snapshot, false, cx);
                changed = true;
            } else if !restores.active_added.is_empty() {
                self.append_inbox_items(std::mem::take(&mut restores.active_added), cx);
                changed = true;
            }
            if let Err(err) = self.playlist_library.poll_restore_confirmations(&mut restores) {
                log::warn!("Collection restoration confirmation failed: {err}");
                restores.notice =
                    Some("Could not finish confirming a restoration. The request will be retried.".into());
            }
            let mut moves = playlist::session::MoveProgress::default();
            let active_before_move = self.playlist_library.active_playlist_id();
            let result = if copied.is_ok() && restored.is_ok() {
                let live = self.playlist_snapshot();
                self.playlist_library.poll_moves_with_playback(
                    &live,
                    self.player.state().status == Status::Idle,
                    &mut moves,
                )
            } else {
                Ok(())
            };
            if !moves.history_changed_playlists.is_empty() {
                for id in std::mem::take(&mut moves.history_changed_playlists) {
                    self.invalidate_parked_playlist_history(id);
                }
                self.enforce_history_budget();
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                changed = true;
            }
            if moves.finished > 0 {
                let removed: Vec<_> = self
                    .parked_playlist_history
                    .iter()
                    .filter(|(id, ..)| {
                        self.playlist_library.playlist_index(*id).is_none()
                            && !self.playlist_library.collection_history_can_restore(*id)
                    })
                    .map(|(id, ..)| *id)
                    .collect();
                for id in removed {
                    self.invalidate_parked_playlist_history(id);
                }
                self.enforce_history_budget();
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
            }
            if active_before_move != self.playlist_library.active_playlist_id() {
                let boundary = playlist::HistoryBoundary::lost_owner(
                    self.playlist.history_sequence(false),
                    self.playlist.history_sequence(true),
                );
                self.apply_history_boundary(boundary);
                if let Some(id) = active_before_move {
                    self.invalidate_parked_playlist_history(id);
                    if self.collection_panel.selected == Some(id) {
                        self.collection_panel.selected = self.playlist_library.active_playlist_id();
                    }
                }
                self.stop_after_playlist_save(window, cx);
                self.restore_playlist_workspace_with_policy(None, false, window, cx);
                changed = true;
            } else if moves.active_reconciled {
                let snapshot = self.playlist_library.snapshot().clone();
                self.reconcile_active_transfer_snapshot(&snapshot, false, cx);
                changed = true;
            } else if !moves.active_added.is_empty() {
                self.append_inbox_items(std::mem::take(&mut moves.active_added), cx);
                changed = true;
            }
            if active_before_move == self.playlist_library.active_playlist_id()
                && !moves.active_reconciled
                && !moves.active_removed.is_empty()
            {
                let removed: std::collections::HashSet<_> = moves.active_removed.iter().copied().collect();
                let ids: Vec<_> = self
                    .playlist
                    .items
                    .iter()
                    .filter(|item| removed.contains(&item.persistent_id))
                    .map(|item| item.id)
                    .collect();
                self.remove_playlist_items_from_view(&ids, false, window, cx);
                let snapshot = self.playlist_snapshot();
                self.playlist_library.capture(snapshot, false, false);
                changed = true;
            }
            let history_edit = self.playlist_library.last_history_edit();
            let live_before_replay = self.playlist_snapshot();
            let workspace_before_replay = self.playlist_library.snapshot().clone();
            let active_before_replay = self.playlist_library.active_playlist_id();
            let playback_idle = self.player.state().status == Status::Idle;
            let dispatch_retry =
                match self.playlist_library.poll_replays_with_playback(Some(&live_before_replay), playback_idle) {
                    Ok((retry, notice)) => {
                        if notice.is_some() && moves.notice.is_none() {
                            moves.notice = notice;
                        }
                        retry
                    }
                    Err(err) => {
                        log::warn!("Could not process remote copy history: {err}");
                        true
                    }
                };
            if active_before_replay != self.playlist_library.active_playlist_id() {
                // A whole-workspace removal is not an item update. Never save
                // the old runtime queue into the newly selected playlist.
                let boundary = playlist::HistoryBoundary::lost_owner(
                    self.playlist.history_sequence(false),
                    self.playlist.history_sequence(true),
                );
                self.apply_history_boundary(boundary);
                if let Some(id) = active_before_replay {
                    self.invalidate_parked_playlist_history(id);
                    if self.collection_panel.selected == Some(id) {
                        self.collection_panel.selected = self.playlist_library.active_playlist_id();
                    }
                }
                self.stop_after_playlist_save(window, cx);
                self.restore_playlist_workspace_with_policy(None, false, window, cx);
                changed = true;
            } else if !workspace_before_replay.same_contents(self.playlist_library.snapshot()) {
                let workspace_after_replay = self.playlist_library.snapshot().clone();
                self.reconcile_active_transfer_snapshot(&workspace_after_replay, false, cx);
                changed = true;
            }
            if self.playlist_library.last_history_edit() != history_edit {
                let removed: Vec<_> = self
                    .parked_playlist_history
                    .iter()
                    .filter(|(id, _, snapshot, _)| {
                        self.playlist_library
                            .playlist_browse_snapshot(*id)
                            .is_none_or(|current| !current.same_contents(snapshot))
                    })
                    .map(|(id, ..)| *id)
                    .collect();
                for id in removed {
                    self.invalidate_parked_playlist_history(id);
                }
                self.enforce_history_budget();
                self.refresh_trash_records(cx);
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                changed = true;
            }
            let replay_retry = match self.playlist_library.poll_remote_replay_transport() {
                Ok(retry) => retry,
                Err(err) => {
                    log::warn!("Could not reconcile remote history messages: {err}");
                    true
                }
            };
            // Confirm before resuming ordinary transfer work on the next tick.
            use playlist::session::RemoteHistoryCompletion;
            let pending_label = self.playlist_library.pending_remote_history_label();
            match self.playlist_library.poll_remote_history_completion() {
                Ok(Some(completion)) => {
                    self.enforce_history_budget();
                    self.refresh_trash_records(cx);
                    self.collection_panel.invalidate_media_previews();
                    self.playlist_previews.invalidate_read_cache();
                    let notice = match completion {
                        RemoteHistoryCompletion::Committed { redo } => {
                            history_confirmation(pending_label.as_deref().unwrap_or(""), redo)
                        }
                        RemoteHistoryCompletion::Rejected { redo, message } => {
                            format!(
                                "Could not {} - {message}",
                                pending_label.as_deref().unwrap_or(if redo { "Redo" } else { "Undo" })
                            )
                        }
                    };
                    self.osd(notice.clone(), cx);
                    self.last_transfer_notice = Some(notice.clone());
                    moves.notice = Some(notice);
                    changed = true;
                }
                Ok(None) => {}
                Err(err) => log::warn!("Could not confirm remote Undo or Redo: {err}"),
            }
            let retry = self.playlist_library.has_pending_copies().unwrap_or(true)
                || moves.retry
                || restores.retry
                || self.playlist_library.has_deferred_restore_undo()
                || replay_retry
                || dispatch_retry
                || self.playlist_library.has_pending_remote_history();
            self.playlist_library.retry_transfers(retry);
            let copied = match copied {
                Ok(count) => count,
                Err(err) => {
                    log::warn!("Collection copy import failed: {err}");
                    moves.notice = Some("Could not finish importing copies because the saved collection data could not be read, written or verified. Reopen this collection.".into());
                    0
                }
            };
            if let Err(err) = restored {
                log::warn!("Collection restoration failed: {err}");
                restores.notice = Some(
                    "Could not finish restoring deleted data. Reopen this collection to recover the restoration."
                        .into(),
                );
                changed = true;
            }
            if moves.notice.is_none() {
                moves.notice = restores.notice.take();
            }
            if let Err(err) = result {
                log::warn!("Collection move processing failed: {err}");
                moves.notice = Some("Could not finish a collection move because the saved data could not be read, written or verified. Reopen this collection before trying again.".into());
                changed = true;
            }
            if copied
                + restores.received
                + restores.finished
                + restores.cancelled
                + restores.rejected
                + moves.received
                + moves.finished
                > 0
            {
                changed = true;
                if moves.notice.is_none() {
                    let mut messages = Vec::new();
                    if copied > 0 {
                        messages.push(format!("Imported {copied} copy request{}", if copied == 1 { "" } else { "s" }));
                    }
                    if restores.received > 0 {
                        messages.push(format!(
                            "Restored {} deletion request{}",
                            restores.received,
                            if restores.received == 1 { "" } else { "s" }
                        ));
                    }
                    if restores.finished > 0 {
                        messages.push(format!(
                            "Completed {} restoration request{}",
                            restores.finished,
                            if restores.finished == 1 { "" } else { "s" }
                        ));
                    }
                    if restores.cancelled > 0 {
                        messages.push(format!(
                            "Cancelled {} restoration request{}; deleted data kept",
                            restores.cancelled,
                            if restores.cancelled == 1 { "" } else { "s" }
                        ));
                    }
                    if restores.rejected > 0 {
                        messages.push(format!(
                            "{} restoration request{} rejected; deleted data kept",
                            restores.rejected,
                            if restores.rejected == 1 { " was" } else { "s were" }
                        ));
                    }
                    if moves.received > 0 {
                        messages.push(format!(
                            "Received {0} move request{1}",
                            moves.received,
                            if moves.received == 1 { "" } else { "s" }
                        ));
                    }
                    if moves.finished > 0 {
                        messages.push(format!(
                            "Completed {0} move{1}",
                            moves.finished,
                            if moves.finished == 1 { "" } else { "s" }
                        ));
                    }
                    self.osd(messages.join(". "), cx);
                }
            }
            if let Some(notice) = moves.notice {
                if self.last_transfer_notice.as_ref() != Some(&notice) {
                    self.osd(notice.clone(), cx);
                    self.last_transfer_notice = Some(notice);
                }
            } else {
                self.last_transfer_notice = None;
            }
            let global_undo = self.global_history_sequence(false);
            let was_pending = self.playlist_library.has_deferred_restore_undo();
            match self.playlist_library.poll_deferred_restore_undo(global_undo) {
                Ok(true) => {
                    self.refresh_trash_records(cx);
                    self.enforce_history_budget();
                    self.osd("Undid Restore to Collection", cx);
                    changed = true;
                }
                Ok(false) => {
                    if was_pending && !self.playlist_library.has_deferred_restore_undo() {
                        self.refresh_trash_records(cx);
                        self.osd("Undo confirmation finished; review the current history", cx);
                        changed = true;
                    }
                }
                Err(err) => log::warn!("Could not confirm restoration Undo: {err}"),
            }
        }
        if matches!(self.dialog, Some(Dialog::Transactions(_)))
            && self.transaction_refresh_at.elapsed() >= Duration::from_secs(2)
        {
            self.refresh_transaction_rows();
            changed = true;
        }
        if self.scrub.is_none() {
            self.player.set_hushed(false);
        }
        if self.ui_stats.2.elapsed() >= Duration::from_secs(1) {
            if log::log_enabled!(log::Level::Debug) && self.player.is_active() {
                let vs = window.viewport_size();
                log::debug!(
                    "ui: {} frames received, {} renders; {}x{}{}{}",
                    self.ui_stats.0,
                    self.ui_stats.1,
                    f32::from(vs.width),
                    f32::from(vs.height),
                    if window.is_fullscreen() { ", fullscreen" } else { "" },
                    if self.wake_pending.load(Ordering::Acquire) { ", wake-up pending" } else { "" },
                );
            }
            self.ui_stats = (0, 0, Instant::now());
        }
        self.update_next();
        if let Some((want, tries)) = self.pending_fit {
            let got = window.viewport_size();
            let off = (f32::from(got.width) - f32::from(want.width)).abs()
                + (f32::from(got.height) - f32::from(want.height)).abs();
            if off < 4.0 || tries == 0 || window.is_fullscreen() || window.is_maximized() {
                self.pending_fit = None;
            } else {
                window.resize(want);
                self.pending_fit = Some((want, tries - 1));
            }
        }
        if let Some(mut mk) = self.media_keys.take() {
            mk.update(self);
            self.media_keys = Some(mk);
        }
        self.update_tray(cx);
        let status = self.player.with_state(|s| s.status.clone());
        if status != self.last_status {
            self.last_status = status.clone();
            changed = true;
        }
        if matches!(status, Status::Playing | Status::Loading) || self.player.with_state(|s| s.buffering) {
            changed = true;
        }
        if let (Some(a), Some(b)) = self.ab_loop
            && b > a
            && self.player.position() >= b
        {
            self.player.seek(a, false, true);
        }
        if let Some((_, t)) = &self.osd
            && t.elapsed() > Duration::from_millis(2200)
        {
            self.osd = None;
            changed = true;
        }
        // Auto-hide transitions.
        let idle = self.last_activity.elapsed().as_secs_f64();
        let hide_after = self.settings.controls_autohide_secs.max(0.5);
        if idle > hide_after && idle < hide_after + 0.5 {
            changed = true;
        }
        if self.was_fullscreen != window.is_fullscreen() {
            self.was_fullscreen = window.is_fullscreen();
            changed = true;
        }
        if changed
            || task_count != self.background_tasks.unfinished_count()
            || task_active != self.background_tasks.has_active_work()
            || (matches!(self.dialog, Some(Dialog::BackgroundTasks))
                && task_revision != self.background_tasks.revision())
        {
            cx.notify();
        }
    }

    pub(super) fn update_thumbnails(&mut self, fullscreen: bool) -> bool {
        let mut waveform_changed = false;
        if self.playlist_previews.has_generation() || self.thumbnails.waveform.has_generation() {
            let current = self.player.with_state(|st| match (&st.source, &st.status) {
                (Some(MediaSource::File(path)), Status::Loading | Status::Playing | Status::Paused | Status::Ended) => {
                    Some(path.clone())
                }
                _ => None,
            });
            // Do not hold the playback-state mutex while walking the playlist.
            let mut paths: std::collections::HashSet<&Path> = self
                .playlist
                .items
                .iter()
                .filter_map(|it| match &it.source {
                    MediaSource::File(path) => Some(path.as_path()),
                    _ => None,
                })
                .collect();
            // Explicit generation also targets inactive working playlists.
            for index in 0..self.playlist_library.slots.len() {
                if index == self.playlist_library.active {
                    continue;
                }
                if let Some(snapshot) = self
                    .playlist_library
                    .playlist_id_at(index)
                    .and_then(|id| self.playlist_library.playlist_browse_snapshot(id))
                {
                    paths.extend(snapshot.sources.iter().filter_map(|source| match source {
                        MediaSource::File(path) => Some(path.as_path()),
                        _ => None,
                    }));
                }
            }
            let keep = |path: &Path| current.as_deref() == Some(path) || paths.contains(path);
            waveform_changed =
                self.playlist_previews.retain_generation(keep) | self.thumbnails.waveform.retain_generation(keep);
        }
        waveform_changed |=
            self.thumbnails.waveform.update(&self.player, &self.settings, fullscreen, &mut self.background_tasks);
        while let Some((path, stream, generated)) = self.thumbnails.waveform.take_completed() {
            if let Some(stream) = stream {
                self.thumbnails.bitrate.cache_updated(&path, stream);
                self.playlist_bitrate.cache_updated(&path, stream);
            }
            if generated {
                self.cache_badges.invalidate_media(&path);
                self.collection_panel.refresh_media_previews(&path);
            }
            waveform_changed = true;
        }
        if self.thumbnails.waveform.take_maintenance() {
            self.thumbnails.refresh_cache_stats();
            self.cache_badges.invalidate();
        }
        let playlist_busy = self.settings.timeline_thumbnails
            && self.player.with_state(|st| {
                let Some(MediaSource::File(path)) = &st.source else {
                    return false;
                };
                let stream = match st.selected.video {
                    Some(TrackId::Stream(stream)) => Some(stream),
                    _ => None,
                };
                self.playlist_previews.generating_for(path, stream)
            });
        let (changed, retired) =
            self.thumbnails.update(&self.player, &self.settings, fullscreen, playlist_busy, &mut self.background_tasks);
        let waveform_paused = self.background_tasks.generation_pauses().is_paused(GenerationQueue::Waveforms);
        let timeline_bitrate =
            self.settings.timeline_visualization(fullscreen) == crate::settings::TimelineVisualization::Bitrate;
        let bitrate_updated = self.player.with_state(|st| {
            let requests =
                super::bitrate_timeline::TimelineBitrate::generation_requests(st, &self.settings, fullscreen);
            self.bitrate_generation.update(
                requests,
                &self.settings.thumbnail_cache_dir(),
                self.bitrate_panel.is_some(),
                |request| {
                    (!timeline_bitrate || self.thumbnails.bitrate.needs_generation(request))
                        && (waveform_paused
                            || !self.thumbnails.waveform.reserves_bitrate(request, st, &self.settings, fullscreen))
                },
                &mut self.background_tasks,
            )
        });
        if let Some(request) = bitrate_updated {
            self.thumbnails.bitrate.cache_updated(&request.path, request.stream);
            self.playlist_bitrate.cache_updated(&request.path, request.stream);
            self.thumbnails.refresh_cache_stats();
            waveform_changed = true;
        }
        self.retired.extend(retired.into_iter().map(|id| (id, RETIRE_AFTER)));
        if let Some((path, generated)) = self.thumbnails.take_completed_path() {
            if generated {
                self.playlist_previews.invalidate(&path);
                let rows = self
                    .playlist
                    .items
                    .iter()
                    .filter(|it| matches!(&it.source, MediaSource::File(p) if p == &path))
                    .filter_map(|it| super::playlist_thumbnails::RepresentativeRow::new(it, &self.settings))
                    .collect();
                self.playlist_previews.refresh_pack_rows(&path, rows, true);
                self.cache_badges.invalidate_media(&path);
                self.collection_panel.refresh_media_previews(&path);
            }
            let st = self.player.state();
            if let Some(index) = self.playlist.current
                && let Some(it) = self.playlist.items.get_mut(index)
                && matches!(&it.source, MediaSource::File(p) if p == &path)
                && let Some(TrackId::Stream(stream)) = st.selected.video
            {
                it.video_stream = Some(stream);
            }
        }
        changed || waveform_changed
    }

    pub(super) fn regenerate_playlist_thumbnails(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let stream = self.player.with_state(|st| {
            if matches!(&st.source, Some(MediaSource::File(p)) if p == &path)
                && let Some(TrackId::Stream(stream)) = st.selected.video
            {
                return Some(stream);
            }
            None
        });
        self.playlist_previews.regenerate(path, stream, self.settings.thumbnail_policy());
        self.resume_generation_queue_for_manual_request(GenerationQueue::Thumbnails, cx);
        cx.notify();
    }

    /// Queue missing or explicitly requested thumbnails for local playlist items.
    pub(super) fn generate_playlist_items(&mut self, ids: Option<&[u64]>, missing_only: bool, cx: &mut Context<Self>) {
        self.generate_playlist_thumbnail_jobs(ids, missing_only, false, cx);
    }

    pub(super) fn generate_playlist_representatives(&mut self, ids: Option<&[u64]>, cx: &mut Context<Self>) {
        self.generate_playlist_thumbnail_jobs(ids, true, true, cx);
    }

    fn generate_playlist_thumbnail_jobs(
        &mut self,
        ids: Option<&[u64]>,
        missing_only: bool,
        single: bool,
        cx: &mut Context<Self>,
    ) {
        let jobs: Vec<_> = self
            .playlist
            .items
            .iter()
            .filter(|it| ids.is_none_or(|ids| ids.contains(&it.id)))
            .filter_map(|it| {
                let MediaSource::File(path) = &it.source else {
                    return None;
                };
                if it.probed && it.duration.is_some() && it.video_stream.is_none() {
                    return None;
                }
                Some((path.clone(), it.video_stream))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        for (path, stream) in jobs {
            let selected_stream = self.player.with_state(|st| {
                if matches!(&st.source, Some(MediaSource::File(p)) if p == &path)
                    && let Some(TrackId::Stream(stream)) = st.selected.video
                {
                    return Some(stream);
                }
                stream
            });
            if single {
                self.playlist_previews.generate_representative(path, selected_stream, self.settings.thumbnail_policy());
            } else if missing_only {
                self.playlist_previews.generate_missing(path, selected_stream, self.settings.thumbnail_policy());
            } else {
                self.playlist_previews.regenerate(path, selected_stream, self.settings.thumbnail_policy());
            }
        }
        self.resume_generation_queue_for_manual_request(GenerationQueue::Thumbnails, cx);
        cx.notify();
    }

    /// Queue source-cache generation without activating the target workspace.
    pub(super) fn generate_inactive_playlist_assets(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        id: playlist::collections::PlaylistId,
        waveform: bool,
        single: bool,
        missing_only: bool,
        cx: &mut Context<Self>,
    ) {
        if self.playlist_library.collection_id() != collection {
            return;
        }
        if self.playlist_library.active_playlist_id() == Some(id) {
            if waveform {
                self.generate_playlist_waveforms(None, missing_only, cx);
            } else if single {
                self.generate_playlist_representatives(None, cx);
            } else {
                self.generate_playlist_items(None, missing_only, cx);
            }
            return;
        }
        let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(id) else {
            return;
        };
        let policy = snapshot.thumbnail_quality.resolve(self.settings.collection_thumbnail_policy());
        let cfg = self.engine_config();
        let jobs: Vec<_> = snapshot
            .sources
            .iter()
            .filter_map(|source| {
                let MediaSource::File(path) = source else { return None };
                let cached = engine::probe::cached_playlist(source, &cfg);
                let stream = cached.as_ref().and_then(|p| if waveform { p.audio_stream } else { p.video_stream });
                if cached.as_ref().is_some_and(|p| p.duration > 0.0) && stream.is_none() {
                    return None;
                }
                Some((path.clone(), stream))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        for (path, stream) in jobs {
            if waveform {
                self.thumbnails.waveform.enqueue(path, stream, &self.settings, !missing_only);
            } else if single {
                self.playlist_previews.generate_representative(path, stream, policy);
            } else if missing_only {
                self.playlist_previews.generate_missing(path, stream, policy);
            } else {
                self.playlist_previews.regenerate(path, stream, policy);
            }
        }
        self.resume_generation_queue_for_manual_request(
            if waveform { GenerationQueue::Waveforms } else { GenerationQueue::Thumbnails },
            cx,
        );
        cx.notify();
    }

    /// Explicit waveform jobs use a separate FIFO and never change playback.
    pub(super) fn generate_playlist_waveforms(
        &mut self,
        ids: Option<&[u64]>,
        missing_only: bool,
        cx: &mut Context<Self>,
    ) {
        let jobs: Vec<_> = self
            .playlist
            .items
            .iter()
            .filter(|it| ids.is_none_or(|ids| ids.contains(&it.id)))
            .filter_map(|it| {
                let MediaSource::File(path) = &it.source else {
                    return None;
                };
                if it.probed && it.duration.is_some() && it.audio_stream.is_none() {
                    return None;
                }
                Some((path.clone(), it.audio_stream))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        for (path, stream) in jobs {
            let stream = self.player.with_state(|st| {
                if matches!(&st.source, Some(MediaSource::File(p)) if p == &path)
                    && let Some(TrackId::Stream(i)) = st.selected.audio
                {
                    return Some(i);
                }
                stream
            });
            self.thumbnails.waveform.enqueue(path, stream, &self.settings, !missing_only);
        }
        self.resume_generation_queue_for_manual_request(GenerationQueue::Waveforms, cx);
        self.update_thumbnails(self.in_fullscreen);
        cx.notify();
    }

    pub(super) fn generate_playlist_visualizations(
        &mut self,
        ids: &[u64],
        selection: VisualizationSelection,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        self.generate_playlist_source_barcode_rules(Some(ids), selection.barcodes, force, cx);
        if selection.filmstrip {
            self.generate_playlist_items(Some(ids), !force, cx);
        }
        if selection.waveform {
            self.generate_playlist_waveforms(Some(ids), !force, cx);
        }
        if selection.needs_bitrate_scan() {
            let playing = self.playback_visualization_source();
            let jobs = self
                .playlist
                .items
                .iter()
                .filter(|item| ids.contains(&item.id))
                .filter_map(|item| {
                    let MediaSource::File(path) = &item.source else { return None };
                    let streams = playing
                        .as_ref()
                        .filter(|source| source.path == *path)
                        .map(|source| source.streams())
                        .or_else(|| item.probed.then_some([item.video_stream, item.audio_stream]));
                    Some((path.clone(), streams))
                })
                .collect();
            self.enqueue_manual_bitrate_jobs(jobs, selection, force, cx);
        }
    }

    pub(super) fn generate_inactive_visualizations(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        id: playlist::collections::PlaylistId,
        selection: VisualizationSelection,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if self.playlist_library.collection_id() != collection {
            return;
        }
        if self.playlist_library.active_playlist_id() == Some(id) {
            let ids: Vec<_> = self.playlist.items.iter().map(|item| item.id).collect();
            self.generate_playlist_visualizations(&ids, selection, force, cx);
            return;
        }
        if selection.needs_bitrate_scan()
            && let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(id)
        {
            let jobs = snapshot
                .sources
                .iter()
                .filter_map(|source| {
                    let MediaSource::File(path) = source else { return None };
                    Some((path.clone(), None))
                })
                .collect();
            self.enqueue_manual_bitrate_jobs(jobs, selection, force, cx);
        }
        if selection.barcodes.enabled_modes().next().is_some() {
            self.generate_inactive_source_barcode_rules(collection, id, selection.barcodes, force, cx);
        }
        if selection.filmstrip {
            self.generate_inactive_playlist_assets(collection, id, false, false, !force, cx);
        }
        if selection.waveform {
            self.generate_inactive_playlist_assets(collection, id, true, false, !force, cx);
        }
    }

    fn enqueue_manual_bitrate_jobs(
        &mut self,
        mut jobs: Vec<(PathBuf, Option<[Option<usize>; 2]>)>,
        selection: VisualizationSelection,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let mut seen = std::collections::HashSet::new();
        jobs.retain(|job| seen.insert(job.clone()));
        if jobs.is_empty() {
            return;
        }
        self.resume_generation_queue_for_manual_request(GenerationQueue::Bitrate, cx);
        let directory = self.settings.thumbnail_cache_dir();
        let epoch = self.generation_request_epoch;
        let cfg = self.engine_config();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |entity, cx| {
            for (path, streams) in jobs {
                let streams = match streams {
                    Some(streams) => streams,
                    None => {
                        let source = MediaSource::File(path.clone());
                        let cfg = cfg.clone();
                        let result = executor.spawn(async move { engine::probe::probe_playlist(&source, &cfg) }).await;
                        let Some(result) = result.filter(|result| result.source_validated) else { continue };
                        [result.video_stream, result.audio_stream]
                    }
                };
                if !entity
                    .update(cx, |this, cx| {
                        if this.settings.thumbnail_cache_dir() != directory || this.generation_request_epoch != epoch {
                            return false;
                        }
                        for stream in selection.bitrate_streams(streams) {
                            this.bitrate_generation.enqueue(
                                super::bitrate_generation::Request {
                                    path: path.clone(),
                                    stream,
                                    directory: directory.clone(),
                                },
                                force,
                                &mut this.background_tasks,
                            );
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false)
                {
                    return;
                }
            }
        })
        .detach();
    }

    /// The display indices are also used by keyboard navigation and selection.
    pub(super) fn visible_playlist_indices(&self, cx: &App) -> Vec<usize> {
        let query = if self.playlist_filter_open {
            self.inputs.get("playlist_filter").map(|input| input.read(cx).text()).unwrap_or_default()
        } else {
            String::new()
        };
        let mut cache = self.playlist_filter_cache.borrow_mut();
        if self.settings.playlist_item_sort == crate::settings::PlaylistItemSort::Manual {
            cache.visible_indices(&self.playlist.items, &query)
        } else {
            cache.sorted_visible_indices(
                &self.playlist.items,
                &query,
                self.settings.playlist_item_sort,
                self.settings.playlist_sort_descending,
            )
        }
    }

    pub(super) fn playlist_can_reorder(&self, cx: &App) -> bool {
        self.playlist_library.writable
            && !self.settings.playlist_order_locked
            && self.settings.playlist_item_sort == crate::settings::PlaylistItemSort::Manual
            && !(self.playlist_filter_open
                && self.inputs.get("playlist_filter").is_some_and(|input| !input.read(cx).text().trim().is_empty()))
    }

    pub(super) fn playlist_view_order_changed(&mut self, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        self.pl_drop = None;
        self.playlist_previews.hover = None;
        self.playlist_previews.pointer = None;
        self.cache_badges.audio_hover = None;
        self.playlist_row_bounds.borrow_mut().clear();
        self.playlist_scrub_bounds.borrow_mut().clear();
        let visible = self.visible_playlist_indices(cx);
        let lead = self.playlist_selection.lead();
        if let Some(row) = visible.iter().position(|&i| Some(self.playlist.items[i].id) == lead) {
            self.pl_scroll.scroll_to_item(row, gpui::ScrollStrategy::Top);
        } else {
            self.pl_scroll.0.borrow().base_handle.set_offset(gpui::point(px(0.), px(0.)));
        }
        self.settings.save();
        cx.notify();
    }

    pub(super) fn playlist_focus_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_browsed_playlist(window, cx) {
            return;
        }
        if self.collection_panel.open && self.collection_panel.replace_media && self.playlist_region_shown() {
            window.focus(&self.collection_panel.focus);
            cx.notify();
            return;
        }
        if !self.playlist_shown() {
            return;
        }
        window.focus(&self.playlist_focus);
        let visible = self.visible_playlist_indices(cx);
        if !visible.iter().any(|&i| self.playlist_selection.contains(self.playlist.items[i].id))
            && let Some(&i) = visible.first()
        {
            self.playlist_selection.single(self.playlist.items[i].id);
            self.pl_scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        }
    }

    fn playlist_focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.collection_panel.open
            && self.playlist_region_shown()
            && (self.collection_panel.replace_media
                || self.collection_panel.focus.is_focused(window)
                || self.browsed_playlist_id().is_some())
        {
            self.toggle_collection_filter(window, cx);
            return;
        }
        if self.playlist_filter_open && self.playlist_shown() {
            self.playlist_filter_open = false;
            window.focus(&self.playlist_focus);
            cx.notify();
            return;
        }
        if !self.playlist_enabled() {
            self.toggle_playlist(window, cx);
        }
        self.playlist_autohide_open = true;
        self.playlist_filter_open = true;
        let input = self.input("playlist_filter", "Filter playlist…", window, cx);
        window.focus(&input.focus_handle(cx));
        cx.notify();
    }

    fn playlist_page_step(&self) -> isize {
        let height = f32::from(self.pl_scroll.0.borrow().base_handle.bounds().size.height);
        (height / self.playlist_row_height()).floor().max(1.0) as isize
    }

    pub(super) fn playlist_pan_by(&self, delta: f32) -> bool {
        let handle = if self.playlist_pan_collection {
            self.collection_panel.scroll.0.borrow().base_handle.clone()
        } else {
            self.pl_scroll.0.borrow().base_handle.clone()
        };
        let old = handle.offset();
        let y = (old.y + px(delta)).clamp(-handle.max_offset().height, px(0.));
        handle.set_offset(gpui::point(old.x, y));
        y != old.y
    }

    pub(super) fn stop_playlist_pan(&mut self) {
        self.playlist_pan = None;
        self.playlist_pan_collection = false;
        self.collection_pan_inertial = false;
        self.playlist_inertia = self.playlist_inertia.wrapping_add(1);
    }

    pub(super) fn begin_playlist_pan(&mut self, button: MouseButton, position: Point<Pixels>) {
        self.stop_playlist_pan();
        self.playlist_pan_suppress_click = false;
        self.playlist_pan = Some((button, position, Instant::now(), 0.0, button == MouseButton::Middle));
    }

    pub(super) fn begin_collection_pan(&mut self, button: MouseButton, position: Point<Pixels>) {
        self.begin_playlist_pan(button, position);
        self.playlist_pan_collection = true;
        self.collection_panel.clear_scrub();
    }

    pub(super) fn update_playlist_pan(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) -> bool {
        let Some((button, last_pos, last, velocity, started)) = self.playlist_pan else { return false };
        if ev.pressed_button != Some(button) {
            self.stop_playlist_pan();
            return false;
        }
        let delta = f32::from(ev.position.y - last_pos.y);
        if !started && delta.abs() < 5.0 {
            return true;
        }
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f32().max(0.001);
        let speed = (delta / dt).clamp(-16000.0, 16000.0);
        let velocity = if !started || dt > 0.1 { speed } else { velocity * 0.35 + speed * 0.65 };
        self.playlist_pan = Some((button, ev.position, now, velocity, true));
        self.playlist_pan_suppress_click |= button == MouseButton::Left;
        self.playlist_pan_by(delta);
        if self.playlist_pan_collection {
            self.collection_panel.clear_scrub();
        }
        self.playlist_previews.hover = None;
        self.playlist_previews.pointer = None;
        cx.notify();
        true
    }

    pub(super) fn finish_playlist_pan(&mut self, button: MouseButton, window: &mut Window, cx: &mut Context<Self>) {
        if !self.playlist_pan.is_some_and(|(b, ..)| b == button) {
            return;
        }
        let Some((_, _, last, mut velocity, started)) = self.playlist_pan.take() else { return };
        if !started {
            return;
        }
        if last.elapsed() > Duration::from_millis(100) {
            return;
        }
        let generation = self.playlist_inertia;
        let collection = self.playlist_pan_collection;
        self.collection_pan_inertial = collection;
        cx.spawn_in(window, async move |this, cx| {
            let mut last = Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_millis(16)).await;
                let dt = last.elapsed().as_secs_f32().min(0.05);
                last = Instant::now();
                velocity *= (-3.0 * dt).exp();
                if velocity.abs() < 15.0 {
                    break;
                }
                match this.update_in(cx, |v, window, cx| {
                    let shown = if collection {
                        v.collection_panel.open && v.playlist_region_shown()
                    } else {
                        v.playlist_shown()
                    };
                    if v.playlist_inertia != generation
                        || !shown
                        || !window.is_window_active()
                        || v.menu.is_some()
                        || v.dialog.is_some()
                    {
                        return false;
                    }
                    let moved = v.playlist_pan_by(velocity * dt);
                    if moved {
                        cx.notify();
                    }
                    moved
                }) {
                    Ok(true) => {}
                    _ => break,
                }
            }
            if collection {
                let _ = this.update_in(cx, |v, _, cx| {
                    if v.playlist_inertia == generation {
                        v.collection_pan_inertial = false;
                        v.playlist_pan_collection = false;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn playlist_key_move(&mut self, delta: isize, extend: bool, cx: &mut Context<Self>) {
        self.stop_playlist_pan();
        let visible = self.visible_playlist_indices(cx);
        let count = visible.len();
        if count == 0 {
            return;
        }
        let lead = self.playlist_selection.lead();
        let pos = visible
            .iter()
            .position(|&i| Some(self.playlist.items[i].id) == lead)
            .or_else(|| visible.iter().position(|&i| self.playlist_selection.contains(self.playlist.items[i].id)));
        let target = match pos {
            Some(p) => p.saturating_add_signed(delta).min(count - 1),
            None if delta < 0 => count - 1,
            None => 0,
        };
        // Home/End use the same path even when nothing is selected.
        let target = if delta == isize::MIN {
            0
        } else if delta == isize::MAX {
            count - 1
        } else {
            target
        };
        self.playlist_selection.click_visible(&self.playlist.items, &visible, visible[target], false, extend);
        self.pl_scroll
            .scroll_to_item(target, if delta < 0 { gpui::ScrollStrategy::Top } else { gpui::ScrollStrategy::Bottom });
        self.playlist_previews.hover = None;
        self.refresh_playlist_hover(cx);
    }

    fn playlist_key_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visible = self.visible_playlist_indices(cx);
        let ids: Vec<_> = visible
            .iter()
            .map(|&i| self.playlist.items[i].id)
            .filter(|&id| self.playlist_selection.contains(id))
            .collect();
        if ids.is_empty() {
            return;
        }
        let first =
            visible.iter().position(|&i| self.playlist_selection.contains(self.playlist.items[i].id)).unwrap_or(0);
        self.remove_playlist_items(&ids, window, cx);
        let visible = self.visible_playlist_indices(cx);
        if let Some(&i) = visible.get(first.min(visible.len().saturating_sub(1))) {
            self.playlist_selection.single(self.playlist.items[i].id);
            self.pl_scroll.scroll_to_item(first.min(visible.len() - 1), gpui::ScrollStrategy::Bottom);
        }
    }

    pub(super) fn playlist_key_play(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visible = self.visible_playlist_indices(cx);
        let selected = |i: usize| self.playlist_selection.contains(self.playlist.items[i].id);
        let lead = self.playlist_selection.lead();
        let index = visible
            .iter()
            .copied()
            .find(|&i| selected(i) && Some(self.playlist.items[i].id) == lead)
            .or_else(|| visible.iter().copied().find(|&i| selected(i)));
        if let Some(i) = index {
            self.play_index(i, window, cx);
        }
    }

    pub(super) fn playlist_key_select_all(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_playlist_indices(cx);
        if let (Some(&first), Some(&last)) = (visible.first(), visible.last()) {
            self.playlist_selection.single(self.playlist.items[first].id);
            self.playlist_selection.click_visible(&self.playlist.items, &visible, last, false, true);
        }
    }

    pub(super) fn remove_playlist_items(&mut self, ids: &[u64], window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let persistent: Vec<_> =
            self.playlist.items.iter().filter(|item| ids.contains(&item.id)).map(|item| item.persistent_id).collect();
        let snapshot = self.playlist_snapshot();
        match self.playlist_library.trash_delete_items_tracked(snapshot, &persistent) {
            Ok(deletion) => {
                let record = deletion.is_some() || self.playlist_library.can_undo_draft_deletion();
                self.remove_playlist_items_from_view_impl(ids, deletion.is_some(), record, window, cx);
                if deletion.is_some() && !persistent.is_empty() {
                    self.playlist.set_latest_history_deletion(deletion);
                }
                self.enforce_history_budget();
            }
            Err(err) => self.osd(format!("Could not delete items from ‘{}’ - {err}", self.playlist_library.name()), cx),
        }
    }

    // Transfer completion bypasses the user deletion entry point. This keeps
    // transactional moves separate from future persistent Trash operations.
    fn remove_playlist_items_from_view(
        &mut self,
        ids: &[u64],
        already_saved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remove_playlist_items_from_view_impl(ids, already_saved, false, window, cx);
    }

    fn remove_playlist_items_from_view_impl(
        &mut self,
        ids: &[u64],
        already_saved: bool,
        record: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids: std::collections::HashSet<u64> = ids.iter().copied().collect();
        if self.playlist.current.and_then(|i| self.playlist.items.get(i)).is_some_and(|it| ids.contains(&it.id)) {
            if already_saved {
                self.stop_after_playlist_save(window, cx);
            } else {
                self.stop(window, cx);
            }
        }
        if record {
            self.playlist.remove_ids_recorded(&ids);
            let snapshot = self.playlist_snapshot();
            self.playlist_library.capture(snapshot, true, false);
        } else {
            if self.playlist.items.iter().any(|item| ids.contains(&item.id)) {
                self.invalidate_untracked_playlist_edit();
            }
            self.playlist.remove_ids(&ids);
        }
        self.clear_removed_playlist_selection(&ids, cx);
    }

    fn clear_removed_playlist_selection(&mut self, ids: &std::collections::HashSet<u64>, cx: &mut Context<Self>) {
        self.playlist_selection.remove(ids);
        if self.playlist_hovered.is_some_and(|id| ids.contains(&id)) {
            self.playlist_hovered = None;
        }
        if self.playlist_previews.hover.as_ref().is_some_and(|h| ids.contains(&h.id)) {
            self.playlist_previews.hover = None;
        }
        self.update_next();
        cx.notify();
    }

    /// In-memory preflight for shortcuts and explicit menu targets. Storage
    /// transactions still validate journals and external changes at execution.
    pub(super) fn history_availability(
        &self,
        scope: HistoryScope,
        redo: bool,
        _cx: &App,
    ) -> Result<(), HistoryUnavailable> {
        if self.playlist_library.has_deferred_restore_undo() || self.playlist_library.has_pending_remote_history() {
            return Err(HistoryUnavailable::Pending);
        }
        if !self.playlist_library.writable {
            return Err(HistoryUnavailable::ReadOnly);
        }
        if scope == HistoryScope::Collection {
            if !self.playlist_library.has_collection_history(redo) {
                return Err(HistoryUnavailable::Empty);
            }
            if self.settings.collection_order_locked && self.playlist_library.collection_history_is_reorder(redo) {
                return Err(HistoryUnavailable::OrderLocked);
            }
            return Ok(());
        }
        if !self.playlist.has_history(redo) {
            return Err(HistoryUnavailable::Empty);
        }
        if !self.playlist.history_matches(redo) {
            return Err(HistoryUnavailable::Changed);
        }
        if self.playlist.history_is_reorder(redo) && self.settings.playlist_order_locked {
            return Err(HistoryUnavailable::OrderLocked);
        }
        if let Some((destination, whole)) = self.playlist.history_external_restore_target(redo) {
            if !self.playlist_library.can_track_saved_restore() {
                return Err(HistoryUnavailable::Storage);
            }
            let exists = self.playlist_library.playlist_index(destination).is_some();
            let active = self.playlist_library.active_playlist_id() == Some(destination);
            if if whole {
                if redo { exists } else { !exists || active || self.playlist_library.slots.len() <= 1 }
            } else {
                !exists || active
            } {
                return Err(HistoryUnavailable::Destination);
            }
        }
        if self.playlist.history_is_restoration(redo) {
            if !self.playlist_library.can_track_saved_restore() {
                return Err(HistoryUnavailable::Storage);
            }
        } else if self.playlist.history_is_deletion(redo) {
            let supported = if self.playlist.history_deletion(redo).is_some() && self.playlist_library.autosave() {
                self.playlist_library.can_undo_saved_deletion()
            } else {
                self.playlist_library.can_undo_draft_deletion()
            };
            if !supported {
                return Err(HistoryUnavailable::Storage);
            }
        }
        Ok(())
    }

    fn global_history_target(&self, redo: bool) -> Option<GlobalHistoryTarget> {
        let active = self.playlist.history_sequence(redo).map(|s| (s, GlobalHistoryTarget::Active));
        let collection =
            self.playlist_library.collection_history_sequence(redo).map(|s| (s, GlobalHistoryTarget::Collection));
        let parked = self.parked_playlist_history.iter().filter_map(|(id, _, _, history)| {
            if self.playlist_library.playlist_index(*id).is_none() {
                return None;
            }
            history.history_sequence(redo).map(|s| (s, GlobalHistoryTarget::Parked(*id)))
        });
        choose_global_history(active.into_iter().chain(collection).chain(parked), redo)
    }

    /// Identify the precise command shown by a menu, not merely its owner.
    pub(super) fn global_history_sequence(&self, redo: bool) -> Option<u64> {
        match self.global_history_target(redo)? {
            GlobalHistoryTarget::Active => self.playlist.history_sequence(redo),
            GlobalHistoryTarget::Collection => self.playlist_library.collection_history_sequence(redo),
            GlobalHistoryTarget::Parked(id) => {
                self.parked_playlist_history.iter().find(|(owner, ..)| *owner == id)?.3.history_sequence(redo)
            }
        }
    }

    pub(super) fn global_history_label(&self, redo: bool) -> Option<String> {
        let name_for = |id| self.playlist_library.playlist_browse_name(id).map(str::to_owned);
        match self.global_history_target(redo)? {
            GlobalHistoryTarget::Active => {
                let label = self.playlist.history_action_label(redo, name_for)?;
                if self.playlist.history_external_restore_target(redo).is_some() {
                    Some(label)
                } else {
                    Some(format!("{label} - {}", self.playlist_library.name()))
                }
            }
            GlobalHistoryTarget::Collection => self.playlist_library.collection_history_action_label(redo),
            GlobalHistoryTarget::Parked(id) => {
                let (_, name, _, history) = self.parked_playlist_history.iter().find(|(owner, ..)| *owner == id)?;
                let label = history.history_action_label(redo, name_for)?;
                Some(format!("{label} - {name}"))
            }
        }
    }

    /// The reserved operation, not the next command in the opposite history branch.
    pub(super) fn pending_history_notice(&self) -> Option<String> {
        if self.playlist_library.has_pending_remote_history() {
            let label = self.playlist_library.pending_remote_history_label().unwrap_or_default();
            Some(history_waiting_notice(&label))
        } else if self.playlist_library.has_deferred_restore_undo() {
            Some(history_waiting_notice("Undo Restore to Collection"))
        } else {
            None
        }
    }

    pub(super) fn global_history_availability(&self, redo: bool, cx: &App) -> Result<(), HistoryUnavailable> {
        if self.playlist_library.has_deferred_restore_undo() || self.playlist_library.has_pending_remote_history() {
            return Err(HistoryUnavailable::Pending);
        }
        if !self.playlist_library.writable {
            return Err(HistoryUnavailable::ReadOnly);
        }
        match self.global_history_target(redo) {
            Some(GlobalHistoryTarget::Active) => self.history_availability(HistoryScope::Playlist, redo, cx),
            Some(GlobalHistoryTarget::Collection) => self.history_availability(HistoryScope::Collection, redo, cx),
            Some(GlobalHistoryTarget::Parked(id)) => {
                if self.playlist_library.playlist_index(id).is_none() {
                    return Err(HistoryUnavailable::Destination);
                }
                let (_, _, _, history) = self
                    .parked_playlist_history
                    .iter()
                    .find(|(owner, ..)| *owner == id)
                    .ok_or(HistoryUnavailable::Destination)?;
                if history.history_is_reorder(redo) && self.settings.playlist_order_locked {
                    return Err(HistoryUnavailable::OrderLocked);
                }
                Ok(())
            }
            None => Err(HistoryUnavailable::Empty),
        }
    }

    pub(super) fn replay_global_history(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_some() || self.menu.is_some() || self.editing_volume || cx.has_active_drag() {
            return;
        }
        if let Some(notice) = self.pending_history_notice() {
            self.osd(notice, cx);
            return;
        }
        if !self.playlist_library.writable {
            self.osd(HistoryUnavailable::ReadOnly.message(redo), cx);
            return;
        }
        match self.global_history_target(redo) {
            Some(GlobalHistoryTarget::Active) => self.replay_history(HistoryScope::Playlist, redo, window, cx),
            Some(GlobalHistoryTarget::Collection) => self.replay_history(HistoryScope::Collection, redo, window, cx),
            Some(GlobalHistoryTarget::Parked(id)) => {
                if let Err(reason) = self.global_history_availability(redo, cx) {
                    self.osd(reason.message(redo), cx);
                    return;
                }
                self.replay_global_parked_history(id, redo, cx);
            }
            None => self.osd(HistoryUnavailable::Empty.message(redo), cx),
        }
    }

    fn replay_global_parked_history(
        &mut self,
        id: playlist::collections::PlaylistId,
        redo: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.parked_playlist_history.iter().position(|(owner, ..)| *owner == id) else {
            return;
        };
        let (_, name, snapshot, history) = &self.parked_playlist_history[index];
        let name = name.clone();
        let label = self.global_history_label(redo).unwrap_or_else(|| if redo { "Redo".into() } else { "Undo".into() });
        let result = if history.preview_rename(redo).is_some() {
            self.playlist_library
                .replay_parked_rename(id, &name, snapshot, history, redo)
                .map(|(new_name, next)| (new_name, snapshot.clone(), Some(next)))
        } else {
            self.playlist_library
                .replay_parked_local_history(id, &name, snapshot, history, redo)
                .map(|(next_snapshot, next)| (name.clone(), next_snapshot, next))
        };
        match result {
            Ok((new_name, next_snapshot, next)) => {
                self.parked_playlist_history.remove(index);
                if let Some(history) = next {
                    self.parked_playlist_history.push_back((id, new_name, next_snapshot, history));
                }
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                self.enforce_history_budget();
                self.osd(history_confirmation(&label, redo), cx);
            }
            Err(err) => {
                self.osd(format!("Could not {} change in ‘{name}’ - {err}", if redo { "redo" } else { "undo" }), cx)
            }
        }
        cx.notify();
    }

    fn replay_history_shortcut(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.inputs.values().any(|input| input.focus_handle(cx).is_focused(window)) || self.capturing_key.is_some() {
            return;
        }
        self.replay_global_history(redo, window, cx);
    }

    /// Replay the selected owner without changing keyboard focus.
    pub(super) fn replay_history(
        &mut self,
        scope: HistoryScope,
        redo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog.is_some() || self.menu.is_some() || self.editing_volume || cx.has_active_drag() {
            return;
        }
        self.replay_playlist_reorder_inner(scope, redo, window, cx);
        self.enforce_history_budget();
        cx.notify();
    }

    fn replay_playlist_reorder_inner(
        &mut self,
        scope: HistoryScope,
        redo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(reason) = self.history_availability(scope, redo, cx) {
            if reason == HistoryUnavailable::Changed && scope == HistoryScope::Playlist {
                self.discard_active_history_branch(redo);
            }
            self.osd(reason.message(redo), cx);
            return;
        }
        if scope == HistoryScope::Collection && self.playlist_library.collection_history_is_remote_move(redo) {
            let label = self.playlist_library.collection_history_action_label(redo).unwrap_or_default();
            let active_before = self.playlist_library.active_playlist_id();
            let live = self.playlist_snapshot();
            let playback_idle = self.player.state().status == Status::Idle;
            match self.playlist_library.replay_whole_move(redo, &live, playback_idle) {
                Ok(false) => {
                    if active_before != self.playlist_library.active_playlist_id() {
                        let boundary = playlist::HistoryBoundary::lost_owner(
                            self.playlist.history_sequence(false),
                            self.playlist.history_sequence(true),
                        );
                        self.apply_history_boundary(boundary);
                        if let Some(id) = active_before {
                            self.invalidate_parked_playlist_history(id);
                            if self.collection_panel.selected == Some(id) {
                                self.collection_panel.selected = self.playlist_library.active_playlist_id();
                            }
                        }
                        self.stop_after_playlist_save(window, cx);
                        self.restore_playlist_workspace_with_policy(None, false, window, cx);
                    }
                    self.collection_panel.invalidate_media_previews();
                    self.playlist_previews.invalidate_read_cache();
                    self.enforce_history_budget();
                    self.osd(history_confirmation(&label, redo), cx);
                }
                Ok(true) => self.osd(history_waiting_notice(&label), cx),
                Err(err) => self.osd(format!("Could not {label} - {err}"), cx),
            }
            return;
        }
        if scope == HistoryScope::Collection && self.playlist_library.collection_history_is_remote_restore(redo) {
            let label = self.playlist_library.collection_history_action_label(redo).unwrap_or_default();
            match self.playlist_library.replay_remote_restore(redo) {
                Ok(false) => {
                    self.refresh_trash_records(cx);
                    self.collection_panel.invalidate_media_previews();
                    self.playlist_previews.invalidate_read_cache();
                    self.enforce_history_budget();
                    self.osd(history_confirmation(&label, redo), cx);
                }
                Ok(true) => self.osd(history_waiting_notice(&label), cx),
                Err(err) => self.osd(format!("Could not {label} - {err}"), cx),
            }
            return;
        }
        if scope == HistoryScope::Collection && self.playlist_library.collection_history_is_remote_item_move(redo) {
            let label = self.playlist_library.collection_history_action_label(redo).unwrap_or_default();
            let live = self.playlist_snapshot();
            match self.playlist_library.replay_remote_item_move(redo, &live) {
                Ok(false) => {
                    let saved = self.playlist_library.snapshot().clone();
                    if !live.same_contents(&saved) {
                        self.reconcile_active_transfer_snapshot(&saved, true, cx);
                    }
                    let stale: Vec<_> = self
                        .parked_playlist_history
                        .iter()
                        .filter(|(id, _, snapshot, _)| {
                            self.playlist_library
                                .playlist_browse_snapshot(*id)
                                .is_none_or(|current| !current.same_contents(snapshot))
                        })
                        .map(|(id, ..)| *id)
                        .collect();
                    for id in stale {
                        self.invalidate_parked_playlist_history(id);
                    }
                    self.collection_panel.invalidate_media_previews();
                    self.playlist_previews.invalidate_read_cache();
                    self.enforce_history_budget();
                    self.osd(history_confirmation(&label, redo), cx);
                }
                Ok(true) => self.osd(history_waiting_notice(&label), cx),
                Err(err) => self.osd(format!("Could not {label} - {err}"), cx),
            }
            return;
        }
        if scope == HistoryScope::Collection && self.playlist_library.collection_history_is_remote_item_copy(redo) {
            let label = self.playlist_library.collection_history_action_label(redo).unwrap_or_default();
            match self.playlist_library.replay_remote_item_copy(redo) {
                Ok(false) => {
                    self.collection_panel.invalidate_media_previews();
                    self.playlist_previews.invalidate_read_cache();
                    self.enforce_history_budget();
                    self.osd(history_confirmation(&label, redo), cx);
                }
                Ok(true) => self.osd(history_waiting_notice(&label), cx),
                Err(err) => self.osd(format!("Could not {label} - {err}"), cx),
            }
            return;
        }
        if scope == HistoryScope::Collection && self.playlist_library.collection_history_is_remote_copy(redo) {
            let label = self.playlist_library.collection_history_action_label(redo).unwrap_or_default();
            match self.playlist_library.replay_playlist_copy(redo) {
                Ok(false) => {
                    self.enforce_history_budget();
                    self.osd(history_confirmation(&label, redo), cx);
                }
                Ok(true) => self.osd(history_waiting_notice(&label), cx),
                Err(err) => self.osd(format!("Could not {label} - {err}"), cx),
            }
            return;
        }
        if scope == HistoryScope::Collection {
            let active_before = self.playlist_library.active_playlist_id();
            let mut removed_workspace = None;
            let mut playback_origin = None;
            if self.playlist_library.collection_replay_removes_active(redo) {
                let name = self.playlist_library.name().to_owned();
                let operation = if redo { "redo" } else { "undo" };
                if matches!(self.player.state().status, Status::Loading | Status::Playing | Status::Paused) {
                    let state = self.player.state();
                    if matches!(state.status, Status::Playing | Status::Paused)
                        && state.source.as_ref().is_some_and(|source| {
                            self.playlist
                                .current
                                .and_then(|i| self.playlist.items.get(i))
                                .is_some_and(|item| &item.source == source)
                        })
                    {
                        playback_origin = self.playlist_library.collection_duplicate_playback_origin(redo);
                    }
                    if playback_origin.is_none() {
                        self.osd(
                            format!("Could not {operation} change to playlist '{name}' - stop playback first"),
                            cx,
                        );
                        return;
                    }
                }
                if !self.playlist_snapshot().same_contents(self.playlist_library.snapshot()) {
                    self.osd(format!("Could not {operation} change to playlist '{name}' - save its changes first"), cx);
                    return;
                }
                removed_workspace = active_before.map(|id| {
                    (
                        id,
                        name,
                        self.playlist_library.snapshot().clone(),
                        self.playlist_library.draft_history_context().map(|ids| ids.to_vec()),
                    )
                });
            }
            self.replay_collection_order(redo, playback_origin, cx);
            if self.playlist_library.active_playlist_id() != active_before {
                if let Some((id, name, snapshot, draft_context)) = removed_workspace {
                    let boundary = playlist::HistoryBoundary::lost_owner(
                        self.playlist.history_sequence(false),
                        self.playlist.history_sequence(true),
                    );
                    self.parked_playlist_history.retain(|(owner, ..)| *owner != id);
                    if self.playlist_library.collection_history_can_restore(id) {
                        if let Some(history) = self.playlist.park_history(draft_context.as_deref()) {
                            self.parked_playlist_history.push_back((id, name, snapshot, history));
                        } else {
                            self.apply_history_boundary(boundary);
                        }
                    } else {
                        self.apply_history_boundary(boundary);
                    }
                }
                if playback_origin.is_some() && self.playlist_library.active_playlist_id() == playback_origin {
                    // Keep the live queue, runtime item IDs and decoder intact.
                    for (item, id) in self.playlist.items.iter_mut().zip(&self.playlist_library.snapshot().ids) {
                        item.persistent_id = *id;
                    }
                    self.playlist.clear_reorder_history();
                    self.resume_active_playlist_history();
                    let snapshot = self.playlist_snapshot();
                    self.playlist_library.capture(snapshot, false, false);
                    self.playlist_previews.invalidate_read_cache();
                    self.collection_panel.invalidate_media_previews();
                    self.update_next();
                } else {
                    self.stop_after_playlist_save(window, cx);
                    self.restore_playlist_workspace_with_target(None, window, cx);
                }
                // The replay's earlier budget check ran before parking the
                // removed workspace and before restoring the original history.
                self.enforce_history_budget();
            }
            return;
        }
        let action_label =
            self.global_history_label(redo).unwrap_or_else(|| if redo { "Redo".into() } else { "Undo".into() });
        if self.playlist.history_is_addition(redo) {
            let Some(preview) = self.playlist.preview_addition(redo) else {
                self.osd("This addition can no longer be undone or redone", cx);
                return;
            };
            let items = self.playlist.history_deleted_items(redo);
            let persistent: Vec<_> = items.iter().map(|(_, id)| *id).collect();
            let before = self.playlist_snapshot();
            let after = self.playlist_snapshot_for(&preview);
            if let Err(err) = self.playlist_library.replay_addition(before, after, &persistent) {
                self.osd(format!("Could not {} item addition - {err}", if redo { "redo" } else { "undo" }), cx);
                return;
            }
            if !redo
                && self
                    .playlist
                    .current
                    .and_then(|i| self.playlist.items.get(i))
                    .is_some_and(|item| items.iter().any(|(id, _)| *id == item.id))
            {
                self.stop_after_playlist_save(window, cx);
            }
            let changed = if redo { self.playlist.redo_reorder() } else { self.playlist.undo_reorder() };
            debug_assert!(changed);
            self.stop_playlist_pan();
            self.playlist_previews.hover = None;
            self.playlist_previews.pointer = None;
            self.playlist_row_bounds.borrow_mut().clear();
            self.playlist_scrub_bounds.borrow_mut().clear();
            self.collection_panel.invalidate_media_previews();
            if redo {
                self.probe_playlist(cx);
            } else {
                let ids = items.iter().map(|(id, _)| *id).collect();
                self.clear_removed_playlist_selection(&ids, cx);
            }
            self.update_next();
            self.osd(history_confirmation(&action_label, redo), cx);
            cx.notify();
            return;
        }
        if let Some(change) = self.playlist.playlist_rename_history(redo) {
            if self.playlist_library.active_playlist_id() != Some(change.playlist) {
                self.discard_active_history_branch(redo);
                self.osd("This playlist name change can no longer be undone or redone", cx);
                return;
            }
            let (expected, name) = if redo { (&change.before, &change.after) } else { (&change.after, &change.before) };
            match self.playlist_library.rename_active_recorded(expected, name) {
                Ok(true) => {
                    self.playlist.finish_playlist_rename_history(redo);
                    self.collection_panel.invalidate_media_previews();
                    self.osd(format!("{}: {name}", history_confirmation(&action_label, redo)), cx);
                    cx.notify();
                }
                Ok(false) => {}
                Err(err) => {
                    self.osd(format!("Could not {} playlist rename - {err}", if redo { "redo" } else { "undo" }), cx)
                }
            }
            return;
        }
        if let Some(id) = self.playlist.history_title_item(redo) {
            if let Err(err) = self.playlist_library.check_title_edit(id) {
                self.osd(format!("Could not {} item title - {err}", if redo { "redo" } else { "undo" }), cx);
                return;
            }
            let Some(preview) = self.playlist.preview_local_history(redo) else {
                self.discard_active_history_branch(redo);
                self.osd("The item title has changed and can no longer be undone or redone", cx);
                return;
            };
            let before = self.playlist_snapshot();
            let after = self.playlist_snapshot_for(&preview);
            if let Err(err) = self.playlist_library.replay_local_edit(before, after, Some(&[id])) {
                self.osd(format!("Could not {} item title - {err}", if redo { "redo" } else { "undo" }), cx);
                return;
            }
            let changed = self.playlist.replay_title_history(redo);
            debug_assert!(changed);
            self.refresh_playlist_item_title(window, cx);
            self.osd(history_confirmation(&action_label, redo), cx);
            return;
        }
        if let Some(restore) = self.playlist.whole_restore_history(redo) {
            match self.playlist_library.replay_whole_restore(&restore, redo) {
                Ok(deletion) => {
                    self.playlist.finish_whole_restore_history(redo, deletion);
                    self.invalidate_parked_playlist_history(restore.playlist);
                    if redo {
                        if let Some(consumed) = restore.deletion {
                            self.invalidate_parked_deletion_history(consumed);
                        }
                    }
                    if !redo && self.collection_panel.selected == Some(restore.playlist) {
                        self.collection_panel.selected = self.playlist_library.active_playlist_id();
                    }
                    self.collection_panel.invalidate_media_previews();
                    self.playlist_previews.invalidate_read_cache();
                    self.osd(history_confirmation(&action_label, redo), cx);
                    cx.notify();
                }
                Err(err) => self.osd(
                    format!(
                        "Could not {} restoration of playlist \"{}\" - {err}",
                        if redo { "redo" } else { "undo" },
                        restore.name
                    ),
                    cx,
                ),
            }
            return;
        }
        if let Some(restore) = self.playlist.inactive_restore_history(redo) {
            let name = self
                .playlist_library
                .playlist_browse_name(restore.destination)
                .unwrap_or("Unknown playlist")
                .to_owned();
            match self.playlist_library.replay_inactive_restore(&restore, redo) {
                Ok(deletion) => {
                    self.playlist.finish_inactive_restore_history(redo, deletion);
                    self.invalidate_parked_playlist_history(restore.destination);
                    if redo {
                        if let Some(consumed) = restore.deletion {
                            self.invalidate_parked_deletion_history(consumed);
                        }
                    }
                    self.collection_panel.invalidate_media_previews();
                    self.playlist_previews.invalidate_read_cache();
                    self.osd(history_confirmation(&action_label, redo), cx);
                    cx.notify();
                }
                Err(err) => self.osd(
                    format!("Could not {} restoration in \"{name}\" - {err}", if redo { "redo" } else { "undo" }),
                    cx,
                ),
            }
            return;
        }
        let restoration = self.playlist.history_is_restoration(redo);
        let removing = redo != restoration;
        let deleted = self.playlist.history_deleted_items(redo);
        if deleted.is_empty() {
            let Some(preview) = self.playlist.preview_local_history(redo) else { return };
            let before = self.playlist_snapshot();
            let after = self.playlist_snapshot_for(&preview);
            if let Err(err) = self.playlist_library.replay_local_edit(before, after, None) {
                self.osd(format!("Could not {} playlist reorder - {err}", if redo { "redo" } else { "undo" }), cx);
                return;
            }
        }
        let deletion = self.playlist.history_deletion(redo);
        let source_deletion = self.playlist.history_source_deletion(redo);
        let mut new_deletion = None;
        if !deleted.is_empty() {
            let persistent: Vec<_> = deleted.iter().map(|(_, id)| *id).collect();
            let result = if restoration {
                let history = self
                    .playlist_library
                    .active_playlist_id()
                    .and_then(|id| self.playlist.manual_restore_history(id, redo));
                if let Some(history) = history {
                    let snapshot = self.playlist_snapshot();
                    self.playlist_library.replay_active_restore(snapshot, &history, redo).map(|id| {
                        new_deletion = id;
                    })
                } else {
                    Err(std::io::Error::other("The restoration undo record is unavailable"))
                }
            } else if removing {
                let snapshot = self.playlist_snapshot();
                let result = if deletion.is_some() && !self.playlist_library.autosave() {
                    self.playlist_library.redo_manual_saved_deletion(snapshot, &persistent)
                } else {
                    self.playlist_library.trash_delete_items_tracked(snapshot, &persistent)
                };
                result.map(|id| {
                    new_deletion = id;
                })
            } else if let Some(deletion) = deletion {
                let snapshot = self.playlist_snapshot();
                self.playlist_library.undo_saved_deletion(snapshot, deletion, &persistent)
            } else {
                self.playlist_library.undo_draft_deletion(&persistent)
            };
            if let Err(err) = result {
                self.osd(
                    format!(
                        "Could not {} {} - {err}",
                        if redo { "redo" } else { "undo" },
                        if restoration { "restoration" } else { "deletion" }
                    ),
                    cx,
                );
                return;
            }
            if !removing {
                if let Some(consumed) = deletion {
                    self.invalidate_parked_deletion_history(consumed);
                }
            }
            if removing
                && self
                    .playlist
                    .current
                    .and_then(|i| self.playlist.items.get(i))
                    .is_some_and(|item| deleted.iter().any(|(id, _)| *id == item.id))
            {
                self.stop_after_playlist_save(window, cx);
            }
        }
        let changed = if redo { self.playlist.redo_reorder() } else { self.playlist.undo_reorder() };
        if changed {
            if restoration && !redo {
                if let Some(deletion) = new_deletion {
                    self.playlist.set_redo_restoration_deletion(deletion);
                    if let Some(source) = source_deletion {
                        let ids: Vec<_> = deleted.iter().map(|(_, id)| *id).collect();
                        self.playlist.rebind_history_deletion(source, deletion, &ids);
                    }
                }
            } else if redo && !deleted.is_empty() && !restoration {
                self.playlist.set_latest_history_deletion(new_deletion);
                if let (Some(old), Some(new)) = (deletion, new_deletion) {
                    let ids: Vec<_> = deleted.iter().map(|(_, id)| *id).collect();
                    self.playlist.rebind_history_deletion(old, new, &ids);
                }
            }
            self.stop_playlist_pan();
            self.playlist_previews.hover = None;
            self.playlist_previews.pointer = None;
            self.playlist_row_bounds.borrow_mut().clear();
            self.playlist_scrub_bounds.borrow_mut().clear();
            self.update_next();
            if !deleted.is_empty() {
                self.save_playlist_session(true, false);
            }
            if restoration {
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
            }
            if deleted.is_empty() {
                self.osd(history_confirmation(&action_label, redo), cx);
            } else {
                if removing {
                    let ids = deleted.iter().map(|(id, _)| *id).collect();
                    self.clear_removed_playlist_selection(&ids, cx);
                } else {
                    self.probe_playlist(cx);
                }
                self.osd(history_confirmation(&action_label, redo), cx);
            }
            cx.notify();
        } else {
            self.osd(if redo { "Nothing to redo" } else { "Nothing to undo" }, cx);
        }
    }

    pub(super) fn move_playlist_items(&mut self, ids: &[u64], up: bool, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if !self.playlist_can_reorder(cx) {
            return;
        }
        self.playlist.move_selected(ids, up);
        self.enforce_history_budget();
        self.playlist_previews.hover = None;
        self.update_next();
        cx.notify();
    }

    pub(super) fn drop_playlist_items(&mut self, ids: &[u64], at: usize, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if !self.playlist_can_reorder(cx) {
            return;
        }
        self.playlist.drop_selected(ids, at);
        self.enforce_history_budget();
        self.playlist_previews.hover = None;
        self.update_next();
        cx.notify();
    }

    pub(super) fn regenerate_thumbnails(&mut self, cx: &mut Context<Self>) {
        if let Some(MediaSource::File(path)) = self.player.with_state(|st| st.source.clone()) {
            self.regenerate_playlist_thumbnails(path, cx);
        }
    }

    fn reset_thumbnails(&mut self) {
        self.retired.extend(self.thumbnails.reset().into_iter().map(|id| (id, RETIRE_AFTER)));
        self.seek_hover = None;
    }

    /// Keeps KWin from scanning the fullscreen window out directly.
    ///
    /// A fullscreen surface that declares itself opaque lets the compositor
    /// put the app's buffers straight on the display instead of compositing
    /// them. With KWin 6 on the NVIDIA driver that path fails ("Failed to
    /// allocate a graphics buffer for a swapchain") and the screen keeps the
    /// last picture while the app goes on rendering. Declaring the surface
    /// non-opaque while fullscreen makes KWin composite it as usual. Every
    /// pixel is still drawn opaque, so nothing looks different.
    pub fn avoid_direct_scanout(&mut self, window: &mut Window) {
        let want = window.is_fullscreen() && cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some();
        if want != self.surface_translucent {
            self.surface_translucent = want;
            window.set_background_appearance(if want {
                gpui::WindowBackgroundAppearance::Transparent
            } else {
                gpui::WindowBackgroundAppearance::Opaque
            });
        }
    }

    /// Frees the texture of a picture no longer shown, a few frames later.
    /// A picture that was never drawn has none: it is just dropped.
    /// (Retiring those would pile up while the window isn't drawn.)
    fn retire_frame(&mut self, old: Option<Arc<RenderImage>>) {
        if let Some(old) = old
            && self.frame_painted
        {
            self.retired.push_back((old.id, RETIRE_AFTER));
        }
        self.frame_painted = false;
    }

    pub fn retire_textures(&mut self, window: &mut Window) {
        self.last_render = Instant::now();
        self.retired.extend(self.trash_previews.take_retired_images().into_iter().map(|id| (id, RETIRE_AFTER)));
        self.retired.extend(self.cache_badges.take_retired_images().into_iter().map(|id| (id, RETIRE_AFTER)));
        self.retired
            .extend(self.collection_panel.browse.take_retired_images().into_iter().map(|id| (id, RETIRE_AFTER)));
        if !self.collection_panel.open
            || !self.playlist_region_shown()
            || self.settings.collection_panel_thumbnails == crate::settings::PlaylistThumbnails::None
        {
            self.collection_panel.clear_artwork_cache();
        }
        self.retired
            .extend(self.collection_panel.take_retired_artwork_images().into_iter().map(|id| (id, RETIRE_AFTER)));
        if !self.menu.as_ref().is_some_and(|menu| menu.playlist_properties) {
            self.playlist_artwork_preview.clear();
        }
        self.retired
            .extend(self.playlist_artwork_preview.take_retired_images().into_iter().map(|id| (id, RETIRE_AFTER)));
        self.retired.extend(self.thumbnails.waveform.take_retired_images().into_iter().map(|id| (id, RETIRE_AFTER)));
        self.retired.extend(self.thumbnails.take_retired_barcode_images().into_iter().map(|id| (id, RETIRE_AFTER)));
        if self.video_hidden && !self.hidden_to_tray {
            self.video_hidden = false;
            self.player.set_video_hidden(false);
        }
        self.frame_painted |= self.frame.is_some();
        for e in self.retired.iter_mut() {
            e.1 = e.1.saturating_sub(1);
        }
        while self.retired.front().is_some_and(|e| e.1 == 0) {
            let (id, _) = self.retired.pop_front().unwrap();
            // `drop_image` only reads the ID (and the frame count: one).
            let mut stub = RenderImage::new(smallvec::smallvec![image::Frame::new(image::RgbaImage::new(1, 1))]);
            stub.id = id;
            let _ = window.drop_image(Arc::new(stub));
        }
    }

    /// Frees subtitle bitmaps not shown for a while (counted in chrome
    /// renders, which show them).
    pub fn age_sub_images(&mut self) {
        let stale: Vec<u64> = self
            .sub_images
            .iter_mut()
            .filter_map(|(id, (_, age))| {
                *age += 1;
                (*age > 30).then_some(*id)
            })
            .collect();
        for id in stale {
            if let Some((img, _)) = self.sub_images.remove(&id) {
                self.retired.push_back((img.id, RETIRE_AFTER));
            }
        }
        let stale_outlined: Vec<u64> = self
            .outlined_sub_images
            .iter_mut()
            .filter_map(|(key, (_, _, _, age))| {
                *age += 1;
                (*age > 30).then_some(*key)
            })
            .collect();
        for key in stale_outlined {
            if let Some((img, _, _, _)) = self.outlined_sub_images.remove(&key) {
                self.retired.push_back((img.id, RETIRE_AFTER));
            }
        }
    }

    // ───────────────────────── opening media ─────────────────────────

    /// Content edits must not branch the global history while a remote replay
    /// owns its next command. Playback and browsing do not use this guard.
    pub(super) fn reject_pending_history_edit(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.playlist_library.has_pending_remote_history() {
            return false;
        }
        self.osd(
            "Could not change the collection - Undo or Redo is waiting for confirmation from the other collection.",
            cx,
        );
        true
    }

    pub fn osd(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        if self.settings.osd_messages {
            self.osd = Some((text.into(), Instant::now()));
            cx.notify();
        }
    }

    pub fn save_current_position(&mut self) {
        let st = self.player.state();
        if let (Some(src), Some(m)) = (st.source, st.media)
            && !m.is_live
            && m.seekable
            // A DVD with menus starts at its menu again.
            && st.dvd.is_none()
            && matches!(st.status, Status::Playing | Status::Paused)
        {
            self.resume.remember(src.key(), self.player.position(), m.duration);
        }
    }

    /// Writes a changed volume or mute to the settings file once it has
    /// stayed put for a moment, so it survives however the app ends.
    fn save_volume_soon(&mut self) {
        let now = (self.player.volume(), self.player.muted());
        if now == self.saved_volume {
            self.volume_change = None;
            return;
        }
        match self.volume_change {
            Some((v, at)) if v == now => {
                if at.elapsed() >= Duration::from_secs(1) {
                    self.settings.volume = now.0;
                    self.settings.muted = now.1;
                    self.settings.save();
                    self.saved_volume = now;
                    self.volume_change = None;
                }
            }
            _ => self.volume_change = Some((now, Instant::now())),
        }
    }

    pub(super) fn refresh_trash_records(&mut self, cx: &mut Context<Self>) {
        match self.playlist_library.trash_records() {
            Ok(records) => {
                if self.trash_records != records {
                    self.trash_previews.clear();
                }
                self.trash_records = records;
            }
            Err(err) => {
                self.trash_previews.clear();
                self.trash_records.clear();
                self.trash_message = Some(format!("Could not read Recycle Bin: {err}"));
            }
        }
        match self.playlist_library.restore_request_summary() {
            Ok(rows) => {
                self.trash_requests = rows;
                self.trash_request_error = None;
            }
            Err(err) => {
                self.trash_requests.clear();
                self.trash_request_error = Some(format!("Could not read restoration requests: {err}"));
            }
        }
        let records = &self.trash_records;
        let requests = &self.trash_requests;
        let writable = self.playlist_library.writable;
        self.trash_selection.retain(|deletion, selected| {
            if !writable || requests.iter().any(|row| !row.inbound && row.deletion == *deletion) {
                return false;
            }
            let Some(record) = records.iter().find(|record| record.id == *deletion) else { return false };
            use playlist::collections::trash::TrashContent;
            match (&record.content, selected) {
                (TrashContent::Playlist { .. }, TrashSelection::Playlist) => true,
                (TrashContent::Items { removed, .. }, TrashSelection::Items(selected)) => {
                    let removed: std::collections::HashSet<_> = removed.iter().copied().collect();
                    selected.retain(|id| removed.contains(id));
                    !selected.is_empty()
                }
                _ => false,
            }
        });
        if self.trash_destination.as_ref().is_some_and(|target| {
            !self.playlist_library.writable
                || !self.trash_records.iter().any(|record| {
                    record.id == target.deletion
                        && match (&record.content, &target.selected) {
                            (playlist::collections::trash::TrashContent::Items { removed, .. }, Some(selected)) => {
                                !selected.is_empty() && selected.iter().all(|id| removed.contains(id))
                            }
                            (_, None) => true,
                            _ => false,
                        }
                })
                || self.trash_requests.iter().any(|row| !row.inbound && row.deletion == target.deletion)
        }) {
            self.trash_destination = None;
        }
        cx.notify();
    }

    /// Process acknowledgements and cancellation decisions, not destination
    /// playlist writes. Reuse the transfer watch while this modal is open.
    pub(super) fn refresh_trash_after_transfer(&mut self, cx: &mut Context<Self>) {
        let mut progress = playlist::session::RestoreProgress::default();
        match self.playlist_library.poll_restore_confirmations(&mut progress) {
            Ok(()) => {
                let mut messages = Vec::new();
                if progress.finished > 0 {
                    messages.push(format!("Completed {} restoration request(s).", progress.finished));
                }
                if progress.cancelled > 0 {
                    messages
                        .push(format!("Cancelled {} restoration request(s); deleted data kept.", progress.cancelled));
                }
                if progress.rejected > 0 {
                    messages.push(format!("{} restoration request(s) rejected; deleted data kept.", progress.rejected));
                }
                if !messages.is_empty() {
                    self.trash_message = Some(messages.join(" "));
                }
            }
            Err(err) => {
                log::warn!("Could not confirm restorations while viewing Recycle Bin: {err}");
                self.trash_message = Some(format!("Could not finish confirming restoration requests: {err}"));
                progress.retry = true;
            }
        }
        self.playlist_library.retry_transfers(progress.retry);
        self.refresh_trash_records(cx);
    }

    pub(super) fn set_trash_destination(
        &mut self,
        destination: TrashRestoreDestination,
        suggested_name: Option<String>,
        confirm_name: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog != Some(Dialog::RecycleBin) {
            return;
        }
        self.trash_destination = Some(destination);
        self.trash_purge_confirmation = None;
        self.trash_message = None;
        if let Some(name) = suggested_name {
            let input = self.input("trash_restore_name", "Playlist name", window, cx);
            let t = self.theme;
            input.update(cx, |input, cx| {
                input.set_text(name, cx);
                input.colors = (t.text, t.text_disabled, t.accent_soft, t.accent);
            });
        }
        if confirm_name {
            if let Some(input) = self.inputs.get("trash_restore_name") {
                window.focus(&input.focus_handle(cx));
            }
            cx.notify();
        } else {
            window.focus(&self.focus);
            self.restore_trash_to_collection(cx);
            // Direct actions never leave a second Restore button waiting.
            // On failure the message remains available and the user may retry.
            self.trash_destination = None;
            cx.notify();
        }
    }

    /// The backend automatically routes restoration to an occupied collection.
    pub(super) fn restore_trash_to_collection(&mut self, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        use playlist::collections::trash::{QueuedRestoreTarget, TrashContent};
        use playlist::session::RestoreOutcome;
        let Some(target) = self.trash_destination.clone() else { return };
        if self.dialog != Some(Dialog::RecycleBin) || !self.playlist_library.writable {
            return;
        }
        let Some(record) = self.trash_records.iter().find(|record| record.id == target.deletion) else {
            self.trash_message = Some("This deletion is no longer available.".into());
            self.refresh_trash_records(cx);
            return;
        };
        let config = crate::settings::config_dir();
        let kind = match &record.content {
            TrashContent::Playlist { .. } => {
                let name = self.inputs.get("trash_restore_name").map(|input| input.read(cx).text()).unwrap_or_default();
                let name = name.trim();
                if name.is_empty() || name.contains(['\r', '\n', '\0']) {
                    self.trash_message = Some("Enter a valid playlist name before restoring.".into());
                    cx.notify();
                    return;
                }
                // Catch names already present in the saved destination before
                // queuing a request. The owner still rechecks live names and
                // identity conflicts when applying the restoration.
                match PlaylistLibrary::inbox_playlist_choices(&config, target.collection) {
                    Ok(choices) if choices.iter().any(|(_, existing)| existing.eq_ignore_ascii_case(name)) => {
                        self.trash_message = Some(format!(
                            "A playlist named \"{name}\" already exists in \"{}\". Choose another name.",
                            target.collection_name,
                        ));
                        cx.notify();
                        return;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        self.trash_message =
                            Some(format!("Could not check names in \"{}\": {err}", target.collection_name));
                        cx.notify();
                        return;
                    }
                }
                QueuedRestoreTarget::Playlist { name: Some(name.to_owned()) }
            }
            TrashContent::Items { removed, .. } => {
                let Some((playlist, _)) = &target.playlist else { return };
                let selected = match &target.selected {
                    Some(selected) if !selected.is_empty() && selected.iter().all(|id| removed.contains(id)) => {
                        selected.clone()
                    }
                    Some(_) => {
                        self.trash_message =
                            Some("Some selected deleted items are no longer available. Select them again.".into());
                        self.refresh_trash_records(cx);
                        return;
                    }
                    None => removed.clone(),
                };
                QueuedRestoreTarget::Items { playlist: *playlist, selected }
            }
        };
        let result =
            self.restore_trash_cross(target.deletion, target.collection, kind.clone(), cx).map(
                |outcome| match outcome {
                    RestoreOutcome::Queued(_) => format!(
                        "Restoration request sent to \"{}\". Restoration will be processed automatically.",
                        target.collection_name
                    ),
                    RestoreOutcome::Playlist => {
                        let QueuedRestoreTarget::Playlist { name } = &kind else { unreachable!() };
                        format!(
                            "Restored playlist \"{}\" to collection \"{}\".",
                            name.as_deref().unwrap_or(""),
                            target.collection_name
                        )
                    }
                    RestoreOutcome::Items(count) => format!(
                        "Restored {count} item(s) to \"{}\" in collection \"{}\".",
                        target.playlist.as_ref().map(|(_, name)| name.as_str()).unwrap_or(""),
                        target.collection_name
                    ),
                },
            );
        self.trash_purge_confirmation = None;
        self.trash_message = Some(match result {
            Ok(message) => {
                self.trash_destination = None;
                message
            }
            Err(err) => format!("Could not restore to \"{}\": {err}", target.collection_name),
        });
        self.refresh_trash_records(cx);
    }

    fn restore_trash_cross(
        &mut self,
        deletion: uuid::Uuid,
        collection: playlist::collections::CollectionId,
        target: playlist::collections::trash::QueuedRestoreTarget,
        cx: &mut Context<Self>,
    ) -> std::io::Result<playlist::session::RestoreOutcome> {
        let transfer = self
            .trash_records
            .iter()
            .find(|record| record.id == deletion)
            .and_then(|record| playlist::session::RestoreCacheTransfer::new(record, &target));
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, false, false);
        let result = self.playlist_library.trash_restore_to_collection_auto(
            &crate::settings::config_dir(),
            deletion,
            collection,
            target,
        );
        if result.is_ok() {
            // A queued request reserves the record even before it is consumed.
            self.invalidate_parked_deletion_history(deletion);
            let boundary = self.playlist.invalidate_consumed_deletion_history(deletion);
            self.apply_history_boundary(boundary);
            self.enforce_history_budget();
            self.collection_panel.invalidate_media_previews();
            self.playlist_previews.invalidate_read_cache();
        }
        if matches!(&result, Ok(playlist::session::RestoreOutcome::Items(_))) {
            if let Some(transfer) = transfer {
                self.transfer_restored_cache(vec![transfer], cx);
            }
        }
        result
    }

    pub(super) fn cancel_trash_request(&mut self, inbound: bool, operation: uuid::Uuid, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let label = self
            .trash_requests
            .iter()
            .find(|row| row.operation == operation && row.inbound == inbound)
            .map(|row| row.label.clone())
            .unwrap_or_else(|| "restoration request".into());
        self.trash_message = Some(match self.playlist_library.cancel_pending_restore(inbound, operation) {
            Ok(true) if inbound => format!("Rejected: {label}. Deleted data is kept in the source collection."),
            Ok(true) => format!(
                "Cancellation requested: {label}. The destination will decide whether it can still be cancelled."
            ),
            Ok(false) => format!("This restoration can no longer be cancelled or rejected: {label}."),
            Err(err) => format!("Could not {} {label}: {err}", if inbound { "reject" } else { "cancel" }),
        });
        self.refresh_trash_records(cx);
    }

    pub(super) fn confirm_trash_purge(&mut self, batch: TrashBatch, cx: &mut Context<Self>) {
        if batch.is_empty() {
            return;
        }
        self.trash_destination = None;
        self.trash_purge_confirmation = Some(batch);
        cx.notify();
    }

    pub(super) fn purge_trash_batch(&mut self, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let Some(batch) = self.trash_purge_confirmation.take() else { return };
        let mut removed = 0;
        let mut failures = Vec::new();
        for (deletion, selection) in batch {
            let selected = match &selection {
                TrashSelection::Playlist => None,
                TrashSelection::Items(ids) => Some(ids.as_slice()),
            };
            let label = self
                .trash_records
                .iter()
                .find(|r| r.id == deletion)
                .map(|r| r.playlist().name.clone())
                .unwrap_or_else(|| deletion.to_string());
            match self.playlist_library.trash_purge_selected(deletion, selected) {
                Ok(count) => {
                    removed += count;
                    if count > 0 {
                        self.prune_changed_trash_history(deletion);
                    }
                }
                Err(err) => failures.push(format!("{label}: {err}")),
            }
        }
        self.trash_message = Some(if failures.is_empty() {
            format!("Permanently removed {removed} selected object(s) from Recycle Bin.")
        } else {
            format!(
                "Removed {removed} object(s). Could not remove {} deletion record(s): {}",
                failures.len(),
                failures.join("; ")
            )
        });
        self.refresh_trash_records(cx);
    }

    pub(super) fn expire_trash_records(&mut self, cx: &mut Context<Self>) {
        if self.playlist_library.has_pending_remote_history() {
            return;
        }
        self.trash_purge_confirmation = None;
        let mut removed = Vec::new();
        let result = self.playlist_library.trash_expire(self.settings.trash_retention_days, &mut removed);
        for &deletion in &removed {
            self.prune_changed_trash_history(deletion);
        }
        match result {
            Ok(()) if removed.is_empty() => {}
            Ok(()) => self.trash_message = Some(format!("Removed {} expired deletion record(s).", removed.len())),
            Err(err) => {
                self.trash_message = Some(format!(
                    "Removed {} expired deletion record(s). Could not finish removing expired deletions: {err}",
                    removed.len()
                ))
            }
        }
        self.refresh_trash_records(cx);
    }

    pub(super) fn restore_trash_record(
        &mut self,
        deletion: uuid::Uuid,
        item: Option<playlist::collections::PlaylistItemId>,
        destination: Option<playlist::collections::PlaylistId>,
        whole_playlist: bool,
        cx: &mut Context<Self>,
    ) {
        self.restore_trash_record_as(deletion, item, destination, whole_playlist, None, cx);
    }

    pub(super) fn restore_trash_record_as(
        &mut self,
        deletion: uuid::Uuid,
        item: Option<playlist::collections::PlaylistItemId>,
        destination: Option<playlist::collections::PlaylistId>,
        whole_playlist: bool,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.restore_trash_selection(deletion, item.map(|id| vec![id]), destination, whole_playlist, name, cx);
    }

    pub(super) fn restore_trash_selection(
        &mut self,
        deletion: uuid::Uuid,
        selection: Option<Vec<playlist::collections::PlaylistItemId>>,
        destination: Option<playlist::collections::PlaylistId>,
        whole_playlist: bool,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let result = self.restore_trash_selection_inner(deletion, selection, destination, whole_playlist, name, cx);
        if result.is_ok() {
            self.probe_playlist(cx);
        }
        self.trash_message = Some(result.unwrap_or_else(|err| format!("Could not restore: {err}")));
        self.refresh_trash_records(cx);
    }

    fn restore_trash_selection_inner(
        &mut self,
        deletion: uuid::Uuid,
        selection: Option<Vec<playlist::collections::PlaylistItemId>>,
        destination: Option<playlist::collections::PlaylistId>,
        whole_playlist: bool,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) -> std::io::Result<String> {
        if selection.as_ref().is_some_and(|ids| ids.is_empty()) {
            return Err(std::io::Error::other("No deleted items selected"));
        }
        self.trash_purge_confirmation = None;
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, false, false);
        // Capture the deleted identities before a successful restore consumes the record.
        let transfer = destination.and_then(|target| {
            let record = self.trash_records.iter().find(|record| record.id == deletion)?;
            let playlist::collections::trash::TrashContent::Items { before, removed } = &record.content else {
                return None;
            };
            if target == before.id {
                return None;
            }
            let entries: Vec<_> = before
                .entries
                .iter()
                .filter(|entry| {
                    removed.contains(&entry.id) && selection.as_ref().is_none_or(|ids| ids.contains(&entry.id))
                })
                .filter_map(|entry| match &entry.source {
                    MediaSource::File(path) => Some((entry.id, path.clone())),
                    _ => None,
                })
                .collect();
            Some((before.id, target, entries))
        });
        let inactive_history = if whole_playlist {
            None
        } else {
            self.trash_records.iter().find(|record| record.id == deletion).and_then(|record| {
                let playlist::collections::trash::TrashContent::Items { before, removed } = &record.content else {
                    return None;
                };
                let target = destination.unwrap_or(before.id);
                if !self.playlist_library.can_track_inactive_restore(target) {
                    return None;
                }
                Some((
                    target,
                    playlist::collections::trash::RestoreOrigin { playlist: before.id, deletion },
                    selection.clone().unwrap_or_else(|| removed.clone()),
                ))
            })
        };
        let restore_origin =
            self.trash_records.iter().find(|record| record.id == deletion).and_then(|record| match &record.content {
                playlist::collections::trash::TrashContent::Items { before, .. } => {
                    Some(playlist::collections::trash::RestoreOrigin { playlist: before.id, deletion })
                }
                _ => None,
            });
        let record_history =
            !whole_playlist && restore_origin.is_some() && self.playlist_library.can_track_saved_restore();
        let before_order = self.playlist.runtime_item_order();
        let result = if whole_playlist {
            self.playlist_library
                .trash_restore_playlist_recorded(deletion, name.as_deref())
                .map(|_| "Playlist restored.".to_owned())
        } else {
            // Flush normal autosave changes before checking whether the destination is clean.
            // Manual-save drafts are not committed by capture/flush.
            self.playlist_library
                .flush()
                .and_then(|_| {
                    self.playlist_library.trash_restore_selected_items(deletion, selection.as_deref(), destination)
                })
                .map(|count| format!("Restored {count} media item(s)."))
        };
        match result {
            Ok(message) => {
                if !whole_playlist {
                    self.invalidate_parked_deletion_history(deletion);
                }
                // Restore only inserts entries; existing runtime IDs, probes, current
                // playback and shuffle history survive Playlist::insert.
                let snapshot = self.playlist_library.snapshot().clone();
                for (index, id) in snapshot.ids.iter().copied().enumerate() {
                    if self.playlist.items.get(index).is_some_and(|item| item.persistent_id == id) {
                        continue;
                    }
                    if self.playlist.items.iter().any(|item| item.persistent_id == id) {
                        continue;
                    }
                    let sources = vec![snapshot.sources[index].clone()];
                    let at = if record_history {
                        self.playlist.insert_restored(index, sources).start
                    } else {
                        self.invalidate_untracked_playlist_edit();
                        self.playlist.insert(index, sources).start
                    };
                    let item = &mut self.playlist.items[at];
                    item.persistent_id = id;
                    item.custom_title = snapshot.custom_titles.get(&index).cloned();
                    item.thumbnail_selection = snapshot.thumbnail_selections.get(&index).copied();
                }
                if record_history && before_order != self.playlist.runtime_item_order() {
                    if let Some(origin) = restore_origin {
                        self.playlist.record_restoration(before_order, origin);
                        if let Some(order) = self
                            .playlist_library
                            .active_playlist_id()
                            .and_then(|id| self.playlist_library.playlist_saved_order(id))
                        {
                            self.playlist.record_restoration_saved_order(order.to_vec());
                        }
                    }
                } else {
                    let boundary = self.playlist.invalidate_consumed_deletion_history(deletion);
                    self.apply_history_boundary(boundary);
                    if let Some((destination, origin, ids)) = inactive_history {
                        self.invalidate_parked_playlist_history(destination);
                        if let Some(order) = self.playlist_library.playlist_saved_order(destination) {
                            self.playlist.record_inactive_restore(playlist::InactiveRestoreHistory {
                                destination,
                                origin,
                                ids,
                                after: order.to_vec(),
                                deletion: None,
                            });
                        }
                    }
                }
                self.enforce_history_budget();
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                if let Some((source, target, entries)) = transfer {
                    self.transfer_restored_cache(
                        vec![playlist::session::RestoreCacheTransfer { source, destination: target, entries }],
                        cx,
                    );
                }
                Ok(message)
            }
            Err(err) => Err(err),
        }
    }

    /// Optional cache work never changes the outcome of an authoritative restore.
    fn transfer_restored_cache(
        &mut self,
        transfers: Vec<playlist::session::RestoreCacheTransfer>,
        cx: &mut Context<Self>,
    ) {
        if transfers.is_empty() {
            return;
        }
        let directory = self.settings.thumbnail_cache_dir();
        let executor = cx.background_executor().clone();
        let task = cx.background_executor().spawn(async move {
            use playlist::collections::thumbnail_cache::transfer_restored_entries;
            let mut copied = 0;
            for transfer in transfers {
                let mut delays = CACHE_TRANSFER_RETRY_MS.into_iter();
                loop {
                    match transfer_restored_entries(
                        &directory,
                        transfer.source,
                        transfer.destination,
                        &transfer.entries,
                    ) {
                        Ok(count) => {
                            copied += count;
                            break;
                        }
                        Err(err) => {
                            if err.kind() == std::io::ErrorKind::WouldBlock
                                && let Some(delay) = delays.next()
                            {
                                executor.timer(Duration::from_millis(delay)).await;
                                continue;
                            }
                            log::debug!("could not transfer restored thumbnail cache: {err}");
                            break;
                        }
                    }
                }
            }
            copied
        });
        cx.spawn(async move |this, cx| {
            if task.await > 0 {
                let _ = this.update(cx, |v, cx| {
                    v.collection_panel.invalidate_media_previews();
                    v.playlist_previews.invalidate_read_cache();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Each deletion has its own durable journal. A failed operation must not
    /// consume the other records or discard the selection of unsuccessful ones.
    pub(super) fn restore_trash_batch(
        &mut self,
        mut batch: TrashBatch,
        target: TrashBatchTarget,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        use playlist::collections::trash::{QueuedRestoreTarget, TrashContent};
        use playlist::session::RestoreOutcome;
        if self.dialog != Some(Dialog::RecycleBin) || !self.playlist_library.writable || batch.is_empty() {
            return;
        }
        let valid_target = match &target {
            TrashBatchTarget::Original => true,
            TrashBatchTarget::Collection { .. } => {
                batch.iter().all(|(_, selection)| matches!(selection, TrashSelection::Playlist))
            }
            _ => batch.iter().all(|(_, selection)| matches!(selection, TrashSelection::Items(_))),
        };
        if !valid_target {
            self.trash_message =
                Some("Select either deleted playlists or media items for a common destination.".into());
            cx.notify();
            return;
        }
        self.trash_destination = None;
        self.trash_purge_confirmation = None;
        // A selected deleted playlist may also be the original destination of
        // earlier item deletions. Restore playlists first, then their items,
        // keeping newest-first order within each kind (reverse deletion order).
        if matches!(&target, TrashBatchTarget::Original) {
            batch.sort_by_key(|(_, selection)| !matches!(selection, TrashSelection::Playlist));
        }
        let destination_label = match &target {
            TrashBatchTarget::Original => "original destinations".to_owned(),
            TrashBatchTarget::Playlist(id) => self
                .playlist_library
                .playlist_summary_headers(false)
                .into_iter()
                .find(|playlist| playlist.id == *id)
                .map(|playlist| format!("playlist \"{}\"", playlist.name))
                .unwrap_or_else(|| "the selected playlist".into()),
            TrashBatchTarget::Collection { name, .. } => format!("collection \"{name}\""),
            TrashBatchTarget::CollectionPlaylist { collection_name, playlist_name, .. } => {
                format!("playlist \"{playlist_name}\" in \"{collection_name}\"")
            }
        };
        // For a batch of whole playlists, do not silently rename conflicts.
        // Reserve names of earlier accepted requests as well as saved names.
        let mut reserved_names = match &target {
            TrashBatchTarget::Collection { id, .. } => {
                match PlaylistLibrary::inbox_playlist_choices(&crate::settings::config_dir(), *id) {
                    Ok(choices) => choices
                        .into_iter()
                        .map(|(_, name)| name.to_ascii_lowercase())
                        .collect::<std::collections::HashSet<_>>(),
                    Err(err) => {
                        self.trash_message = Some(format!("Could not list playlists in {destination_label}: {err}"));
                        cx.notify();
                        return;
                    }
                }
            }
            _ => std::collections::HashSet::new(),
        };
        let mut restored_items = 0;
        let mut restored_playlists = 0;
        let mut queued = 0;
        let mut failed = 0;
        let mut errors = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (deletion, selection) in batch {
            let name = self
                .trash_records
                .iter()
                .find(|record| record.id == deletion)
                .map(|record| record.playlist().name.clone());
            let outcome = if !seen.insert(deletion) {
                Err(std::io::Error::other("Duplicate deletion in selection"))
            } else if !self.playlist_library.writable {
                Err(std::io::Error::other("This collection can no longer be edited"))
            } else if self.trash_requests.iter().any(|row| !row.inbound && row.deletion == deletion) {
                Err(std::io::Error::other("A restoration request is already pending"))
            } else if !self.trash_records.iter().any(|record| {
                record.id == deletion
                    && match (&record.content, &selection) {
                        (TrashContent::Playlist { .. }, TrashSelection::Playlist) => true,
                        (TrashContent::Items { removed, .. }, TrashSelection::Items(ids)) => {
                            !ids.is_empty() && ids.iter().all(|id| removed.contains(id))
                        }
                        _ => false,
                    }
            }) {
                Err(std::io::Error::other("The selected deleted content is no longer available"))
            } else {
                match (&target, selection) {
                    (TrashBatchTarget::Original, TrashSelection::Playlist) => self
                        .restore_trash_selection_inner(deletion, None, None, true, None, cx)
                        .map(|_| RestoreOutcome::Playlist),
                    (TrashBatchTarget::Original, TrashSelection::Items(ids)) => {
                        let count = ids.len();
                        self.restore_trash_selection_inner(deletion, Some(ids), None, false, None, cx)
                            .map(|_| RestoreOutcome::Items(count))
                    }
                    (TrashBatchTarget::Playlist(id), TrashSelection::Items(ids)) => {
                        let count = ids.len();
                        self.restore_trash_selection_inner(deletion, Some(ids), Some(*id), false, None, cx)
                            .map(|_| RestoreOutcome::Items(count))
                    }
                    (TrashBatchTarget::CollectionPlaylist { collection, playlist, .. }, TrashSelection::Items(ids)) => {
                        self.restore_trash_cross(
                            deletion,
                            *collection,
                            QueuedRestoreTarget::Items { playlist: *playlist, selected: ids },
                            cx,
                        )
                    }
                    (TrashBatchTarget::Collection { id, .. }, TrashSelection::Playlist) => {
                        let name = name.as_deref().unwrap_or_default();
                        let key = name.to_ascii_lowercase();
                        if reserved_names.contains(&key) {
                            Err(std::io::Error::other(format!(
                                "A playlist named \"{name}\" already exists or is being restored. Restore this playlist individually to choose another name."
                            )))
                        } else {
                            let result = self.restore_trash_cross(
                                deletion,
                                *id,
                                QueuedRestoreTarget::Playlist { name: Some(name.to_owned()) },
                                cx,
                            );
                            if result.is_ok() {
                                reserved_names.insert(key);
                            }
                            result
                        }
                    }
                    _ => unreachable!("batch target validated before restoring"),
                }
            };
            match outcome {
                Ok(RestoreOutcome::Playlist) => restored_playlists += 1,
                Ok(RestoreOutcome::Items(count)) => restored_items += count,
                Ok(RestoreOutcome::Queued(_)) => queued += 1,
                Err(err) => {
                    failed += 1;
                    let message = format!("{}: {err}", name.as_deref().unwrap_or("Deleted content"));
                    log::warn!("Could not restore deletion {deletion}: {message}");
                    if errors.len() < 3 {
                        errors.push(message);
                    }
                }
            }
        }
        let mut messages = Vec::new();
        if restored_items > 0 || restored_playlists > 0 {
            messages.push(format!(
                "Restored {restored_items} media item(s) and {restored_playlists} playlist(s) to {destination_label}."
            ));
            self.probe_playlist(cx);
        }
        if queued > 0 {
            messages.push(format!(
                "Sent {queued} restoration request(s) to {destination_label}; they will be processed automatically."
            ));
        }
        if failed > 0 {
            messages.push(format!("Could not restore {failed} deletion(s): {}.", errors.join("; ")));
            if failed > errors.len() {
                messages.push("See the log for the remaining errors.".into());
            }
        }
        self.trash_message = Some(messages.join(" "));
        self.refresh_trash_records(cx);
    }

    pub(super) fn resolve_destination_move(&mut self, attempt: uuid::Uuid, cx: &mut Context<Self>) {
        match self.playlist_library.resolve_destination_move(attempt) {
            Ok(old) => {
                self.invalidate_parked_playlist_history(old);
                self.playlist_previews.invalidate_read_cache();
                self.osd("Move resolved manually. The received playlist was kept independently.", cx);
            }
            Err(err) => self.osd(format!("Could not resolve the move - {err}"), cx),
        }
    }

    pub(super) fn resolve_source_move(&mut self, attempt: uuid::Uuid, cx: &mut Context<Self>) {
        let live = self.playlist_snapshot();
        match self.playlist_library.resolve_keep_both_closed_destination(attempt, &live) {
            Ok(()) => self.osd("Move resolved manually. The original playlist was kept.", cx),
            Err(err) => self.osd(format!("Could not resolve the move - {err}"), cx),
        }
    }

    fn playlist_snapshot(&self) -> PlaylistSnapshot {
        self.playlist_snapshot_for(&self.playlist)
    }

    fn playlist_snapshot_for(&self, playlist: &playlist::Playlist) -> PlaylistSnapshot {
        let sources: Vec<_> = playlist
            .items
            .iter()
            .map(|it| match &it.source {
                MediaSource::File(path) if path.is_relative() => {
                    MediaSource::File(std::path::absolute(path).unwrap_or_else(|_| path.clone()))
                }
                source => source.clone(),
            })
            .collect();
        let current = playlist.current.filter(|&i| i < sources.len());
        let previous = self.playlist_library.snapshot();
        let position = current.and_then(|i| {
            let st = self.player.state();
            if st.source.as_ref() == Some(&playlist.items[i].source) {
                if matches!(st.status, Status::Playing | Status::Paused)
                    && st.media.as_ref().is_some_and(|m| m.seekable && !m.is_live)
                    && st.dvd.is_none()
                {
                    return Some(self.player.position().max(0.0));
                }
                if st.status == Status::Ended {
                    return None;
                }
            }
            if previous.current.is_some_and(|j| {
                previous.ids.get(j) == Some(&playlist.items[i].persistent_id)
                    && previous.sources.get(j) == sources.get(i)
            }) {
                previous.position
            } else {
                None
            }
        });
        let custom_titles = playlist
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.custom_title.clone().map(|title| (i, title)))
            .collect();
        let ids = playlist.items.iter().map(|item| item.persistent_id).collect();
        let thumbnail_selections = playlist
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.thumbnail_selection.map(|selection| (i, selection)))
            .collect();
        PlaylistSnapshot {
            sources,
            ids,
            custom_titles,
            thumbnail_selections,
            artwork: previous.artwork.clone(),
            thumbnail_quality: previous.thumbnail_quality,
            import_rules: previous.import_rules,
            current,
            position,
        }
    }

    /// Reconcile a transfer whose durable placement may insert rows before
    /// existing ones. Preserve the surviving runtime IDs, decoder and shuffle
    /// order. These transfers never reorder or modify unrelated surviving rows.
    fn reconcile_active_transfer_snapshot(
        &mut self,
        saved: &PlaylistSnapshot,
        completed_replay: bool,
        cx: &mut Context<Self>,
    ) {
        if completed_replay || self.playlist_library.has_pending_remote_history() {
            // This content change is part of the reserved replay itself, not
            // a new edit. Drop stale local history without allocating a new
            // edit sequence that would clear the newly completed Redo branch.
            let boundary = playlist::HistoryBoundary::lost_owner(
                self.playlist.history_sequence(false),
                self.playlist.history_sequence(true),
            );
            self.playlist.clear_reorder_history();
            self.apply_history_boundary(boundary);
        } else {
            self.invalidate_untracked_playlist_edit();
        }
        let saved_ids: std::collections::HashSet<_> = saved.ids.iter().copied().collect();
        let removed: std::collections::HashSet<_> = self
            .playlist
            .items
            .iter()
            .filter(|item| !saved_ids.contains(&item.persistent_id))
            .map(|item| item.id)
            .collect();
        self.playlist.remove_ids(&removed);
        for (index, id) in saved.ids.iter().copied().enumerate() {
            if self.playlist.items.get(index).is_some_and(|item| item.persistent_id == id) {
                continue;
            }
            let at = self.playlist.insert(index, vec![saved.sources[index].clone()]).start;
            let item = &mut self.playlist.items[at];
            item.persistent_id = id;
            item.custom_title = saved.custom_titles.get(&index).cloned();
            item.thumbnail_selection = saved.thumbnail_selections.get(&index).copied();
        }
        self.clear_removed_playlist_selection(&removed, cx);
        self.probe_playlist(cx);
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, false, false);
    }

    fn append_inbox_items(&mut self, entries: Vec<playlist::collections::PlaylistEntry>, cx: &mut Context<Self>) {
        if entries.is_empty() {
            return;
        }
        self.invalidate_untracked_playlist_edit();
        let range = self.playlist.add(entries.iter().map(|entry| entry.source.clone()).collect());
        for (index, entry) in range.zip(entries) {
            self.playlist.items[index].persistent_id = entry.id;
            self.playlist.items[index].custom_title = entry.custom_title;
            self.playlist.items[index].thumbnail_selection = entry.thumbnail_selection;
        }
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, false, false);
        self.probe_playlist(cx);
    }

    pub(super) fn save_playlist_session(&mut self, exact: bool, manual: bool) {
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, exact, manual);
        let result = if manual {
            self.playlist_library.flush_with_draft_deletion()
        } else {
            self.playlist_library.flush().map(|()| None)
        };
        match result {
            Ok(record) if manual && self.playlist_library.writable => {
                self.reconcile_saved_draft_history(record.as_ref())
            }
            Ok(_) => {}
            Err(err) => log::warn!("could not save playlist state: {err}"),
        }
    }

    pub(super) fn set_playlist_item_title(
        &mut self,
        id: u64,
        title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if let Some(item) = self.playlist.items.iter().find(|item| item.id == id) {
            if let Err(err) = self.playlist_library.check_title_edit(item.persistent_id) {
                self.osd(format!("Could not change item title - {err}"), cx);
                return;
            }
            if self.playlist.set_item_title_recorded(id, title) {
                self.save_playlist_session(true, false);
                self.refresh_playlist_item_title(window, cx);
                self.enforce_history_budget();
            }
        }
        self.close_dialog(window, cx);
    }

    fn refresh_playlist_item_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = self.playlist.current.and_then(|index| self.playlist.items.get(index)) {
            window.set_window_title(&super::media_window_title(item.display_title()));
        }
        self.collection_panel.invalidate_media_previews();
        cx.notify();
    }

    pub(super) fn toggle_playlist_autosave(&mut self, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let enabled = !self.playlist_library.autosave();
        let snapshot = self.playlist_snapshot();
        match self.playlist_library.change_autosave(snapshot, enabled) {
            Ok(record) => {
                if enabled {
                    self.reconcile_saved_draft_history(record.as_ref());
                }
                self.enforce_history_budget();
            }
            Err(err) => self.osd(format!("Could not change Autosave - {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn save_inactive_playlist_workspace(
        &mut self,
        id: playlist::collections::PlaylistId,
        autosave: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let Some(index) = self.playlist_library.playlist_index(id) else { return };
        if self.playlist_library.active_playlist_id() == Some(id)
            || autosave == Some(self.playlist_library.slots[index].autosave)
        {
            return;
        }
        match self.playlist_library.save_inactive_workspace(id, autosave) {
            Ok(record) => {
                if autosave != Some(false) {
                    let mut boundary = playlist::HistoryBoundary::default();
                    if let Some((_, _, _, history)) =
                        self.parked_playlist_history.iter_mut().find(|(owner, ..)| *owner == id)
                    {
                        boundary = history.reconcile_saved_draft_deletion(record.as_ref());
                    }
                    self.apply_history_boundary(boundary);
                }
                self.enforce_history_budget();
                self.collection_panel.invalidate_media_previews();
                if autosave.is_none() {
                    self.osd("Playlist state saved", cx);
                }
            }
            Err(err) => self.osd(format!("Could not save playlist state - {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn save_playlist_workspace(&mut self, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if !self.playlist_library.writable {
            self.osd("Playlist state is not writable in this window", cx);
            return;
        }
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, true, true);
        match self.playlist_library.flush_with_draft_deletion() {
            Ok(record) => {
                self.reconcile_saved_draft_history(record.as_ref());
                self.osd("Playlist state saved", cx);
            }
            Err(err) => self.osd(format!("Could not save playlist state: {err}"), cx),
        }
    }

    fn prepare_collection_switch(&mut self) -> std::io::Result<()> {
        if self.playlist_library.has_deferred_restore_undo() || self.playlist_library.has_pending_remote_history() {
            return Err(std::io::Error::other("Undo or Redo is waiting for confirmation from the other collection"));
        }
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, true, false);
        if !self.playlist_library.can_leave() {
            return Err(std::io::Error::other(
                "Save unsaved playlists before switching; save or keep a nonempty temporary session first",
            ));
        }
        self.playlist_library.flush()
    }

    pub(super) fn switch_collection_workspace(
        &mut self,
        id: crate::playlist::collections::CollectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.playlist_library.collection_id() == Some(id) {
            return;
        }
        // Capture the active draft before deciding whether confirmation is needed.
        if self.playlist_library.writable
            && !self.playlist_library.is_temporary()
            && !self.playlist_library.has_deferred_restore_undo()
            && !self.playlist_library.has_pending_remote_history()
            && let Some(source) = self.playlist_library.collection_id()
        {
            let snapshot = self.playlist_snapshot();
            self.playlist_library.capture(snapshot, true, false);
            if !self.playlist_library.unsaved_playlist_ids().is_empty() {
                self.show_dialog(Dialog::SwitchCollectionDrafts(source, id), window, cx);
                return;
            }
        }
        let result = self.prepare_collection_switch().and_then(|()| PlaylistLibrary::open_for_switch(id));
        match result {
            Ok(next) => {
                self.stop(window, cx);
                if let Err(err) = self.playlist_library.finish_temporary() {
                    self.osd(format!("Could not close temporary collection: {err}"), cx);
                    return;
                }
                self.park_collection_workspace_history();
                self.playlist_library = next;
                self.restore_playlist_workspace(window, cx);
            }
            Err(err) => {
                log::warn!("Could not switch collection {id}: {err}");
                self.osd(format!("Could not switch collection - {err}"), cx);
            }
        }
    }

    pub(super) fn resolve_collection_switch_drafts(
        &mut self,
        source: playlist::collections::CollectionId,
        destination: playlist::collections::CollectionId,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.playlist_library.collection_id() != Some(source) {
            self.close_dialog(window, cx);
            self.osd("The collection has changed. Choose the destination again.", cx);
            return;
        }
        if self.playlist_library.has_deferred_restore_undo() || self.reject_pending_history_edit(cx) {
            self.osd("Undo or Redo is waiting for confirmation from the other collection", cx);
            return;
        }
        if !self.playlist_library.writable || self.playlist_library.is_temporary() {
            self.osd("The current collection is not writable", cx);
            return;
        }
        if !save {
            self.close_dialog(window, cx);
            self.discard_and_switch_collection_workspace(destination, window, cx);
            return;
        }
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, true, false);
        for id in self.playlist_library.unsaved_playlist_ids() {
            match self.playlist_library.save_switch_draft(id) {
                Ok(record) => {
                    if self.playlist_library.active_playlist_id() == Some(id) {
                        self.reconcile_saved_draft_history(record.as_ref());
                    } else {
                        let mut boundary = playlist::HistoryBoundary::default();
                        if let Some((_, _, _, history)) =
                            self.parked_playlist_history.iter_mut().find(|(owner, ..)| *owner == id)
                        {
                            boundary = history.reconcile_saved_draft_deletion(record.as_ref());
                        }
                        self.apply_history_boundary(boundary);
                    }
                }
                Err(err) => {
                    self.osd(format!("Could not save all playlists - {err}"), cx);
                    self.collection_panel.invalidate_media_previews();
                    cx.notify();
                    return;
                }
            }
        }
        self.enforce_history_budget();
        self.collection_panel.invalidate_media_previews();
        self.close_dialog(window, cx);
        self.switch_collection_workspace(destination, window, cx);
    }

    /// Explicit Discard and switch action. Do not park history from the
    /// discarded workspace: it can contain commands referring to draft items.
    pub(super) fn discard_and_switch_collection_workspace(
        &mut self,
        id: crate::playlist::collections::CollectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, true, false);
        match self.playlist_library.prepare_discard_switch(id) {
            Ok(next) => {
                self.stop_after_playlist_save(window, cx);
                if let Some(source) = self.playlist_library.collection_id() {
                    self.closed_collection_history.retain(|(owner, _)| *owner != source);
                }
                self.parked_playlist_history.clear();
                self.playlist.clear_reorder_history();
                self.playlist_library = next;
                self.restore_playlist_workspace(window, cx);
            }
            Err(err) => self.osd(format!("Could not switch collection - {err}"), cx),
        }
    }

    pub(super) fn switch_temporary_workspace(
        &mut self,
        recover: Option<crate::playlist::collections::CollectionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result = self.prepare_collection_switch().and_then(|()| match recover {
            Some(id) => PlaylistLibrary::recover_for_switch(id),
            None => PlaylistLibrary::temporary_for_switch(),
        });
        match result {
            Ok(mut next) => {
                self.stop(window, cx);
                if let Err(err) = self.playlist_library.finish_temporary() {
                    if recover.is_none() {
                        let _ = next.close_temporary();
                    }
                    self.osd(format!("Could not close temporary collection: {err}"), cx);
                    return;
                }
                self.park_collection_workspace_history();
                self.playlist_library = next;
                self.restore_playlist_workspace(window, cx);
            }
            Err(err) => self.osd(format!("Could not open temporary collection: {err}"), cx),
        }
    }

    pub(super) fn promote_collection_workspace(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot, true, true);
        match self.playlist_library.promote_session(&crate::settings::config_dir(), name) {
            Ok(()) => {
                self.refresh_collection_thumbnail_quality();
                // Promotion replaces the collection storage and its transaction domain.
                self.parked_playlist_history.clear();
                self.playlist.clear_reorder_history();
                self.close_dialog(window, cx);
            }
            Err(err) => self.osd(format!("Could not save temporary collection: {err}"), cx),
        }
    }

    pub(super) fn create_collection_workspace(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let result = self.prepare_collection_switch().map_err(anyhow::Error::from).and_then(|()| {
            let context = crate::commands::CommandContext { config: &crate::settings::config_dir() };
            crate::commands::dispatch(&context, crate::commands::CreateCollection { name })
        });
        match result {
            Ok(id) => {
                self.close_dialog(window, cx);
                self.switch_collection_workspace(id, window, cx);
            }
            Err(err) => self.osd(format!("Could not create collection: {err:#}"), cx),
        }
    }

    pub(super) fn rename_collection_workspace(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        match self.playlist_library.rename_collection(&crate::settings::config_dir(), name) {
            Ok(()) => self.close_dialog(window, cx),
            Err(err) => self.osd(format!("Could not rename collection: {err}"), cx),
        }
    }

    pub(super) fn edit_collection_order(&mut self, delta: Option<isize>, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if let Err(err) = self.playlist_library.edit_collection_index(&crate::settings::config_dir(), delta) {
            self.osd(format!("Could not update collection index: {err}"), cx);
        }
        cx.notify();
    }

    pub(super) fn delete_collection_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let result = self
            .prepare_collection_switch()
            .and_then(|()| self.playlist_library.remove_collection(&crate::settings::config_dir()));
        match result {
            Ok(next) => {
                self.close_dialog(window, cx);
                self.stop(window, cx);
                self.playlist_library = next;
                self.restore_playlist_workspace(window, cx);
            }
            Err(err) => self.osd(format!("Could not delete collection: {err}"), cx),
        }
    }

    /// Called only after the authoritative playlist operation succeeds. The
    /// cache is optional: contention or missing records must never undo it.
    fn transfer_playlist_thumbnail_records(
        &self,
        source: Option<playlist::collections::PlaylistId>,
        destination: Option<playlist::collections::PlaylistId>,
        pairs: impl IntoIterator<Item = (usize, playlist::collections::PlaylistItemId)>,
        cx: &mut Context<Self>,
    ) {
        use playlist::collections::thumbnail_cache::{Selection, TransferEntry, transfer_entries};
        let (Some(source), Some(destination)) = (source, destination) else {
            return;
        };
        if source == destination {
            return;
        }
        let entries: Vec<_> = pairs
            .into_iter()
            .filter_map(|(index, destination)| {
                let item = self.playlist.items.get(index)?;
                let MediaSource::File(path) = &item.source else {
                    return None;
                };
                let selection = if let Some(key) = super::playlist_thumbnails::Key::new(item, &self.settings) {
                    key.selection(key.representative_time(&self.settings, item.duration?, item.thumbnail_selection))
                } else if item.video_stream.is_none() {
                    Selection {
                        path: path.clone(),
                        stream: item.audio_stream?,
                        count: 0,
                        width: 240,
                        height: 135,
                        frame_sampling: FrameSampling::Fast,
                        target: 0.0,
                    }
                } else {
                    return None;
                };
                Some(TransferEntry { source: item.persistent_id, destination, selection })
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        let directory = self.settings.thumbnail_cache_dir();
        let executor = cx.background_executor().clone();
        let task = cx.background_executor().spawn(async move {
            let mut delays = CACHE_TRANSFER_RETRY_MS.into_iter();
            loop {
                match transfer_entries(&directory, source, destination, &entries) {
                    Ok(count) => break count,
                    Err(err) => {
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            && let Some(delay) = delays.next()
                        {
                            executor.timer(Duration::from_millis(delay)).await;
                            continue;
                        }
                        log::debug!("could not transfer playlist thumbnail cache: {err}");
                        break 0;
                    }
                }
            }
        });
        cx.spawn(async move |this, cx| {
            if task.await > 0 {
                let _ = this.update(cx, |v, cx| {
                    v.collection_panel.invalidate_media_previews();
                    v.playlist_previews.invalidate_read_cache();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn copy_playlist_items_to(&mut self, target: usize, ids: &[u64], cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let ids: std::collections::HashSet<_> = ids.iter().copied().collect();
        let indices: Vec<_> = self
            .playlist
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| ids.contains(&item.id).then_some(i))
            .collect();
        if indices.len() != ids.len() {
            self.osd("Playlist selection changed; retry copying", cx);
            return;
        }
        let snapshot = self.playlist_snapshot();
        match self.playlist_library.copy_items(target, &snapshot, &indices) {
            Ok(count) => {
                let destination = self.playlist_library.playlist_id_at(target);
                let copied_ids = destination
                    .and_then(|id| self.playlist_library.playlist_browse_snapshot(id))
                    .and_then(|snapshot| snapshot.ids.get(snapshot.ids.len().checked_sub(count)?..))
                    .unwrap_or_default()
                    .to_vec();
                self.transfer_playlist_thumbnail_records(
                    self.playlist_library.active_playlist_id(),
                    destination,
                    indices.iter().copied().zip(copied_ids),
                    cx,
                );
                self.osd(format!("Copied {count} playlist items"), cx);
            }
            Err(err) => self.osd(format!("Could not confirm playlist copy: {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn move_playlist_items_to(
        &mut self,
        target: usize,
        ids: &[u64],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let selected: std::collections::HashSet<_> = ids.iter().copied().collect();
        let indices: Vec<_> = self
            .playlist
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| selected.contains(&item.id).then_some(i))
            .collect();
        if indices.len() != selected.len() {
            self.osd("Playlist selection changed; retry moving", cx);
            return;
        }
        // Avoid stopping playback before a move is confirmed durable.
        if self.playlist.current.is_some_and(|i| indices.contains(&i)) {
            self.osd("Cannot move the selected items because one of them is currently open for playback.", cx);
            return;
        }
        let snapshot = self.playlist_snapshot();
        match self.playlist_library.move_items(target, &snapshot, &indices) {
            Ok(count) => {
                let destination = self.playlist_library.playlist_id_at(target);
                self.transfer_playlist_thumbnail_records(
                    self.playlist_library.active_playlist_id(),
                    destination,
                    indices.iter().map(|&i| (i, snapshot.ids[i])),
                    cx,
                );
                self.remove_playlist_items_from_view(ids, false, window, cx);
                self.osd(format!("Moved {count} playlist items"), cx);
            }
            Err(err) => self.osd(format!("Could not confirm playlist move: {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn queue_items_to_collection(
        &mut self,
        collection: crate::playlist::collections::CollectionId,
        target: crate::playlist::collections::PlaylistId,
        ids: &[u64],
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let selected: std::collections::HashSet<_> = ids.iter().copied().collect();
        let indices: Vec<_> = self
            .playlist
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| selected.contains(&item.id).then_some(i))
            .collect();
        if indices.len() != selected.len() {
            self.osd("Playlist selection changed; retry copying", cx);
            return;
        }
        match PlaylistLibrary::queue_item_copy(
            &crate::settings::config_dir(),
            collection,
            target,
            &self.playlist_snapshot(),
            &indices,
        ) {
            Ok((request_id, copied_ids)) => {
                self.playlist_library.record_remote_item_copy(collection, target, request_id);
                self.enforce_history_budget();
                self.transfer_playlist_thumbnail_records(
                    self.playlist_library.active_playlist_id(),
                    Some(target),
                    indices.iter().copied().zip(copied_ids),
                    cx,
                );
                self.osd(format!("Queued {} items for copying to destination playlist", indices.len()), cx);
            }
            Err(err) => self.osd(format!("Could not queue item copy: {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn queue_move_items_to_collection(
        &mut self,
        collection: crate::playlist::collections::CollectionId,
        target: crate::playlist::collections::PlaylistId,
        ids: &[u64],
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let selected: std::collections::HashSet<_> = ids.iter().copied().collect();
        let indices: Vec<_> = self
            .playlist
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| selected.contains(&item.id).then_some(i))
            .collect();
        if indices.len() != selected.len() || indices.is_empty() {
            self.osd("The selected items have changed; select them again.", cx);
            return;
        }
        if self.playlist.current.is_some_and(|i| indices.contains(&i)) {
            self.osd("Cannot move the selected items because one of them is currently open for playback.", cx);
            return;
        }
        let snapshot = self.playlist_snapshot();
        match self.playlist_library.queue_item_move_recorded(collection, target, &snapshot, &indices) {
            Ok(()) => {
                self.enforce_history_budget();
                // Cache prepopulation is optional and is not a move receipt.
                // Keep the source records for cancellation and recovery.
                self.transfer_playlist_thumbnail_records(
                    self.playlist_library.active_playlist_id(),
                    Some(target),
                    indices.iter().map(|&i| (i, snapshot.ids[i])),
                    cx,
                );
                self.osd("Move requested. The original items will remain until the destination confirms the move.", cx)
            }
            Err(err) => self.osd(format!("Could not request the move: {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn queue_playlist_to_collection(
        &mut self,
        id: crate::playlist::collections::CollectionId,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let result = PlaylistLibrary::queue_playlist_copy_with_result(
            &crate::settings::config_dir(),
            id,
            self.playlist_library.name(),
            true,
            self.playlist_snapshot(),
        );
        match result {
            Ok(result) => {
                let destination = result.manifest.id;
                let ids: Vec<_> = result.manifest.entries.iter().map(|entry| entry.id).collect();
                let history = self.playlist_library.record_remote_copy(&result);
                self.enforce_history_budget();
                self.transfer_playlist_thumbnail_records(
                    self.playlist_library.active_playlist_id(),
                    Some(destination),
                    ids.into_iter().enumerate(),
                    cx,
                );
                if let Err(err) = history {
                    self.osd(format!("Playlist copy queued, but could not record Undo - {err}"), cx);
                } else {
                    self.osd("Playlist copy queued for the destination collection", cx);
                }
            }
            Err(err) => self.osd(format!("Could not queue playlist copy: {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn transfer_inactive_playlist(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        source: playlist::collections::PlaylistId,
        destination: playlist::collections::CollectionId,
        moving: bool,
        queued: bool,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if self.playlist_library.collection_id() != collection
            || collection == Some(destination)
            || self.playlist_library.active_playlist_id() == Some(source)
        {
            self.osd("Could not transfer playlist - the source selection changed", cx);
            return;
        }
        let Some(index) = self.playlist_library.playlist_index(source) else {
            self.osd("Could not transfer playlist - it no longer exists", cx);
            return;
        };
        let name = self.playlist_library.slots[index].name.clone();
        let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(source).cloned() else { return };
        if moving {
            match PlaylistLibrary::open_for_switch(destination) {
                Ok(mut target) => match self.playlist_library.move_inactive_playlist_recorded(source, &mut target) {
                    Ok(result) => {
                        let name = result.after.name;
                        self.invalidate_parked_playlist_history(source);
                        self.enforce_history_budget();
                        self.collection_panel.invalidate_media_previews();
                        self.playlist_previews.invalidate_read_cache();
                        self.osd(format!("Moved playlist '{name}'"), cx);
                    }
                    Err(err) => self.osd(format!("Could not move playlist '{name}' - {err}"), cx),
                },
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    match self.playlist_library.queue_playlist_move_recorded(source, destination, &snapshot) {
                        Ok(()) => {
                            self.enforce_history_budget();
                            self.osd(format!("Move requested for playlist '{name}'. The original will remain until the destination confirms the move."), cx);
                        }
                        Err(err) => self.osd(format!("Could not request move of playlist '{name}' - {err}"), cx),
                    }
                }
                Err(err) => self.osd(format!("Could not move playlist '{name}' - {err}"), cx),
            }
        } else {
            let result = if queued {
                PlaylistLibrary::queue_playlist_copy_with_result(
                    &crate::settings::config_dir(),
                    destination,
                    &name,
                    true,
                    snapshot.clone(),
                )
                .map(|result| (result, true))
            } else {
                PlaylistLibrary::copy_or_queue_playlist(
                    &crate::settings::config_dir(),
                    destination,
                    &name,
                    true,
                    snapshot.clone(),
                )
            };
            match result {
                Ok((result, queued)) => {
                    let id = result.manifest.id;
                    let ids: Vec<_> = result.manifest.entries.iter().map(|entry| entry.id).collect();
                    let history = self.playlist_library.record_remote_copy(&result);
                    self.enforce_history_budget();
                    self.copy_inactive_thumbnail_records(source, id, &snapshot, &ids, cx);
                    if let Err(err) = history {
                        self.osd(format!("Copied playlist '{name}', but could not record Undo - {err}"), cx);
                        return;
                    }
                    self.osd(
                        if queued {
                            format!("Playlist '{name}' queued for copying")
                        } else {
                            format!("Copied playlist '{name}'")
                        },
                        cx,
                    );
                }
                Err(err) => self.osd(format!("Could not copy playlist '{name}' - {err}"), cx),
            }
        }
        cx.notify();
    }

    fn copy_inactive_thumbnail_records(
        &self,
        source: playlist::collections::PlaylistId,
        destination: playlist::collections::PlaylistId,
        snapshot: &playlist::session::Snapshot,
        ids: &[playlist::collections::PlaylistItemId],
        cx: &mut Context<Self>,
    ) {
        let items: Vec<_> = snapshot
            .ids
            .iter()
            .zip(ids)
            .zip(&snapshot.sources)
            .filter_map(|((&old, &new), media)| match media {
                MediaSource::File(path) => Some((old, new, path.clone())),
                _ => None,
            })
            .collect();
        let directory = self.settings.thumbnail_cache_dir();
        let executor = cx.background_executor().clone();
        let task = cx.background_executor().spawn(async move {
            let mut delays = CACHE_TRANSFER_RETRY_MS.into_iter();
            loop {
                match playlist::collections::thumbnail_cache::transfer_mapped_entries(
                    &directory,
                    source,
                    destination,
                    &items,
                ) {
                    Ok(count) => break count,
                    Err(err) => {
                        if err.kind() == std::io::ErrorKind::WouldBlock
                            && let Some(delay) = delays.next()
                        {
                            executor.timer(Duration::from_millis(delay)).await;
                            continue;
                        }
                        log::debug!("Could not copy playlist thumbnail records: {err}");
                        break 0;
                    }
                }
            }
        });
        cx.spawn(async move |this, cx| {
            if task.await > 0 {
                let _ = this.update(cx, |v, cx| {
                    v.collection_panel.invalidate_media_previews();
                    v.playlist_previews.invalidate_read_cache();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn copy_playlist_to_collection(
        &mut self,
        id: crate::playlist::collections::CollectionId,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if self.playlist_library.collection_id() == Some(id) {
            return;
        }
        let snapshot = self.playlist_snapshot();
        let result = PlaylistLibrary::copy_or_queue_playlist(
            &crate::settings::config_dir(),
            id,
            self.playlist_library.name(),
            true,
            snapshot,
        );
        match result {
            Ok((result, queued)) => {
                let ids: Vec<_> = result.manifest.entries.iter().map(|entry| entry.id).collect();
                let name = result.manifest.name.clone();
                let destination = Some(result.manifest.id);
                let history = self.playlist_library.record_remote_copy(&result);
                self.enforce_history_budget();
                self.transfer_playlist_thumbnail_records(
                    self.playlist_library.active_playlist_id(),
                    destination,
                    ids.into_iter().enumerate(),
                    cx,
                );
                match history {
                    Ok(()) if queued => self.osd(format!("Playlist '{name}' queued for copying"), cx),
                    Ok(()) => self.osd(format!("Copied playlist: {name}"), cx),
                    Err(err) => self.osd(format!("Copied playlist '{name}', but could not record Undo - {err}"), cx),
                }
            }
            Err(err) => self.osd(format!("Could not copy playlist - {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn move_playlist_to_collection(
        &mut self,
        id: crate::playlist::collections::CollectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if self.playlist_library.collection_id() == Some(id) {
            return;
        }
        let snapshot = self.playlist_snapshot();
        let source = self.playlist_library.active_playlist_id();
        let result = match PlaylistLibrary::open_for_switch(id) {
            Ok(mut target) => self.playlist_library.move_playlist_recorded(&mut target, &snapshot),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                match source
                    .ok_or_else(|| std::io::Error::other("The playlist no longer exists"))
                    .and_then(|source| self.playlist_library.queue_playlist_move_recorded(source, id, &snapshot))
                {
                    Ok(()) => {
                        self.enforce_history_budget();
                        self.osd(format!("Move requested for playlist '{}'. Switch to another playlist in '{}' to finish the move after it is received.", self.playlist_library.name(), self.playlist_library.collection_label()), cx);
                    }
                    Err(err) => self.osd(format!("Could not request the playlist move: {err}"), cx),
                }
                cx.notify();
                return;
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(result) => {
                let name = result.after.name;
                self.stop_after_playlist_save(window, cx);
                if let Some(source) = source {
                    self.invalidate_parked_playlist_history(source);
                }
                self.restore_playlist_workspace_with_target(None, window, cx);
                self.osd(format!("Moved playlist: {name}"), cx);
            }
            Err(err) => self.osd(format!("Could not confirm playlist move: {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn switch_playlist_workspace(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index == self.playlist_library.active || index >= self.playlist_library.slots.len() {
            return;
        }
        self.stop(window, cx);
        self.park_active_playlist_history();
        self.playlist_library.switch(index);
        self.restore_playlist_workspace_with_target(None, window, cx);
    }

    pub(super) fn delete_playlist_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if !self.playlist_library.can_delete() {
            return;
        }
        self.close_dialog(window, cx);
        self.stop(window, cx);
        let name = self.playlist_library.name().to_owned();
        let deleted = self.playlist_library.active_playlist_id();
        let Some(target) = deleted else { return };
        let snapshot = self.playlist_library.snapshot().clone();
        let draft_context = self.playlist_library.draft_history_context().map(|ids| ids.to_vec());
        let boundary = playlist::HistoryBoundary::lost_owner(
            self.playlist.history_sequence(false),
            self.playlist.history_sequence(true),
        );
        match self.playlist_library.delete_playlist_recorded(target) {
            Ok(true) => {
                if self.playlist_library.collection_history_can_restore(target) {
                    if let Some(history) = self.playlist.park_history(draft_context.as_deref()) {
                        self.parked_playlist_history.retain(|(id, ..)| *id != target);
                        self.parked_playlist_history.push_back((target, name.clone(), snapshot, history));
                    } else {
                        self.apply_history_boundary(boundary);
                    }
                } else {
                    self.invalidate_parked_playlist_history(target);
                    self.apply_history_boundary(boundary);
                }
                self.restore_playlist_workspace_with_target(None, window, cx);
            }
            Ok(false) => {}
            Err(err) => self.osd(format!("Could not delete playlist ‘{name}’ - {err}"), cx),
        }
    }

    pub(super) fn delete_inactive_playlist_workspace(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        id: playlist::collections::PlaylistId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if self.playlist_library.collection_id() != collection {
            self.close_dialog(window, cx);
            self.osd("Could not delete playlist - the collection changed", cx);
            return;
        }
        let name = self.playlist_library.playlist_browse_name(id).unwrap_or("Unavailable playlist").to_owned();
        if self.playlist_library.active_playlist_id() == Some(id) {
            self.close_dialog(window, cx);
            self.osd("Could not delete playlist - it is now active", cx);
            return;
        }
        match self.playlist_library.delete_playlist_recorded(id) {
            Ok(true) => {
                if !self.playlist_library.collection_history_can_restore(id) {
                    self.invalidate_parked_playlist_history(id);
                }
                self.enforce_history_budget();
                if self.collection_panel.selected == Some(id) {
                    self.collection_panel.selected = self.playlist_library.active_playlist_id();
                }
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                self.close_dialog(window, cx);
                self.osd(format!("Playlist '{name}' moved to Recycle Bin"), cx);
            }
            Ok(false) => {}
            Err(err) => {
                self.close_dialog(window, cx);
                self.osd(format!("Could not delete playlist '{name}' - {err}"), cx);
            }
        }
        cx.notify();
    }

    pub(super) fn name_playlist_workspace(
        &mut self,
        name: String,
        rename: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if !self.playlist_library.valid_name(&name, rename) {
            self.osd("Choose a unique playlist name", cx);
            return;
        }
        self.close_dialog(window, cx);
        if rename {
            let before = self.playlist_library.name().to_owned();
            match self.playlist_library.rename_active_recorded(&before, &name) {
                Ok(true) => {
                    if let Some(playlist) = self.playlist_library.active_playlist_id() {
                        self.playlist.record_playlist_rename(crate::playlist::PlaylistRenameHistory {
                            playlist,
                            before,
                            after: name.trim().to_owned(),
                        });
                        self.enforce_history_budget();
                    }
                    self.collection_panel.invalidate_media_previews();
                }
                Ok(false) => {}
                Err(err) => self.osd(format!("Could not rename playlist - {err}"), cx),
            }
        } else {
            self.stop(window, cx);
            self.park_active_playlist_history();
            if let Err(err) = self.playlist_library.create_recorded(name) {
                self.osd(format!("Could not create playlist - {err}"), cx);
            }
            self.restore_playlist_workspace_with_target(None, window, cx);
        }
        cx.notify();
    }

    pub(super) fn rename_inactive_playlist_workspace(
        &mut self,
        id: playlist::collections::PlaylistId,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let parked = self
            .parked_playlist_history
            .iter()
            .find(|(owner, ..)| *owner == id)
            .map(|(_, name, snapshot, history)| (name.as_str(), snapshot, history));
        match self.playlist_library.rename_inactive_recorded(id, name, parked) {
            Ok(Some((name, snapshot, history))) => {
                self.parked_playlist_history.retain(|(owner, ..)| *owner != id);
                self.parked_playlist_history.push_back((id, name, snapshot, history));
                self.enforce_history_budget();
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                self.close_dialog(window, cx);
            }
            Ok(None) => self.close_dialog(window, cx),
            Err(err) => self.osd(format!("Could not rename playlist - {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn duplicate_playlist_workspace(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if !self.playlist_library.writable {
            self.osd("Playlist state is not writable in this window", cx);
            return;
        }
        if !self.playlist_library.valid_name(&name, false) {
            self.osd("Choose a unique playlist name", cx);
            return;
        }
        let source = self.playlist_library.active_playlist_id();
        let snapshot = self.playlist_snapshot();
        self.playlist_library.capture(snapshot.clone(), true, false);
        self.park_active_playlist_history();
        if let Err(err) = self.playlist_library.duplicate_active_recorded(name, snapshot) {
            self.resume_active_playlist_history();
            self.osd(format!("Could not duplicate playlist - {err}"), cx);
            return;
        }
        {
            let ids = self.playlist_library.snapshot().ids.clone();
            self.transfer_playlist_thumbnail_records(
                source,
                self.playlist_library.active_playlist_id(),
                ids.into_iter().enumerate(),
                cx,
            );
        }
        self.playlist.clear_reorder_history();
        self.enforce_history_budget();
        // The live queue is now the duplicate, without restarting playback.
        for (item, id) in self.playlist.items.iter_mut().zip(&self.playlist_library.snapshot().ids) {
            item.persistent_id = *id;
        }
        self.close_dialog(window, cx);
        self.collection_panel.invalidate_media_previews();
        self.playlist_previews.invalidate_read_cache();
        self.osd("Playlist duplicated", cx);
        cx.notify();
    }

    pub(super) fn duplicate_inactive_playlist_workspace(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        source: playlist::collections::PlaylistId,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if self.playlist_library.collection_id() != collection {
            self.osd("Could not duplicate playlist - the collection changed", cx);
            return;
        }
        let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(source).cloned() else {
            self.osd("Could not duplicate playlist - it no longer exists", cx);
            return;
        };
        let source_name = self.playlist_library.playlist_browse_name(source).unwrap_or_default().to_owned();
        match self.playlist_library.duplicate_inactive(source, name) {
            Ok(destination) => {
                let ids = self
                    .playlist_library
                    .playlist_browse_snapshot(destination)
                    .map(|target| target.ids.clone())
                    .unwrap_or_default();
                self.copy_inactive_thumbnail_records(source, destination, &snapshot, &ids, cx);
                self.enforce_history_budget();
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                self.close_dialog(window, cx);
                self.osd(format!("Playlist '{source_name}' duplicated as '{name}'"), cx);
            }
            Err(err) => self.osd(format!("Could not duplicate playlist '{source_name}' - {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn export_inactive_playlist(&mut self, id: playlist::collections::PlaylistId, cx: &mut Context<Self>) {
        let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(id).cloned() else {
            self.osd("Could not export playlist - it no longer exists", cx);
            return;
        };
        if snapshot.sources.is_empty() {
            self.osd("The playlist is empty", cx);
            return;
        }
        let dir = self.settings.last_dir.clone().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let rx = cx.prompt_for_new_path(&dir, Some("playlist.m3u"));
        let cfg = self.engine_config();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = rx.await {
                let output = path.clone();
                let result = executor
                    .spawn(async move {
                        let mut exported = Playlist::new(RepeatMode::Off, false);
                        exported.add(snapshot.sources);
                        for (i, item) in exported.items.iter_mut().enumerate() {
                            item.custom_title = snapshot.custom_titles.get(&i).cloned();
                            if let Some(metadata) = engine::probe::cached_playlist(&item.source, &cfg) {
                                item.title = metadata.title;
                                item.artist = metadata.artist;
                                item.duration = (metadata.duration.is_finite() && metadata.duration > 0.0)
                                    .then_some(metadata.duration);
                            }
                        }
                        exported.save_m3u(&output)
                    })
                    .await;
                let _ = this.update(cx, |v, cx| match result {
                    Ok(()) => v.osd(format!("Playlist exported: {}", path.display()), cx),
                    Err(err) => v.osd(format!("Could not export playlist - {err}"), cx),
                });
            }
        })
        .detach();
    }

    fn invalidate_parked_playlist_history(&mut self, playlist: playlist::collections::PlaylistId) {
        let mut boundary = playlist::HistoryBoundary::default();
        self.parked_playlist_history.retain(|(id, _, _, history)| {
            let affected = *id == playlist || history.references_restore_destination(playlist);
            if affected {
                boundary.merge(playlist::HistoryBoundary::lost_owner(
                    history.history_sequence(false),
                    history.history_sequence(true),
                ));
            }
            !affected
        });
        self.apply_history_boundary(boundary);
    }

    // A partial purge changes the exact item set required by deletion replay.
    // Treat it like expiry, but preserve the contiguous newer history.
    fn prune_changed_trash_history(&mut self, deletion: uuid::Uuid) {
        let mut boundary = self.playlist.expired_deletion_boundary(deletion);
        boundary.merge(self.playlist_library.collection_deletion_boundary(deletion));
        for (_, _, _, history) in &self.parked_playlist_history {
            boundary.merge(history.expired_deletion_boundary(deletion));
        }
        self.apply_history_boundary(boundary);
    }

    fn reconcile_saved_draft_history(&mut self, record: Option<&playlist::collections::trash::TrashRecord>) {
        let boundary = self.playlist.reconcile_saved_draft_deletion(record);
        self.apply_history_boundary(boundary);
    }

    pub(super) fn apply_history_boundary(&mut self, boundary: playlist::HistoryBoundary) {
        self.playlist.prune_history_boundary(boundary);
        self.playlist_library.prune_collection_history_boundary(boundary);
        for (_, _, _, history) in &mut self.parked_playlist_history {
            history.prune_history_boundary(boundary);
        }
        self.parked_playlist_history.retain(|(_, _, _, history)| !history.is_empty());
    }

    pub(super) fn invalidate_untracked_playlist_edit(&mut self) {
        let boundary = self.playlist.record_untracked_content_edit();
        self.apply_history_boundary(boundary);
        self.enforce_history_budget();
    }

    fn discard_active_history_branch(&mut self, redo: bool) {
        let boundary = playlist::HistoryBoundary::lost_branch(self.playlist.history_sequence(redo), redo);
        self.apply_history_boundary(boundary);
    }

    fn invalidate_parked_deletion_history(&mut self, deletion: uuid::Uuid) {
        let mut boundary = self.playlist_library.collection_deletion_boundary(deletion);
        self.parked_playlist_history.retain(|(_, _, _, history)| {
            let affected = history.references_deletion(deletion);
            if affected {
                boundary.merge(playlist::HistoryBoundary::lost_owner(
                    history.history_sequence(false),
                    history.history_sequence(true),
                ));
            }
            !affected
        });
        self.apply_history_boundary(boundary);
    }

    /// Snapshot undo/redo cache references on the UI thread, before maintenance.
    /// A future compactor must also protect live manifests, drafts, Trash and
    /// transaction journals, and coordinate with every other writable instance.
    #[allow(dead_code)] // Consumed by the compaction phase.
    pub(super) fn history_cache_protection(&self) -> playlist::HistoryCacheProtection {
        let mut protection = playlist::HistoryCacheProtection::default();
        if let Some(owner) = self.playlist_library.active_playlist_id() {
            self.playlist.collect_cache_protection(owner, &mut protection);
        }
        for (owner, _, _, history) in &self.parked_playlist_history {
            history.collect_cache_protection(*owner, &mut protection);
        }
        for (_, parked) in &self.closed_collection_history {
            for (owner, _, _, history) in &parked.playlists {
                history.collect_cache_protection(*owner, &mut protection);
            }
        }
        protection
    }

    /// Local roots only. Other processes, disk manifests, Trash and journals
    /// are not covered by this snapshot; missing references remain unresolved.
    #[allow(dead_code)]
    pub(super) fn local_cache_protection(&self) -> playlist::HistoryCacheProtection {
        let mut protection = self.history_cache_protection();
        self.playlist_library.collect_workspace_cache_protection(&mut protection);
        if let Some(owner) = self.playlist_library.active_playlist_id() {
            protection.items.extend(self.playlist.items.iter().map(|item| (owner, item.persistent_id)));
        }
        for (owner, _, snapshot, _) in &self.parked_playlist_history {
            protection.items.extend(snapshot.ids.iter().map(|&id| (*owner, id)));
        }
        protection
    }

    fn invalidate_redo_after_new_edit(&mut self) {
        if playlist::session::invalidate_global_redo(
            &mut self.last_history_edit,
            &mut self.playlist,
            &mut self.playlist_library,
            self.parked_playlist_history.iter_mut().map(|(_, _, _, history)| history),
        ) {
            self.parked_playlist_history.retain(|(_, _, _, history)| !history.is_empty());
            for (_, parked) in &mut self.closed_collection_history {
                parked.clear_redo();
            }
            self.closed_collection_history.retain(|(_, parked)| !parked.is_empty());
        }
    }

    fn prune_unreachable_parked_history(&mut self) {
        loop {
            let mut boundary = playlist::HistoryBoundary::default();
            let before = self.parked_playlist_history.len();
            let library = &self.playlist_library;
            self.parked_playlist_history.retain(|(id, _, _, history)| {
                let keep = match library.playlist_browse_snapshot(*id) {
                    Some(_) => true,
                    None => library.collection_history_can_restore(*id),
                };
                if !keep {
                    boundary.merge(playlist::HistoryBoundary::lost_owner(
                        history.history_sequence(false),
                        history.history_sequence(true),
                    ));
                }
                keep
            });
            if before == self.parked_playlist_history.len() {
                break;
            }
            self.apply_history_boundary(boundary);
        }
    }

    /// One shared estimated memory budget for active, parked and collection history.
    /// Evict chronological endpoints globally, never whole owners by recency.
    pub(super) fn enforce_history_budget(&mut self) {
        // Do not evict a command while its outcome is owned by another instance.
        if self.playlist_library.has_pending_remote_history() {
            return;
        }
        self.invalidate_redo_after_new_edit();
        self.prune_unreachable_parked_history();
        let budget = playlist::HISTORY_BUDGET_BYTES;
        // Closed collections are not executable history owners. Discard their
        // oldest cached workspace first rather than keeping storage locks or
        // allowing the cache to grow beyond the existing window budget.
        while self.estimated_history_bytes() > budget && !self.closed_collection_history.is_empty() {
            self.closed_collection_history.pop_front();
        }
        if self.estimated_history_bytes() <= budget {
            return;
        }
        self.shrink_history_storage();
        while self.estimated_history_bytes() > budget {
            let endpoints = |redo| {
                let candidates = self
                    .playlist
                    .distant_history_sequence(redo)
                    .into_iter()
                    .chain(self.playlist_library.distant_collection_history_sequence(redo))
                    .chain(
                        self.parked_playlist_history
                            .iter()
                            .filter_map(|(_, _, _, history)| history.distant_history_sequence(redo)),
                    );
                if redo { candidates.max() } else { candidates.min() }
            };
            let undo = endpoints(false);
            let redo = endpoints(true);
            let Some(boundary) = playlist::HistoryBoundary::evict_distant(undo, redo) else { break };
            self.apply_history_boundary(boundary);
            self.prune_unreachable_parked_history();
            self.shrink_history_storage();
        }
    }

    fn estimated_history_bytes(&self) -> usize {
        let parked = &self.parked_playlist_history;
        self.playlist
            .history_bytes()
            .saturating_add(self.playlist_library.collection_history_bytes())
            .saturating_add(
                self.closed_collection_history.iter().map(|(_, parked)| parked.estimated_bytes()).sum::<usize>(),
            )
            .saturating_add(
                parked.capacity()
                    * std::mem::size_of::<(
                        playlist::collections::PlaylistId,
                        String,
                        PlaylistSnapshot,
                        playlist::ParkedPlaylistHistory,
                    )>(),
            )
            .saturating_add(
                parked
                    .iter()
                    .map(|(_, name, snapshot, history)| {
                        name.capacity() + snapshot.history_bytes() + history.estimated_bytes()
                    })
                    .sum::<usize>(),
            )
    }

    fn shrink_history_storage(&mut self) {
        self.playlist.shrink_history_storage();
        self.playlist_library.shrink_collection_history_storage();
        for (_, _, _, history) in &mut self.parked_playlist_history {
            history.shrink_history_storage();
        }
        self.parked_playlist_history.retain(|(_, _, _, history)| !history.is_empty());
        self.parked_playlist_history.shrink_to_fit();
    }

    fn park_active_playlist_history(&mut self) {
        let Some(id) = self.playlist_library.active_playlist_id() else { return };
        self.parked_playlist_history.retain(|(key, ..)| *key != id);
        let boundary = playlist::HistoryBoundary::lost_owner(
            self.playlist.history_sequence(false),
            self.playlist.history_sequence(true),
        );
        if let Some(history) = self.playlist.park_history(self.playlist_library.draft_history_context()) {
            self.parked_playlist_history.push_back((
                id,
                self.playlist_library.name().to_owned(),
                self.playlist_library.snapshot().clone(),
                history,
            ));
            self.enforce_history_budget();
        } else {
            self.apply_history_boundary(boundary);
        }
    }

    /// Explicit artwork is not a content-history command. Refresh only that
    /// field, leaving the other snapshot checks intact.
    pub(super) fn refresh_parked_playlist_artwork(
        &mut self,
        id: playlist::collections::PlaylistId,
        previous: Option<playlist::collections::artwork::PlaylistArtwork>,
    ) {
        let Some(current) = self.playlist_library.playlist_browse_snapshot(id) else { return };
        if let Some((_, _, snapshot, _)) = self.parked_playlist_history.iter_mut().find(|(owner, ..)| *owner == id) {
            if snapshot.artwork == previous {
                snapshot.artwork = current.artwork.clone();
            }
        }
        self.enforce_history_budget();
    }

    pub(super) fn refresh_parked_playlist_quality(
        &mut self,
        id: playlist::collections::PlaylistId,
        previous: Option<playlist::collections::thumbnail_quality::ThumbnailOverrides>,
    ) {
        let Some(current) = self.playlist_library.playlist_browse_snapshot(id) else { return };
        if let Some((_, _, snapshot, _)) = self.parked_playlist_history.iter_mut().find(|(owner, ..)| *owner == id) {
            if Some(snapshot.thumbnail_quality) == previous {
                snapshot.thumbnail_quality = current.thumbnail_quality;
            }
        }
        self.enforce_history_budget();
    }

    fn resume_active_playlist_history(&mut self) {
        let Some(id) = self.playlist_library.active_playlist_id() else { return };
        let Some(index) = self.parked_playlist_history.iter().position(|(key, ..)| *key == id) else { return };
        let Some((_, name, mut previous, history)) = self.parked_playlist_history.remove(index) else { return };
        let current = self.playlist_library.snapshot();
        // Playback position is not a content change.
        previous.current = current.current;
        previous.position = current.position;
        let boundary =
            playlist::HistoryBoundary::lost_owner(history.history_sequence(false), history.history_sequence(true));
        if name == self.playlist_library.name()
            && &previous == current
            && history.matches_draft_context(self.playlist_library.draft_history_context())
            && self.playlist.resume_history(history)
        {
            self.enforce_history_budget();
        } else {
            self.apply_history_boundary(boundary);
        }
    }

    fn park_collection_workspace_history(&mut self) {
        let Some(id) = self.playlist_library.collection_id() else { return };
        self.enforce_history_budget();
        self.park_active_playlist_history();
        self.closed_collection_history.retain(|(owner, _)| *owner != id);
        if self.parked_playlist_history.is_empty()
            && !self.playlist_library.has_collection_history(false)
            && !self.playlist_library.has_collection_history(true)
        {
            return;
        }
        if let Some(collection) = self.playlist_library.park_collection_history() {
            let parked =
                ClosedCollectionHistory { collection, playlists: std::mem::take(&mut self.parked_playlist_history) };
            if !parked.is_empty() {
                self.closed_collection_history.push_back((id, parked));
            }
        }
    }

    fn restore_playlist_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_collection_thumbnail_quality();
        self.parked_playlist_history.clear();
        if let Some(id) = self.playlist_library.collection_id()
            && let Some(index) = self.closed_collection_history.iter().position(|(owner, _)| *owner == id)
            && let Some((_, parked)) = self.closed_collection_history.remove(index)
            && self.playlist_library.resume_collection_history(parked.collection)
        {
            self.parked_playlist_history = parked.playlists;
        }
        self.restore_playlist_workspace_with_target(None, window, cx);
    }

    /// An explicit item selection must not first open the playlist's saved
    /// playback position. Switch once, then start the chosen persistent item.
    pub(super) fn play_playlist_workspace_item(
        &mut self,
        playlist: crate::playlist::collections::PlaylistId,
        item: crate::playlist::collections::PlaylistItemId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.playlist_library.playlist_index(playlist) else {
            return;
        };
        if index == self.playlist_library.active || self.playlist_library.playlist_item_index(playlist, item).is_none()
        {
            return;
        }
        self.stop(window, cx);
        self.park_active_playlist_history();
        if self.playlist_library.switch(index) {
            self.restore_playlist_workspace_with_target(Some(item), window, cx);
        }
    }

    fn restore_playlist_workspace_with_target(
        &mut self,
        target: Option<crate::playlist::collections::PlaylistItemId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_playlist_workspace_with_policy(target, true, window, cx);
    }

    fn restore_playlist_workspace_with_policy(
        &mut self,
        target: Option<crate::playlist::collections::PlaylistItemId>,
        allow_entry_playback: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_collection_thumbnail_quality();
        let snapshot = self.playlist_library.snapshot().clone();
        self.playlist.clear(); // Keep the monotonic item IDs used by asynchronous probes.
        self.playlist_selection.clear();
        self.playlist_hovered = None;
        self.playlist_previews.hover = None;
        self.armed = None;
        self.playlist.add(snapshot.sources);
        for (item, id) in self.playlist.items.iter_mut().zip(snapshot.ids) {
            item.persistent_id = id;
        }
        for (i, item) in self.playlist.items.iter_mut().enumerate() {
            item.thumbnail_selection = snapshot.thumbnail_selections.get(&i).copied();
        }
        for (i, title) in snapshot.custom_titles {
            if let Some(item) = self.playlist.items.get_mut(i) {
                item.custom_title = Some(title);
            }
        }
        self.resume_active_playlist_history();
        self.enforce_history_budget();
        self.probe_playlist(cx);
        if let Some(target) = target {
            if let Some(index) = self.playlist.items.iter().position(|item| item.persistent_id == target) {
                self.playlist_selection.single(self.playlist.items[index].id);
                self.play_index(index, window, cx);
            }
        } else if let Some(index) = snapshot.current.filter(|&i| i < self.playlist.items.len()) {
            if let Some(paused) = self.settings.playlist_entry_playback.paused().filter(|_| allow_entry_playback) {
                self.start_item_at(index, true, paused, Some(snapshot.position), window, cx);
            } else {
                // The normal stopped-playlist state preserves the saved playback cursor.
                self.playlist.current = Some(index);
            }
        }
        if let Err(err) = self.playlist_library.flush() {
            self.osd(format!("Could not save playlists: {err}"), cx);
        }
        cx.notify();
    }

    pub fn close_state(&mut self) {
        self.display_idle.release();
        self.save_generation_checkpoint();
        self.save_state();
        if let Err(err) = self.playlist_library.finish_temporary() {
            eprintln!("Could not close temporary session: {err}");
        }
    }

    pub fn save_state(&mut self) {
        self.save_current_position();
        self.save_playlist_session(true, false);
        self.settings.volume = self.player.volume();
        self.settings.muted = self.player.muted();
        self.settings.repeat = self.playlist.repeat;
        self.settings.shuffle = self.playlist.shuffle();
        self.settings.show_playlist = self.show_playlist;
        self.settings.save();
        self.saved_volume = (self.settings.volume, self.settings.muted);
        self.resume.save();
    }

    /// Plays playlist item `idx` because the user chose it (paused instead
    /// if "Start files paused" is on).
    pub fn play_index(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.start_item(idx, true, self.settings.start_paused, window, cx);
    }

    /// Moves on to item `idx` by itself (the previous one ended or failed):
    /// always plays.
    fn continue_to(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.start_item(idx, true, false, window, cx);
    }

    /// Makes `idx` the current item. With `load` false the engine is
    /// already playing it (started early by [`Boot`]).
    fn start_item(&mut self, idx: usize, load: bool, paused: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.start_item_at(idx, load, paused, None, window, cx);
    }

    fn start_item_at(
        &mut self,
        idx: usize,
        load: bool,
        paused: bool,
        restored_position: Option<Option<f64>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self.playlist.items.get(idx).cloned() else { return };
        self.thumbnails.waveform.reset();
        self.reset_thumbnails();
        self.save_current_position();
        self.playlist.current = Some(idx);
        self.playlist_selection.select_if_empty(&self.playlist.items, idx);
        self.ab_loop = (None, None);
        self.sub_delay = 0.0;
        let old = self.frame.take();
        self.retire_frame(old);
        self.subs.clear();
        if let MediaSource::Dvd { path, title: 0, .. } = &item.source
            && !self.dvd_menus_on()
        {
            self.open_dvd_auto(path.clone(), window, cx);
            return;
        }
        if let MediaSource::Cd { device, track: 0 } = &item.source {
            self.open_audio_cd(device.clone(), idx, paused, window, cx);
            return;
        }
        self.load_counter += 1;
        // A new load drops whatever was queued in the engine.
        self.armed = None;
        if load {
            let start_at = restored_position.unwrap_or_else(|| {
                if self.settings.resume_playback { self.resume.get(&item.source.key()) } else { None }
            });
            self.player.load(item.source.clone(), LoadOptions { start_at, start_paused: paused, ..Default::default() });
        }
        match &item.source {
            // One entry for the whole disc, not one per track.
            MediaSource::Cd { device, .. } => {
                self.settings.add_recent(&MediaSource::Cd { device: device.clone(), track: 0 })
            }
            src => self.settings.add_recent(src),
        }
        window.set_window_title(&super::media_window_title(item.display_title()));
        // The title list (for the DVD Titles menu); a disc played with its
        // menus has its own, and reading it meanwhile would make the drive seek.
        if let MediaSource::Dvd { path, title, .. } = &item.source
            && (*title > 0 || !self.dvd_menus_on())
            && self.dvd_titles.as_ref().map(|(p, _)| p != path).unwrap_or(true)
        {
            self.probe_dvd_titles(path.clone(), None, window, cx);
        }
        cx.notify();
    }

    /// Reloads the current item at the current position (after settings
    /// that need a fresh decoder, like hardware decoding).
    pub fn reload_current(&mut self, cx: &mut Context<Self>) {
        let st = self.player.state();
        let Some(src) = st.source else { return };
        self.thumbnails.waveform.reset();
        self.reset_thumbnails();
        let pos = self.player.position();
        let paused = self.player.paused();
        // A DVD played with its menus resumes its title, not the first-play program.
        let dvd_title = st.dvd.as_ref().filter(|d| d.domain == DvdDomain::Title && d.title > 0).map(|d| d.title);
        self.player.set_config(self.engine_config());
        self.player
            .load(src, LoadOptions { start_at: Some(pos), dvd_title, start_paused: paused, ..Default::default() });
        cx.notify();
    }

    pub fn open_sources(&mut self, sources: Vec<MediaSource>, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if sources.is_empty() {
            self.osd("No playable files found", cx);
            return;
        }
        let append = self.settings.open_mode == crate::settings::OpenMode::Append && !self.playlist.items.is_empty();
        if !append {
            self.save_current_position();
            self.invalidate_untracked_playlist_edit();
            self.playlist.clear();
        }
        let range = if append {
            self.playlist.insert_recorded(self.playlist.items.len(), sources)
        } else {
            self.playlist.add(sources)
        };
        self.enforce_history_budget();
        self.probe_playlist_import(range.clone(), cx);
        self.play_index(range.start, window, cx);
    }

    /// Media sent by another launch while this window is open.
    pub fn open_remote(&mut self, req: crate::instance::Request, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        use crate::settings::RunningMode;
        self.show_window(window, cx);
        if req.sources.is_empty() {
            return;
        }
        match req.mode {
            RunningMode::Enqueue => self.enqueue(req.sources, window, cx),
            RunningMode::Replace => {
                self.save_current_position();
                self.invalidate_untracked_playlist_edit();
                self.playlist.clear();
                self.playlist_selection.clear();
                self.playlist_hovered = None;
                let range = self.playlist.add(req.sources);
                self.probe_playlist_import(range.clone(), cx);
                self.play_index(range.start, window, cx);
            }
            RunningMode::PlayNow | RunningMode::NewWindow => {
                let range = self.playlist.insert_recorded(self.playlist.items.len(), req.sources);
                self.enforce_history_budget();
                self.probe_playlist_import(range.clone(), cx);
                self.play_index(range.start, window, cx);
            }
        }
    }

    /// Adds without interrupting playback.
    pub fn enqueue(&mut self, sources: Vec<MediaSource>, window: &mut Window, cx: &mut Context<Self>) {
        self.enqueue_at(self.playlist.items.len(), sources, window, cx);
    }

    /// Inserts into the playlist before index `at` without interrupting
    /// playback (starts playing if nothing is).
    pub fn enqueue_at(&mut self, at: usize, sources: Vec<MediaSource>, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if sources.is_empty() {
            return;
        }
        let was_empty = self.playlist.items.is_empty();
        let n = sources.len();
        let range = self.playlist.insert_recorded(at, sources);
        self.enforce_history_budget();
        self.probe_playlist_import(range.clone(), cx);
        if was_empty || !self.player.is_active() {
            self.play_index(range.start, window, cx);
        } else {
            self.osd(format!("Added {n} item(s) to the playlist"), cx);
        }
    }

    pub fn open_paths(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        // A lone subtitle file dropped onto a playing video loads as subtitles.
        if paths.len() == 1 && self.player.is_active() {
            let ext = paths[0].extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if engine_sub_ext(&ext) {
                self.player.add_subtitle_file(&paths[0]);
                self.remember_subtitles(true);
                self.osd(format!("Subtitles: {}", paths[0].file_name().unwrap_or_default().to_string_lossy()), cx);
                return;
            }
        }
        if let Some(d) = paths.first().and_then(|p| p.parent()) {
            self.settings.last_dir = Some(d.to_path_buf());
        }
        let sources = playlist::expand_paths(&paths);
        self.open_sources(sources, window, cx);
    }

    /// Remember the destination separately from the source-level generation queue.
    fn remember_import_pack_targets(
        &mut self,
        destination: playlist::collections::PlaylistId,
        ids: &[playlist::collections::PlaylistItemId],
        source: &MediaSource,
        result: &engine::probe::ProbeResult,
        rules: crate::settings::ImportRules,
        policy: engine::thumbnails::ThumbnailPolicy,
    ) {
        let MediaSource::File(path) = source else { return };
        let Some(stream) = result.video_stream else { return };
        if !self.playlist_library.writable
            || !rules.representative_thumbnail
            || !result.source_validated
            || !result.duration.is_finite()
            || result.duration <= 0.0
        {
            return;
        }
        let collection = self.playlist_library.collection_id();
        let directory = self.settings.thumbnail_cache_dir();
        for &item in ids {
            self.import_pack_targets
                .retain(|old| old.collection != collection || old.playlist != destination || old.item != item);
            self.import_pack_targets.push(ImportPackTarget {
                collection,
                playlist: destination,
                item,
                path: path.clone(),
                stream,
                policy,
                directory: directory.clone(),
                ready_duration: None,
            });
        }
    }

    fn finish_import_pack_targets(&mut self, key: &super::playlist_thumbnails::Key, duration: f64) {
        for target in &mut self.import_pack_targets {
            if target.path == key.path
                && target.stream == key.stream
                && target.policy.spec(target.stream, duration).ok() == Some(key.spec())
                && target.directory == key.directory
            {
                target.ready_duration = Some(duration);
            }
        }
    }

    /// Keep completed requests for closed collections in memory. Validate the
    /// destination again immediately before handing work to the pack writer.
    fn flush_import_pack_targets(&mut self) {
        let collection = self.playlist_library.collection_id();
        let directory = self.settings.thumbnail_cache_dir();
        let targets = std::mem::take(&mut self.import_pack_targets);
        for target in targets {
            if target.directory != directory {
                continue;
            }
            let Some(duration) = target.ready_duration else {
                self.import_pack_targets.push(target);
                continue;
            };
            if !self.playlist_library.writable
                || target.collection != collection
                || !self.playlist_previews.import_pack_writer_idle()
            {
                self.import_pack_targets.push(target);
                continue;
            }
            // Only persist rows which are still present in the saved playlist.
            // Never reopen a closed collection or resurrect an unsaved/deleted row.
            if !self
                .playlist_library
                .playlist_saved_order(target.playlist)
                .is_some_and(|ids| ids.contains(&target.item))
            {
                continue;
            }
            let source = MediaSource::File(target.path.clone());
            let present = if self.playlist_library.active_playlist_id() == Some(target.playlist) {
                self.playlist.items.iter().any(|it| {
                    it.persistent_id == target.item && it.source == source && it.thumbnail_selection.is_none()
                })
            } else {
                self.playlist_library.playlist_browse_snapshot(target.playlist).is_some_and(|snapshot| {
                    snapshot.ids.iter().zip(&snapshot.sources).enumerate().any(|(i, (id, item))| {
                        *id == target.item && item == &source && !snapshot.thumbnail_selections.contains_key(&i)
                    })
                })
            };
            if !present {
                continue;
            }
            let settings = self.settings.with_thumbnail_policy(target.policy);
            if let Some(row) = super::playlist_thumbnails::RepresentativeRow::for_import(
                target.item,
                target.path.clone(),
                target.stream,
                duration,
                &settings,
            ) {
                if !self.playlist_previews.start_import_pack_write(target.playlist, row) {
                    self.import_pack_targets.push(target);
                }
            }
        }
    }

    /// Manual source-cache generation is independent of import and display rules.
    pub(super) fn generate_playlist_source_barcodes(
        &mut self,
        ids: Option<&[u64]>,
        mode: Option<crate::settings::TimelineVisualization>,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let mut rules = crate::settings::BarcodeImportRules::default();
        for candidate in crate::settings::BarcodeImportRules::MODES {
            rules.set_enabled(candidate, mode.is_none_or(|m| m == candidate));
        }
        self.generate_playlist_source_barcode_rules(ids, rules, force, cx);
    }

    pub(super) fn open_visualization_selection(
        &mut self,
        ids: Option<&[u64]>,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids = self
            .playlist
            .items
            .iter()
            .filter(|item| ids.is_none_or(|ids| ids.contains(&item.id)) && matches!(item.source, MediaSource::File(_)))
            .map(|item| item.id)
            .collect();
        self.visualization_selection = Default::default();
        self.visualization_target = Some(VisualizationTarget::PlaylistItems {
            owner: self.playlist_library.collection_id(),
            playlist: self.playlist_library.active_playlist_id(),
            ids,
        });
        self.show_dialog(Dialog::SelectVisualizations(force), window, cx);
    }

    pub(super) fn open_inactive_visualization_selection(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        id: playlist::collections::PlaylistId,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.playlist_library.collection_id() != collection {
            return;
        }
        if self.playlist_library.active_playlist_id() == Some(id) {
            self.open_visualization_selection(None, force, window, cx);
            return;
        }
        if self.playlist_library.playlist_browse_snapshot(id).is_none() {
            return;
        }
        self.visualization_selection = Default::default();
        self.visualization_target = Some(VisualizationTarget::InactivePlaylist { owner: collection, playlist: id });
        self.show_dialog(Dialog::SelectVisualizations(force), window, cx);
    }

    pub(super) fn playback_visualization_source(&self) -> Option<VisualizationSource> {
        self.player.with_state(VisualizationSource::for_playback)
    }

    pub(super) fn open_playback_visualization_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.playback_visualization_source() else { return };
        self.visualization_selection = VisualizationSelection {
            filmstrip: source.video.is_some() && self.settings.timeline_thumbnails,
            waveform: self.player.with_state(|state| self.thumbnails.waveform.can_regenerate(state, &self.settings)),
            ..Default::default()
        };
        self.visualization_target = Some(VisualizationTarget::Playback(source));
        self.show_dialog(Dialog::SelectVisualizations(true), window, cx);
    }

    pub(super) fn visualization_options(&self) -> VisualizationSelection {
        let mut options = VisualizationSelection {
            filmstrip: true,
            waveform: true,
            bitrate_video: true,
            bitrate_audio: true,
            ..Default::default()
        };
        let barcodes = match &self.visualization_target {
            Some(VisualizationTarget::Playback(source)) => {
                options.bitrate_video = source.video.is_some();
                options.bitrate_audio = source.audio.is_some();
                options.filmstrip = source.video.is_some() && self.settings.timeline_thumbnails;
                options.waveform =
                    self.player.with_state(|state| self.thumbnails.waveform.can_regenerate(state, &self.settings));
                source.video.is_some()
            }
            _ => true,
        };
        for mode in crate::settings::BarcodeImportRules::MODES {
            options.barcodes.set_enabled(mode, barcodes);
        }
        options
    }

    pub(super) fn submit_visualization_selection(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.visualization_target.take();
        let selection = self.visualization_selection;
        self.close_dialog(window, cx);
        let collection = self.playlist_library.collection_id();
        match target {
            Some(VisualizationTarget::Playback(source))
                if self.playback_visualization_source().as_ref() == Some(&source) =>
            {
                if selection.filmstrip {
                    self.regenerate_thumbnails(cx);
                }
                if selection.waveform {
                    self.regenerate_current_waveform(cx);
                }
                if let Some(video) = source.video {
                    self.enqueue_manual_source_barcode_jobs(
                        vec![(source.path.clone(), Some(video))],
                        selection.barcodes,
                        force,
                        cx,
                    );
                }
                if selection.needs_bitrate_scan() {
                    let streams = source.streams();
                    self.enqueue_manual_bitrate_jobs(vec![(source.path, Some(streams))], selection, force, cx);
                }
            }
            Some(VisualizationTarget::PlaylistItems { owner, playlist, ids })
                if owner == collection && playlist == self.playlist_library.active_playlist_id() =>
            {
                self.generate_playlist_visualizations(&ids, selection, force, cx);
            }
            Some(VisualizationTarget::InactivePlaylist { owner, playlist })
                if owner == collection && self.playlist_library.playlist_index(playlist).is_some() =>
            {
                self.generate_inactive_visualizations(owner, playlist, selection, force, cx);
            }
            _ => self.osd("The selected media is no longer available for generation.", cx),
        }
    }

    pub(super) fn generate_inactive_source_barcodes(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        id: playlist::collections::PlaylistId,
        mode: Option<crate::settings::TimelineVisualization>,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let mut rules = crate::settings::BarcodeImportRules::default();
        for candidate in crate::settings::BarcodeImportRules::MODES {
            rules.set_enabled(candidate, mode.is_none_or(|m| m == candidate));
        }
        self.generate_inactive_source_barcode_rules(collection, id, rules, force, cx);
    }

    pub(super) fn generate_inactive_source_barcode_rules(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        id: playlist::collections::PlaylistId,
        rules: crate::settings::BarcodeImportRules,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if self.playlist_library.collection_id() != collection {
            return;
        }
        if self.playlist_library.active_playlist_id() == Some(id) {
            self.generate_playlist_source_barcode_rules(None, rules, force, cx);
            return;
        }
        let Some(snapshot) = self.playlist_library.playlist_browse_snapshot(id) else {
            return;
        };
        let cfg = self.engine_config();
        let mut jobs = Vec::new();
        for source in &snapshot.sources {
            let MediaSource::File(path) = source else { continue };
            let cached = engine::probe::cached_playlist(source, &cfg);
            let stream = cached.as_ref().and_then(|p| p.video_stream);
            if cached.as_ref().is_some_and(|p| p.duration > 0.0) && stream.is_none() {
                continue;
            }
            let job = (path.clone(), stream);
            if !jobs.contains(&job) {
                jobs.push(job);
            }
        }
        self.enqueue_manual_source_barcode_jobs(jobs, rules, force, cx);
    }

    pub(super) fn generate_playlist_source_barcode_rules(
        &mut self,
        ids: Option<&[u64]>,
        rules: crate::settings::BarcodeImportRules,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if rules.enabled_modes().next().is_none() {
            return;
        }
        let mut jobs = Vec::new();
        for item in &self.playlist.items {
            if !ids.is_none_or(|ids| ids.contains(&item.id)) {
                continue;
            }
            let MediaSource::File(path) = &item.source else { continue };
            let stream = self.player.with_state(|st| {
                if matches!(&st.source, Some(MediaSource::File(p)) if p == path)
                    && let Some(TrackId::Stream(stream)) = st.selected.video
                {
                    return Some(stream);
                }
                item.video_stream
            });
            if stream.is_none() && item.probed && item.duration.is_some() {
                continue;
            }
            let job = (path.clone(), stream);
            if !jobs.contains(&job) {
                jobs.push(job);
            }
        }
        self.enqueue_manual_source_barcode_jobs(jobs, rules, force, cx);
    }

    fn enqueue_manual_source_barcode_jobs(
        &mut self,
        jobs: Vec<(std::path::PathBuf, Option<usize>)>,
        rules: crate::settings::BarcodeImportRules,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if jobs.is_empty() || rules.enabled_modes().next().is_none() {
            return;
        }
        self.resume_generation_queue_for_manual_request(GenerationQueue::Barcodes, cx);
        let profiles = self.settings.source_barcode_profiles;
        let directory = self.settings.thumbnail_cache_dir();
        let generation_epoch = self.generation_request_epoch;
        let cfg = self.engine_config();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            for (path, stream) in jobs {
                let stream = if let Some(stream) = stream {
                    Some(stream)
                } else {
                    let source = MediaSource::File(path.clone());
                    let cfg = cfg.clone();
                    executor
                        .spawn(async move {
                            engine::probe::probe_playlist(&source, &cfg)
                                .filter(|r| r.source_validated && r.duration.is_finite() && r.duration > 0.0)
                                .and_then(|r| r.video_stream)
                        })
                        .await
                };
                let Some(stream) = stream else { continue };
                if this
                    .update(cx, |v, cx| {
                        if v.settings.thumbnail_cache_dir() != directory
                            || v.generation_request_epoch != generation_epoch
                        {
                            return;
                        }
                        v.source_barcode_import.enqueue(
                            SourceBarcodeImportJob {
                                path,
                                stream,
                                directory: directory.clone(),
                                rules,
                                profiles,
                                force,
                            },
                            &mut v.background_tasks,
                        );
                        v.start_source_barcode_import(cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
    }

    /// Cancel a registered barcode job without releasing the running slot early.
    #[allow(dead_code)] // Used by the Background Tasks controls in the next steps.
    pub(super) fn cancel_source_barcode_task(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let changed = self.source_barcode_import.cancel(id, &mut self.background_tasks);
        if changed {
            cx.notify();
        }
        changed
    }

    #[allow(dead_code)]
    pub(super) fn cancel_all_source_barcode_tasks(&mut self, cx: &mut Context<Self>) -> bool {
        let changed = self.source_barcode_import.cancel_all(&mut self.background_tasks);
        if changed {
            cx.notify();
        }
        changed
    }

    #[allow(dead_code)] // Wired into the common Background Tasks panel later.
    pub(super) fn cancel_thumbnail_task(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let changed = self.playlist_previews.cancel_generation_task(id, &mut self.background_tasks)
            || self.thumbnails.cancel_generation_task(id, &mut self.background_tasks);
        if changed {
            cx.notify();
        }
        changed
    }

    #[allow(dead_code)] // Wired into the common Background Tasks panel later.
    pub(super) fn cancel_waveform_task(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let changed = self.thumbnails.waveform.cancel_generation_task(id, &mut self.background_tasks);
        if changed {
            cx.notify();
        }
        changed
    }

    #[allow(dead_code)] // Used by the Background Tasks panel.
    pub(super) fn pause_background_task(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let changed = self.source_barcode_import.pause(id, &mut self.background_tasks)
            || self.playlist_previews.pause_generation_task(id, &mut self.background_tasks)
            || self.thumbnails.pause_generation_task(id, &mut self.background_tasks)
            || self.thumbnails.waveform.pause_generation_task(id, &mut self.background_tasks)
            || self.bitrate_generation.set_paused(id, true, &mut self.background_tasks);
        if changed {
            cx.notify();
        }
        changed
    }

    #[allow(dead_code)] // Used by the Background Tasks panel.
    pub(super) fn resume_background_task(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        if self.background_tasks.snapshots().any(|task| {
            task.id == id && self.background_tasks.generation_pauses().is_paused(task.info.kind.generation_queue())
        }) {
            return false;
        }
        let changed = self.source_barcode_import.resume(id, &mut self.background_tasks)
            || self.playlist_previews.resume_generation_task(id, &mut self.background_tasks)
            || self.thumbnails.resume_generation_task(id, &mut self.background_tasks)
            || self.thumbnails.waveform.resume_generation_task(id, &mut self.background_tasks)
            || self.bitrate_generation.set_paused(id, false, &mut self.background_tasks);
        if changed {
            cx.notify();
        }
        changed
    }

    /// Freeze dispatch while continuing to accept new requests.
    #[allow(dead_code)] // Used by the Background Tasks panel.
    pub(super) fn pause_all_background_tasks(&mut self, cx: &mut Context<Self>) {
        self.background_tasks.set_generation_paused(true);
        self.set_automatic_bitrate_paused(true);
        self.playlist_previews.set_generation_paused(true, &mut self.background_tasks);
        self.thumbnails.set_generation_paused(true, &mut self.background_tasks);
        self.thumbnails.waveform.set_generation_paused(true, &mut self.background_tasks);
        if let Some(id) = self.source_barcode_import.running.as_ref().map(|(id, _, _, _, _)| *id) {
            self.source_barcode_import.pause(id, &mut self.background_tasks);
        }
        self.save_generation_checkpoint();
        cx.notify();
    }

    /// Change one dispatcher without changing the pause state of other queues.
    pub(super) fn set_generation_queue_paused(&mut self, queue: GenerationQueue, paused: bool, cx: &mut Context<Self>) {
        let mut pauses = self.background_tasks.generation_pauses();
        let changed = pauses.is_paused(queue) != paused;
        pauses.set(queue, paused);
        self.background_tasks.set_generation_pauses(pauses);
        match queue {
            GenerationQueue::Thumbnails => {
                self.playlist_previews.set_generation_paused(paused, &mut self.background_tasks);
                self.thumbnails.set_generation_paused(paused, &mut self.background_tasks);
            }
            GenerationQueue::Waveforms => {
                self.thumbnails.waveform.set_generation_paused(paused, &mut self.background_tasks);
            }
            GenerationQueue::Barcodes => {
                if let Some(id) = self.source_barcode_import.running.as_ref().map(|(id, _, _, _, _)| *id) {
                    if paused {
                        self.source_barcode_import.pause(id, &mut self.background_tasks);
                    } else {
                        self.source_barcode_import.resume(id, &mut self.background_tasks);
                    }
                }
                if !paused {
                    self.start_source_barcode_import(cx);
                }
            }
            GenerationQueue::Bitrate => self.set_automatic_bitrate_paused(paused),
        }
        if changed {
            self.save_generation_checkpoint();
        }
        cx.notify();
    }

    /// Explicit generation resumes its queue, including individually paused workers.
    fn resume_generation_queue_for_manual_request(&mut self, queue: GenerationQueue, cx: &mut Context<Self>) {
        self.set_generation_queue_paused(queue, false, cx);
    }

    pub(super) fn regenerate_current_waveform(&mut self, cx: &mut Context<Self>) {
        if !self.player.with_state(|st| self.thumbnails.waveform.can_regenerate(st, &self.settings)) {
            return;
        }
        self.thumbnails.waveform.regenerate(&self.player, &self.settings);
        self.resume_generation_queue_for_manual_request(GenerationQueue::Waveforms, cx);
    }

    /// Resume every paused generator and allow queued requests to start again.
    #[allow(dead_code)] // Used by the Background Tasks panel.
    pub(super) fn resume_all_background_tasks(&mut self, cx: &mut Context<Self>) {
        self.background_tasks.set_generation_paused(false);
        self.set_automatic_bitrate_paused(false);
        self.playlist_previews.set_generation_paused(false, &mut self.background_tasks);
        self.thumbnails.set_generation_paused(false, &mut self.background_tasks);
        self.thumbnails.waveform.set_generation_paused(false, &mut self.background_tasks);
        if let Some(id) = self.source_barcode_import.running.as_ref().map(|(id, _, _, _, _)| *id) {
            self.source_barcode_import.resume(id, &mut self.background_tasks);
        }
        self.start_source_barcode_import(cx);
        self.save_generation_checkpoint();
        cx.notify();
    }

    /// Restore a claimed checkpoint into the real queues without starting workers.
    /// The caller must retain the checkpoint owner and invoke this before dispatch.
    pub(super) fn restore_generation_checkpoint(&mut self, checkpoint: GenerationCheckpoint) -> std::io::Result<()> {
        let pauses = checkpoint.generation_pauses();
        restore_generation_jobs(
            checkpoint,
            &self.settings,
            &mut self.playlist_previews,
            &mut self.thumbnails.waveform,
            &mut self.source_barcode_import,
            &mut self.bitrate_generation,
            &mut self.background_tasks,
        )?;
        self.background_tasks.set_generation_pauses(pauses);
        Ok(())
    }

    /// Claim compatible abandoned queues before startup import or playback can dispatch work.
    fn recover_generation_checkpoint_on_startup(&mut self) {
        if self.generation_checkpoint_owner.is_some() {
            return;
        }
        let directory = self.settings.thumbnail_cache_dir();
        match GenerationCheckpointOwner::recover_many(&crate::settings::config_dir(), &directory) {
            Ok(Some((owner, checkpoint))) => {
                // Keep the original file locked throughout restoration and subsequent saves.
                match self.restore_generation_checkpoint(checkpoint) {
                    Ok(()) => self.generation_checkpoint_owner = Some(owner),
                    Err(err) => log::warn!("Could not restore background generation queue: {err}"),
                }
            }
            Ok(None) => {}
            Err(err) => log::warn!("Could not claim background generation queue: {err}"),
        }
    }

    fn save_generation_checkpoint(&mut self) {
        let result = (|| -> std::io::Result<()> {
            let checkpoint = self.generation_checkpoint()?;
            if self.generation_checkpoint_owner.is_none() {
                if checkpoint.jobs.is_empty() && !checkpoint.generation_pauses().any() {
                    return Ok(());
                }
                self.generation_checkpoint_owner =
                    Some(GenerationCheckpointOwner::create(&crate::settings::config_dir())?);
            }
            if let Some(owner) = self.generation_checkpoint_owner.as_mut() {
                owner.save(checkpoint)?;
            }
            Ok(())
        })();
        if let Err(err) = result {
            log::warn!("Could not save background generation queue: {err}");
        }
    }

    /// Snapshot real generation requests rather than registry presentation state.
    pub(super) fn generation_checkpoint(&self) -> std::io::Result<GenerationCheckpoint> {
        let directory = self.settings.thumbnail_cache_dir();
        let mut jobs = self.playlist_previews.generation_checkpoint_jobs(&directory);
        // The playback generator is independent; on restart it becomes a
        // missing-only filmstrip request behind the previously active job.
        if let Some(job) = self.thumbnails.generation_checkpoint_job(&directory)
            && !jobs.contains(&job)
        {
            jobs.insert(0, job);
        }
        jobs.extend(self.thumbnails.waveform.generation_checkpoint_jobs(&directory));
        jobs.extend(self.source_barcode_import.generation_checkpoint_jobs(&directory));
        jobs.extend(self.bitrate_generation.checkpoint_jobs(&directory));
        for job in &mut jobs {
            let path = match job {
                PersistedGeneration::Thumbnail { path, .. }
                | PersistedGeneration::Waveform { path, .. }
                | PersistedGeneration::Bitrate { path, .. }
                | PersistedGeneration::SourceBarcodes { path, .. } => path,
            };
            if !path.is_absolute() {
                *path = std::path::absolute(&*path)?;
            }
        }
        let mut checkpoint = GenerationCheckpoint::new(directory, false, jobs);
        checkpoint.set_generation_pauses(self.background_tasks.generation_pauses());
        Ok(checkpoint)
    }

    /// Physical queue positions, grouped by independent generator.
    pub(super) fn background_queue_positions(&self) -> HashMap<TaskId, (usize, usize)> {
        self.playlist_previews
            .generation_queue_ids()
            .map(|(index, id)| (id, (0, index)))
            .chain(self.thumbnails.waveform.generation_queue_ids().map(|(index, id)| (id, (1, index))))
            .chain(self.source_barcode_import.pending.iter().enumerate().map(|(index, (id, _))| (*id, (2, index))))
            .chain(self.bitrate_generation.queued_ids().enumerate().map(|(index, id)| (id, (3, index))))
            .collect()
    }

    pub(super) fn prioritize_background_task(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let changed = self.source_barcode_import.prioritize(id)
            || self.playlist_previews.prioritize_generation_task(id)
            || self.thumbnails.waveform.prioritize_generation_task(id)
            || self.bitrate_generation.prioritize(id);
        if changed {
            self.save_generation_checkpoint();
            cx.notify();
        }
        changed
    }

    /// Route a registered request to its owning generator.
    #[allow(dead_code)] // Used by the Background Tasks panel.
    pub(super) fn cancel_background_task(&mut self, id: TaskId, cx: &mut Context<Self>) -> bool {
        let changed = self.cancel_source_barcode_task(id, cx)
            || self.cancel_thumbnail_task(id, cx)
            || self.cancel_waveform_task(id, cx)
            || self.bitrate_generation.cancel(id, &mut self.background_tasks);
        if changed {
            self.save_generation_checkpoint();
            cx.notify();
        }
        changed
    }

    /// Invalidate outstanding generation requests before draining the queues.
    /// Metadata probing itself remains useful and may finish normally.
    #[allow(dead_code)] // Used by the Background Tasks panel.
    pub(super) fn cancel_all_background_tasks(&mut self, cx: &mut Context<Self>) {
        self.generation_request_epoch = self.generation_request_epoch.wrapping_add(1);
        let directory = self.settings.thumbnail_cache_dir();
        self.playlist_previews.cancel_all_generation_tasks(&directory, &mut self.background_tasks);
        self.thumbnails.cancel_all_generation_tasks(&mut self.background_tasks);
        self.thumbnails.waveform.cancel_all_generation_tasks(&mut self.background_tasks);
        self.source_barcode_import.cancel_all(&mut self.background_tasks);
        self.bitrate_generation.cancel_all(&mut self.background_tasks);
        // Already produced cache files may still be packed; unfinished generation
        // must not leave requests waiting for an unrelated future job.
        self.import_pack_targets.retain(|target| target.ready_duration.is_some());
        self.save_generation_checkpoint();
        cx.notify();
    }

    fn set_automatic_bitrate_paused(&mut self, paused: bool) {
        if let Some(id) = self.bitrate_generation.active_id() {
            self.bitrate_generation.set_paused(id, paused, &mut self.background_tasks);
        }
    }

    pub(super) fn cancel_automatic_bitrate(&mut self) {
        self.bitrate_generation.cancel_automatic(&mut self.background_tasks);
    }

    fn start_source_barcode_import(&mut self, cx: &mut Context<Self>) {
        let directory = self.settings.thumbnail_cache_dir();
        self.source_barcode_import.retain_directory(&directory, &mut self.background_tasks);
        self.source_barcode_import.poll_progress(&mut self.background_tasks);
        if self.background_tasks.generation_pauses().is_paused(GenerationQueue::Barcodes)
            || self.source_barcode_import.running.is_some()
            || self.player.with_state(|state| state.status == Status::Loading)
        {
            return;
        }
        let Some((id, job)) = self.source_barcode_import.pending.pop_front() else { return };
        let stop = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(engine::thumbnails::GenerationProgress::new(1));
        let control = Arc::new(TaskControl::default());
        let cfg = self.engine_config();
        let (work, worker_stop, worker_progress, worker_control) =
            (job.clone(), stop.clone(), progress.clone(), control.clone());
        let (tx, rx) = futures::channel::oneshot::channel();
        let worker = std::thread::Builder::new().name("source-barcode-generation".into()).spawn(move || {
            super::background_priority::lower();
            let result = engine::thumbnails::source_barcode::generate_cached(
                &work.path,
                &work.directory,
                &cfg,
                work.stream,
                work.rules,
                work.profiles,
                work.force,
                &worker_stop,
                &worker_progress,
                || worker_control.checkpoint(),
            );
            let outcome = match result {
                Ok(()) => (TaskState::Completed, None),
                Err(_) if worker_stop.load(Ordering::Relaxed) => (TaskState::Cancelled, None),
                Err(err) => {
                    log::warn!("Could not generate source barcodes for {}: {err:#}", work.path.display());
                    (TaskState::Failed, Some(format!("{err:#}")))
                }
            };
            let _ = tx.send(outcome);
        });
        if let Err(err) = worker {
            self.background_tasks.transition(id, TaskState::Failed, Some(err.to_string()));
            cx.notify();
            return;
        }
        self.background_tasks.transition(id, TaskState::Running, None);
        self.source_barcode_import.running = Some((id, job.clone(), stop, progress, control));
        cx.spawn(async move |this, cx| {
            let (state, error) =
                rx.await.unwrap_or_else(|_| (TaskState::Failed, Some("Source barcode worker disconnected".into())));
            let _ = this.update(cx, |v, cx| {
                v.source_barcode_import.running = None;
                if state == TaskState::Completed {
                    // A late pause request must not hide a successful commit.
                    if v.background_tasks.snapshots().any(|t| t.id == id && t.state == TaskState::Paused) {
                        v.background_tasks.transition(id, TaskState::Running, None);
                    }
                }
                v.background_tasks.transition(id, state, error);
                v.thumbnails.source_barcodes_completed(&job.path, job.stream, &job.directory);
                v.start_source_barcode_import(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Queue source-level cache work without changing the active playlist or playback.
    fn enqueue_inactive_import_cache(
        &mut self,
        source: &MediaSource,
        result: &engine::probe::ProbeResult,
        rules: crate::settings::ImportRules,
        policy: engine::thumbnails::ThumbnailPolicy,
        profiles: crate::settings::SourceBarcodeProfiles,
        cx: &mut Context<Self>,
    ) {
        let MediaSource::File(path) = source else { return };
        if !result.source_validated || !result.duration.is_finite() || result.duration <= 0.0 {
            return;
        }
        for stream in rules.bitrate_streams(result.video_stream, result.audio_stream) {
            self.bitrate_generation.enqueue(
                super::bitrate_generation::Request {
                    path: path.clone(),
                    stream,
                    directory: self.settings.thumbnail_cache_dir(),
                },
                false,
                &mut self.background_tasks,
            );
        }
        if let Some(stream) = result.audio_stream
            && rules.waveform_for(result.video_stream.is_some())
        {
            self.thumbnails.waveform.enqueue(path.clone(), Some(stream), &self.settings, false);
            self.thumbnails.waveform.protect_import_generation(path);
        }
        if let Some(stream) = result.video_stream {
            self.source_barcode_import.enqueue(
                SourceBarcodeImportJob {
                    path: path.clone(),
                    stream,
                    directory: self.settings.thumbnail_cache_dir(),
                    rules: rules.barcodes,
                    profiles,
                    force: false,
                },
                &mut self.background_tasks,
            );
            self.start_source_barcode_import(cx);
            if rules.filmstrip || rules.representative_thumbnail {
                self.playlist_previews.protect_import_generation(path);
            }
            if rules.filmstrip {
                self.playlist_previews.generate_missing(path.clone(), Some(stream), policy);
            } else if rules.representative_thumbnail {
                self.playlist_previews.generate_representative(path.clone(), Some(stream), policy);
            }
        }
    }

    /// Import directly into a named inactive workspace. Resolve its policy before
    /// probing and check persistent membership again before scheduling cache work.
    fn probe_inactive_import(
        &mut self,
        destination: playlist::collections::PlaylistId,
        first: usize,
        snapshot: &PlaylistSnapshot,
        cx: &mut Context<Self>,
    ) {
        let collection = self.playlist_library.collection_id();
        let Ok(overrides) = self.playlist_library.collection_import_overrides() else { return };
        let rules = snapshot.import_rules.resolve(overrides.resolve(self.settings.import_rules()));
        let profiles = self.settings.source_barcode_profiles;
        let policy = snapshot.thumbnail_quality.resolve(self.settings.collection_thumbnail_policy());
        let mut jobs: HashMap<MediaSource, Vec<playlist::collections::PlaylistItemId>> = HashMap::new();
        for (source, id) in snapshot.sources.iter().zip(&snapshot.ids).skip(first) {
            if matches!(source, MediaSource::File(_)) {
                jobs.entry(source.clone()).or_default().push(*id);
            }
        }
        let cfg = self.engine_config();
        let directory = self.settings.thumbnail_cache_dir();
        let generation_epoch = self.generation_request_epoch;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            for (source, ids) in jobs {
                let probe_source = source.clone();
                let cfg = cfg.clone();
                let result = executor.spawn(async move { engine::probe::probe_playlist(&probe_source, &cfg) }).await;
                let Some(result) = result else { continue };
                if this
                    .update(cx, |v, cx| {
                        if v.settings.thumbnail_cache_dir() != directory
                            || v.generation_request_epoch != generation_epoch
                        {
                            return;
                        }
                        if v.playlist_library.collection_id() != collection {
                            // The original collection may now be open in another window.
                            // Finish only source-level cache work; never write its playlist.
                            v.enqueue_inactive_import_cache(&source, &result, rules, policy, profiles, cx);
                            cx.notify();
                            return;
                        }
                        let present = if v.playlist_library.active_playlist_id() == Some(destination) {
                            v.playlist
                                .items
                                .iter()
                                .any(|item| ids.contains(&item.persistent_id) && item.source == source)
                        } else {
                            v.playlist_library.playlist_browse_snapshot(destination).is_some_and(|s| {
                                s.ids.iter().zip(&s.sources).any(|(id, item)| ids.contains(id) && item == &source)
                            })
                        };
                        if present {
                            v.remember_import_pack_targets(destination, &ids, &source, &result, rules, policy);
                            v.enqueue_inactive_import_cache(&source, &result, rules, policy, profiles, cx);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
    }

    fn probe_playlist(&mut self, cx: &mut Context<Self>) {
        self.probe_playlist_import(0..0, cx);
    }

    /// Only newly inserted rows are eligible for automatic import generation.
    /// Metadata probing remains available for every unprobed file in the list.
    fn probe_playlist_import(&mut self, imported: std::ops::Range<usize>, cx: &mut Context<Self>) {
        let profiles = self.settings.source_barcode_profiles;
        let (todo, imported_ids) = take_playlist_probe_jobs(&mut self.playlist, imported);
        if todo.is_empty() {
            return;
        }
        // Resolve import preferences once for the destination of this probe batch.
        // A later playlist switch or preference edit must not change its policy.
        let destination = self.playlist_library.active_playlist_id();
        let collection = self.playlist_library.collection_id();
        let policy = self.settings.thumbnail_policy();
        let directory = self.settings.thumbnail_cache_dir();
        let generation_epoch = self.generation_request_epoch;
        let rules = if imported_ids.is_empty() {
            None
        } else {
            match self.playlist_library.collection_import_overrides() {
                Ok(overrides) => {
                    let parent = overrides.resolve(self.settings.import_rules());
                    Some(
                        destination
                            .and_then(|id| self.playlist_library.playlist_browse_snapshot(id))
                            .map_or(parent, |snapshot| snapshot.import_rules.resolve(parent)),
                    )
                }
                Err(err) => {
                    log::warn!("Could not read collection import rules: {err}");
                    None
                }
            }
        };
        let identities: HashMap<_, _> = self.playlist.items.iter().map(|item| (item.id, item.persistent_id)).collect();
        // A few workers (probing is mostly waiting on the disk), with results
        // shown as they arrive rather than after the whole list.
        let cfg = self.engine_config();
        // One probe per source in this batch, even when it occurs multiple times.
        let mut jobs: Vec<(Vec<u64>, MediaSource)> = Vec::new();
        let mut indices = HashMap::new();
        let imported_sources: HashMap<_, _> =
            todo.iter().filter(|(id, _)| imported_ids.contains(id)).cloned().collect();
        for (id, source) in todo {
            let index = *indices.entry(source.clone()).or_insert_with(|| {
                jobs.push((Vec::new(), source));
                jobs.len() - 1
            });
            jobs[index].0.push(id);
        }
        drop(indices);
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, 4));
        let executor = cx.background_executor().clone();
        cx.background_executor()
            .spawn(async move {
                // Publish all available local cache records before any source
                // checks. A slow or disconnected NAS must not delay browsing
                // cached entries elsewhere in the list.
                for (ids, source) in &jobs {
                    if let Some(result) = engine::probe::cached_playlist(source, &cfg) {
                        for &id in ids {
                            if tx.unbounded_send((id, Some(result.clone()))).is_err() {
                                return;
                            }
                        }
                    }
                }
                let queue = Arc::new(parking_lot::Mutex::new(VecDeque::from(jobs)));
                for _ in 0..workers {
                    let (queue, tx, cfg) = (queue.clone(), tx.clone(), cfg.clone());
                    executor
                        .spawn(async move {
                            loop {
                                let job = queue.lock().pop_front();
                                let Some((ids, source)) = job else { break };
                                let result = engine::probe::probe_playlist(&source, &cfg);
                                for id in ids {
                                    if tx.unbounded_send((id, result.clone())).is_err() {
                                        return; // the window closed
                                    }
                                }
                            }
                        })
                        .detach();
                }
            })
            .detach();
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut batch = vec![first];
                while let Ok(r) = rx.try_recv() {
                    batch.push(r);
                }
                let applied = this.update(cx, |v, cx| {
                    // A cache-directory change invalidates pending generation, not metadata.
                    let rules = rules.filter(|_| {
                        v.settings.thumbnail_cache_dir() == directory && v.generation_request_epoch == generation_epoch
                    });
                    if v.playlist_library.collection_id() != collection {
                        if let Some(rules) = rules {
                            for (id, result) in batch {
                                if let (Some(source), Some(result)) = (imported_sources.get(&id), result) {
                                    v.enqueue_inactive_import_cache(source, &result, rules, policy, profiles, cx);
                                }
                            }
                            cx.notify();
                        }
                        return;
                    }
                    if v.playlist_library.active_playlist_id() != destination {
                        if let (Some(destination), Some(rules)) = (destination, rules) {
                            for (id, result) in batch {
                                if let (Some(source), Some(persistent), Some(result)) =
                                    (imported_sources.get(&id), identities.get(&id), result)
                                    && v.playlist_library.playlist_browse_snapshot(destination).is_some_and(|s| {
                                        s.ids
                                            .iter()
                                            .zip(&s.sources)
                                            .any(|(id, item)| id == persistent && item == source)
                                    })
                                {
                                    v.remember_import_pack_targets(
                                        destination,
                                        &[*persistent],
                                        source,
                                        &result,
                                        rules,
                                        policy,
                                    );
                                    v.enqueue_inactive_import_cache(source, &result, rules, policy, profiles, cx);
                                }
                            }
                            cx.notify();
                        }
                        return;
                    }
                    let state = v.player.state();
                    let loaded_id = v
                        .playlist
                        .current
                        .and_then(|i| v.playlist.items.get(i))
                        .filter(|it| state.media.is_some() && state.source.as_ref() == Some(&it.source))
                        .map(|it| it.id);
                    let mut pack_targets = Vec::new();
                    let mut barcode_jobs = Vec::new();
                    for (original_id, r) in batch {
                        let Some(persistent) = identities.get(&original_id) else { continue };
                        let id = if let Some(source) = imported_sources.get(&original_id) {
                            // A named destination may have been reopened since this probe started.
                            // For ephemeral workspaces retain the original runtime identity check.
                            if destination.is_some() {
                                let Some(id) = imported_runtime_id(&v.playlist, *persistent, source) else { continue };
                                id
                            } else {
                                original_id
                            }
                        } else {
                            original_id
                        };
                        if let (Some(it), Some(r)) =
                            (v.playlist.items.iter_mut().find(|i| i.id == id && i.persistent_id == *persistent), r)
                        {
                            let old_streams = (it.video_stream, it.audio_stream);
                            // The live engine is authoritative for the loaded item.
                            // Other items may replace provisional cached values.
                            if loaded_id != Some(id) {
                                it.duration = Some(r.duration).filter(|d| *d > 0.0);
                                it.video_stream = r.video_stream;
                                it.audio_stream = r.audio_stream;
                                it.has_subtitles = r.has_subtitles;
                                it.title = r.title.clone();
                                it.artist = r.artist.clone();
                            } else if r.source_validated {
                                it.has_subtitles = r.has_subtitles
                                    || state.media.as_ref().is_some_and(|media| {
                                        media.tracks.iter().any(|t| t.kind == TrackKind::Subtitle)
                                    });
                            } else {
                                it.has_subtitles |= r.has_subtitles;
                            }
                            if old_streams != (it.video_stream, it.audio_stream)
                                && it.video_stream.is_none()
                                && let Some(entry) = super::cache_badges::Entry::new(it, &v.settings)
                            {
                                v.cache_badges.queue_background_entry(v.playlist_library.active_playlist_id(), entry);
                            }
                            if let Some(rules) = rules.filter(|_| imported_ids.contains(&original_id))
                                && r.source_validated
                                && let MediaSource::File(path) = &it.source
                                && it.duration.is_some_and(|d| d.is_finite() && d > 0.0)
                            {
                                for stream in rules.bitrate_streams(it.video_stream, it.audio_stream) {
                                    v.bitrate_generation.enqueue(
                                        super::bitrate_generation::Request {
                                            path: path.clone(),
                                            stream,
                                            directory: directory.clone(),
                                        },
                                        false,
                                        &mut v.background_tasks,
                                    );
                                }
                                if let Some(stream) = it.audio_stream
                                    && rules.waveform_for(it.video_stream.is_some())
                                {
                                    v.thumbnails.waveform.enqueue(path.clone(), Some(stream), &v.settings, false);
                                    v.thumbnails.waveform.protect_import_generation(path);
                                }
                            }
                            if let Some(rules) = rules.filter(|_| imported_ids.contains(&original_id))
                                && r.source_validated
                                && let MediaSource::File(path) = &it.source
                                && let Some(stream) = it.video_stream
                                && it.duration.is_some_and(|d| d.is_finite() && d > 0.0)
                            {
                                barcode_jobs.push(SourceBarcodeImportJob {
                                    path: path.clone(),
                                    stream,
                                    directory: directory.clone(),
                                    rules: rules.barcodes,
                                    profiles,
                                    force: false,
                                });
                                if rules.representative_thumbnail
                                    && let Some(destination) = destination
                                {
                                    pack_targets.push((destination, *persistent, it.source.clone(), r.clone(), rules));
                                }
                                if rules.filmstrip || rules.representative_thumbnail {
                                    v.playlist_previews.protect_import_generation(path);
                                }
                                if rules.filmstrip {
                                    v.playlist_previews.generate_missing(path.clone(), Some(stream), policy);
                                } else if rules.representative_thumbnail {
                                    if let (Some(playlist), Some(row)) = (
                                        v.playlist_library.active_playlist_id(),
                                        super::playlist_thumbnails::RepresentativeRow::new(
                                            it,
                                            &v.settings.with_thumbnail_policy(policy),
                                        ),
                                    ) {
                                        v.playlist_previews.generate_auto_representative(playlist, row, policy);
                                    } else {
                                        v.playlist_previews.generate_representative(path.clone(), Some(stream), policy);
                                    }
                                }
                            }
                        }
                    }
                    for job in barcode_jobs {
                        v.source_barcode_import.enqueue(job, &mut v.background_tasks);
                    }
                    v.start_source_barcode_import(cx);
                    for (destination, item, source, result, rules) in pack_targets {
                        v.remember_import_pack_targets(destination, &[item], &source, &result, rules, policy);
                    }
                    cx.notify();
                });
                if applied.is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |v, cx| {
                if v.collection_panel.refresh_incomplete() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn enqueue_paths_at(
        &mut self,
        at: usize,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(d) = paths.first().and_then(|p| p.parent()) {
            self.settings.last_dir = Some(d.to_path_buf());
        }
        let sources = playlist::expand_playlist_paths(&paths);
        if sources.is_empty() {
            if !paths.is_empty() {
                self.osd("No supported media files", cx);
            }
            return;
        }
        self.enqueue_at(at, sources, window, cx);
    }

    pub(super) fn clear_inactive_playlist_contents(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        id: playlist::collections::PlaylistId,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        if self.playlist_library.collection_id() != collection || self.playlist_library.active_playlist_id() == Some(id)
        {
            self.osd("Could not clear playlist - the playlist or collection changed", cx);
            return;
        }
        let name = self.playlist_library.playlist_browse_name(id).unwrap_or("Unavailable playlist").to_owned();
        let parked = self
            .parked_playlist_history
            .iter()
            .find(|(owner, ..)| *owner == id)
            .map(|(_, name, snapshot, history)| (name.as_str(), snapshot, history));
        match self.playlist_library.clear_inactive_recorded(id, parked) {
            Ok(Some((name, snapshot, history))) => {
                self.parked_playlist_history.retain(|(owner, ..)| *owner != id);
                self.parked_playlist_history.push_back((id, name.clone(), snapshot, history));
                self.enforce_history_budget();
                self.collection_panel.invalidate_media_previews();
                self.playlist_previews.invalidate_read_cache();
                self.osd(format!("Cleared playlist '{name}'"), cx);
            }
            Ok(None) => {}
            Err(err) => self.osd(format!("Could not clear playlist '{name}' - {err}"), cx),
        }
        cx.notify();
    }

    pub(super) fn prompt_inactive_playlist_add(
        &mut self,
        collection: Option<playlist::collections::CollectionId>,
        id: playlist::collections::PlaylistId,
        dirs_mode: bool,
        playlists_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.playlist_library.collection_id() != collection || !self.playlist_library.writable {
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !dirs_mode,
            directories: dirs_mode,
            multiple: true,
            prompt: Some(
                if playlists_only {
                    "Import playlist from file"
                } else if dirs_mode {
                    "Add folder"
                } else {
                    "Add files"
                }
                .into(),
            ),
        });
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| match rx.await {
            Ok(Ok(Some(mut paths))) => {
                if playlists_only {
                    paths.retain(|p| {
                        p.extension().is_some_and(|e| {
                            playlist::PLAYLIST_EXTS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str())
                        })
                    });
                }
                let sources = executor
                    .spawn(async move {
                        playlist::expand_playlist_paths(&paths)
                            .into_iter()
                            .map(|source| match source {
                                MediaSource::File(path) if path.is_relative() => {
                                    MediaSource::File(std::path::absolute(&path).unwrap_or(path))
                                }
                                source => source,
                            })
                            .collect::<Vec<_>>()
                    })
                    .await;
                let _ = this.update(cx, |v, cx| {
                    if v.reject_pending_history_edit(cx) {
                        return;
                    }
                    if v.playlist_library.collection_id() != collection
                        || v.playlist_library.active_playlist_id() == Some(id)
                    {
                        v.osd("Could not add files - the playlist or collection changed", cx);
                        return;
                    }
                    if sources.is_empty() {
                        v.osd("No supported media files", cx);
                        return;
                    }
                    let count = sources.len();
                    let name = v.playlist_library.playlist_browse_name(id).unwrap_or("Unavailable playlist").to_owned();
                    let parked = v
                        .parked_playlist_history
                        .iter()
                        .find(|(owner, ..)| *owner == id)
                        .map(|(_, name, snapshot, history)| (name.as_str(), snapshot, history));
                    match v.playlist_library.add_inactive_recorded(id, sources, parked) {
                        Ok(Some((name, snapshot, history))) => {
                            v.probe_inactive_import(id, snapshot.sources.len().saturating_sub(count), &snapshot, cx);
                            v.parked_playlist_history.retain(|(owner, ..)| *owner != id);
                            v.parked_playlist_history.push_back((id, name.clone(), snapshot, history));
                            v.enforce_history_budget();
                            v.collection_panel.invalidate_media_previews();
                            v.playlist_previews.invalidate_read_cache();
                            v.osd(format!("Added {count} item(s) to playlist '{name}'"), cx);
                        }
                        Ok(None) => {}
                        Err(err) => v.osd(format!("Could not add files to playlist '{name}' - {err}"), cx),
                    }
                    cx.notify();
                });
            }
            Ok(Err(err)) => {
                let _ = this.update(cx, |v, cx| v.osd(format!("File dialog failed: {err}"), cx));
            }
            _ => {}
        })
        .detach();
    }

    pub(super) fn prompt_playlist_add(&mut self, dirs_mode: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt_playlist_add_paths(dirs_mode, false, window, cx);
    }

    pub(super) fn prompt_playlist_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt_playlist_add_paths(false, true, window, cx);
    }

    fn prompt_playlist_add_paths(
        &mut self,
        dirs_mode: bool,
        playlists_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !dirs_mode,
            directories: dirs_mode,
            multiple: true,
            prompt: Some(
                if playlists_only {
                    "Import playlist from file"
                } else if dirs_mode {
                    "Add folder"
                } else {
                    "Add files"
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |this, cx| match rx.await {
            Ok(Ok(Some(mut paths))) => {
                let _ = this.update_in(cx, |v, window, cx| {
                    if playlists_only {
                        paths.retain(|p| {
                            p.extension().is_some_and(|e| {
                                playlist::PLAYLIST_EXTS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str())
                            })
                        });
                        if paths.is_empty() {
                            v.osd("No supported playlist files", cx);
                            return;
                        }
                    }
                    v.enqueue_paths_at(v.playlist.items.len(), paths, window, cx);
                });
            }
            Ok(Err(e)) => {
                let _ = this.update(cx, |v, cx| v.osd(format!("File dialog failed: {e}"), cx));
            }
            _ => {}
        })
        .detach();
    }

    pub fn prompt_open(&mut self, dirs_mode: bool, subtitle: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !dirs_mode,
            directories: dirs_mode,
            multiple: !subtitle,
            prompt: Some(if subtitle { "Load Subtitles" } else { "Open" }.into()),
        });
        cx.spawn_in(window, async move |this, cx| match rx.await {
            Ok(Ok(Some(paths))) if !paths.is_empty() => {
                let _ = this.update_in(cx, |v, window, cx| {
                    if subtitle {
                        v.player.add_subtitle_file(&paths[0]);
                        v.remember_subtitles(true);
                    } else {
                        v.open_paths(paths, window, cx);
                    }
                });
            }
            Ok(Err(e)) => {
                let _ = this.update(cx, |v, cx| v.osd(format!("File dialog failed: {e}"), cx));
            }
            _ => {}
        })
        .detach();
    }

    /// Opens a disc: reads the title list first so the main feature plays.
    pub fn open_dvd_auto(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        self.reading_disc = true;
        self.player.stop();
        self.osd("Reading disc…", cx);
        self.probe_dvd_titles(path, Some(()), window, cx);
    }

    fn probe_dvd_titles(&mut self, path: String, then_play: Option<()>, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = self.engine_config();
        let p = path.clone();
        let task = cx.background_executor().spawn(async move { disc::probe_titles(&p, &cfg, 99) });
        cx.spawn_in(window, async move |this, cx| {
            let titles = task.await;
            let _ = this.update_in(cx, |v, window, cx| {
                let main = disc::main_title(&titles);
                v.dvd_titles = Some((path.clone(), titles));
                if then_play.is_some() {
                    v.reading_disc = false;
                    match main {
                        Some(t) => v.play_dvd_title(path, t, window, cx),
                        None => v.osd("Could not read the disc (no titles found)", cx),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A whole DVD (title 0) starts at its own menu, unless this build
    /// can't show menus: then it plays the main feature.
    pub fn dvd_menus_on(&self) -> bool {
        engine::dvd_menus_available()
    }

    /// A DVD playing with its menus shows buttons: arrow keys, Enter and
    /// the mouse go to them.
    pub fn dvd_buttons(&self) -> bool {
        self.player.with_state(|s| s.dvd.as_ref().is_some_and(|d| d.takes_input()))
    }

    /// Shows one of the disc's menus. A DVD playing title by title is
    /// reopened with its menus first.
    pub fn dvd_menu(&mut self, menu: DvdMenu, window: &mut Window, cx: &mut Context<Self>) {
        if self.player.with_state(|s| s.dvd.is_some()) {
            let ok = self.player.dvd_command(DvdCommand::Menu(menu))
                || (menu == DvdMenu::Root && self.player.dvd_command(DvdCommand::Menu(DvdMenu::Title)));
            if !ok {
                self.osd("The disc doesn't offer that menu here", cx);
            }
            return;
        }
        let Some(MediaSource::Dvd { path, .. }) = self.player.with_state(|s| s.source.clone()) else {
            self.osd("Disc menus are for DVDs", cx);
            return;
        };
        if !engine::dvd_menus_available() {
            self.osd(format!("This build of {APP_DISPLAY_NAME} can't show DVD menus"), cx);
            return;
        }
        if self.reject_pending_history_edit(cx) {
            return;
        }
        self.save_current_position();
        let src = MediaSource::Dvd { path, title: 0, angle: 1 };
        if let Some(i) = self.playlist.current {
            if self.playlist.items[i].source != src {
                self.invalidate_untracked_playlist_edit();
            }
            self.playlist.items[i].source = src.clone();
            self.playlist.items[i].title = None;
        }
        self.player.load(src, LoadOptions::default());
        self.load_counter += 1;
        cx.notify();
        let _ = window;
    }

    /// Sends a remote-control command to a DVD playing with its menus.
    pub fn dvd(&mut self, cmd: DvdCommand, cx: &mut Context<Self>) {
        if self.player.dvd_command(cmd) {
            cx.notify();
        }
    }

    /// A point in the window → the DVD picture's own pixels (for buttons).
    pub fn dvd_point(&self, p: gpui::Point<Pixels>) -> Option<(f32, f32)> {
        let rect = super::render::video_rect(self.video_bounds.get(), self.frame_size, self.aspect, self.zoom);
        let (cw, ch) = self.player.subtitle_canvas();
        let (w, h) = (f32::from(rect.size.width), f32::from(rect.size.height));
        if cw == 0 || ch == 0 || w <= 0.0 || h <= 0.0 {
            return None;
        }
        let (x, y) = (f32::from(p.x - rect.origin.x) / w, f32::from(p.y - rect.origin.y) / h);
        ((0.0..1.0).contains(&x) && (0.0..1.0).contains(&y)).then_some((x * cw as f32, y * ch as f32))
    }

    /// Reads an audio CD's track list and puts one playlist item per track
    /// in place of item `idx` (the whole disc), then plays the first.
    pub fn open_audio_cd(
        &mut self,
        device: String,
        idx: usize,
        paused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reading_disc = true;
        self.player.stop();
        self.osd("Reading CD…", cx);
        let d = device.clone();
        let task = cx.background_executor().spawn(async move { engine::cdda::read_toc(&d) });
        cx.spawn_in(window, async move |this, cx| {
            let toc = task.await;
            let _ = this.update_in(cx, |v, window, cx| {
                v.reading_disc = false;
                let toc = match toc {
                    Ok(t) => t,
                    Err(e) => {
                        if let Some(it) = v.playlist.items.get_mut(idx) {
                            it.failed = true;
                        }
                        v.osd(format!("Could not read the CD: {e}"), cx);
                        cx.notify();
                        return;
                    }
                };
                v.play_cd_tracks(device, &toc, Some(idx), 0, paused, window, cx);
            });
        })
        .detach();
    }

    /// Puts an audio CD's tracks in the playlist (in place of item `replace`,
    /// or replacing everything) and plays track number `first` (0-based).
    #[allow(clippy::too_many_arguments)]
    pub fn play_cd_tracks(
        &mut self,
        device: String,
        toc: &engine::cdda::CdToc,
        replace: Option<usize>,
        first: usize,
        paused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let sources: Vec<MediaSource> =
            toc.tracks.iter().map(|t| MediaSource::Cd { device: device.clone(), track: t.number }).collect();
        if sources.is_empty() {
            self.osd("The CD has no audio tracks", cx);
            return;
        }
        self.invalidate_untracked_playlist_edit();
        let at = match replace.filter(|&i| i < self.playlist.items.len()) {
            Some(i) => {
                self.playlist.remove(i);
                i
            }
            None => {
                self.save_current_position();
                self.playlist.clear();
                0
            }
        };
        let range = self.playlist.insert(at, sources);
        for (it, t) in self.playlist.items[range.clone()].iter_mut().zip(&toc.tracks) {
            it.title = Some(t.title.clone().unwrap_or_else(|| format!("Track {}", t.number)));
            it.artist = t.artist.clone();
            it.duration = Some(t.duration());
            it.probed = true;
        }
        self.start_item(range.start + first.min(range.len() - 1), true, paused, window, cx);
    }

    pub fn play_dvd_title(&mut self, path: String, title: u32, window: &mut Window, cx: &mut Context<Self>) {
        if self.reject_pending_history_edit(cx) {
            return;
        }
        let src = MediaSource::Dvd { path, title, angle: 1 };
        let idx = self.playlist.current.filter(|&i| matches!(self.playlist.items[i].source, MediaSource::Dvd { .. }));
        match idx {
            Some(i) => {
                if self.playlist.items[i].source != src {
                    self.invalidate_untracked_playlist_edit();
                }
                self.playlist.items[i].source = src.clone();
                self.playlist.items[i].title = Some(format!("DVD – Title {title}"));
                let start_at = if self.settings.resume_playback { self.resume.get(&src.key()) } else { None };
                let start_paused = self.settings.start_paused;
                self.player.load(src.clone(), LoadOptions { start_at, start_paused, ..Default::default() });
                self.settings.add_recent(&src);
                self.load_counter += 1;
                window.set_window_title(&super::media_window_title(self.playlist.items[i].display_title()));
            }
            None => {
                self.invalidate_untracked_playlist_edit();
                self.playlist.clear();
                self.playlist.add(vec![src]);
                self.play_index(0, window, cx);
            }
        }
        cx.notify();
    }

    fn fit_window_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Hidden in the tray: fit once shown again (`show_window`).
        if self.fitted_for == Some(self.load_counter) || self.hidden_to_tray {
            return;
        }
        self.fitted_for = Some(self.load_counter);
        if self.settings.fit_window_to_video {
            self.fit_window(true, window, cx);
        }
    }

    /// Sizes the window to the video (capped to the screen). Opening a file
    /// only grows it (`grow_only`): a small video leaves a larger window as it
    /// is. The Fit Window to Video command fits it exactly, shrinking too.
    pub fn fit_window(&mut self, grow_only: bool, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_fullscreen() || window.is_maximized() {
            return;
        }
        let Some(v) = self.player.with_state(|s| s.video.clone()) else { return };
        if self.player.with_state(|s| s.media.as_ref().map(|m| !m.has_video()).unwrap_or(true)) {
            return;
        }
        let aspect = match self.aspect {
            Aspect::Ratio(r, _) => r,
            _ => v.display_aspect,
        };
        if v.height <= 0 || !aspect.is_finite() {
            return;
        }
        let scale = window.scale_factor() as f64;
        let mut vh = v.height as f64 / scale;
        let mut vw = vh * aspect;
        // Wayland only reports the window's output once it has been entered, and
        // never a "primary" one; fall back to the smallest known output.
        let screen = window
            .display(cx)
            .or_else(|| cx.primary_display())
            .map(|d| d.bounds().size)
            .or_else(|| {
                cx.displays()
                    .iter()
                    .map(|d| d.bounds().size)
                    .min_by(|a, b| a.height.partial_cmp(&b.height).unwrap_or(std::cmp::Ordering::Equal))
            })
            .unwrap_or(size(px(1920.), px(1080.)));
        let (sw, sh) = (f32::from(screen.width) as f64 * 0.85, f32::from(screen.height) as f64 * 0.85);
        let chrome_h =
            f32::from(window.viewport_size().height) as f64 - f32::from(self.video_bounds.get().size.height) as f64;
        let side = if self.show_playlist && !self.settings.playlist_autohide_for(false) { 320.0 } else { 0.0 };
        let k = ((sw - side) / vw).min((sh - chrome_h) / vh).min(1.0);
        vw *= k;
        vh *= k;
        // Never narrower than the bottom bar's controls need.
        let min_w = super::bar::min_window_width(&self.settings.bar_controls) as f64;
        let (mut w, mut h) = ((vw + side).max(480.0).max(min_w), (vh + chrome_h).max(320.0));
        if grow_only {
            let now = window.viewport_size();
            let (cw, ch) = (f32::from(now.width) as f64, f32::from(now.height) as f64);
            if w <= cw + 1.0 && h <= ch + 1.0 {
                return;
            }
            w = w.max(cw);
            h = h.max(ch);
        }
        let want = size(px(w as f32), px(h as f32));
        window.resize(want);
        self.pending_fit = Some((want, 4));
    }

    pub fn is_fullscreen(&self, window: &Window) -> bool {
        window.is_fullscreen()
    }

    pub(super) fn playlist_autohide(&self) -> bool {
        self.settings.playlist_autohide_for(self.in_fullscreen)
    }

    pub(super) fn set_playlist_autohide(&mut self, enabled: bool) {
        self.settings.set_playlist_autohide_for(self.in_fullscreen, enabled);
        self.playlist_autohide_open = false;
        self.playlist_previews.hover = None;
        self.playlist_hovered = None;
    }

    /// Whether the playlist is enabled, even when temporarily autohidden.
    pub(super) fn playlist_enabled(&self) -> bool {
        if self.in_fullscreen { self.fs_playlist } else { self.show_playlist }
    }

    pub(super) fn playlist_region_shown(&self) -> bool {
        self.playlist_enabled() && (!self.playlist_autohide() || self.playlist_autohide_open)
    }

    pub fn playlist_shown(&self) -> bool {
        self.playlist_region_shown()
            && !(self.collection_panel.open && self.collection_panel.replace_media)
            && self.browsed_playlist_id().is_none()
    }

    pub(super) fn update_playlist_autohide(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.playlist_autohide() || !self.playlist_enabled() {
            return;
        }
        if self.menu.is_some()
            || self.dialog.is_some()
            || self.drag.is_some()
            || self.scrub.is_some()
            || cx.has_active_drag()
            || super::widgets::scrollbar_dragging()
        {
            return;
        }
        let hovered = window.is_window_hovered();
        if window.is_window_active() && self.collection_panel.open && self.collection_filter_focused(window, cx) {
            return;
        }
        if window.is_window_active()
            && self.playlist_filter_open
            && self.inputs.get("playlist_filter").is_some_and(|input| input.focus_handle(cx).is_focused(window))
        {
            return;
        }
        let viewport = window.viewport_size();
        let bounds = if self.collection_panel.open {
            self.collection_panel.region_bounds.get()
        } else {
            self.playlist_bounds.get()
        };
        let pos = window.mouse_position();
        let open = hovered
            && if self.playlist_autohide_open && bounds.size.width > px(0.) {
                bounds.contains(&pos)
            } else {
                pos.x >= viewport.width - px(16.)
                    && pos.x <= viewport.width
                    && pos.y >= px(0.)
                    && pos.y <= viewport.height
            };
        if open != self.playlist_autohide_open {
            self.playlist_autohide_open = open;
            if !open {
                self.playlist_previews.hover = None;
                self.playlist_hovered = None;
            }
            cx.notify();
        }
    }

    pub fn toggle_playlist(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.playlist_previews.hover = None;
        self.track_fullscreen(window);
        if self.in_fullscreen {
            self.fs_playlist = !self.fs_playlist;
        } else {
            self.show_playlist = !self.show_playlist;
            self.settings.set_playlist_visibility(false, self.show_playlist);
        }
        self.playlist_autohide_open = self.playlist_enabled();
        cx.notify();
    }

    /// Called every render: reset the transient reveal state when switching modes.
    pub fn track_fullscreen(&mut self, window: &Window) {
        let fs = window.is_fullscreen();
        if fs != self.in_fullscreen {
            self.in_fullscreen = fs;
            self.playlist_autohide_open = false;
            if fs {
                self.fs_playlist = self.settings.fullscreen_playlist_initially_visible();
            }
        }
    }

    pub fn input(
        &mut self,
        key: &'static str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        if let Some(e) = self.inputs.get(key) {
            return e.clone();
        }
        let ph = placeholder.to_string();
        let e = cx.new(|cx| TextInput::new(cx, ph));
        let sub = cx.subscribe_in(&e, window, move |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Submit => this.on_input_submit(key, window, cx),
            InputEvent::Cancel if key == "volume" => this.finish_volume_edit(false, window, cx),
            InputEvent::Cancel if key == "playlist_switch" => {
                this.close_menu(cx);
                if this.dialog == Some(Dialog::RecycleBin) {
                    window.focus(&this.focus);
                } else if this.collection_panel.open
                    && this.collection_panel.replace_media
                    && this.playlist_region_shown()
                {
                    window.focus(&this.collection_panel.focus);
                } else {
                    window.focus(&this.playlist_focus);
                }
            }
            InputEvent::Cancel if key == "trash_restore_name" && this.dialog == Some(Dialog::RecycleBin) => {
                this.trash_destination = None;
                this.trash_message = None;
                window.focus(&this.focus);
                cx.notify();
            }
            InputEvent::Cancel if key == "collection_filter" => {
                this.collection_panel.filter_open = false;
                window.focus(&this.collection_panel.focus);
                cx.notify();
            }
            InputEvent::Cancel if key == "playlist_filter" => {
                this.playlist_filter_open = false;
                window.focus(&this.playlist_focus);
                cx.notify();
            }
            InputEvent::Cancel => this.close_dialog(window, cx),
            InputEvent::Changed => this.on_input_changed(key, cx),
        });
        self._subs.push(sub);
        if key == "playlist_filter" || key == "collection_filter" {
            let focus = e.focus_handle(cx);
            self._subs.push(cx.on_focus(&focus, window, |_, _, cx| cx.notify()));
            self._subs.push(cx.on_blur(&focus, window, |_, _, cx| cx.notify()));
        }
        self.inputs.insert(key, e.clone());
        e
    }

    /// Swaps the volume percentage for a text field (double-click on it).
    pub fn start_volume_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input("volume", "%", window, cx);
        let t = self.theme;
        let pct = format!("{:.0}", self.player.volume() * 100.0);
        input.update(cx, |i, cx| {
            i.colors = (t.text, t.text_disabled, t.accent_soft, t.accent);
            i.set_text(pct, cx);
        });
        let fh = input.focus_handle(cx);
        window.focus(&fh);
        self.editing_volume = true;
        // Clicking elsewhere applies what was typed.
        self.volume_blur = Some(cx.on_blur(&fh, window, |this, window, cx| this.finish_volume_edit(true, window, cx)));
        cx.notify();
    }

    /// Ends volume editing; `apply` sets the typed percentage (Enter / blur),
    /// otherwise it is discarded (Escape).
    pub fn finish_volume_edit(&mut self, apply: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editing_volume {
            return;
        }
        self.editing_volume = false;
        self.volume_blur = None;
        if apply {
            let text = self.inputs.get("volume").map(|i| i.read(cx).text()).unwrap_or_default();
            match parse_volume(&text) {
                Some(pct) => self.set_volume(pct / 100.0, cx),
                None => self.osd("Type a volume like 80 or 80%", cx),
            }
        }
        window.focus(&self.focus);
        cx.notify();
    }

    pub fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bitrate_panel = None;
        if self.dialog == Some(Dialog::BackgroundTasks) && self.background_cancel_confirmation {
            self.background_cancel_confirmation = false;
            window.focus(&self.focus);
            cx.notify();
            return;
        }
        self.background_cancel_confirmation = false;
        if self.drag.is_some() {
            self.end_drag(window, cx);
        }
        self.modal_drag_origin = None;
        self.visualization_target = None;
        self.visualization_selection = Default::default();
        if !(matches!(self.dialog, Some(Dialog::NamePlaylist(true) | Dialog::RenameInactivePlaylist(_)))
            && self.menu.as_ref().is_some_and(|menu| menu.playlist_management.is_some()))
        {
            self.close_menu(cx);
        }

        if let Some(Dialog::Integrate) = self.dialog {
            let _ = std::fs::create_dir_all(crate::settings::config_dir());
            let _ = std::fs::write(crate::integration::prompt_marker(), b"asked");
        }
        self.capturing_key = None;
        self.transaction_rows.clear();
        if self.dialog == Some(Dialog::RecycleBin) {
            // The Recycle Bin may have consumed the watcher notification for
            // a new incoming restore/copy/move while reviewing requests.
            self.playlist_library.retry_transfers(true);
        }
        self.trash_previews.clear();
        self.trash_records.clear();
        self.trash_selection.clear();
        self.trash_destination = None;
        self.trash_requests.clear();
        self.trash_request_error = None;
        self.trash_message = None;
        self.trash_purge_confirmation = None;
        if self.dialog.take().is_some() {
            self.settings.save();
        }
        window.focus(&self.focus);
        cx.notify();
    }

    pub fn engine_config(&self) -> crate::engine::EngineConfig {
        self.settings.engine_config()
    }

    /// Cancel old-directory requests before changing the setting. Otherwise a
    /// checkpoint can resurrect work that the cache switch implicitly cancelled.
    pub(super) fn set_generation_cache_directory(&mut self, directory: Option<PathBuf>, cx: &mut Context<Self>) {
        let old_directory = self.settings.thumbnail_cache_dir();
        let mut next = self.settings.clone();
        next.thumbnail_cache_dir = directory.clone();
        if old_directory != next.thumbnail_cache_dir() {
            self.cancel_all_background_tasks(cx);
            self.import_pack_targets.clear();
        }
        self.settings.thumbnail_cache_dir = directory;
        self.apply_settings(cx);
        self.save_generation_checkpoint();
    }

    pub fn apply_settings(&mut self, cx: &mut Context<Self>) {
        self.update_thumbnails(self.in_fullscreen);
        self.player.set_config(self.engine_config());
        icons::set_use_system_theme(self.settings.icon_theme == crate::settings::IconTheme::System);
        self.settings.save();
        cx.notify();
    }

    // ───────────────────────── track helpers ─────────────────────────

    pub fn select_track(&mut self, kind: TrackKind, id: Option<TrackId>, cx: &mut Context<Self>) {
        self.player.select_track(kind, id);
        if kind == TrackKind::Audio
            && let Some(item) = self.playlist.current.and_then(|i| self.playlist.items.get_mut(i))
        {
            item.audio_stream = match id {
                Some(TrackId::Stream(i)) => Some(i),
                _ => item.audio_stream,
            };
            self.cache_badges.invalidate();
        }
        let label = self.track_label(kind, id);
        let what = match kind {
            TrackKind::Audio => "Audio",
            TrackKind::Subtitle => "Subtitles",
            TrackKind::Video => "Video",
        };
        if kind == TrackKind::Subtitle {
            // Picking a track turns subtitles on, "Off" turns them off.
            self.remember_subtitles(id.is_some());
        }
        self.osd(format!("{what}: {label}"), cx);
    }

    pub fn track_label(&self, kind: TrackKind, id: Option<TrackId>) -> String {
        let Some(id) = id else { return "Off".into() };
        self.player.with_state(|s| {
            s.media
                .as_ref()
                .and_then(|m| m.tracks_of(kind).enumerate().find(|(_, t)| t.id == id).map(|(n, t)| t.label(n + 1)))
                .unwrap_or_else(|| "?".into())
        })
    }

    /// Subtitles are on (the user's choice, kept across files and launches).
    /// A chosen track is hidden while they are off.
    /// Identifies the subtitles on screen now (what `video_area` shows).
    fn subtitle_signature(&mut self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut subs = std::mem::take(&mut self.subs);
        subs.clear();
        let dvd_nav = self.player.with_state(|s| s.dvd.is_some());
        if (self.subs_visible() || dvd_nav) && self.player.is_active() {
            self.player.subtitles_at(self.player.position() - self.sub_delay, &mut subs);
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for ev in &subs {
            (ev.start.to_bits(), ev.end.to_bits()).hash(&mut h);
            match &ev.content {
                crate::engine::SubContent::Text(t) => t.hash(&mut h),
                crate::engine::SubContent::Bitmap(b) => (Arc::as_ptr(b) as usize).hash(&mut h),
            }
        }
        self.subs = subs;
        h.finish()
    }

    pub fn subs_visible(&self) -> bool {
        self.settings.show_subtitles
    }

    /// Subtitles are on screen (a track is chosen and not hidden).
    pub fn subs_shown(&self) -> bool {
        self.subs_visible() && self.player.with_state(|s| s.selected.subtitle.is_some())
    }

    /// The subtitle track to show when the user asks for subtitles.
    fn best_subtitle(&self) -> Option<TrackId> {
        let langs = self.settings.engine_config().sub_langs;
        self.player.with_state(|s| s.media.as_ref().and_then(|m| engine::pick_subtitle(m, &langs)))
    }

    /// Records the user's subtitle on/off choice: saved right away, and the
    /// engine starts later files (and the one queued next) with it.
    fn remember_subtitles(&mut self, on: bool) {
        if self.settings.show_subtitles == on {
            return;
        }
        self.settings.show_subtitles = on;
        self.player.set_config(self.engine_config());
        self.settings.save();
    }

    /// With subtitles on, a file that started without a track (it was queued
    /// before they were turned on, or its subtitle file loaded later) gets
    /// the best one.
    pub fn ensure_subtitle(&mut self) {
        if !self.subs_visible() || self.player.with_state(|s| s.selected.subtitle.is_some()) {
            return;
        }
        if let Some(id) = self.best_subtitle() {
            self.player.select_track(TrackKind::Subtitle, Some(id));
        }
    }

    /// Turns subtitles on or off (Preferences): the same as the subtitle button.
    pub fn set_show_subtitles(&mut self, on: bool) {
        self.remember_subtitles(on);
        self.ensure_subtitle();
    }

    /// Show / hide subtitles. Showing picks the best track by itself when
    /// none is chosen yet, and later files and launches follow the choice.
    fn toggle_subtitles(&mut self, cx: &mut Context<Self>) {
        let cur = self.player.with_state(|s| s.selected.subtitle);
        if self.subs_visible() && cur.is_some() {
            self.remember_subtitles(false);
            // A DVD with menus always draws its pictures (buttons, forced
            // subtitles): deselect rather than hide.
            if self.player.with_state(|s| s.dvd.is_some()) {
                self.player.select_track(TrackKind::Subtitle, None);
            }
            self.osd("Subtitles off", cx);
            return;
        }
        let Some(id) = cur.or_else(|| self.best_subtitle()) else {
            // Nothing to show here, but later files come with subtitles.
            self.remember_subtitles(true);
            self.osd("No subtitles", cx);
            return;
        };
        if cur.is_none() {
            self.select_track(TrackKind::Subtitle, Some(id), cx);
        } else {
            self.remember_subtitles(true);
            let label = self.track_label(TrackKind::Subtitle, Some(id));
            self.osd(format!("Subtitles: {label}"), cx);
        }
    }

    /// Next (`step` 1) or previous (-1) track. Subtitles move between
    /// languages; when they are off, this turns them on with the best one.
    fn cycle_track(&mut self, kind: TrackKind, step: isize, cx: &mut Context<Self>) {
        let (ids, cur) = self.player.with_state(|s| {
            let ids: Vec<TrackId> = s
                .media
                .as_ref()
                .map(|m| m.tracks_of(kind).filter(|t| !t.is_cover_art).map(|t| t.id).collect())
                .unwrap_or_default();
            let cur = match kind {
                TrackKind::Audio => s.selected.audio,
                TrackKind::Subtitle => s.selected.subtitle,
                TrackKind::Video => s.selected.video,
            };
            (ids, cur)
        });
        if ids.is_empty() {
            self.osd(if kind == TrackKind::Audio { "No audio tracks" } else { "No subtitles" }, cx);
            return;
        }
        let pos = ids.iter().position(|i| Some(*i) == cur);
        let next = match pos {
            Some(_) if kind == TrackKind::Subtitle && !self.subs_visible() => cur,
            Some(p) => Some(ids[(p as isize + step).rem_euclid(ids.len() as isize) as usize]),
            None if kind == TrackKind::Subtitle => self.best_subtitle().or(Some(ids[0])),
            None => Some(ids[0]),
        };
        self.select_track(kind, next, cx);
    }

    pub(super) fn step_volume(&mut self, direction: f64, cx: &mut Context<Self>) {
        let delta = direction * self.settings.volume_step / 100.0;
        self.set_volume(volume_after_step(self.player.volume(), delta), cx);
    }

    pub fn set_volume(&mut self, v: f64, cx: &mut Context<Self>) {
        // Media-key clients (MPRIS) can send anything, NaN included.
        if !v.is_finite() {
            return;
        }
        let max = self.settings.max_volume as f64 / 100.0;
        let v = v.clamp(0.0, max);
        self.player.set_volume(v);
        self.player.set_muted(false);
        self.settings.volume = v;
        self.osd(format!("Volume {:.0}%", v * 100.0), cx);
    }

    pub fn set_speed(&mut self, s: f64, cx: &mut Context<Self>) {
        self.player.set_speed(s);
        self.osd(format!("Speed {}", super::widgets::format_speed(self.player.speed())), cx);
    }

    pub fn set_video_adjust(&mut self, adj: VideoAdjust, cx: &mut Context<Self>) {
        self.video_adjust = adj.clone();
        self.player.set_video_adjust(adj);
        cx.notify();
    }

    pub fn seek_relative(&mut self, secs: f64, precise: bool, cx: &mut Context<Self>) {
        if !self.player.is_active() {
            return;
        }
        self.player.seek(secs, true, precise || self.settings.exact_seeks);
        let target = (self.player.position()).max(0.0);
        let d = self.player.duration();
        self.osd(format!("{} / {}", super::widgets::format_time(target), super::widgets::format_time(d)), cx);
        cx.notify();
    }

    /// The position the progress bar and time show: under the pointer while
    /// the bar is dragged and the video hasn't caught up (keyframe seeks lag
    /// and land near it), otherwise the playback position, which keeps
    /// moving while the bar is held still.
    pub fn shown_position(&self) -> f64 {
        match &self.scrub {
            Some(s) if s.sought != Some((s.frac, true)) => s.frac as f64 * self.player.duration(),
            _ => self.player.position(),
        }
    }

    /// The progress bar was pressed at `f`: seeks there (exactly) and, if
    /// set to, pauses until it is released.
    pub fn scrub_start(&mut self, f: f32, cx: &mut Context<Self>) {
        let pause = self.settings.seek_drag == crate::settings::SeekDragMode::Pause && !self.player.paused();
        if pause {
            self.player.set_paused(true);
        }
        let now = Instant::now();
        self.scrub = Some(Scrub {
            frac: f,
            sought: None,
            last_seek: now,
            seek_scheduled: false,
            last_move: now,
            settle_scheduled: false,
            resume: pause,
        });
        self.seek_hover = Some(f);
        self.seek_fraction(f as f64, cx);
        if let Some(s) = self.scrub.as_mut() {
            s.sought = Some((f, true));
        }
    }

    /// The pointer moved while holding the bar. The bar follows at once;
    /// the video follows with fast keyframe seeks, at most one per
    /// [`SCRUB_INTERVAL`], and lands exactly under the pointer once it
    /// rests for [`SCRUB_SETTLE`].
    pub fn scrub_move(&mut self, f: f32, cx: &mut Context<Self>) {
        let Some(s) = self.scrub.as_mut() else { return };
        if s.frac == f {
            return;
        }
        s.frac = f;
        s.last_move = Instant::now();
        self.seek_hover = Some(f);
        // Snippets from every position passed would stutter: keep quiet
        // until the pointer rests.
        self.player.set_hushed(true);
        self.scrub_seek(cx);
        self.scrub_settle(cx);
        cx.notify();
    }

    fn scrub_settle(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.scrub.as_mut() else { return };
        if s.settle_scheduled || s.sought == Some((s.frac, true)) {
            return;
        }
        let wait = SCRUB_SETTLE.saturating_sub(s.last_move.elapsed());
        if wait.is_zero() {
            s.sought = Some((s.frac, true));
            s.last_seek = Instant::now();
            let f = s.frac as f64;
            self.seek_fraction(f, cx);
            self.player.set_hushed(false);
            return;
        }
        s.settle_scheduled = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |v, cx| {
                if let Some(s) = v.scrub.as_mut() {
                    s.settle_scheduled = false;
                }
                v.scrub_settle(cx);
            });
        })
        .detach();
    }

    fn scrub_seek(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.scrub.as_mut() else { return };
        if s.sought.is_some_and(|(at, _)| at == s.frac) {
            return;
        }
        let wait = SCRUB_INTERVAL.saturating_sub(s.last_seek.elapsed());
        if wait.is_zero() {
            s.last_seek = Instant::now();
            s.sought = Some((s.frac, false));
            let target = self.player.duration() * s.frac as f64;
            self.player.seek(target, false, false);
        } else if !s.seek_scheduled {
            s.seek_scheduled = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |v, cx| {
                    if let Some(s) = v.scrub.as_mut() {
                        s.seek_scheduled = false;
                    }
                    v.scrub_seek(cx);
                });
            })
            .detach();
        }
    }

    /// The bar was released at `f`: lands exactly there (unless the press
    /// already did) and resumes playback if the drag paused it.
    pub fn scrub_end(&mut self, f: f32, cx: &mut Context<Self>) {
        let Some(s) = self.scrub.take() else { return };
        if s.sought != Some((f, true)) {
            self.seek_fraction(f as f64, cx);
        }
        self.player.set_hushed(false);
        if s.resume && self.player.paused() {
            self.player.set_paused(false);
        }
        self.seek_hover = None;
        cx.notify();
    }

    /// Discrete percentage shortcuts use OSD; continuous seekbar scrubbing does not.
    fn jump_to_percent(&mut self, percent: u8, cx: &mut Context<Self>) {
        if !self.player.is_active()
            || !self.player.with_state(|st| st.media.as_ref().is_some_and(|m| m.seekable && !m.is_live))
        {
            return;
        }
        let Some((target, message)) = percentage_jump(self.player.duration(), percent) else { return };
        self.player.seek(target, false, true);
        self.osd(message, cx);
        cx.notify();
    }

    pub fn seek_fraction(&mut self, f: f64, cx: &mut Context<Self>) {
        let d = self.player.duration();
        if d > 0.0 {
            self.player.seek(d * f.clamp(0.0, 1.0), false, true);
            cx.notify();
        }
    }

    pub fn next_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(n) = self.playlist.next_index(true) {
            self.play_index(n, window, cx);
        } else {
            self.osd("End of playlist", cx);
        }
    }

    pub fn prev_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Like most players: restart the current item unless near its start.
        if self.player.position() > 5.0 {
            self.player.seek(0.0, false, true);
            return;
        }
        if let Some(p) = self.playlist.prev_index() {
            self.play_index(p, window, cx);
        }
    }

    pub fn stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_playlist_session(true, false);
        self.stop_after_playlist_save(window, cx);
    }

    fn stop_after_playlist_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.thumbnails.waveform.reset();
        self.reset_thumbnails();
        self.save_current_position();
        self.player.stop();
        let old = self.frame.take();
        self.retire_frame(old);
        self.subs.clear();
        window.set_window_title(APP_DISPLAY_NAME);
        cx.notify();
    }

    pub fn chapter_jump(&mut self, forward: bool, cx: &mut Context<Self>) {
        let chapters = self.player.with_state(|s| s.media.as_ref().map(|m| m.chapters.clone()).unwrap_or_default());
        if chapters.is_empty() {
            let step = self.settings.seek_step_large;
            self.seek_relative(if forward { step } else { -step }, false, cx);
            return;
        }
        let pos = self.player.position();
        let target = if forward {
            chapters.iter().find(|c| c.start > pos + 0.5)
        } else {
            chapters.iter().rev().find(|c| c.start < pos - 2.0).or(chapters.first())
        };
        if let Some(c) = target {
            let (start, title) = (c.start, c.title.clone());
            self.player.seek(start, false, true);
            self.osd(format!("Chapter: {title}"), cx);
        }
    }

    pub fn cycle_repeat(&mut self, cx: &mut Context<Self>) {
        self.playlist.repeat = match self.playlist.repeat {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        };
        self.settings.repeat = self.playlist.repeat;
        let s = match self.playlist.repeat {
            RepeatMode::Off => "Repeat: off",
            RepeatMode::All => "Repeat: all",
            RepeatMode::One => "Repeat: current item",
        };
        self.osd(s, cx);
    }

    pub fn screenshot(&mut self, cx: &mut Context<Self>) {
        if !self.player.has_frame() {
            self.osd("No picture to capture", cx);
            return;
        }
        let name = self
            .player
            .with_state(|s| s.source.as_ref().map(|x| x.display_name()))
            .unwrap_or_else(|| "mavplayer".into());
        let stem = Path::new(&name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or(name);
        let t = self.player.position();
        let ms = (t * 1000.0) as u64;
        let file = format!(
            "{}_{:02}-{:02}-{:02}.{:03}.png",
            stem.replace(['/', '\\', ':'], "_"),
            ms / 3_600_000,
            (ms / 60_000) % 60,
            (ms / 1000) % 60,
            ms % 1000
        );
        self.player.screenshot(self.settings.screenshot_dir().join(file));
    }

    // ───────────────────────── tray ─────────────────────────

    /// "Play in the background" is on and there is a tray icon to come back from.
    pub fn can_hide_to_tray(&self, cx: &App) -> bool {
        self.settings.tray_playback && super::shell::tray_up(cx)
    }

    /// Closing the window hides it instead: a file is open (playing or paused).
    fn hide_on_close(&self, cx: &App) -> bool {
        self.can_hide_to_tray(cx)
            && self.player.is_active()
            && self.player.with_state(|s| matches!(s.status, Status::Playing | Status::Paused | Status::Loading))
    }

    /// Hides the window to the tray. Playback, media keys and the playlist
    /// carry on; the tray icon's menu controls them and brings it back.
    pub fn hide_to_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hidden_to_tray {
            return;
        }
        if !self.can_hide_to_tray(cx) {
            let msg = if self.settings.tray_playback {
                "No system tray to hide in"
            } else {
                "Turn on “Play in the background” in Preferences → Playback first"
            };
            self.osd(msg, cx);
            return;
        }
        // Saved now, in case the session ends while nothing can be seen.
        self.save_state();
        self.close_menu(cx);
        if window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        window.set_window_visible(false);
        self.hidden_to_tray = true;
        self.display_idle.release();
        // Nothing will be drawn: don't convert pictures meanwhile.
        self.video_hidden = true;
        self.player.set_video_hidden(true);
        log::debug!("ui: window hidden to the tray");
        self.update_tray(cx);
    }

    /// Brings the window back from the tray (if hidden) and to the front.
    pub fn show_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_window_with(None, window, cx);
    }

    /// `show_window`, with the activation token of the click that asked for
    /// it (from the tray host), without which a Wayland compositor may leave
    /// the window behind the one in front.
    fn show_window_with(&mut self, token: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.hidden_to_tray {
            self.hidden_to_tray = false;
            window.set_window_visible(true);
            // The next render turns picture conversion back on.
            log::debug!("ui: window shown from the tray");
            self.update_tray(cx);
            self.fit_window_if_needed(window, cx);
            cx.notify();
        }
        match token {
            Some(t) => window.activate_window_with_token(&t),
            None => window.activate_window(),
        }
    }

    /// The window is the one in front, as far as a click on the tray icon
    /// goes. A panel may take the keyboard focus as the icon is pressed
    /// (Plasma on Wayland does), before the click reaches us: a window that
    /// had it a moment ago counts too.
    fn in_front(&self, window: &Window) -> bool {
        window.is_window_active() || self.deactivated_at.is_some_and(|t| t.elapsed() < Duration::from_secs(1))
    }

    /// A click on the tray icon or its menu.
    pub fn on_tray(&mut self, ev: TrayEvent, window: &mut Window, cx: &mut Context<Self>) {
        use souvlaki::MediaControlEvent as Event;
        // Taken whatever the click does: a token works only once, and soon.
        let token = super::tray::take_activation_token();
        match ev {
            // The icon toggles a window that is in front.
            TrayEvent::Activate if !self.hidden_to_tray && self.in_front(window) && self.can_hide_to_tray(cx) => {
                self.hide_to_tray(window, cx)
            }
            TrayEvent::Activate | TrayEvent::Show => self.show_window_with(token, window, cx),
            TrayEvent::Hide => self.hide_to_tray(window, cx),
            TrayEvent::PlayPause => self.on_media_event(Event::Toggle, window, cx),
            TrayEvent::Previous => self.on_media_event(Event::Previous, window, cx),
            TrayEvent::Next => self.on_media_event(Event::Next, window, cx),
            // Handled by the shell.
            TrayEvent::Quit => {}
        }
        self.update_tray(cx);
        cx.notify();
    }

    /// Tells the tray icon's menu what is playing.
    fn update_tray(&self, cx: &mut App) {
        let (status, paused) = (self.player.with_state(|s| s.status.clone()), self.player.paused());
        let state = TrayState {
            controls: self.settings.tray_playback,
            playing: self.player.is_active() && !paused && matches!(status, Status::Playing | Status::Loading),
            has_media: !self.playlist.items.is_empty(),
            title: self.playlist.current.and_then(|i| self.playlist.items.get(i)).map(|it| it.display_title()),
            hidden: self.hidden_to_tray,
        };
        super::shell::set_tray_state(state, cx);
    }

    // ───────────────────────── action handlers ─────────────────────────

    pub fn register_actions<E: gpui::InteractiveElement>(&self, el: E, cx: &mut Context<Self>) -> E {
        macro_rules! on {
            ($el:expr, $($action:ident => |$this:ident, $w:ident, $cx:ident| $body:expr),* $(,)?) => {
                $el$(.on_action(cx.listener(move |$this: &mut Self, _: &$action, $w: &mut Window, $cx: &mut Context<Self>| { $body; $cx.notify(); })))*
            };
        }
        let step = self.settings.seek_step;
        let big = self.settings.seek_step_large;
        on!(el,
            TogglePause => |this, w, cx| {
                if this.player.is_active() {
                    this.player.toggle_pause();
                } else if let Some(index) =
                    this.playlist.current.or_else(|| (!this.playlist.items.is_empty()).then_some(0))
                {
                    this.play_index(index, w, cx);
                }
            },
            DiscUp => |this, _w, cx| this.dvd(DvdCommand::Up, cx),
            DiscDown => |this, _w, cx| this.dvd(DvdCommand::Down, cx),
            DiscLeft => |this, _w, cx| this.dvd(DvdCommand::Left, cx),
            DiscRight => |this, _w, cx| this.dvd(DvdCommand::Right, cx),
            DiscActivate => |this, _w, cx| this.dvd(DvdCommand::Activate, cx),
            DiscMenu => |this, w, cx| this.dvd_menu(DvdMenu::Root, w, cx),
            DiscTitleMenu => |this, w, cx| this.dvd_menu(DvdMenu::Title, w, cx),
            Stop => |this, w, cx| this.stop(w, cx),
            PlayNext => |this, w, cx| this.next_item(w, cx),
            PlayPrevious => |this, w, cx| this.prev_item(w, cx),
            SeekForward => |this, _w, cx| this.seek_relative(step, false, cx),
            SeekBackward => |this, _w, cx| this.seek_relative(-step, false, cx),
            SeekForwardSmall => |this, _w, cx| this.seek_relative(1.0, true, cx),
            SeekBackwardSmall => |this, _w, cx| this.seek_relative(-1.0, true, cx),
            SeekForwardLarge => |this, _w, cx| this.seek_relative(big, false, cx),
            SeekBackwardLarge => |this, _w, cx| this.seek_relative(-big, false, cx),
            NextChapter => |this, _w, cx| this.chapter_jump(true, cx),
            PreviousChapter => |this, _w, cx| this.chapter_jump(false, cx),
            FrameStep => |this, _w, _cx| this.player.frame_step(true),
            FrameBackStep => |this, _w, _cx| this.player.frame_step(false),
            VolumeUp => |this, _w, cx| this.step_volume(1.0, cx),
            VolumeDown => |this, _w, cx| this.step_volume(-1.0, cx),
            ToggleMute => |this, _w, cx| {
                let m = !this.player.muted();
                this.player.set_muted(m);
                this.settings.muted = m;
                this.osd(if m { "Muted" } else { "Unmuted" }, cx)
            },
            SpeedUp => |this, _w, cx| {
                let s = this.player.speed();
                let n = SPEEDS.iter().copied().find(|&x| x > s + 1e-3).unwrap_or(4.0);
                this.set_speed(n, cx)
            },
            SpeedDown => |this, _w, cx| {
                let s = this.player.speed();
                let n = SPEEDS.iter().rev().copied().find(|&x| x < s - 1e-3).unwrap_or(0.25);
                this.set_speed(n, cx)
            },
            SpeedReset => |this, _w, cx| this.set_speed(1.0, cx),
            CycleAudio => |this, _w, cx| this.cycle_track(TrackKind::Audio, 1, cx),
            CycleAudioBack => |this, _w, cx| this.cycle_track(TrackKind::Audio, -1, cx),
            CycleSubtitle => |this, _w, cx| this.cycle_track(TrackKind::Subtitle, 1, cx),
            CycleSubtitleBack => |this, _w, cx| this.cycle_track(TrackKind::Subtitle, -1, cx),
            ToggleSubtitles => |this, _w, cx| this.toggle_subtitles(cx),
            SubDelayIncrease => |this, _w, cx| { this.sub_delay += 0.1; let d = this.sub_delay; this.osd(format!("Subtitle delay {:+.0} ms", d * 1000.0), cx) },
            SubDelayDecrease => |this, _w, cx| { this.sub_delay -= 0.1; let d = this.sub_delay; this.osd(format!("Subtitle delay {:+.0} ms", d * 1000.0), cx) },
            AudioDelayIncrease => |this, _w, cx| { let d = this.player.audio_delay() + 0.1; this.player.set_audio_delay(d); this.osd(format!("Audio delay {:+.0} ms", d * 1000.0), cx) },
            AudioDelayDecrease => |this, _w, cx| { let d = this.player.audio_delay() - 0.1; this.player.set_audio_delay(d); this.osd(format!("Audio delay {:+.0} ms", d * 1000.0), cx) },
            SubScaleUp => |this, _w, cx| { this.settings.sub_scale = (this.settings.sub_scale + 0.1).min(3.0); let s = this.settings.sub_scale; this.osd(format!("Subtitle size {:.0}%", s * 100.0), cx) },
            SubScaleDown => |this, _w, cx| { this.settings.sub_scale = (this.settings.sub_scale - 0.1).max(0.3); let s = this.settings.sub_scale; this.osd(format!("Subtitle size {:.0}%", s * 100.0), cx) },
            ToggleFullscreen => |_this, w, _cx| w.toggle_fullscreen(),
            ExitFullscreen => |this, w, cx| {
                if this.menu.is_some() { this.close_menu(cx) }
                else if this.dialog.is_some() { this.close_dialog(w, cx) }
                else if w.is_fullscreen() { w.toggle_fullscreen() }
            },
            Screenshot => |this, _w, cx| this.screenshot(cx),
            ShowMediaInfo => |this, w, cx| {
                if this.dialog == Some(Dialog::MediaInfo) { this.close_dialog(w, cx) }
                else { this.show_dialog(Dialog::MediaInfo, w, cx) }
            },
            ShowBitrateAnalysis => |this, w, cx| {
                if this.dialog == Some(Dialog::BitrateAnalysis) { this.close_dialog(w, cx) }
                else { this.show_dialog(Dialog::BitrateAnalysis, w, cx) }
            },
            ShowBarcodeStatistics => |this, w, cx| {
                if matches!(this.dialog, Some(Dialog::BarcodeStatistics(_))) {
                    this.close_dialog(w, cx);
                } else {
                    let mode = this.settings.timeline_visualization(w.is_fullscreen());
                    this.show_dialog(Dialog::BarcodeStatistics(mode), w, cx);
                }
            },
            GenerateBarcodeStatistics => |this, _w, cx| {
                if let Some(Dialog::BarcodeStatistics(mode)) = this.dialog
                    && let Some(job) = this.barcode_statistics_generation_target(mode)
                {
                    let mut rules = crate::settings::BarcodeImportRules::default();
                    rules.set_enabled(mode, true);
                    this.enqueue_manual_source_barcode_jobs(vec![job], rules, false, cx);
                }
            },
            ShowBitrateTimeline => |this, w, cx| {
                if this.dialog == Some(Dialog::BitrateAnalysis) { this.close_dialog(w, cx); }
                this.settings.set_timeline_visualization(w.is_fullscreen(), crate::settings::TimelineVisualization::Bitrate);
                this.apply_settings(cx);
            },
            ToggleTimelineBitrateStyle => |this, _w, cx| {
                use crate::settings::TimelineBitrateStyle::{Barcode, Bars};
                let (style, label) = match this.settings.timeline_bitrate_style {
                    Barcode => (Bars, "Bars"),
                    Bars => (Barcode, "Barcode"),
                };
                this.settings.timeline_bitrate_style = style;
                this.settings.save();
                cx.notify();
                this.osd(format!("Timeline bitrate · {label}"), cx);
            },
            ToggleTimelineBarcodeBars => |this, _w, cx| {
                this.settings.timeline_barcode_bars = !this.settings.timeline_barcode_bars;
                this.settings.save();
                cx.notify();
                let style = if this.settings.timeline_barcode_bars { "Bars" } else { "Strips" };
                this.osd(format!("Single-row barcodes · {style}"), cx);
            },
            ToggleTimelineBitrateAudio => |this, _w, cx| {
                this.settings.timeline_bitrate_audio_overlay = !this.settings.timeline_bitrate_audio_overlay;
                let state = if this.settings.timeline_bitrate_audio_overlay { "On" } else { "Off" };
                this.apply_settings(cx);
                this.osd(format!("Timeline audio bitrate overlay · {state}"), cx);
            },
            ToggleAutomaticVideoBitrate => |this, _w, cx| {
                this.settings.bitrate_auto_playback = !this.settings.bitrate_auto_playback;
                this.apply_settings(cx);
            },
            TogglePlaylistScrubBitrate => |this, _w, cx| {
                this.settings.playlist_scrub_bitrate = !this.settings.playlist_scrub_bitrate;
                this.apply_settings(cx);
                let state = if this.settings.playlist_scrub_bitrate { "On" } else { "Off" };
                this.osd(format!("Playlist scrub bitrate · {state}"), cx);
            },
            BitratePreviousStream => |this, _w, cx| this.bitrate_change_stream(-1, cx),
            BitrateNextStream => |this, _w, cx| this.bitrate_change_stream(1, cx),
            BitrateToggleCombined => |this, _w, cx| this.bitrate_toggle_combined(cx),
            BitrateToggleIncluded => |this, _w, cx| this.bitrate_toggle_included(cx),
            BitrateCycleChart => |this, _w, cx| this.bitrate_cycle_chart(cx),
            BitrateCycleScale => |this, _w, cx| this.bitrate_cycle_scale(cx),
            BitrateCursorLeft => |this, _w, cx| this.bitrate_move_cursor(-1.0, cx),
            BitrateCursorRight => |this, _w, cx| this.bitrate_move_cursor(1.0, cx),
            BitrateSeek => |this, _w, cx| this.bitrate_seek(cx),
            BitrateSetRangeIn => |this, _w, cx| this.bitrate_mark_range(false, cx),
            BitrateSetRangeOut => |this, _w, cx| this.bitrate_mark_range(true, cx),
            BitrateClearRange => |this, _w, cx| this.bitrate_clear_range(cx),
            BitrateExportCsv => |this, _w, cx| this.bitrate_export(engine::packet_analysis::export::ExportFormat::Csv, cx),
            BitrateExportJson => |this, _w, cx| this.bitrate_export(engine::packet_analysis::export::ExportFormat::Json, cx),
            BitrateZoomIn => |this, _w, cx| this.bitrate_zoom(0.5, cx),
            BitrateZoomOut => |this, _w, cx| this.bitrate_zoom(2.0, cx),
            BitrateRefresh => |this, _w, cx| {
                if this.dialog == Some(Dialog::BitrateAnalysis) { this.bitrate_refresh(cx) }
            },
            ToggleAbLoop => |this, _w, cx| {
                let pos = this.player.position();
                this.ab_loop = match this.ab_loop {
                    (None, _) => (Some(pos), None),
                    (Some(a), None) if pos > a + 0.1 => (Some(a), Some(pos)),
                    _ => (None, None),
                };
                let msg = match this.ab_loop {
                    (Some(a), None) => format!("Loop A: {}", super::widgets::format_time(a)),
                    (Some(a), Some(b)) => format!("Loop {} → {}", super::widgets::format_time(a), super::widgets::format_time(b)),
                    _ => "A-B loop cleared".into(),
                };
                this.osd(msg, cx)
            },
            ToggleLoopFile => |this, _w, cx| { this.loop_file = !this.loop_file; let l = this.loop_file; this.osd(if l { "Loop file: on" } else { "Loop file: off" }, cx) },
            CycleRepeat => |this, _w, cx| this.cycle_repeat(cx),
            ToggleShuffle => |this, _w, cx| {
                let s = !this.playlist.shuffle();
                this.playlist.set_shuffle(s);
                this.settings.shuffle = s;
                this.osd(if s { "Shuffle: on" } else { "Shuffle: off" }, cx)
            },
            OpenFile => |this, w, cx| this.prompt_open(false, false, w, cx),
            OpenFolder => |this, w, cx| this.prompt_open(true, false, w, cx),
            OpenUrl => |this, w, cx| this.show_dialog(Dialog::OpenUrl, w, cx),
            ShowWebRemote => |this, w, cx| this.show_dialog(Dialog::WebRemote, w, cx),
            OpenDisc => |this, w, cx| this.show_dialog(Dialog::OpenDisc, w, cx),
            OpenSubtitle => |this, w, cx| {
                if this.player.is_active() { this.prompt_open(false, true, w, cx) } else { this.osd("Open a video first", cx) }
            },
            SavePlaylist => |this, _w, cx| this.save_playlist_workspace(cx),
            ExportPlaylist => |this, w, cx| this.export_playlist(w, cx),
            ShowPreferences => |this, w, cx| this.show_dialog(Dialog::Settings(0), w, cx),
            ShowEffects => |this, w, cx| this.show_dialog(Dialog::Effects(0), w, cx),
            TogglePlaylist => |this, w, cx| this.toggle_playlist(w, cx),
            PlaylistFocus => |this, w, cx| this.playlist_focus_list(w, cx),
            PlaylistFocusPlayer => |this, w, _cx| w.focus(&this.focus),
            PlaylistUp => |this, _w, cx| this.playlist_key_move(-1, false, cx),
            PlaylistDown => |this, _w, cx| this.playlist_key_move(1, false, cx),
            PlaylistPageUp => |this, _w, cx| this.playlist_key_move(-this.playlist_page_step(), false, cx),
            PlaylistPageDown => |this, _w, cx| this.playlist_key_move(this.playlist_page_step(), false, cx),
            PlaylistExtendUp => |this, _w, cx| this.playlist_key_move(-1, true, cx),
            PlaylistExtendDown => |this, _w, cx| this.playlist_key_move(1, true, cx),
            PlaylistExtendHome => |this, _w, cx| this.playlist_key_move(isize::MIN, true, cx),
            PlaylistExtendEnd => |this, _w, cx| this.playlist_key_move(isize::MAX, true, cx),
            ComboUp => |this, _w, cx| this.combo_move(-1, cx),
            ComboDown => |this, _w, cx| this.combo_move(1, cx),
            ComboPageUp => |this, _w, cx| this.combo_move(-this.combo_page_step(), cx),
            ComboPageDown => |this, _w, cx| this.combo_move(this.combo_page_step(), cx),
            ComboHome => |this, _w, cx| this.combo_move(isize::MIN, cx),
            ComboEnd => |this, _w, cx| this.combo_move(isize::MAX, cx),
            PlaylistDelete => |this, w, cx| this.playlist_key_delete(w, cx),
            PlaylistPlay => |this, w, cx| this.playlist_key_play(w, cx),
            PlaylistSelectAll => |this, _w, cx| this.playlist_key_select_all(cx),
            PlaylistUndoReorder => |this, w, cx| this.replay_history_shortcut(false, w, cx),
            PlaylistRedoReorder => |this, w, cx| this.replay_history_shortcut(true, w, cx),
            PlaylistFilter => |this, w, cx| this.playlist_focus_filter(w, cx),
            ToggleMenubar => |this, _w, cx| {
                this.settings.show_menubar = !this.settings.show_menubar;
                this.settings.save();
                if !this.settings.show_menubar { let k = super::keymap::shortcut_for(&ToggleMenubar).map(|k| format!(" or press {k}")).unwrap_or_default();
                    this.osd(format!("Menu bar hidden - right-click{k} to bring it back"), cx)  }
            },
            JumpToTime => |this, w, cx| this.show_dialog(Dialog::JumpTo, w, cx),
            CycleAspect => |this, _w, cx| {
                let i = ASPECTS.iter().position(|a| *a == this.aspect).map(|i| (i + 1) % ASPECTS.len()).unwrap_or(0);
                this.aspect = ASPECTS[i];
                let l = this.aspect.label();
                this.osd(format!("Aspect ratio: {l}"), cx)
            },
            CycleDeinterlace => |this, _w, cx| {
                this.settings.deinterlace = match this.settings.deinterlace { Deinterlace::Auto => Deinterlace::On, Deinterlace::On => Deinterlace::Off, Deinterlace::Off => Deinterlace::Auto };
                this.apply_settings(cx);
                let s = format!("Deinterlacing: {:?}", this.settings.deinterlace);
                this.osd(s, cx)
            },
            ToggleHwdec => |this, _w, cx| {
                this.settings.hwdec = if this.settings.hwdec == HwDecode::Off { HwDecode::Always } else { HwDecode::Off };
                this.apply_settings(cx);
                this.reload_current(cx);
                let s = if this.settings.hwdec == HwDecode::Off { "Hardware decoding: off" } else { "Hardware decoding: on" };
                this.osd(s, cx)
            },
            RotateClockwise => |this, _w, cx| {
                let mut a = this.video_adjust.clone();
                a.rotation = match a.rotation { Rotation::None => Rotation::R90, Rotation::R90 => Rotation::R180, Rotation::R180 => Rotation::R270, Rotation::R270 => Rotation::None };
                let deg = match a.rotation { Rotation::None => 0, Rotation::R90 => 90, Rotation::R180 => 180, Rotation::R270 => 270 };
                this.set_video_adjust(a, cx);
                this.osd(format!("Rotation {deg}°"), cx)
            },
            ZoomIn => |this, _w, cx| { this.zoom = (this.zoom * 1.1).min(8.0); let z = this.zoom; this.osd(format!("Zoom {:.0}%", z * 100.0), cx) },
            ZoomOut => |this, _w, cx| { this.zoom = (this.zoom / 1.1).max(0.25); let z = this.zoom; this.osd(format!("Zoom {:.0}%", z * 100.0), cx) },
            ZoomReset => |this, _w, cx| { this.zoom = 1.0; this.aspect = Aspect::Auto; this.osd("Zoom reset", cx) },
            FitWindow => |this, w, cx| this.fit_window(false, w, cx),
            ShowShortcuts => |this, w, cx| this.show_dialog(Dialog::Settings(super::dialogs::SHORTCUTS_TAB), w, cx),
            ShowAbout => |this, w, cx| this.show_dialog(Dialog::About, w, cx),
            CloseOverlay => |this, w, cx| {
                if this.menu.is_some() && this.dialog.is_none() && !this.editing_volume {
                    this.close_menu(cx);
                } else {
                    this.close_dialog(w, cx);
                }
            },
            Quit => |this, _w, cx| { this.close_state(); super::shell::quit(cx) },
            HideToTray => |this, w, cx| this.hide_to_tray(w, cx),
            Seek0 => |this, _w, cx| this.jump_to_percent(0, cx),
            Seek1 => |this, _w, cx| this.jump_to_percent(10, cx),
            Seek2 => |this, _w, cx| this.jump_to_percent(20, cx),
            Seek3 => |this, _w, cx| this.jump_to_percent(30, cx),
            Seek4 => |this, _w, cx| this.jump_to_percent(40, cx),
            Seek5 => |this, _w, cx| this.jump_to_percent(50, cx),
            Seek6 => |this, _w, cx| this.jump_to_percent(60, cx),
            Seek7 => |this, _w, cx| this.jump_to_percent(70, cx),
            Seek8 => |this, _w, cx| this.jump_to_percent(80, cx),
            Seek9 => |this, _w, cx| this.jump_to_percent(90, cx),
        )
    }

    pub fn export_playlist(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.playlist.items.is_empty() {
            self.osd("The playlist is empty", cx);
            return;
        }
        let dir = self.settings.last_dir.clone().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let rx = cx.prompt_for_new_path(&dir, Some("playlist.m3u"));
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = rx.await {
                let _ = this.update(cx, |v, cx| match v.playlist.save_m3u(&path) {
                    Ok(()) => v.osd(format!("Playlist exported: {}", path.display()), cx),
                    Err(e) => v.osd(format!("Could not export playlist: {e}"), cx),
                });
            }
        })
        .detach();
    }

    pub fn note_activity(&mut self, cx: &mut Context<Self>) {
        let was_hidden = !self.controls_visible();
        self.last_activity = Instant::now();
        if was_hidden {
            cx.notify();
        }
    }

    pub fn controls_visible(&self) -> bool {
        if self.in_fullscreen
            && self.menu.as_ref().is_some_and(|m| m.playlist_context)
            && self.player.is_active()
            && !self.player.paused()
        {
            return false;
        }
        self.last_activity.elapsed().as_secs_f64() < self.settings.controls_autohide_secs.max(0.5)
            || self.pointer_over_controls
            || self.menu.is_some()
            || self.dialog.is_some()
            || self.drag.is_some()
            || self.player.paused()
            || !self.player.is_active()
    }
}

/// Show the requested position, not a possibly stale decoder clock after seeking.
fn percentage_jump(duration: f64, percent: u8) -> Option<(f64, String)> {
    if !duration.is_finite() || duration <= 0.0 || percent > 100 {
        return None;
    }
    let target = duration * (f64::from(percent) / 100.0);
    Some((
        target,
        format!(
            "Jumped to {percent} % - {}/{}",
            super::widgets::format_time(target),
            super::widgets::format_time(duration)
        ),
    ))
}

/// A submitted command is not yet a completed history operation.
pub(super) fn history_waiting_notice(label: &str) -> String {
    let label = label.trim();
    let action = if label.is_empty() { "Undo or Redo" } else { label };
    format!("{action} - waiting for confirmation from the other collection")
}

/// The menu describes a command; the OSD confirms its completion.
pub(super) fn history_confirmation(label: &str, redo: bool) -> String {
    let (prefix, completed) = if redo { ("Redo", "Redone") } else { ("Undo", "Undone") };
    match label.strip_prefix(prefix).map(str::trim).filter(|action| !action.is_empty()) {
        Some(action) => format!("{completed}: {action}"),
        None => completed.into(),
    }
}

fn engine_sub_ext(ext: &str) -> bool {
    matches!(ext, "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "smi" | "sup" | "ttml" | "lrc")
}

fn volume_after_step(current: f64, delta: f64) -> f64 {
    const UNITY: f64 = 1.0;
    // Account for rounding from repeated percentage steps near unity.
    const TOLERANCE: f64 = 1e-12;
    let next = current + delta;
    if (current < UNITY && next >= UNITY - TOLERANCE)
        || (current > UNITY && next <= UNITY + TOLERANCE)
    {
        UNITY
    } else {
        next
    }
}

/// Parses a typed volume percentage: "80", "80%", " 72.5 % ".
pub fn parse_volume(text: &str) -> Option<f64> {
    let n: f64 = text.trim().trim_end_matches('%').trim().parse().ok()?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::{history_confirmation, history_waiting_notice, parse_volume, percentage_jump, volume_after_step};

    #[test]
    fn volume_steps_stop_at_unity_and_continue_on_the_next_step() {
        assert_eq!(volume_after_step(0.98, 0.05), 1.0);
        assert_eq!(volume_after_step(1.02, -0.05), 1.0);
        assert_eq!(volume_after_step(1.0, 0.05), 1.05);
        assert_eq!(volume_after_step(1.0, -0.05), 0.95);
        assert_eq!(volume_after_step(0.95 - f64::EPSILON, 0.05), 1.0);
        assert_eq!(volume_after_step(1.05 + f64::EPSILON, -0.05), 1.0);
        assert_eq!(volume_after_step(0.95, 0.02), 0.95 + 0.02);
        assert_eq!(volume_after_step(1.05, -0.02), 1.05 - 0.02);
    }

    #[test]
    fn import_rules_source_barcode_queue_deduplicates_and_cancels_old_directory() {
        use super::{Arc, AtomicBool, Ordering, Path, PathBuf, SourceBarcodeImportJob, SourceBarcodeImportQueue};
        let mut queue = SourceBarcodeImportQueue::default();
        let mut registry = super::TaskRegistry::default();
        let mut job = SourceBarcodeImportJob {
            path: PathBuf::from("video.mp4"),
            stream: 0,
            directory: PathBuf::from("cache-a"),
            rules: crate::settings::BarcodeImportRules::default(),
            profiles: crate::settings::SourceBarcodeProfiles::default(),
            force: false,
        };
        queue.enqueue(job.clone(), &mut registry);
        assert!(queue.pending.is_empty());
        job.rules.average_color = true;
        queue.enqueue(job.clone(), &mut registry);
        queue.enqueue(job.clone(), &mut registry);
        assert_eq!(queue.pending.len(), 1);
        let stop = Arc::new(AtomicBool::new(false));
        let (id, running) = queue.pending.pop_front().unwrap();
        registry.transition(id, super::TaskState::Running, None);
        queue.running = Some((
            id,
            running,
            stop.clone(),
            Arc::new(super::engine::thumbnails::GenerationProgress::new(1)),
            Arc::new(super::TaskControl::default()),
        ));
        queue.enqueue(job.clone(), &mut registry);
        assert!(queue.pending.is_empty());
        // An explicit regeneration must not be swallowed by an ordinary job.
        job.force = true;
        queue.enqueue(job.clone(), &mut registry);
        queue.enqueue(job.clone(), &mut registry);
        assert_eq!(queue.pending.len(), 1);
        job.directory = PathBuf::from("cache-b");
        queue.enqueue(job, &mut registry);
        queue.retain_directory(Path::new("cache-b"), &mut registry);
        assert!(stop.load(Ordering::Relaxed));
        assert_eq!(queue.pending.len(), 1);
        let states: Vec<_> = registry.snapshots().map(|task| task.state).collect();
        assert_eq!(states, vec![super::TaskState::Cancelling, super::TaskState::Cancelled, super::TaskState::Queued]);
    }

    #[test]
    fn background_tasks_checkpoint_restore_real_queues() {
        use super::{
            GenerationCheckpoint, PersistedGeneration, Settings, SourceBarcodeImportQueue, TaskRegistry,
            restore_generation_jobs,
        };
        let root = std::env::temp_dir();
        let mut settings = Settings::default();
        let directory = root.join("mavplayer-recovery-test-cache");
        settings.thumbnail_cache_dir = Some(directory.clone());
        let policy = crate::engine::thumbnails::ThumbnailPolicy::default();
        let mut rules = crate::settings::BarcodeImportRules::default();
        rules.average_color = true;
        let jobs = vec![
            PersistedGeneration::Thumbnail {
                path: root.join("a.mp4"),
                stream: Some(0),
                single: false,
                missing_only: false,
                policy,
            },
            PersistedGeneration::Thumbnail {
                path: root.join("b.mp4"),
                stream: Some(1),
                single: true,
                missing_only: true,
                policy,
            },
            PersistedGeneration::Waveform { path: root.join("c.flac"), stream: Some(2), force: true },
            PersistedGeneration::SourceBarcodes {
                path: root.join("d.mp4"),
                stream: 3,
                rules,
                profiles: crate::settings::SourceBarcodeProfiles::default(),
                force: true,
            },
        ];
        let mut previews = super::super::playlist_thumbnails::PlaylistPreviews::default();
        let mut waveform = super::super::waveform::Waveform::default();
        let mut barcodes = SourceBarcodeImportQueue::default();
        let mut bitrate = super::super::bitrate_generation::BitrateGeneration::default();
        let mut registry = TaskRegistry::default();
        let wrong = GenerationCheckpoint::new(root.join("other-cache"), false, jobs.clone());
        assert!(
            restore_generation_jobs(
                wrong,
                &settings,
                &mut previews,
                &mut waveform,
                &mut barcodes,
                &mut bitrate,
                &mut registry
            )
            .is_err()
        );
        assert!(!previews.has_generation() && !waveform.has_generation() && barcodes.pending.is_empty());
        restore_generation_jobs(
            GenerationCheckpoint::new(directory.clone(), true, jobs.clone()),
            &settings,
            &mut previews,
            &mut waveform,
            &mut barcodes,
            &mut bitrate,
            &mut registry,
        )
        .unwrap();
        // Recovered work may refer to a playlist outside the current collection.
        previews.retain_generation(|_| false);
        waveform.retain_generation(|_| false);
        let mut exported = previews.generation_checkpoint_jobs(&directory);
        exported.extend(waveform.generation_checkpoint_jobs(&directory));
        exported.extend(barcodes.generation_checkpoint_jobs(&directory));
        exported.extend(bitrate.checkpoint_jobs(&directory));
        assert_eq!(exported, jobs);
    }

    #[test]
    fn background_tasks_checkpoint_cancel_restored_mixed_queues() {
        use super::{
            GenerationCheckpoint, GenerationCheckpointOwner, PersistedGeneration, Settings, SourceBarcodeImportQueue,
            TaskRegistry,
        };
        let root = std::env::temp_dir().join(format!("mav-generation-mixed-{}", uuid::Uuid::new_v4()));
        let directory = root.join("cache");
        let mut settings = Settings::default();
        settings.thumbnail_cache_dir = Some(directory.clone());
        let policy = crate::engine::thumbnails::ThumbnailPolicy::default();
        let rules = crate::settings::BarcodeImportRules { average_color: true, ..Default::default() };
        let jobs = vec![
            PersistedGeneration::Thumbnail {
                path: root.join("a.mp4"),
                stream: Some(0),
                single: false,
                missing_only: true,
                policy,
            },
            PersistedGeneration::Waveform { path: root.join("b.flac"), stream: Some(1), force: true },
            PersistedGeneration::SourceBarcodes {
                path: root.join("c.mp4"),
                stream: 2,
                rules,
                profiles: crate::settings::SourceBarcodeProfiles::default(),
                force: false,
            },
            PersistedGeneration::Bitrate { path: root.join("a.mp4"), stream: 0, force: true },
        ];
        let mut owner = GenerationCheckpointOwner::create(&root).unwrap();
        owner.save(GenerationCheckpoint::new(directory.clone(), true, jobs.clone())).unwrap();
        drop(owner);
        let (mut owner, checkpoint) = GenerationCheckpointOwner::recover_many(&root, &directory).unwrap().unwrap();
        assert!(checkpoint.paused);
        let mut previews = super::super::playlist_thumbnails::PlaylistPreviews::default();
        let mut waveform = super::super::waveform::Waveform::default();
        let mut barcodes = SourceBarcodeImportQueue::default();
        let mut bitrate = super::super::bitrate_generation::BitrateGeneration::default();
        let mut registry = TaskRegistry::default();
        registry.set_generation_pauses(checkpoint.generation_pauses());
        super::restore_generation_jobs(
            checkpoint,
            &settings,
            &mut previews,
            &mut waveform,
            &mut barcodes,
            &mut bitrate,
            &mut registry,
        )
        .unwrap();
        previews.retain_generation(|_| false);
        waveform.retain_generation(|_| false);
        let mut exported = previews.generation_checkpoint_jobs(&directory);
        exported.extend(waveform.generation_checkpoint_jobs(&directory));
        exported.extend(barcodes.generation_checkpoint_jobs(&directory));
        exported.extend(bitrate.checkpoint_jobs(&directory));
        assert_eq!(exported, jobs);

        // Cancel before the queued thumbnail/waveform requests have received IDs.
        previews.cancel_all_generation_tasks(&directory, &mut registry);
        waveform.cancel_all_generation_tasks(&mut registry);
        assert!(barcodes.cancel_all(&mut registry));
        bitrate.cancel_all(&mut registry);
        assert_eq!(registry.unfinished_count(), 0);
        assert!(registry.generation_paused());
        let mut remaining = previews.generation_checkpoint_jobs(&directory);
        remaining.extend(waveform.generation_checkpoint_jobs(&directory));
        remaining.extend(barcodes.generation_checkpoint_jobs(&directory));
        remaining.extend(bitrate.checkpoint_jobs(&directory));
        assert!(remaining.is_empty());
        owner.save(GenerationCheckpoint::new(directory.clone(), registry.generation_paused(), remaining)).unwrap();
        drop(owner);

        let (mut owner, checkpoint) = GenerationCheckpointOwner::recover_many(&root, &directory).unwrap().unwrap();
        assert!(checkpoint.paused);
        assert!(checkpoint.jobs.is_empty());
        owner.save(GenerationCheckpoint::new(directory.clone(), false, vec![])).unwrap();
        drop(owner);
        assert!(GenerationCheckpointOwner::recover_many(&root, &directory).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pending_barcode_requests_share_one_job_for_the_same_stream_and_profiles() {
        use super::{SourceBarcodeImportJob, SourceBarcodeImportQueue, TaskRegistry};
        use crate::settings::{BarcodeImportRules, TimelineVisualization};
        let mut queue = SourceBarcodeImportQueue::default();
        let mut registry = TaskRegistry::default();
        let mut job = SourceBarcodeImportJob {
            path: "video.mp4".into(),
            stream: 0,
            directory: "cache".into(),
            rules: BarcodeImportRules { average_color: true, ..Default::default() },
            profiles: Default::default(),
            force: true,
        };
        queue.enqueue(job.clone(), &mut registry);
        job.rules = BarcodeImportRules { average_brightness: true, ..Default::default() };
        queue.enqueue(job.clone(), &mut registry);
        assert_eq!(registry.unfinished_count(), 1);
        assert_eq!(
            queue.pending[0].1.rules.enabled_modes().collect::<Vec<_>>(),
            [TimelineVisualization::BarcodeAverage, TimelineVisualization::Luma]
        );
        assert_eq!(registry.snapshots().next().unwrap().info.description, "Regenerate 2 barcode type(s)");
        job.stream = 1;
        queue.enqueue(job, &mut registry);
        assert_eq!(queue.pending.len(), 2);
    }

    #[test]
    fn background_tasks_barcode_priority_keeps_other_jobs_in_order() {
        use super::{SourceBarcodeImportJob, SourceBarcodeImportQueue, TaskRegistry};
        let mut queue = SourceBarcodeImportQueue::default();
        let mut registry = TaskRegistry::default();
        let mut job = SourceBarcodeImportJob {
            path: "a.mp4".into(),
            stream: 0,
            directory: "cache".into(),
            rules: crate::settings::BarcodeImportRules::default(),
            profiles: crate::settings::SourceBarcodeProfiles::default(),
            force: false,
        };
        job.rules.average_color = true;
        for path in ["a.mp4", "b.mp4", "c.mp4"] {
            job.path = path.into();
            queue.enqueue(job.clone(), &mut registry);
        }
        let ids: Vec<_> = queue.pending.iter().map(|(id, _)| *id).collect();
        assert!(queue.prioritize(ids[2]));
        assert_eq!(queue.pending.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![ids[2], ids[0], ids[1]]);
        assert_eq!(registry.unfinished_count(), 3);
        queue.pending.pop_front();
        assert!(!queue.prioritize(ids[2]));
    }

    #[test]
    fn background_tasks_barcode_cancel_one_and_all() {
        use super::{
            Arc, AtomicBool, Ordering, SourceBarcodeImportJob, SourceBarcodeImportQueue, TaskRegistry, TaskState,
        };
        let mut queue = SourceBarcodeImportQueue::default();
        let mut registry = TaskRegistry::default();
        let mut job = SourceBarcodeImportJob {
            path: "video.mp4".into(),
            stream: 0,
            directory: "cache".into(),
            rules: crate::settings::BarcodeImportRules::default(),
            profiles: crate::settings::SourceBarcodeProfiles::default(),
            force: false,
        };
        job.rules.average_color = true;
        queue.enqueue(job.clone(), &mut registry);
        let (active, running) = queue.pending.pop_front().unwrap();
        assert!(registry.transition(active, TaskState::Running, None));
        let stop = Arc::new(AtomicBool::new(false));
        queue.running = Some((
            active,
            running,
            stop.clone(),
            Arc::new(super::engine::thumbnails::GenerationProgress::new(1)),
            Arc::new(super::TaskControl::default()),
        ));
        job.path = "other.mp4".into();
        queue.enqueue(job.clone(), &mut registry);
        let queued = queue.pending.front().unwrap().0;
        assert!(queue.cancel(queued, &mut registry));
        assert!(queue.pending.is_empty());
        assert!(!stop.load(Ordering::Relaxed));
        assert!(!queue.cancel(queued, &mut registry));
        // A running task can be paused and resumed, then cancelled while paused.
        assert!(queue.pause(active, &mut registry));
        assert_eq!(registry.snapshots().find(|t| t.id == active).unwrap().state, TaskState::Pausing);
        assert!(queue.resume(active, &mut registry));
        assert!(queue.pause(active, &mut registry));
        let control = queue.running.as_ref().unwrap().4.clone();
        // A subsequent explicit request may be queued again.
        queue.enqueue(job, &mut registry);
        assert!(queue.cancel_all(&mut registry));
        assert!(queue.pending.is_empty());
        assert!(stop.load(Ordering::Relaxed));
        assert!(queue.running.is_some());
        assert!(!control.checkpoint());
        assert!(!queue.cancel_all(&mut registry));
        assert_eq!(registry.snapshots().find(|t| t.id == active).unwrap().state, TaskState::Cancelling);
        // Only the worker completion handler releases the running slot.
        queue.running = None;
        assert!(registry.transition(active, TaskState::Cancelled, None));
        assert!(registry.snapshots().all(|t| t.state == TaskState::Cancelled));
    }

    #[test]
    fn import_rules_probe_only_new_rows_even_for_duplicate_sources() {
        use super::{MediaSource, Playlist, RepeatMode, take_playlist_probe_jobs};
        let mut playlist = Playlist::new(RepeatMode::Off, false);
        let source = MediaSource::File("same.mp4".into());
        playlist.add(vec![source.clone()]);
        let existing = playlist.items[0].id;
        let range = playlist.insert_recorded(0, vec![source]);
        let added = playlist.items[range.start].id;
        let (jobs, imported) = take_playlist_probe_jobs(&mut playlist, range);
        assert_eq!(jobs.len(), 2);
        assert!(imported.contains(&added));
        assert!(!imported.contains(&existing));
        assert!(take_playlist_probe_jobs(&mut playlist, 0..0).0.is_empty());
    }

    #[test]
    fn import_rules_reactivated_row_resolves_durable_identity() {
        use super::{MediaSource, Playlist, RepeatMode, imported_runtime_id};
        let mut playlist = Playlist::new(RepeatMode::Off, false);
        let source = MediaSource::File("same.mp4".into());
        playlist.add(vec![source.clone(), source.clone()]);
        let persistent = playlist.items[0].persistent_id;
        let original = playlist.items[0].id;
        let changed = playlist.items.iter().map(|item| item.id).max().unwrap() + 1;
        playlist.items[0].id = changed;
        assert_ne!(original, changed);
        assert_eq!(imported_runtime_id(&playlist, persistent, &source), Some(changed));
        assert_eq!(imported_runtime_id(&playlist, persistent, &MediaSource::File("other.mp4".into())), None);
        playlist.items.remove(0);
        assert_eq!(imported_runtime_id(&playlist, persistent, &source), None);
    }

    #[test]
    fn import_rules_probe_existing_playlist_is_metadata_only() {
        use super::{MediaSource, Playlist, RepeatMode, take_playlist_probe_jobs};
        let mut playlist = Playlist::new(RepeatMode::Off, false);
        playlist.add(vec![MediaSource::File("existing.mp4".into())]);
        let (jobs, imported) = take_playlist_probe_jobs(&mut playlist, 0..0);
        assert_eq!(jobs.len(), 1);
        assert!(imported.is_empty());
    }

    #[test]
    fn global_history_lost_owner_keeps_reachable_commands() {
        use crate::playlist::HistoryBoundary;
        let mut boundary = HistoryBoundary::lost_owner(Some(12), Some(18));
        boundary.merge(HistoryBoundary::lost_owner(Some(14), Some(16)));
        assert!(!boundary.keeps(14, false));
        assert!(boundary.keeps(15, false));
        assert!(boundary.keeps(15, true));
        assert!(!boundary.keeps(16, true));
        let empty = HistoryBoundary::lost_owner(None, None);
        assert!(empty.keeps(1, false));
        assert!(empty.keeps(1, true));
    }

    #[test]
    fn global_history_lost_branch_preserves_opposite_direction() {
        use crate::playlist::HistoryBoundary;
        let undo = HistoryBoundary::lost_branch(Some(12), false);
        assert!(!undo.keeps(11, false));
        assert!(!undo.keeps(12, false));
        assert!(undo.keeps(13, false));
        assert!(undo.keeps(20, true));
        let redo = HistoryBoundary::lost_branch(Some(18), true);
        assert!(redo.keeps(17, true));
        assert!(!redo.keeps(18, true));
        assert!(!redo.keeps(19, true));
        assert!(redo.keeps(1, false));
    }

    #[test]
    fn global_history_dispatch_order() {
        use super::{GlobalHistoryTarget, choose_global_history};
        let parked = GlobalHistoryTarget::Parked(crate::playlist::collections::PlaylistId::new());
        let candidates = [(9, GlobalHistoryTarget::Active), (12, parked), (10, GlobalHistoryTarget::Collection)];
        assert_eq!(choose_global_history(candidates.into_iter(), false), Some(parked));
        assert_eq!(choose_global_history(candidates.into_iter(), true), Some(GlobalHistoryTarget::Active));
        assert_eq!(choose_global_history(candidates.into_iter().skip(1), true), Some(GlobalHistoryTarget::Collection));
        assert_eq!(choose_global_history(std::iter::empty(), false), None);
    }

    #[test]
    fn percentage_jump_osd() {
        assert_eq!(percentage_jump(2075.0, 20), Some((415.0, "Jumped to 20 % - 06:55/34:35".into())));
        assert_eq!(percentage_jump(2075.0, 0), Some((0.0, "Jumped to 0 % - 00:00/34:35".into())));
        assert_eq!(percentage_jump(7200.0, 90), Some((6480.0, "Jumped to 90 % - 1:48:00/2:00:00".into())));
        for duration in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(percentage_jump(duration, 20), None);
        }
        assert_eq!(percentage_jump(60.0, 101), None);
    }

    #[test]
    fn history_osd_waiting_notice() {
        assert_eq!(
            history_waiting_notice("Undo Copy Items"),
            "Undo Copy Items - waiting for confirmation from the other collection"
        );
        assert_eq!(
            history_waiting_notice("Redo Move Items"),
            "Redo Move Items - waiting for confirmation from the other collection"
        );
        assert_eq!(history_waiting_notice(""), "Undo or Redo - waiting for confirmation from the other collection");
    }

    #[test]
    fn history_osd_confirmation() {
        assert_eq!(history_confirmation("Undo Delete 3 Items", false), "Undone: Delete 3 Items");
        assert_eq!(history_confirmation("Redo Move Playlist \"Music\"", true), "Redone: Move Playlist \"Music\"");
        assert_eq!(history_confirmation("Undo", false), "Undone");
    }

    #[test]
    fn volume_parsing() {
        assert_eq!(parse_volume("80"), Some(80.0));
        assert_eq!(parse_volume(" 72.5 % "), Some(72.5));
        assert_eq!(parse_volume("120%"), Some(120.0));
        assert_eq!(parse_volume("-5"), None);
        assert_eq!(parse_volume("loud"), None);
        assert_eq!(parse_volume(""), None);
    }
}
