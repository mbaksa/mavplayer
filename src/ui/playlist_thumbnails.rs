//! Bounded, cache-only playlist previews. Explicit regeneration uses a separate worker.
#[cfg(test)]
mod retention_benchmark;

use super::background_tasks::{
    ControlStatus, GenerationQueue, PersistedGeneration, TaskControl, TaskId, TaskInfo, TaskKind, TaskRegistry,
    TaskState,
};
use super::thumbnails::{Preview, TimelineThumbnails};
use crate::engine::thumbnails::FrameSampling;
use crate::engine::{
    MediaSource, PlaybackState, Status, TrackId,
    thumbnails::{
        GenerationProgress, Thumbnail, ThumbnailPolicy, ThumbnailSpec,
        cache::{
            GenerationControl, HoverCache, HoverWindow, compatible_representative_jpeg, decode_representative,
            generate_for_playlist, load_cached_cancellable, load_compatible_representative, load_or_generate,
        },
    },
};
use crate::playlist::{
    PlaylistItem,
    collections::{PlaylistId, PlaylistItemId, ThumbnailSelection, thumbnail_cache},
};
use crate::settings::{PlaylistThumbnails, Settings};
use gpui::{Bounds, ImageId, Pixels, Point};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, TryRecvError},
    },
};

const INLINE_BATCH: usize = 12;
pub(super) const PREFETCH_ROWS: usize = 4;

#[derive(Clone)]
pub(super) struct RepresentativeRow {
    key: Key,
    target: f64,
    item: PlaylistItemId,
}
impl RepresentativeRow {
    pub(super) fn for_import(
        item: PlaylistItemId,
        path: PathBuf,
        stream: usize,
        duration: f64,
        settings: &Settings,
    ) -> Option<Self> {
        let key =
            Key::from_policy(path, stream, duration, settings.thumbnail_cache_dir(), settings.thumbnail_policy())?;
        // Never replace a legacy explicitly selected representative frame either.
        if key.has_selection(settings, duration, None) {
            return None;
        }
        let target = key.representative_time(settings, duration, None);
        Some(Self { key, target, item })
    }
    pub fn new(item: &PlaylistItem, settings: &Settings) -> Option<Self> {
        let key = Key::new(item, settings)?;
        let target = key.representative_time(settings, item.duration?, item.thumbnail_selection);
        Some(Self { key, target, item: item.persistent_id })
    }

    pub(super) fn cached_jpeg(
        &self,
        playlist: Option<PlaylistId>,
        previews: &parking_lot::Mutex<Option<(PathBuf, PlaylistId, thumbnail_cache::Pack)>>,
    ) -> Option<Vec<u8>> {
        let selection = self.key.selection(self.target);
        let read = |pack: &mut thumbnail_cache::Pack| {
            let stored = pack.compatible_selection(self.item, &selection)?;
            let (time, jpeg) = pack.read(self.item, &stored).ok()??;
            Some((stored.spec(), time, jpeg))
        };
        let stop = AtomicBool::new(false);
        let packed = playlist.and_then(|playlist| {
            if let Some(mut slot) = previews.try_lock()
                && let Some((directory, owner, pack)) = slot.as_mut()
                && *directory == self.key.directory
                && *owner == playlist
            {
                return read(pack);
            }
            let mut pack = thumbnail_cache::Pack::open_for_browse(&self.key.directory, playlist, &stop).ok()?;
            read(&mut pack)
        });
        packed
            .and_then(|(spec, time, jpeg)| {
                decode_representative(jpeg.clone(), spec, time).ok()?;
                Some(jpeg)
            })
            .or_else(|| {
                compatible_representative_jpeg(&self.key.path, self.key.spec(), &self.key.directory, self.target, &stop)
                    .ok()
                    .map(|(_, jpeg, _)| jpeg)
            })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Key {
    pub path: PathBuf,
    pub stream: usize,
    pub count: u32,
    width: u32,
    height: u32,
    frame_sampling: FrameSampling,
    pub(super) directory: PathBuf,
}
impl Key {
    pub(super) fn new(item: &PlaylistItem, settings: &Settings) -> Option<Self> {
        let MediaSource::File(path) = &item.source else { return None };
        let duration = item.duration.filter(|d| d.is_finite() && *d > 0.0)?;
        Self::from_policy(
            path.clone(),
            item.video_stream?,
            duration,
            settings.thumbnail_cache_dir(),
            settings.thumbnail_policy(),
        )
    }

    fn from_policy(
        path: PathBuf,
        stream: usize,
        duration: f64,
        directory: PathBuf,
        policy: ThumbnailPolicy,
    ) -> Option<Self> {
        let spec = policy.spec(stream, duration).ok()?;
        Some(Self {
            path,
            stream: spec.stream,
            count: spec.count,
            width: spec.width,
            height: spec.height,
            frame_sampling: spec.frame_sampling,
            directory,
        })
    }
    pub fn selection_key(&self) -> String {
        format!("{}:{}", self.stream, self.path.to_string_lossy())
    }
    fn selected_time(&self, settings: &Settings, duration: f64, selection: Option<ThumbnailSelection>) -> Option<f64> {
        match selection {
            Some(choice) => choice.time(self.stream),
            None => settings.playlist_thumbnail_times.get(&self.selection_key()).copied(),
        }
        .filter(|t| t.is_finite() && *t >= 0.0 && *t <= duration)
    }
    pub fn has_selection(&self, settings: &Settings, duration: f64, selection: Option<ThumbnailSelection>) -> bool {
        self.selected_time(settings, duration, selection).is_some()
    }
    pub fn representative_time(
        &self,
        settings: &Settings,
        duration: f64,
        selection: Option<ThumbnailSelection>,
    ) -> f64 {
        self.selected_time(settings, duration, selection)
            .unwrap_or(duration * crate::engine::thumbnails::representative_fraction(&self.path))
    }
    pub(super) fn spec(&self) -> ThumbnailSpec {
        ThumbnailSpec {
            stream: self.stream,
            count: self.count,
            width: self.width,
            height: self.height,
            frame_sampling: self.frame_sampling,
        }
    }

    pub(super) fn selection(&self, target: f64) -> thumbnail_cache::Selection {
        thumbnail_cache::Selection {
            path: self.path.clone(),
            stream: self.stream,
            count: self.count,
            width: self.width,
            height: self.height,
            frame_sampling: self.frame_sampling,
            target,
        }
    }
}

pub(super) struct Hover {
    pub id: u64,
    pub key: Key,
    pub duration: f64,
    pub fraction: f32,
    pub bounds: Bounds<Pixels>,
}
enum JobOutput {
    Media(Key, Vec<Thumbnail>, f64, bool, f64),
    Existing(Key, f64, Thumbnail, f64),
    Representative(Key, f64, Thumbnail, f64),
    Skipped,
}
type JobResult = anyhow::Result<JobOutput>;

struct Job {
    missing_only: bool,
    control: Arc<TaskControl>,
    kind: JobKind,
    cancel: Arc<AtomicBool>,
    progress: Option<Arc<GenerationProgress>>,
    result: Receiver<JobResult>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.control.cancel();
    }
}
#[derive(Clone)]
enum JobKind {
    Generate(PathBuf, Option<usize>, bool, ThumbnailPolicy),
}

struct HoverJob {
    key: Key,
    cancel: Arc<AtomicBool>,
    reserved_pixel_bytes: u64,
    result: Receiver<anyhow::Result<HoverWindow<Preview>>>,
}
impl Drop for HoverJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub(super) struct PlaylistPreviewMemory {
    pub decoded_bytes: u64,
    pub additional_prefetch_bytes: u64,
}

struct InlineJob {
    requests: Vec<(Key, f64)>,
    cancel: Arc<AtomicBool>,
    result: Receiver<(Key, f64, Option<Thumbnail>)>,
}
impl Drop for InlineJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

// Only called on thumbnail workers. Retain the requested write and its
// preview while a compactor briefly owns the pack; never wait on the UI.
fn open_pack_for_write(
    directory: &std::path::Path,
    playlist: PlaylistId,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<thumbnail_cache::Pack> {
    let delays = [100, 200, 400, 800, 1600, 3200, 3200];
    for delay in delays.into_iter().map(Some).chain(std::iter::once(None)) {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
        match thumbnail_cache::Pack::open(directory, playlist) {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock && delay.is_some() => {
                // Check cancellation in short intervals, without busy waiting.
                let mut remaining = delay.unwrap();
                while remaining > 0 {
                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                    }
                    let step = remaining.min(100);
                    std::thread::sleep(std::time::Duration::from_millis(step));
                    remaining -= step;
                }
            }
            result => return result,
        }
    }
    unreachable!("final attempt always returns")
}

fn to_bgra(mut thumb: Thumbnail) -> Thumbnail {
    let pixels: &mut [u8] = thumb.image.as_mut();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    thumb
}

fn packed_representative(
    mut pack: Option<&mut thumbnail_cache::Pack>,
    key: &Key,
    target: f64,
    rows: &[&RepresentativeRow],
    display: bool,
    stop: &AtomicBool,
) -> Option<Thumbnail> {
    let selection = key.selection(target);
    let started = std::time::Instant::now();
    if let Some(p) = pack.as_deref_mut() {
        for row in rows {
            let Some(stored) = p.compatible_selection(row.item, &selection) else { continue };
            if !display {
                return None;
            }
            if let Ok(Some((time, jpeg))) = p.read(row.item, &stored) {
                if !display {
                    return None;
                }
                if let Ok(image) = decode_representative(jpeg, stored.spec(), time) {
                    log::trace!("playlist JPEG hit: {:?}, {:?}", key.path, started.elapsed());
                    return Some(to_bgra(image));
                }
            }
        }
    }
    log::trace!("playlist JPEG miss: {:?}", key.path);
    let version = pack.as_ref().and_then(|_| thumbnail_cache::SourceVersion::read(&key.directory, &selection).ok());
    let (actual, jpeg, thumbnail) =
        compatible_representative_jpeg(&key.path, key.spec(), &key.directory, target, stop).ok()?;
    let selection =
        thumbnail_cache::Selection { count: actual.count, width: actual.width, height: actual.height, ..selection };
    let time = thumbnail.time;
    let image = display.then(|| to_bgra(thumbnail));
    if let (Some(p), Some(version)) = (pack, version) {
        for row in rows {
            if let Err(err) = p.append_versioned(row.item, selection.clone(), time, &jpeg, &version) {
                log::debug!("could not append playlist thumbnail: {err}");
            }
        }
    }
    image
}

/// Reuse the compressed frame if possible. A selected preview can also come
/// from a partially generated filmstrip that has not been published yet.
fn persist_selection(
    pack: &mut thumbnail_cache::Pack,
    row: &RepresentativeRow,
    sample: Option<&Thumbnail>,
) -> anyhow::Result<()> {
    let key = &row.key;
    let selection = key.selection(row.target);
    let matches_time = |time: f64| (time - row.target).abs() <= 0.000001;
    if let Some(stored) = pack.compatible_selection(row.item, &selection) {
        if let Ok(Some((time, _))) = pack.read(row.item, &stored) {
            if sample.is_none() || matches_time(time) {
                return Ok(());
            }
        }
    }
    let version = thumbnail_cache::SourceVersion::read(&key.directory, &selection)?;
    let cached =
        compatible_representative_jpeg(&key.path, key.spec(), &key.directory, row.target, &AtomicBool::new(false));
    let (actual, time, jpeg) = match (cached, sample) {
        (Ok((spec, jpeg, frame)), None) => (spec, frame.time, jpeg),
        (Ok((spec, jpeg, frame)), Some(_)) if matches_time(frame.time) => (spec, frame.time, jpeg),
        (_, Some(sample)) if matches_time(sample.time) => {
            // Preview pixels are BGRA; JPEG expects RGB. Only re-encode when
            // the exact selected compressed frame is not available on disk.
            let mut pixels = sample.image.clone();
            for pixel in pixels.pixels_mut() {
                pixel.0.swap(0, 2);
            }
            let mut image = image::DynamicImage::ImageRgba8(pixels);
            let spec = key.spec();
            if image.width() > spec.width || image.height() > spec.height {
                image = image.thumbnail(spec.width, spec.height);
            }
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&image.into_rgb8())?;
            (key.spec(), sample.time, jpeg)
        }
        (Err(err), None) => return Err(err),
        _ => anyhow::bail!("selected thumbnail time changed"),
    };
    let selection =
        thumbnail_cache::Selection { count: actual.count, width: actual.width, height: actual.height, ..selection };
    pack.append_versioned(row.item, selection, time, &jpeg, &version)?;
    Ok(())
}

struct ActiveGeneration {
    progress: Arc<GenerationProgress>,
    filename: String,
    index: usize,
    total: usize,
}
#[derive(Default)]
pub(super) struct QueueActivity(parking_lot::Mutex<Option<ActiveGeneration>>);
impl QueueActivity {
    pub fn label(&self) -> String {
        let activity = self.0.lock();
        let Some(ActiveGeneration { progress, filename, index, total }) = activity.as_ref() else {
            return "Thumbnail queue finished".into();
        };
        let (count, percent, extracted) = progress.snapshot();
        let status = if count == 1 && extracted == 0 {
            "Preparing thumbnails".into()
        } else {
            format!("Generating up to {count} thumbnails ({percent}% done, {extracted} generated)")
        };
        format!("{status}\n{filename} ({index}/{total})")
    }
}

#[derive(Default)]
pub(super) struct PlaylistPreviews {
    pub hover: Option<Hover>,
    pub pointer: Option<Point<Pixels>>,
    entries: VecDeque<(Key, f64, Option<Preview>)>,
    full: Option<(Key, Vec<Preview>)>,
    recent: VecDeque<(Key, Vec<Preview>)>,
    hover_window: Option<(Key, f64, f64, Vec<Preview>)>,
    hover_cache: Option<Arc<HoverCache>>,
    hover_decoded_budget: u64,
    retained_budget: Option<u64>,
    generation_decoded_budget: Arc<AtomicU64>,
    hover_worker: Option<HoverJob>,
    hover_wake: Option<futures::channel::mpsc::UnboundedSender<()>>,
    pending: VecDeque<(Key, f64)>,
    playlist: Option<PlaylistId>,
    pub(super) pack: Arc<parking_lot::Mutex<Option<(PathBuf, PlaylistId, thumbnail_cache::Pack)>>>,
    background_rows: VecDeque<RepresentativeRow>,
    selection_writes: VecDeque<(PlaylistId, RepresentativeRow, Option<Arc<Thumbnail>>)>,
    invalidated_pack_paths: Vec<PathBuf>,
    visible_rows: Vec<RepresentativeRow>,
    prefetch_rows: Vec<RepresentativeRow>,
    manual: VecDeque<(PathBuf, Option<usize>, bool, ThumbnailPolicy)>,
    queued_task_ids: std::collections::HashMap<(PathBuf, Option<usize>, bool, ThumbnailPolicy), TaskId>,
    active_task_id: Option<TaskId>,
    retired_task_ids: Vec<TaskId>,
    retiring_workers: Vec<(TaskId, Job)>,
    queue_registry_dirty: bool,
    auto_rows: std::collections::HashMap<(PathBuf, usize, ThumbnailPolicy), (PlaylistId, RepresentativeRow)>,
    import_paths: std::collections::HashSet<PathBuf>,
    batch_total: usize,
    missing_only: Vec<(PathBuf, Option<usize>, bool, ThumbnailPolicy)>,
    activity: Arc<QueueActivity>,
    worker: Option<Job>,
    inline_worker: Option<InlineJob>,
    directory: Option<PathBuf>,
    mode: Option<PlaylistThumbnails>,
    retired: Vec<ImageId>,
    maintenance_pending: bool,
    completed: Option<(Key, f64)>,
    pack_refresh: Option<(Key, f64, bool)>,
    message: Option<String>,
}
impl PlaylistPreviews {
    pub fn with_wake(wake: futures::channel::mpsc::UnboundedSender<()>) -> Self {
        Self { hover_wake: Some(wake), ..Default::default() }
    }
    pub fn mode(settings: &Settings) -> PlaylistThumbnails {
        settings.playlist_thumbnails
    }
    pub fn retain_visible(
        &mut self,
        playlist: Option<PlaylistId>,
        visible: Vec<RepresentativeRow>,
        prefetch: Vec<RepresentativeRow>,
    ) {
        if self.playlist != playlist {
            if let Some(worker) = &self.inline_worker {
                worker.cancel.store(true, Ordering::Relaxed);
            }
            self.pending.clear();
            self.background_rows.clear();
            self.invalidated_pack_paths.clear();
            self.pack = Arc::default();
            self.playlist = playlist;
        }
        self.pending.retain(|(key, _)| visible.iter().any(|row| &row.key == key));
        self.visible_rows = visible;
        self.prefetch_rows = prefetch;
    }

    pub fn needs_pack_rows(&self, playlist: Option<PlaylistId>) -> bool {
        playlist.is_some() && self.playlist != playlist
    }

    pub fn set_pack_rows(&mut self, rows: Vec<RepresentativeRow>) {
        self.background_rows = rows.into();
    }

    pub fn refresh_pack_rows(&mut self, path: &std::path::Path, rows: Vec<RepresentativeRow>, regenerated: bool) {
        if self.playlist.is_none() {
            return;
        }
        if regenerated && !self.invalidated_pack_paths.iter().any(|p| p == path) {
            self.invalidated_pack_paths.push(path.to_path_buf());
        }
        self.background_rows.retain(|row| row.key.path != path);
        for row in rows.into_iter().rev() {
            self.background_rows.push_front(row);
        }
    }

    /// Persist explicit selections independently of the decoded-image LRU and viewport.
    pub fn queue_selection_write(
        &mut self,
        playlist: PlaylistId,
        rows: Vec<RepresentativeRow>,
        sample: Option<Arc<Thumbnail>>,
    ) {
        for row in rows {
            self.selection_writes.retain(|(id, old, _)| *id != playlist || old.item != row.item);
            if self.playlist == Some(playlist) {
                for old in self.background_rows.iter_mut().chain(&mut self.visible_rows).chain(&mut self.prefetch_rows)
                {
                    if old.item == row.item {
                        *old = row.clone();
                    }
                }
            }
            self.selection_writes.push_back((playlist, row, sample.clone()));
        }
        if let Some(wake) = &self.hover_wake {
            let _ = wake.unbounded_send(());
        }
    }

    /// Automatic imports must not supersede pending explicit selection writes.
    pub(super) fn queue_import_pack_write(&mut self, playlist: PlaylistId, row: RepresentativeRow) {
        if self.selection_writes.iter().any(|(id, old, _)| *id == playlist && old.item == row.item) {
            return;
        }
        self.selection_writes.push_back((playlist, row, None));
        if let Some(wake) = &self.hover_wake {
            let _ = wake.unbounded_send(());
        }
    }

    pub(super) fn import_pack_writer_idle(&self) -> bool {
        self.inline_worker.is_none() && self.selection_writes.is_empty()
    }

    /// Called only after the owner has revalidated the saved destination.
    /// A failed spawn must not leave an automatic row queued without validation.
    pub(super) fn start_import_pack_write(&mut self, playlist: PlaylistId, row: RepresentativeRow) -> bool {
        if !self.import_pack_writer_idle() {
            return false;
        }
        self.queue_import_pack_write(playlist, row);
        self.start_selection_write();
        if self.inline_worker.is_none() {
            self.selection_writes.clear();
            return false;
        }
        true
    }

    fn start_selection_write(&mut self) {
        let Some((playlist, first, sample)) = self.selection_writes.pop_front() else {
            return;
        };
        let directory = first.key.directory.clone();
        let mut rows = vec![(first, sample)];
        while rows.len() < INLINE_BATCH
            && self
                .selection_writes
                .front()
                .is_some_and(|(id, row, _)| *id == playlist && row.key.directory == directory)
        {
            let (_, row, sample) = self.selection_writes.pop_front().unwrap();
            rows.push((row, sample));
        }
        let retry = rows.clone();
        let pack_slot = self.pack.clone();
        let active = self.playlist == Some(playlist);
        let mut invalidations = Vec::new();
        if active {
            self.invalidated_pack_paths.retain(|path| {
                if rows.iter().any(|(row, _)| &row.key.path == path) {
                    invalidations.push(path.clone());
                    false
                } else {
                    true
                }
            });
        }
        let retry_invalidations = invalidations.clone();
        let wake = self.hover_wake.clone();
        let (tx, result) = std::sync::mpsc::channel();
        match std::thread::Builder::new().name("playlist-selection-write".into()).spawn(move || {
            let mut slot = pack_slot.lock();
            let matching = slot.as_ref().is_some_and(|(dir, id, _)| *dir == directory && *id == playlist);
            let mut temporary = None;
            if !matching {
                match open_pack_for_write(&directory, playlist, None) {
                    Ok(pack) if active => *slot = Some((directory.clone(), playlist, pack)),
                    Ok(pack) => temporary = Some(pack),
                    Err(err) => log::debug!("could not open playlist for thumbnail selection: {err}"),
                }
            }
            let pack = if matching || active {
                slot.as_mut().filter(|(dir, id, _)| *dir == directory && *id == playlist).map(|(_, _, pack)| pack)
            } else {
                temporary.as_mut()
            };
            if let Some(pack) = pack {
                for path in invalidations {
                    if let Err(err) = pack.invalidate_path(&path) {
                        log::debug!("could not invalidate playlist thumbnails: {err}");
                    }
                }
                for (row, sample) in rows {
                    if let Err(err) = persist_selection(pack, &row, sample.as_deref()) {
                        log::debug!("could not save selected playlist thumbnail: {err}");
                    }
                }
            }
            drop(temporary);
            drop(slot);
            drop(tx);
            if let Some(wake) = &wake {
                let _ = wake.unbounded_send(());
            }
        }) {
            Ok(_) => {
                self.inline_worker =
                    Some(InlineJob { requests: Vec::new(), cancel: Arc::new(AtomicBool::new(false)), result })
            }
            Err(err) => {
                for (row, sample) in retry.into_iter().rev() {
                    self.selection_writes.push_front((playlist, row, sample));
                }
                self.invalidated_pack_paths.extend(retry_invalidations);
                log::debug!("could not start playlist thumbnail selection write: {err}");
            }
        }
    }

    pub fn inline_pair(&mut self, key: &Key, target: f64, default: f64) -> Option<Preview> {
        let chosen = self.inline(key, target);
        if target == default {
            return chosen;
        }
        let original = self.inline(key, default);
        chosen.or(original)
    }
    fn inline(&mut self, key: &Key, target: f64) -> Option<Preview> {
        let mut known_missing = false;
        if let Some(index) = self.entries.iter().position(|(k, t, _)| k == key && *t == target) {
            let entry = self.entries.remove(index)?;
            let image = entry.2.clone();
            self.entries.push_back(entry);
            if image.is_some() {
                return image;
            }
            known_missing = true;
        }
        if let Some(p) = self.full_scrub(key, target).cloned() {
            self.remember(key.clone(), target, Some(p.clone()));
            return Some(p);
        }
        if !known_missing
            && self.pending.len() < 192
            && !self.pending.iter().any(|(k, t)| k == key && *t == target)
            && !self.inline_worker.as_ref().is_some_and(|w| {
                !w.cancel.load(Ordering::Relaxed) && w.requests.iter().any(|(k, t)| k == key && *t == target)
            })
        {
            let was_empty = self.pending.is_empty();
            self.pending.push_back((key.clone(), target));
            if was_empty && let Some(wake) = &self.hover_wake {
                let _ = wake.unbounded_send(());
            }
        }
        None
    }
    fn remember(&mut self, key: Key, target: f64, preview: Option<Preview>) {
        let old =
            self.entries.iter().position(|(k, t, _)| k == &key && *t == target).and_then(|i| self.entries.remove(i));
        let preview = preview.or_else(|| old.as_ref().and_then(|(_, _, p)| p.clone()));
        let preview = preview.map(|p| {
            self.entries
                .iter()
                .find_map(|(k, _, existing)| {
                    if k == &key { existing.as_ref().filter(|existing| existing.time == p.time).cloned() } else { None }
                })
                .unwrap_or(p)
        });
        self.entries.push_back((key, target, preview));
        if let Some((_, _, Some(p))) = old {
            self.retire_if_unused(p.image.id);
        }
        if self.entries.len() > 192
            && let Some((_, _, Some(p))) = self.entries.pop_front()
        {
            self.retire_if_unused(p.image.id);
        }
    }
    pub fn remember_selection(&mut self, key: Key, time: f64, preview: Preview) {
        self.pending.retain(|(k, t)| k != &key || *t != time);
        self.remember(key, time, Some(preview));
    }
    fn retire_if_unused(&mut self, id: ImageId) {
        if !self.entries.iter().any(|(_, _, p)| p.as_ref().is_some_and(|p| p.image.id == id))
            && !self.full.as_ref().is_some_and(|(_, images)| images.iter().any(|p| p.image.id == id))
            && !self.recent.iter().any(|(_, images)| images.iter().any(|p| p.image.id == id))
            && !self.hover_window.as_ref().is_some_and(|(_, _, _, images)| images.iter().any(|p| p.image.id == id))
            && !self.retired.contains(&id)
        {
            self.retired.push(id);
        }
    }
    pub(super) fn cached_representative(&self, key: &Key, target: f64, default: f64) -> Option<&Preview> {
        self.full_scrub(key, target).or_else(|| {
            [target, default].into_iter().find_map(|time| {
                self.entries.iter().find_map(|(k, t, p)| if k == key && *t == time { p.as_ref() } else { None })
            })
        })
    }
    pub fn scrub(&self, key: &Key, time: f64) -> Option<&Preview> {
        self.full_scrub(key, time).or_else(|| {
            let (k, lower, upper, images) = self.hover_window.as_ref()?;
            if k != key || time <= *lower || time > *upper {
                return None;
            }
            images.iter().min_by(|a, b| (a.time - time).abs().total_cmp(&(b.time - time).abs()))
        })
    }
    fn full_scrub(&self, key: &Key, time: f64) -> Option<&Preview> {
        let (_, images) = self.full.iter().chain(self.recent.iter()).find(|(k, _)| k == key)?;
        images.iter().min_by(|a, b| (a.time - time).abs().total_cmp(&(b.time - time).abs()))
    }
    pub fn regenerate(&mut self, path: PathBuf, stream: Option<usize>, policy: ThumbnailPolicy) {
        self.enqueue(path, stream, false, false, policy);
    }
    pub fn generate_missing(&mut self, path: PathBuf, stream: Option<usize>, policy: ThumbnailPolicy) {
        self.enqueue(path, stream, false, true, policy);
    }
    pub fn generate_representative(&mut self, path: PathBuf, stream: Option<usize>, policy: ThumbnailPolicy) {
        self.enqueue(path, stream, true, true, policy);
    }
    pub fn generate_auto_representative(
        &mut self,
        playlist: PlaylistId,
        row: RepresentativeRow,
        policy: ThumbnailPolicy,
    ) {
        let key = (row.key.path.clone(), row.key.stream, policy);
        self.auto_rows.insert(key.clone(), (playlist, row));
        self.generate_representative(key.0, Some(key.1), policy);
    }
    /// Recovered source-level work must survive collection navigation.
    pub(super) fn restore_generation(
        &mut self,
        path: PathBuf,
        stream: Option<usize>,
        single: bool,
        missing_only: bool,
        policy: ThumbnailPolicy,
    ) {
        self.protect_import_generation(&path);
        self.enqueue(path, stream, single, missing_only, policy);
    }

    fn enqueue(&mut self, path: PathBuf, stream: Option<usize>, single: bool, missing: bool, policy: ThumbnailPolicy) {
        let request = (path, stream, single, policy);
        let same = |p: &PathBuf, s: Option<usize>, one: bool, queued_policy: ThumbnailPolicy| {
            queued_policy == policy
                && p == &request.0
                && (s.is_none() || stream.is_none() || s == stream)
                && (one == single || single)
        };
        if !missing {
            self.missing_only.retain(|r| r != &request);
        }
        if self.worker.as_ref().is_some_and(|w| {
            !w.cancel.load(Ordering::Relaxed)
                && matches!(&w.kind, JobKind::Generate(p, s, one, q) if same(p, *s, *one, *q))
        }) || self.manual.iter().any(|(p, s, one, q)| same(p, *s, *one, *q))
        {
            return;
        }
        if !single {
            let before = self.manual.len();
            self.manual.retain(|(p, s, one, q)| {
                !(*q == policy && *one && p == &request.0 && (s.is_none() || stream.is_none() || *s == stream))
            });
            self.missing_only.retain(|(p, s, one, q)| {
                !(*q == policy && *one && p == &request.0 && (s.is_none() || stream.is_none() || *s == stream))
            });
            self.batch_total = self.batch_total.saturating_sub(before - self.manual.len());
            if before != self.manual.len() {
                self.retire_removed_task_ids();
            }
        }
        if self.manual.is_empty() && !self.worker.as_ref().is_some_and(|w| w.progress.is_some()) {
            self.batch_total = 0;
        }
        if missing {
            self.missing_only.push(request.clone());
        }
        self.manual.push_back(request);
        self.queue_registry_dirty = true;
        self.batch_total += 1;
        self.refresh_activity();
    }
    /// Prefer a richer pending filmstrip request before a weaker missing-only
    /// request for the same explicit stream. Keep both logical requests so each
    /// still publishes its own result, and a failed richer job cannot lose work.
    fn compatible_generation_index(&self, index: usize) -> usize {
        let Some(request @ (path, Some(stream), false, policy)) = self.manual.get(index) else {
            return index;
        };
        if !self.missing_only.contains(request) {
            return index;
        }
        // All frequency presets have the same ordering for every duration
        // bucket. Use a valid representative duration for recipe comparison.
        let Ok(mut best_spec) = policy.spec(*stream, 3601.0) else {
            return index;
        };
        let mut best = index;
        for (i, candidate @ (other_path, other_stream, single, other_policy)) in
            self.manual.iter().enumerate().skip(index + 1)
        {
            if other_path != path {
                continue;
            }
            // Do not reorder across an explicit regeneration, representative
            // request or unresolved stream selection for this media.
            if *single || other_stream.is_none() || !self.missing_only.contains(candidate) {
                break;
            }
            if *other_stream != Some(*stream) {
                continue;
            }
            if let Ok(spec) = other_policy.spec(*stream, 3601.0)
                && spec != best_spec
                && spec.satisfies(best_spec)
            {
                best = i;
                best_spec = spec;
            }
        }
        best
    }

    /// Import cache work is source-level and must survive collection navigation.
    pub fn protect_import_generation(&mut self, path: &std::path::Path) {
        self.import_paths.insert(path.to_path_buf());
    }
    pub fn has_generation(&self) -> bool {
        self.worker.is_some() || !self.manual.is_empty()
    }
    pub fn retain_generation(&mut self, keep: impl Fn(&std::path::Path) -> bool) -> bool {
        self.import_paths.retain(|path| {
            self.manual.iter().any(|(p, _, _, _)| p == path)
                || self.worker.as_ref().is_some_and(|w| {
                    let JobKind::Generate(p, _, _, _) = &w.kind;
                    p == path && !w.cancel.load(Ordering::Relaxed)
                })
        });
        let imports = &self.import_paths;
        let keep = |path: &std::path::Path| imports.contains(path) || keep(path);
        let before = self.manual.len();
        self.manual.retain(|(path, _, _, _)| keep(path));
        self.missing_only.retain(|(path, _, _, _)| keep(path));
        self.batch_total = self.batch_total.saturating_sub(before - self.manual.len());
        let cancelled = self.worker.as_ref().is_some_and(|w| {
            let JobKind::Generate(path, _, _, _) = &w.kind;
            if !keep(path) && !w.cancel.swap(true, Ordering::Relaxed) {
                w.control.cancel();
                true
            } else {
                false
            }
        });
        if before != self.manual.len() {
            self.retire_removed_task_ids();
        }
        if cancelled || before != self.manual.len() {
            self.refresh_activity();
        }
        cancelled || before != self.manual.len()
    }
    /// Discard read-side previews without cancelling the generation queue or
    /// dropping queued representative selections.
    pub(super) fn invalidate_read_cache(&mut self) {
        self.pending.clear();
        self.prefetch_rows.clear();
        // A selection-only worker has no read results and must finish its write.
        if self.inline_worker.as_ref().is_some_and(|w| !w.requests.is_empty()) {
            self.inline_worker = None;
        }
        self.cancel_hover();
        self.drop_full();
        let recent = std::mem::take(&mut self.recent);
        for (_, images) in recent {
            for p in images {
                self.retire_if_unused(p.image.id);
            }
        }
        let removed: Vec<_> = self.entries.drain(..).filter_map(|(_, _, p)| p.map(|p| p.image.id)).collect();
        for id in removed {
            self.retire_if_unused(id);
        }
    }

    /// Rebuild read requests for the new quality without losing queued jobs or selections.
    pub(super) fn profile_changed(&mut self) {
        self.invalidate_read_cache();
        self.hover = None;
        self.visible_rows.clear();
        self.background_rows.clear();
        self.playlist = None;
        // Queued generation retains its requested policy. Discard old pack shortcuts.
        self.auto_rows.clear();
    }

    pub fn invalidate(&mut self, path: &std::path::Path) {
        self.pending.retain(|(k, _)| k.path.as_path() != path);
        self.prefetch_rows.retain(|row| row.key.path.as_path() != path);
        if self.inline_worker.as_ref().is_some_and(|w| w.requests.iter().any(|(k, _)| k.path.as_path() == path)) {
            self.inline_worker = None;
        }
        if self.hover_worker.as_ref().is_some_and(|w| w.key.path.as_path() == path)
            || self.hover_window.as_ref().is_some_and(|(k, _, _, _)| k.path.as_path() == path)
        {
            self.cancel_hover();
        }
        let mut kept = VecDeque::new();
        let mut removed = Vec::new();
        for (k, target, p) in self.entries.drain(..) {
            if k.path.as_path() == path {
                if let Some(p) = p {
                    removed.push(p.image.id);
                }
            } else {
                kept.push_back((k, target, p));
            }
        }
        self.entries = kept;
        if self.full.as_ref().is_some_and(|(k, _)| k.path.as_path() == path) {
            self.drop_full();
        }
        self.recent.retain(|(k, images)| {
            if k.path.as_path() == path {
                removed.extend(images.iter().map(|p| p.image.id));
                false
            } else {
                true
            }
        });
        for id in removed {
            self.retire_if_unused(id);
        }
    }
    fn drop_full(&mut self) {
        if let Some((_, images)) = self.full.take() {
            for p in images {
                self.retire_if_unused(p.image.id);
            }
        }
    }
    fn decoded_bytes(images: &[Preview]) -> u64 {
        images.iter().map(|p| u64::from(p.width) * u64::from(p.height) * 4).sum()
    }

    fn active_window_bytes(&self) -> u64 {
        self.hover_window.as_ref().map_or(0, |(_, _, _, images)| Self::decoded_bytes(images))
    }

    fn hover_reservation_bytes(&self) -> u64 {
        self.hover_worker.as_ref().map_or(0, |job| job.reserved_pixel_bytes)
    }

    pub(super) fn decoded_preview_memory(&self) -> PlaylistPreviewMemory {
        let active = self.active_window_bytes();
        PlaylistPreviewMemory {
            decoded_bytes: self.full_sets_bytes() + active,
            additional_prefetch_bytes: self.hover_reservation_bytes().saturating_sub(active),
        }
    }

    fn full_set_budget(&self) -> u64 {
        // Full prefetch reuses the active window from the same cache.
        let active = self.active_window_bytes().max(self.hover_reservation_bytes());
        self.retained_budget.unwrap_or(256 * 1024 * 1024).saturating_sub(active)
    }

    fn full_sets_bytes(&self) -> u64 {
        self.full.iter().chain(self.recent.iter()).map(|(_, images)| Self::decoded_bytes(images)).sum()
    }

    fn update_generation_decoded_budget(&self) {
        let available = self.full_set_budget().saturating_sub(self.full_sets_bytes());
        self.generation_decoded_budget.store(available, Ordering::Relaxed);
    }

    fn trim_full_sets(&mut self) {
        // The small active window stays available. Older full sets use the
        // space left after its pixels have been accounted for.
        let budget = self.full_set_budget();
        let mut bytes = self.full_sets_bytes();
        while bytes > budget || self.recent.len() > 1024 {
            let Some((_, images)) = self.recent.pop_front() else { break };
            bytes = bytes.saturating_sub(Self::decoded_bytes(&images));
            for p in images {
                self.retire_if_unused(p.image.id);
            }
        }
        if bytes > budget {
            self.drop_full();
        }
        self.update_generation_decoded_budget();
    }

    fn replace_full(&mut self, key: Key, images: Vec<Preview>) {
        // Publish the replacement before retiring shared atlas identities.
        let old = self.full.replace((key.clone(), images));
        let mut removed = Vec::new();
        self.recent.retain(|(k, images)| {
            if k == &key {
                removed.extend(images.iter().map(|p| p.image.id));
                false
            } else {
                true
            }
        });
        if let Some((old_key, old_images)) = old {
            if old_key != key && !old_images.is_empty() {
                self.recent.push_back((old_key, old_images));
            } else {
                removed.extend(old_images.iter().map(|p| p.image.id));
            }
        }
        for id in removed {
            self.retire_if_unused(id);
        }
        self.trim_full_sets();
    }

    fn retain_generated_images(&mut self, key: Key, target: f64, images: Vec<Thumbnail>) {
        let bytes = images
            .iter()
            .map(|sample| u64::from(sample.image.width()) * u64::from(sample.image.height()) * 4)
            .sum::<u64>();
        if bytes <= self.full_set_budget() {
            self.replace_full(key, images.into_iter().map(Preview::from_bgra).collect());
        } else if let Some(image) =
            images.into_iter().min_by(|a, b| (a.time - target).abs().total_cmp(&(b.time - target).abs()))
        {
            self.remember(key, target, Some(Preview::from_bgra(image)));
        }
    }

    fn promote_recent(&mut self, key: &Key) {
        if let Some(index) = self.recent.iter().position(|(k, _)| k == key)
            && let Some((key, images)) = self.recent.remove(index)
        {
            self.replace_full(key, images);
        }
    }
    pub fn resume_hover(&mut self) {
        if let Some(h) = self.hover.as_mut() {
            if let Some(pos) = self.pointer.filter(|p| h.bounds.contains(p)) {
                let width = f32::from(h.bounds.size.width);
                if width > 0.0 {
                    h.fraction = (f32::from(pos.x - h.bounds.left()) / width).clamp(0.0, 1.0);
                }
            } else {
                self.hover = None;
            }
        }
    }
    fn refresh_activity(&self) {
        let active = self.worker.as_ref().filter(|w| !w.cancel.load(Ordering::Relaxed)).and_then(|worker| {
            let JobKind::Generate(path, _, _, _) = &worker.kind;
            Some(ActiveGeneration {
                progress: worker.progress.clone()?,
                filename: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                index: self.batch_total.saturating_sub(self.manual.len()),
                total: self.batch_total,
            })
        });
        *self.activity.0.lock() = active;
    }
    pub fn progress(&self) -> Option<Arc<QueueActivity>> {
        self.activity.0.lock().is_some().then(|| self.activity.clone())
    }
    pub fn generating_for(&self, path: &std::path::Path, stream: Option<usize>) -> bool {
        self.worker.as_ref().is_some_and(|w| matches!(&w.kind, JobKind::Generate(p, s, _, _) if p.as_path() == path && (s.is_none() || stream.is_none() || *s == stream)))
    }
    /// Read the visible representatives as a batch, separately from the
    /// potentially slow FFmpeg generation and full scrub-preview jobs.
    pub(super) fn update_inline(&mut self, visible: bool) -> bool {
        if !visible {
            // Let the current bounded batch finish; do not start more hidden work.
            self.pending.clear();
            self.visible_rows.clear();
            self.prefetch_rows.clear();
        }
        let mut changed = false;
        if let Some(mut job) = self.inline_worker.take() {
            let mut finished = false;
            loop {
                match job.result.try_recv() {
                    Ok((key, target, image)) => {
                        job.requests.retain(|(k, t)| k != &key || *t != target);
                        if !job.cancel.load(Ordering::Relaxed) {
                            self.remember(key, target, image.map(Preview::from_bgra));
                            changed = true;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
            if !finished {
                self.inline_worker = Some(job);
            }
        }
        if self.inline_worker.is_none() && !self.selection_writes.is_empty() {
            self.start_selection_write();
        }
        if !visible {
            return changed;
        }
        // Promote visible rows ahead of any queued prefetch.
        let visible = self.visible_rows.clone();
        for row in &visible {
            let _ = self.inline(&row.key, row.target);
        }
        self.pending
            .make_contiguous()
            .sort_by_key(|(key, target)| !visible.iter().any(|row| row.key == *key && row.target == *target));
        if self.inline_worker.is_none() && self.pending.is_empty() {
            for row in self.prefetch_rows.clone() {
                let _ = self.inline(&row.key, row.target);
            }
        }
        if self.inline_worker.is_none() && (!self.pending.is_empty() || !self.background_rows.is_empty()) {
            let count = self.pending.len().min(INLINE_BATCH);
            let requests: Vec<_> = self.pending.drain(..count).collect();
            let playlist = self.playlist;
            let rows: Vec<_> = self.visible_rows.iter().chain(&self.prefetch_rows).cloned().collect();
            let batch = requests.clone();
            let background: Vec<_> = if batch.is_empty() {
                let count = self.background_rows.len().min(INLINE_BATCH);
                self.background_rows.drain(..count).collect()
            } else {
                Vec::new()
            };
            let pack_slot = self.pack.clone();
            let invalidations = std::mem::take(&mut self.invalidated_pack_paths);
            let cancel = Arc::new(AtomicBool::new(false));
            let stop = cancel.clone();
            let (tx, result) = std::sync::mpsc::channel();
            let wake = self.hover_wake.clone();
            match std::thread::Builder::new().name("playlist-representatives".into()).spawn(move || {
                let directory = batch
                    .first()
                    .map(|(key, _)| &key.directory)
                    .or_else(|| background.first().map(|row| &row.key.directory))
                    .unwrap()
                    .clone();
                let mut slot = pack_slot.lock();
                if let Some(id) = playlist {
                    if !slot.as_ref().is_some_and(|(dir, old, _)| dir == &directory && *old == id) {
                        *slot = match open_pack_for_write(&directory, id, Some(&stop)) {
                            Ok(pack) => Some((directory, id, pack)),
                            Err(err) => {
                                log::debug!("could not open playlist thumbnail pack: {err}");
                                None
                            }
                        };
                    }
                } else {
                    *slot = None;
                }
                let mut pack = slot.as_mut().map(|(_, _, pack)| pack);
                if let Some(p) = pack.as_deref_mut() {
                    for path in invalidations {
                        if let Err(err) = p.invalidate_path(&path) {
                            log::debug!("could not invalidate playlist thumbnails: {err}");
                        }
                    }
                }
                for (key, target) in batch {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let matching: Vec<_> = rows.iter().filter(|row| row.key == key && row.target == target).collect();
                    let image = packed_representative(pack.as_deref_mut(), &key, target, &matching, true, &stop);
                    if tx.send((key, target, image)).is_err() {
                        break;
                    }
                    if let Some(wake) = &wake {
                        let _ = wake.unbounded_send(());
                    }
                }
                for row in background {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = packed_representative(pack.as_deref_mut(), &row.key, row.target, &[&row], false, &stop);
                }
                drop(slot);
                drop(tx);
                if let Some(wake) = &wake {
                    let _ = wake.unbounded_send(());
                }
            }) {
                Ok(_) => self.inline_worker = Some(InlineJob { requests, cancel, result }),
                Err(err) => {
                    log::debug!("could not start representative lookup: {err}");
                }
            }
        }
        changed
    }

    fn cancel_hover(&mut self) {
        let released = self.hover_worker.take().is_some();
        self.hover_cache = None;
        self.drop_hover_window();
        if released {
            self.update_generation_decoded_budget();
        }
    }

    fn drop_hover_window(&mut self) {
        if let Some((_, _, _, images)) = self.hover_window.take() {
            for p in images {
                self.retire_if_unused(p.image.id);
            }
            self.update_generation_decoded_budget();
        }
    }

    // Publish before retiring old IDs so overlapping previews keep their atlas entries.
    fn publish_hover_images(&mut self, key: Key, lower: f64, upper: f64, images: Vec<Preview>) {
        let old = self.hover_window.replace((key, lower, upper, images));
        if let Some((_, _, _, images)) = old {
            for p in images {
                self.retire_if_unused(p.image.id);
            }
        }
        self.trim_full_sets();
    }

    /// Called directly by pointer events and by worker wake-ups, not just the UI tick.
    pub fn update_hover(
        &mut self,
        settings: &Settings,
        visible: bool,
        panel_item: Option<u64>,
        timeline: &TimelineThumbnails,
    ) -> bool {
        let budget = settings.thumbnail_decoded_ram_bytes().saturating_sub(timeline.decoded_preview_bytes());
        self.retained_budget = Some(budget);
        if self.hover_decoded_budget != budget {
            self.cancel_hover();
            self.hover_decoded_budget = budget;
        }
        self.trim_full_sets();
        let wanted = self
            .hover
            .as_ref()
            .filter(|h| {
                visible
                    && (Self::mode(settings).scrubbing() || panel_item == Some(h.id))
                    && h.key.directory == settings.thumbnail_cache_dir()
                    && !timeline.has_playlist_samples(&h.key.path, h.key.spec())
                    && !timeline.busy_for(&h.key.path, Some(h.key.stream))
            })
            .map(|h| (h.key.clone(), h.duration * f64::from(h.fraction)));
        let Some((key, time)) = wanted else {
            self.cancel_hover();
            return false;
        };
        if self.hover_worker.as_ref().is_some_and(|job| job.key != key)
            || self.hover_window.as_ref().is_some_and(|(k, _, _, _)| k != &key)
        {
            self.cancel_hover();
        }
        self.promote_recent(&key);
        let mut changed = false;
        if let Some(job) = self.hover_worker.take() {
            match job.result.try_recv() {
                Ok(Ok(window)) => {
                    self.hover_cache = Some(window.cache);
                    self.publish_hover_images(key.clone(), window.lower, window.upper, window.images);
                    if window.lower == f64::NEG_INFINITY
                        && window.upper == f64::INFINITY
                        && let Some((_, _, _, images)) = self.hover_window.as_ref()
                        && Self::decoded_bytes(images) <= budget
                    {
                        let (_, _, _, images) = self.hover_window.take().unwrap();
                        self.replace_full(key.clone(), images);
                        self.hover_cache = None;
                    }
                    changed = true;
                }
                Ok(Err(err)) => {
                    log::debug!("playlist hover cache: {err}");
                    self.drop_hover_window();
                    self.hover_cache = None;
                    self.replace_full(key.clone(), Vec::new());
                    changed = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.drop_hover_window();
                    self.hover_cache = None;
                    self.replace_full(key.clone(), Vec::new());
                    changed = true;
                }
                Err(TryRecvError::Empty) => self.hover_worker = Some(job),
            }
        }
        // Complete hover sets and unpublished-cache fallbacks share the retained cache.
        let has_full = self.full.iter().chain(self.recent.iter()).any(|(k, _)| k == &key);
        let covered =
            self.hover_window.as_ref().is_some_and(|(k, lower, upper, _)| k == &key && time > *lower && time <= *upper);
        let prefetch_full = self.hover_cache.as_ref().is_some_and(|cache| cache.fits_decoded_budget(budget))
            && self
                .hover_window
                .as_ref()
                .is_some_and(|(_, lower, upper, _)| *lower != f64::NEG_INFINITY || *upper != f64::INFINITY);
        if self.hover_worker.is_none() && !has_full && (!covered || prefetch_full) {
            let cancel = Arc::new(AtomicBool::new(false));
            let (stop, work, wake) = (cancel.clone(), key.clone(), self.hover_wake.clone());
            let cached = self.hover_cache.clone();
            let reserved_pixel_bytes = cached
                .as_ref()
                .filter(|cache| cache.fits_decoded_budget(budget))
                .map_or(0, |cache| cache.decoded_pixel_bytes());
            // The retained compressed cache and window are published and cleared together.
            let previous = self
                .hover_window
                .as_ref()
                .filter(|(k, _, _, _)| k == &key)
                .map(|(_, _, _, images)| images.clone())
                .unwrap_or_default();
            let (tx, result) = std::sync::mpsc::channel();
            let (start_tx, start_rx) = std::sync::mpsc::channel();
            if std::thread::Builder::new()
                .name("playlist-hover".into())
                .spawn(move || {
                    if start_rx.recv().is_err() {
                        return;
                    }
                    let outcome = match cached {
                        Some(cache) => cache.window_reusing(
                            time,
                            &stop,
                            budget,
                            &previous,
                            |p| p.time,
                            |image| Preview::from_bgra(to_bgra(image)),
                        ),
                        None => {
                            HoverCache::compatible_window(&work.path, work.spec(), &work.directory, time, &stop, budget)
                                .map(|window| HoverWindow {
                                    lower: window.lower,
                                    upper: window.upper,
                                    cache: window.cache,
                                    images: window
                                        .images
                                        .into_iter()
                                        .map(|image| Preview::from_bgra(to_bgra(image)))
                                        .collect(),
                                })
                        }
                    };
                    let _ = tx.send(outcome);
                    if let Some(wake) = &wake {
                        let _ = wake.unbounded_send(());
                    }
                })
                .is_ok()
            {
                self.hover_worker = Some(HoverJob { key, cancel, reserved_pixel_bytes, result });
                if reserved_pixel_bytes != 0 {
                    let before = self.full_sets_bytes();
                    self.trim_full_sets();
                    changed |= self.full_sets_bytes() < before;
                }
                let _ = start_tx.send(());
            }
        }
        changed
    }

    /// Also cover workers that have not yet registered their generation phase.
    pub(super) fn set_generation_paused(&mut self, paused: bool, registry: &mut TaskRegistry) {
        let Some(worker) = &self.worker else { return };
        if worker.cancel.load(Ordering::Relaxed) {
            return;
        }
        let changed = if paused { worker.control.pause() } else { worker.control.resume() };
        if changed && let Some(id) = self.active_task_id {
            registry.transition(id, if paused { TaskState::Pausing } else { TaskState::Running }, None);
        }
    }

    pub(super) fn pause_generation_task(&self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some(worker) = &self.worker else { return false };
        if self.active_task_id != Some(id) || worker.cancel.load(Ordering::Relaxed) {
            return false;
        }
        if !registry.transition(id, TaskState::Pausing, None) {
            return false;
        }
        worker.control.pause()
    }

    pub(super) fn resume_generation_task(&self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        let Some(worker) = &self.worker else { return false };
        if self.active_task_id != Some(id) || worker.cancel.load(Ordering::Relaxed) {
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

    /// Cancel only the selected logical request. Keep the active worker slot
    /// reserved until its receiver acknowledges termination.
    /// Export the active logical request first, followed by physical queue order.
    pub(super) fn generation_checkpoint_jobs(&self, directory: &std::path::Path) -> Vec<PersistedGeneration> {
        if self.directory.as_deref().is_some_and(|d| d != directory) {
            return Vec::new();
        }
        let encode = |path: &PathBuf, stream, single, policy, missing_only| PersistedGeneration::Thumbnail {
            path: path.clone(),
            stream,
            single,
            missing_only,
            policy,
        };
        let mut jobs = Vec::new();
        if let Some(worker) = &self.worker
            && !worker.cancel.load(Ordering::Relaxed)
        {
            let JobKind::Generate(path, stream, single, policy) = &worker.kind;
            jobs.push(encode(path, *stream, *single, *policy, worker.missing_only));
        }
        jobs.extend(self.manual.iter().map(|request @ (path, stream, single, policy)| {
            encode(path, *stream, *single, *policy, self.missing_only.contains(request))
        }));
        jobs
    }

    pub(super) fn generation_queue_ids(&self) -> impl Iterator<Item = (usize, TaskId)> + '_ {
        self.manual
            .iter()
            .enumerate()
            .filter_map(|(index, request)| self.queued_task_ids.get(request).copied().map(|id| (index, id)))
    }

    pub(super) fn prioritize_generation_task(&mut self, id: TaskId) -> bool {
        let Some(index) = self.manual.iter().position(|request| self.queued_task_ids.get(request) == Some(&id)) else {
            return false;
        };
        if index != 0 {
            let request = self.manual.remove(index).expect("located thumbnail job");
            self.manual.push_front(request);
        }
        true
    }

    pub(super) fn cancel_generation_task(&mut self, id: TaskId, registry: &mut TaskRegistry) -> bool {
        if self.active_task_id == Some(id) {
            if let Some(worker) = &self.worker {
                if !worker.cancel.swap(true, Ordering::Relaxed) {
                    worker.control.cancel();
                    registry.transition(id, TaskState::Cancelling, None);
                    self.refresh_activity();
                    return true;
                }
            }
            return false;
        }
        let Some(request) =
            self.queued_task_ids.iter().find_map(|(request, task)| (*task == id).then(|| request.clone()))
        else {
            return false;
        };
        let before = self.manual.len();
        self.manual.retain(|r| r != &request);
        if before == self.manual.len() {
            return false;
        }
        self.queued_task_ids.remove(&request);
        self.missing_only.retain(|r| r != &request);
        if request.2
            && let Some(stream) = request.1
        {
            self.auto_rows.remove(&(request.0.clone(), stream, request.3));
        }
        self.batch_total = self.batch_total.saturating_sub(before - self.manual.len());
        registry.transition(id, TaskState::Cancelled, None);
        self.refresh_activity();
        true
    }

    pub(super) fn cancel_all_generation_tasks(&mut self, directory: &std::path::Path, registry: &mut TaskRegistry) {
        // Register requests added since the last UI tick, then drain in bulk.
        self.sync_generation_tasks(directory, registry);
        registry.cancel_queued_batch(self.queued_task_ids.drain().map(|(_, id)| id));
        self.batch_total = self.batch_total.saturating_sub(self.manual.len());
        self.manual.clear();
        self.missing_only.clear();
        self.auto_rows.clear();
        self.queue_registry_dirty = false;
        if let Some(id) = self.active_task_id {
            self.cancel_generation_task(id, registry);
        }
        self.import_paths.clear();
        self.refresh_activity();
    }

    fn retire_removed_task_ids(&mut self) {
        let pending = &self.manual;
        let retired = &mut self.retired_task_ids;
        self.queued_task_ids.retain(|request, id| {
            if pending.contains(request) {
                return true;
            }
            retired.push(*id);
            false
        });
    }

    fn sync_generation_tasks(&mut self, directory: &std::path::Path, registry: &mut TaskRegistry) {
        for id in self.retired_task_ids.drain(..) {
            registry.transition(id, TaskState::Cancelled, None);
        }
        // Clear/cache-directory changes discard old UI results, but keep the
        // worker receiver until it acknowledges termination.
        self.retiring_workers.retain(|(id, worker)| {
            registry.transition(*id, TaskState::Cancelling, None);
            if matches!(worker.result.try_recv(), Err(TryRecvError::Empty)) {
                true
            } else {
                registry.transition(*id, TaskState::Cancelled, None);
                false
            }
        });
        // Avoid walking the full queue on every playback update.
        if std::mem::take(&mut self.queue_registry_dirty) {
            for request @ (path, stream, single, policy) in &self.manual {
                if self.queued_task_ids.contains_key(request) {
                    continue;
                }
                let (width, height) = policy.resolution.dimensions();
                let id = registry.insert(TaskInfo {
                    kind: if *single { TaskKind::PlaylistThumbnail } else { TaskKind::Filmstrip },
                    path: path.clone(),
                    stream: *stream,
                    cache_directory: directory.to_path_buf(),
                    // A missing-only job may be upgraded to forced generation
                    // while queued. Keep its description independent of that flag.
                    description: if *single {
                        format!("{width} x {height} px")
                    } else {
                        format!("{:?} frequency, {width} x {height} px", policy.frequency)
                    },
                });
                self.queued_task_ids.insert(request.clone(), id);
            }
        }
        if let (Some(id), Some(worker)) = (self.active_task_id, &self.worker) {
            if worker.cancel.load(Ordering::Relaxed) {
                registry.transition(id, TaskState::Cancelling, None);
            }
            if let Some(progress) = &worker.progress {
                registry.progress(id, progress.snapshot().1 as u8);
            }
            if !worker.cancel.load(Ordering::Relaxed) && worker.control.status() == ControlStatus::Paused {
                registry.transition(id, TaskState::Paused, None);
            }
        }
    }

    pub fn update(
        &mut self,
        settings: &Settings,
        visible: bool,
        panel_item: Option<u64>,
        timeline: &TimelineThumbnails,
        current: &PlaybackState,
        registry: &mut TaskRegistry,
    ) -> (bool, Vec<ImageId>) {
        let mode = Self::mode(settings);
        let directory = settings.thumbnail_cache_dir();
        let mut changed = false;
        if self.directory.as_ref() != Some(&directory) || self.mode != Some(mode) {
            let directory_changed = self.directory.as_ref().is_some_and(|d| d != &directory);
            self.directory = Some(directory.clone());
            self.mode = Some(mode);
            if directory_changed {
                self.clear();
            } else if !mode.scrubbing() {
                self.hover = None;
                self.pending.clear();
                self.cancel_hover();
            }
            changed = true;
        }
        self.sync_generation_tasks(&directory, registry);
        if !visible {
            self.hover = None;
            self.pending.clear();
            self.cancel_hover();
        }
        // The generation queue is independent of timeline visibility.
        // Display modes only control read-side previews.
        if !mode.inline() && self.playlist.is_some() {
            self.visible_rows.clear();
            self.prefetch_rows.clear();
            self.playlist = None;
            self.background_rows.clear();
            self.invalidated_pack_paths.clear();
            self.pack = Arc::default();
        }
        changed |= self.update_inline(visible && (mode.inline() || panel_item.is_some()));
        changed |= self.update_hover(settings, visible, panel_item, timeline);
        if let Some(worker) = &self.worker {
            let result = match worker.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return (changed, std::mem::take(&mut self.retired)),
                Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("playlist thumbnail worker disconnected")),
            };
            let kind = worker.kind.clone();
            let cancelled = worker.cancel.load(Ordering::Relaxed);
            self.worker = None;
            if let Some(id) = self.active_task_id.take() {
                let (state, error) = if cancelled {
                    (TaskState::Cancelled, None)
                } else {
                    match &result {
                        Ok(_) => (TaskState::Completed, None),
                        Err(err) => (TaskState::Failed, Some(format!("{err:#}"))),
                    }
                };
                registry.transition(id, state, error);
            }
            if cancelled {
                self.maintenance_pending = true;
                self.batch_total = self.batch_total.saturating_sub(1);
                self.refresh_activity();
                return (true, std::mem::take(&mut self.retired));
            }
            match kind {
                JobKind::Generate(path, _, _, _) => {
                    match result {
                        Ok(JobOutput::Media(key, images, duration, representative_only, target)) => {
                            self.invalidate(&path);
                            self.completed = Some((key.clone(), duration));
                            self.pack_refresh = Some((key.clone(), duration, true));
                            if representative_only {
                                if let Some(image) = images.into_iter().next() {
                                    self.remember(key, target, Some(Preview::from_bgra(image)));
                                }
                            } else if mode != PlaylistThumbnails::None
                                && self.hover.as_ref().is_none_or(|h| h.key == key)
                            {
                                self.retain_generated_images(key, target, images);
                            }
                        }
                        Ok(JobOutput::Representative(key, target, image, duration)) => {
                            self.pack_refresh = Some((key.clone(), duration, true));
                            self.invalidate(&path);
                            self.remember(key, target, Some(Preview::from_bgra(image)));
                        }
                        Ok(JobOutput::Existing(key, target, image, duration)) => {
                            self.pack_refresh = Some((key.clone(), duration, false));
                            // A cache may have been created by another instance since
                            // the last lookup. Discard only negative entries for it.
                            self.entries.retain(|(k, _, p)| k != &key || p.is_some());
                            if self.full.as_ref().is_some_and(|(k, images)| k == &key && images.is_empty()) {
                                self.drop_full();
                            }
                            self.remember(key, target, Some(Preview::from_bgra(image)));
                        }
                        Err(err) => {
                            log::debug!("playlist thumbnail generation: {err}");
                            self.message = Some(format!("Thumbnail generation failed: {err}"));
                        }
                        _ => {}
                    }
                    self.maintenance_pending = true;
                }
            }
            changed = true;
        }
        // Let playback finish opening the file before starting more I/O.
        if current.status == Status::Loading || registry.generation_pauses().is_paused(GenerationQueue::Thumbnails) {
            self.refresh_activity();
            return (changed, std::mem::take(&mut self.retired));
        }
        // Explicit and automatic generation requests share this queue. Hover has its own worker.
        let preferred = if let (Some(MediaSource::File(path)), Some(TrackId::Stream(stream))) =
            (&current.source, current.selected.video)
        {
            self.manual
                .iter()
                .position(|(p, s, _, _)| p == path && *s == Some(stream))
                .or_else(|| self.manual.iter().position(|(p, s, _, _)| p == path && s.is_none()))
        } else {
            None
        };
        let index = preferred.unwrap_or(0);
        let kind = if let Some((path, stream, _, _)) = self.manual.get(index) {
            // The timeline worker may already be preparing this media. Other
            // queued jobs can proceed while that independent worker finishes.
            let index = if timeline.busy_for(path, *stream) {
                self.manual.iter().position(|(p, s, _, _)| !timeline.busy_for(p, *s))
            } else {
                Some(index)
            };
            index
                .map(|i| self.compatible_generation_index(i))
                .and_then(|i| self.manual.remove(i))
                .map(|(path, stream, single, policy)| JobKind::Generate(path, stream, single, policy))
        } else {
            None
        };
        if let Some(kind) = kind {
            let work = kind.clone();
            let JobKind::Generate(path, stream, single, policy) = &kind;
            let task_id = self.queued_task_ids.remove(&(path.clone(), *stream, *single, *policy));
            let missing_only = self
                .missing_only
                .iter()
                .position(|(p, st, one, q)| p == path && st == stream && one == single && q == policy)
                .map(|i| self.missing_only.remove(i))
                .is_some();
            let auto = if *single && missing_only {
                stream.and_then(|stream| self.auto_rows.remove(&(path.clone(), stream, *policy)))
            } else {
                None
            };
            let pack_slot = self.pack.clone();
            let cfg = settings.engine_config();
            let policy = *policy;
            self.update_generation_decoded_budget();
            let decoded_budget = self.generation_decoded_budget.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            let stop = cancel.clone();
            let task_control = Arc::new(TaskControl::default());
            let worker_control = task_control.clone();
            let progress = Some(Arc::new(GenerationProgress::new(1)));
            let report = progress.clone();
            let (tx, result) = std::sync::mpsc::channel();
            let spawned = std::thread::Builder::new().name("playlist-thumbnails".into()).spawn(move || {
                super::background_priority::lower();
                let result = (|| -> JobResult {
                    anyhow::ensure!(!stop.load(Ordering::Relaxed), "thumbnail generation cancelled");
                    anyhow::ensure!(worker_control.checkpoint(), "thumbnail generation cancelled");
                    match work {
                        JobKind::Generate(path, selected_stream, single, _) => {
                            if let Some((id, row)) = auto {
                                let selection = row.key.selection(row.target);
                                let slot = pack_slot.lock();
                                if slot.as_ref().is_some_and(|(dir, old, _)| dir == &row.key.directory && *old == id) {
                                    if slot.as_ref().is_some_and(|(_, _, pack)| {
                                        pack.compatible_selection(row.item, &selection).is_some()
                                    }) {
                                        return Ok(JobOutput::Skipped);
                                    }
                                } else if let Ok(pack) = thumbnail_cache::Pack::open(&row.key.directory, id) {
                                    if pack.compatible_selection(row.item, &selection).is_some() {
                                        return Ok(JobOutput::Skipped);
                                    }
                                }
                            }
                            let probe = crate::engine::probe::probe(&MediaSource::File(path.clone()), &cfg)
                                .ok_or_else(|| anyhow::anyhow!("could not probe media"))?;
                            let Some(stream) = selected_stream.or(probe.video_stream) else {
                                if missing_only {
                                    return Ok(JobOutput::Skipped);
                                }
                                return Err(anyhow::anyhow!("no video stream"));
                            };
                            let key = Key::from_policy(path, stream, probe.duration, directory, policy)
                                .ok_or_else(|| anyhow::anyhow!("invalid thumbnail specification"))?;
                            let target = probe.duration * crate::engine::thumbnails::representative_fraction(&key.path);
                            if missing_only
                                && let Ok(image) =
                                    load_compatible_representative(&key.path, key.spec(), &key.directory, target, &stop)
                            {
                                // The UI key identifies the request, not the disk recipe.
                                return Ok(JobOutput::Existing(key, target, to_bgra(image), probe.duration));
                            }
                            anyhow::ensure!(!stop.load(Ordering::Relaxed), "thumbnail generation cancelled");
                            let progress = report.as_ref().expect("manual generation progress");
                            if single {
                                let spec = ThumbnailSpec { count: 1, ..key.spec() };
                                if missing_only
                                    && let Ok(mut images) =
                                        load_cached_cancellable(&key.path, spec, &key.directory, Some(target), &stop)
                                    && let Some(image) = images.pop()
                                {
                                    return Ok(JobOutput::Existing(key, target, to_bgra(image), probe.duration));
                                }
                                let mut images = load_or_generate(
                                    &key.path,
                                    &cfg,
                                    spec,
                                    &key.directory,
                                    !missing_only,
                                    GenerationControl {
                                        stop: &stop,
                                        generating: &AtomicBool::new(false),
                                        progress,
                                        checkpoint: &|| worker_control.checkpoint(),
                                    },
                                )?;
                                let image =
                                    images.pop().ok_or_else(|| anyhow::anyhow!("no representative thumbnail"))?;
                                return Ok(JobOutput::Representative(key, target, to_bgra(image), probe.duration));
                            }
                            progress.set_total(key.count);
                            let (images, representative_only) = generate_for_playlist(
                                &key.path,
                                &cfg,
                                key.spec(),
                                &key.directory,
                                GenerationControl {
                                    stop: &stop,
                                    generating: &AtomicBool::new(false),
                                    progress,
                                    checkpoint: &|| worker_control.checkpoint(),
                                },
                                target,
                                &|| decoded_budget.load(Ordering::Relaxed),
                            )?;
                            Ok(JobOutput::Media(
                                key,
                                images.into_iter().map(to_bgra).collect(),
                                probe.duration,
                                representative_only,
                                target,
                            ))
                        }
                    }
                })()
                .and_then(|output| {
                    anyhow::ensure!(worker_control.checkpoint(), "thumbnail generation cancelled");
                    Ok(output)
                });
                let _ = tx.send(result);
            });
            match spawned {
                Ok(_) => {
                    if let Some(id) = task_id {
                        registry.transition(id, TaskState::Running, None);
                    }
                    self.active_task_id = task_id;
                    self.worker = Some(Job { missing_only, control: task_control, kind, cancel, progress, result });
                    changed = true;
                }
                Err(err) => {
                    if let Some(id) = task_id {
                        registry.transition(id, TaskState::Failed, Some(err.to_string()));
                    }
                    self.message = Some(format!("Could not start thumbnail generation: {err}"));
                    changed = true;
                }
            }
        }
        self.refresh_activity();
        (changed, std::mem::take(&mut self.retired))
    }
    pub fn take_message(&mut self) -> Option<String> {
        self.message.take()
    }
    pub fn take_completed(&mut self) -> Option<(Key, f64)> {
        self.completed.take()
    }
    pub fn take_pack_refresh(&mut self) -> Option<(Key, f64, bool)> {
        self.pack_refresh.take()
    }
    pub fn clear(&mut self) {
        self.pack_refresh = None;
        if let (Some(id), Some(worker)) = (self.active_task_id.take(), self.worker.take()) {
            worker.cancel.store(true, Ordering::Relaxed);
            worker.control.cancel();
            self.retiring_workers.push((id, worker));
        }
        self.cancel_hover();
        self.inline_worker = None;
        self.manual.clear();
        self.retire_removed_task_ids();
        self.queue_registry_dirty = false;
        self.import_paths.clear();
        self.auto_rows.clear();
        self.missing_only.clear();
        self.batch_total = 0;
        self.pending.clear();
        self.visible_rows.clear();
        self.prefetch_rows.clear();
        self.playlist = None;
        self.background_rows.clear();
        self.selection_writes.clear();
        self.invalidated_pack_paths.clear();
        self.pack = Arc::default();
        self.hover = None;
        self.drop_full();
        let recent = std::mem::take(&mut self.recent);
        for (_, images) in recent {
            for p in images {
                self.retire_if_unused(p.image.id);
            }
        }
        let removed: Vec<_> = self.entries.drain(..).filter_map(|(_, _, p)| p.map(|p| p.image.id)).collect();
        for id in removed {
            self.retire_if_unused(id);
        }
        self.refresh_activity();
    }
    pub fn take_maintenance(&mut self) -> bool {
        std::mem::take(&mut self.maintenance_pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key(path: PathBuf, directory: PathBuf) -> Key {
        Key::from_policy(path, 0, 60.0, directory, ThumbnailPolicy::default()).unwrap()
    }

    #[test]
    fn concurrent_thumbnail_write_retries_busy_pack() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-selection-retry-{}", uuid::Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            let playlist = PlaylistId::new();
            let writer = thumbnail_cache::Pack::open(&root, playlist)?;
            assert_eq!(
                thumbnail_cache::Pack::open(&root, playlist).err().unwrap().kind(),
                std::io::ErrorKind::WouldBlock
            );
            let stop = AtomicBool::new(true);
            assert_eq!(
                open_pack_for_write(&root, playlist, Some(&stop)).err().unwrap().kind(),
                std::io::ErrorKind::Interrupted
            );
            let release = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(150));
                drop(writer);
            });
            let opened = open_pack_for_write(&root, playlist, None);
            release.join().expect("release cache writer");
            let mut pack = opened?;
            let row = RepresentativeRow {
                key: test_key(root.join("offline.mp4"), root.clone()),
                target: 35.,
                item: PlaylistItemId::new(),
            };
            let sample =
                Thumbnail { time: 35., image: image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 255, 255])) };
            persist_selection(&mut pack, &row, Some(&sample))?;
            let selection = thumbnail_cache::Selection {
                path: row.key.path.clone(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 35.,
            };
            assert!(pack.read(row.item, &selection)?.is_some());
            pack.invalidate_path(&row.key.path)?;
            assert!(pack.read(row.item, &selection)?.is_none());
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(root);
        result
    }

    #[test]
    fn explicit_selection_persists_preview_without_media_cache() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-selection-{}", uuid::Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            let playlist = PlaylistId::new();
            let row = RepresentativeRow {
                key: test_key(root.join("offline.mp4"), root.clone()),
                target: 35.,
                item: PlaylistItemId::new(),
            };
            let mut pack = thumbnail_cache::Pack::open(&root, playlist)?;
            let sample =
                Thumbnail { time: 35., image: image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 255, 255])) };
            persist_selection(&mut pack, &row, Some(&sample))?;
            drop(pack);
            let mut pack = thumbnail_cache::Pack::open(&root, playlist)?;
            let selection = thumbnail_cache::Selection {
                path: row.key.path.clone(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 35.,
            };
            let (time, jpeg) = pack.read(row.item, &selection)?.expect("selected frame");
            assert_eq!(time, 35.);
            let previews = parking_lot::Mutex::new(Some((root.clone(), playlist, pack)));
            assert_eq!(row.cached_jpeg(Some(playlist), &previews).as_deref(), Some(jpeg.as_slice()));
            drop(previews);
            let previews = parking_lot::Mutex::new(None);
            assert_eq!(row.cached_jpeg(Some(playlist), &previews).as_deref(), Some(jpeg.as_slice()));
            let decoded = decode_representative(jpeg, row.key.spec(), time)?;
            assert!(decoded.image.get_pixel(0, 0).0[0] > 240);
            assert!(decoded.image.get_pixel(0, 0).0[2] < 15);
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(root);
        result
    }

    #[test]
    fn explicit_selection_queue_coalesces_and_survives_playlist_switch() {
        let mut previews = PlaylistPreviews::default();
        let playlist = PlaylistId::new();
        let mut row = RepresentativeRow {
            key: test_key("movie.mp4".into(), "cache".into()),
            target: 5.,
            item: PlaylistItemId::new(),
        };
        previews.retain_visible(Some(playlist), vec![row.clone()], Vec::new());
        previews.set_pack_rows(vec![row.clone()]);
        previews.queue_selection_write(playlist, vec![row.clone()], None);
        row.target = 35.;
        previews.queue_selection_write(playlist, vec![row.clone()], None);
        assert_eq!(previews.selection_writes.len(), 1);
        assert_eq!(previews.visible_rows[0].target, 35.);
        assert_eq!(previews.background_rows[0].target, 35.);
        previews.retain_visible(Some(PlaylistId::new()), Vec::new(), Vec::new());
        assert_eq!(previews.selection_writes[0].0, playlist);
        assert_eq!(previews.selection_writes[0].1.target, 35.);
    }

    #[test]
    fn import_pack_write_preserves_explicit_selection() {
        let mut previews = PlaylistPreviews::default();
        let playlist = PlaylistId::new();
        let mut row = RepresentativeRow {
            key: test_key("movie.mp4".into(), "cache".into()),
            target: 5.,
            item: PlaylistItemId::new(),
        };
        assert!(previews.import_pack_writer_idle());
        previews.queue_import_pack_write(playlist, row.clone());
        assert!(!previews.import_pack_writer_idle());
        row.target = 35.;
        previews.queue_selection_write(playlist, vec![row.clone()], None);
        row.target = 5.;
        previews.queue_import_pack_write(playlist, row);
        assert_eq!(previews.selection_writes.len(), 1);
        assert_eq!(previews.selection_writes[0].1.target, 35.);
        let pending = previews.selection_writes[0].1.clone();
        assert!(!previews.start_import_pack_write(playlist, pending));
        assert_eq!(previews.selection_writes.len(), 1);
        assert_eq!(previews.selection_writes[0].1.target, 35.);
    }

    #[test]
    fn viewport_change_prunes_old_requests_and_switch_cancels_worker() {
        let mut previews = PlaylistPreviews::default();
        let playlist = PlaylistId::new();
        let row = |path: &str| RepresentativeRow {
            key: test_key(path.into(), "cache".into()),
            target: 5.,
            item: PlaylistItemId::new(),
        };
        let a = row("a.mp4");
        let b = row("b.mp4");
        previews.retain_visible(Some(playlist), vec![a.clone(), b.clone()], Vec::new());
        assert!(previews.inline(&a.key, a.target).is_none());
        assert!(previews.inline(&b.key, b.target).is_none());
        previews.retain_visible(Some(playlist), vec![b.clone()], vec![a.clone()]);
        assert_eq!(previews.pending.len(), 1);
        assert!(previews.pending[0].0 == b.key);
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, result) = std::sync::mpsc::channel();
        previews.inline_worker =
            Some(InlineJob { requests: vec![(b.key.clone(), b.target)], cancel: cancel.clone(), result });
        previews.retain_visible(Some(PlaylistId::new()), vec![a], Vec::new());
        assert!(cancel.load(Ordering::Relaxed));
        assert!(previews.pending.is_empty());
        assert!(previews.inline_worker.is_some());
    }

    #[test]
    fn playlist_profile_identity_distinguishes_resolution_and_frequency() {
        use crate::engine::thumbnails::{ThumbnailFrequency, ThumbnailResolution};
        let key = test_key("movie.mp4".into(), "cache".into());
        let frequencies = [
            ThumbnailFrequency::Low,
            ThumbnailFrequency::Standard,
            ThumbnailFrequency::High,
            ThumbnailFrequency::VeryHigh,
            ThumbnailFrequency::Ultra,
        ];
        let resolutions = [
            ThumbnailResolution::Low,
            ThumbnailResolution::Standard,
            ThumbnailResolution::High,
            ThumbnailResolution::VeryHigh,
            ThumbnailResolution::Ultra,
        ];
        let mut keys = Vec::new();
        for frequency in frequencies {
            for resolution in resolutions {
                let policy = ThumbnailPolicy { frequency, resolution, ..ThumbnailPolicy::default() };
                let other = Key::from_policy(key.path.clone(), 0, 60.0, key.directory.clone(), policy).unwrap();
                assert_eq!(other.spec(), policy.spec(0, 60.0).unwrap());
                assert_eq!(other == key, policy == ThumbnailPolicy::default());
                assert_eq!(other.selection_key(), key.selection_key());
                assert!(!keys.contains(&other));
                keys.push(other);
            }
        }
        assert_eq!(keys.len(), 25);
        assert!(Key::from_policy(key.path, 0, f64::NAN, key.directory, ThumbnailPolicy::default()).is_none());
    }

    #[test]
    fn thumbnail_selection_is_independent_per_occurrence() {
        let mut settings = Settings::default();
        let key = test_key("movie.mp4".into(), settings.thumbnail_cache_dir());
        settings.playlist_thumbnail_times.insert(key.selection_key(), 12.0);
        let first = ThumbnailSelection::frame(0, 35.0);
        let second = ThumbnailSelection::frame(0, 55.0);
        let duration = 100.0;
        assert_eq!(key.representative_time(&settings, duration, first), 35.0);
        assert_eq!(key.representative_time(&settings, duration, second), 55.0);
        assert_eq!(key.representative_time(&settings, duration, None), 12.0);
        assert_eq!(
            key.representative_time(&settings, duration, Some(ThumbnailSelection::Automatic)),
            duration * crate::engine::thumbnails::representative_fraction(&key.path)
        );
        assert!(!key.has_selection(&settings, duration, Some(ThumbnailSelection::Automatic)));
        assert_eq!(key.representative_time(&settings, duration, second), 55.0);
    }

    #[test]
    fn playlist_thumbnail_mode_is_independent_of_timeline() {
        let mut settings = Settings::default();
        settings.timeline_thumbnails = false;
        settings.playlist_thumbnails = PlaylistThumbnails::StaticInline;
        assert_eq!(PlaylistPreviews::mode(&settings), PlaylistThumbnails::StaticInline);
        assert!(settings.playlist_thumbnail_auto_video);
        assert!(!settings.filmstrip_auto_video);
        assert!(!settings.filmstrip_auto_playback);
    }

    #[test]
    fn playlist_representative_pair_survives_inline_mode_switch() {
        let mut settings = Settings::default();
        settings.playlist_thumbnails = PlaylistThumbnails::Inline;
        settings.timeline_thumbnails = true;
        let key = test_key("movie.mp4".into(), settings.thumbnail_cache_dir());
        let make = |time| Preview::from_bgra(Thumbnail { time, image: image::RgbaImage::new(2, 2) });
        let default = make(5.0);
        let chosen = make(35.0);
        let mut previews = PlaylistPreviews {
            directory: Some(key.directory.clone()),
            mode: Some(PlaylistThumbnails::Inline),
            ..Default::default()
        };
        previews.full = Some((key.clone(), vec![default.clone(), chosen.clone()]));
        assert!(Arc::ptr_eq(&previews.inline_pair(&key, 35., 5.).unwrap().image, &chosen.image));
        previews.drop_full();
        settings.playlist_thumbnails = PlaylistThumbnails::InlineSide;
        let (_, retired) = previews.update(
            &settings,
            true,
            None,
            &TimelineThumbnails::default(),
            &PlaybackState::default(),
            &mut TaskRegistry::default(),
        );
        assert!(retired.is_empty());
        assert!(Arc::ptr_eq(&previews.inline_pair(&key, 5., 5.).unwrap().image, &default.image));
        assert!(Arc::ptr_eq(&previews.inline_pair(&key, 35., 5.).unwrap().image, &chosen.image));
        assert!(previews.pending.is_empty());
    }

    #[test]
    fn panel_representative_lookup_prefers_selected_and_falls_back_to_default() {
        let mut previews = PlaylistPreviews::default();
        let key = test_key("movie.mp4".into(), "cache".into());
        let make = |time| Preview::from_bgra(Thumbnail { time, image: image::RgbaImage::new(2, 2) });
        assert!(previews.cached_representative(&key, 35., 5.).is_none());
        previews.remember_selection(key.clone(), 5., make(5.));
        assert_eq!(previews.cached_representative(&key, 35., 5.).unwrap().time, 5.);
        previews.remember_selection(key.clone(), 35., make(35.));
        assert_eq!(previews.cached_representative(&key, 35., 5.).unwrap().time, 35.);
        assert!(previews.pending.is_empty());
    }

    #[test]
    fn hover_expansion_preserves_overlapping_texture_ids() {
        let mut previews = PlaylistPreviews::default();
        let key = test_key("movie.mp4".into(), "cache".into());
        let make = |time| Preview::from_bgra(Thumbnail { time, image: image::RgbaImage::new(2, 2) });
        previews.publish_hover_images(key.clone(), 0., 10., vec![make(2.), make(5.)]);
        let first = previews.scrub(&key, 2.).unwrap().image.id;
        let shared = previews.scrub(&key, 5.).unwrap().clone();
        previews.publish_hover_images(key.clone(), 3., 15., vec![shared.clone(), make(12.)]);
        assert!(Arc::ptr_eq(&previews.scrub(&key, 5.).unwrap().image, &shared.image));
        assert_eq!(previews.retired, vec![first]);
        previews.publish_hover_images(key.clone(), 3., 15., vec![make(5.), make(12.)]);
        assert!(!Arc::ptr_eq(&previews.scrub(&key, 5.).unwrap().image, &shared.image));
        assert!(previews.retired.contains(&shared.image.id));
    }

    #[test]
    fn retained_scrub_sets_follow_byte_budget_and_recency() {
        let mut previews = PlaylistPreviews::default();
        previews.retained_budget = Some(48);
        let make_key = |path: &str| test_key(path.into(), "cache".into());
        let make = || Preview::from_bgra(Thumbnail { time: 5.0, image: image::RgbaImage::new(2, 2) });
        let a = make_key("a.mp4");
        let b = make_key("b.mp4");
        let c = make_key("c.mp4");
        let d = make_key("d.mp4");
        let original = make();
        previews.replace_full(a.clone(), vec![original.clone()]);
        previews.replace_full(b.clone(), vec![make()]);
        previews.replace_full(c.clone(), vec![make()]);
        previews.promote_recent(&a);
        previews.replace_full(d.clone(), vec![make()]);
        assert!(previews.scrub(&b, 5.0).is_none());
        assert!(Arc::ptr_eq(&previews.scrub(&a, 5.0).unwrap().image, &original.image));
        previews.retained_budget = Some(16);
        previews.trim_full_sets();
        assert!(previews.recent.is_empty());
        assert!(previews.scrub(&d, 5.0).is_some());
        previews.retained_budget = Some(0);
        previews.trim_full_sets();
        assert!(previews.full.is_none());
    }

    #[test]
    fn active_hover_window_evicts_older_full_sets() {
        let mut previews = PlaylistPreviews { retained_budget: Some(48), ..Default::default() };
        let make_key = |path: &str| test_key(path.into(), "cache".into());
        let make = |time| Preview::from_bgra(Thumbnail { time, image: image::RgbaImage::new(2, 2) });
        let a = make_key("a.mp4");
        let b = make_key("b.mp4");
        let c = make_key("c.mp4");
        let active = make_key("active.mp4");
        let oldest = make(5.0);
        previews.replace_full(a.clone(), vec![oldest.clone()]);
        previews.replace_full(b.clone(), vec![make(5.0)]);
        previews.replace_full(c.clone(), vec![make(5.0)]);
        assert_eq!(previews.generation_decoded_budget.load(Ordering::Relaxed), 0);
        previews.publish_hover_images(active.clone(), 0.0, 10.0, vec![make(4.0)]);
        assert!(previews.scrub(&a, 5.0).is_none());
        assert!(previews.retired.contains(&oldest.image.id));
        assert!(previews.scrub(&b, 5.0).is_some());
        assert!(previews.scrub(&c, 5.0).is_some());
        assert!(previews.scrub(&active, 4.0).is_some());
        assert_eq!(previews.generation_decoded_budget.load(Ordering::Relaxed), 0);

        previews.retained_budget = Some(64);
        previews.trim_full_sets();
        assert_eq!(previews.generation_decoded_budget.load(Ordering::Relaxed), 16);

        previews.retained_budget = Some(8);
        previews.trim_full_sets();
        assert!(previews.full.is_none() && previews.recent.is_empty());
        assert!(previews.scrub(&active, 4.0).is_some());
    }

    #[test]
    fn hover_prefetch_reserves_pixels_and_releases_budget_on_cancel() {
        let mut previews = PlaylistPreviews { retained_budget: Some(64), ..Default::default() };
        let key = |path: &str| test_key(path.into(), "cache".into());
        let make = || Preview::from_bgra(Thumbnail { time: 5.0, image: image::RgbaImage::new(2, 2) });
        let old = key("old.mp4");
        let recent = key("recent.mp4");
        let hovered = key("hovered.mp4");
        previews.replace_full(old.clone(), vec![make()]);
        previews.replace_full(recent.clone(), vec![make()]);
        previews.publish_hover_images(hovered.clone(), 0.0, 10.0, vec![make()]);
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, result) = std::sync::mpsc::channel();
        previews.hover_worker =
            Some(HoverJob { key: hovered.clone(), cancel: cancel.clone(), reserved_pixel_bytes: 48, result });
        previews.trim_full_sets();
        assert!(previews.scrub(&old, 5.0).is_none());
        assert!(previews.scrub(&recent, 5.0).is_some());
        assert!(previews.scrub(&hovered, 5.0).is_some());
        assert_eq!(previews.generation_decoded_budget.load(Ordering::Relaxed), 0);
        let memory = previews.decoded_preview_memory();
        assert_eq!(memory.decoded_bytes, 32);
        assert_eq!(memory.additional_prefetch_bytes, 32);

        previews.cancel_hover();
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(previews.generation_decoded_budget.load(Ordering::Relaxed), 48);
        let memory = previews.decoded_preview_memory();
        assert_eq!(memory.decoded_bytes, 16);
        assert_eq!(memory.additional_prefetch_bytes, 0);
    }

    #[test]
    fn oversized_generation_keeps_representative_and_existing_full_set() {
        let mut previews = PlaylistPreviews { retained_budget: Some(64), ..Default::default() };
        let existing = test_key("existing.mp4".into(), "cache".into());
        let active = test_key("hovered.mp4".into(), "cache".into());
        let generated = test_key("generated.mp4".into(), "cache".into());
        let make = |time| Thumbnail { time, image: image::RgbaImage::new(2, 2) };
        previews.replace_full(existing.clone(), vec![Preview::from_bgra(make(5.0))]);
        previews.publish_hover_images(active.clone(), 0.0, 10.0, vec![Preview::from_bgra(make(5.0))]);
        previews.retained_budget = Some(40);
        previews.retain_generated_images(generated.clone(), 4.0, vec![make(1.0), make(5.0)]);
        assert!(previews.full_scrub(&existing, 5.0).is_some());
        assert!(previews.scrub(&active, 5.0).is_some());
        assert!(previews.full_scrub(&generated, 4.0).is_none());
        assert_eq!(previews.cached_representative(&generated, 4.0, 4.0).unwrap().time, 5.0);
    }

    #[test]
    fn recent_scrub_sets_are_reused_and_invalidated() {
        let mut previews = PlaylistPreviews::default();
        let make_key = |path: &str| test_key(path.into(), "cache".into());
        let make = |time| Preview::from_bgra(Thumbnail { time, image: image::RgbaImage::new(2, 2) });
        let a = make_key("a.mp4");
        let b = make_key("b.mp4");
        let original = make(5.0);
        previews.replace_full(a.clone(), vec![original.clone()]);
        previews.replace_full(b, vec![make(10.0)]);
        assert!(Arc::ptr_eq(&previews.scrub(&a, 5.0).unwrap().image, &original.image));
        previews.invalidate(&a.path);
        assert!(previews.scrub(&a, 5.0).is_none());
    }

    #[test]
    fn external_read_cache_refresh_preserves_generation_queue() {
        let mut previews = PlaylistPreviews::default();
        let key = test_key("movie.mp4".into(), "cache".into());
        let image = Preview::from_bgra(Thumbnail { time: 5.0, image: image::RgbaImage::new(2, 2) });
        previews.remember_selection(key.clone(), 5.0, image.clone());
        previews.replace_full(key.clone(), vec![image]);
        previews.regenerate(key.path.clone(), Some(key.stream), ThumbnailPolicy::default());
        let queued = previews.manual.clone();
        previews.invalidate_read_cache();
        assert_eq!(previews.manual, queued);
        assert!(previews.cached_representative(&key, 5.0, 5.0).is_none());
        assert!(previews.scrub(&key, 5.0).is_none());
    }

    #[test]
    fn profile_changed_preserves_generation_queue_and_restarts_pack_reads() {
        let mut previews = PlaylistPreviews::default();
        let playlist = PlaylistId::new();
        previews.playlist = Some(playlist);
        let key = test_key("movie.mp4".into(), "cache".into());
        previews.generate_missing(key.path.clone(), Some(key.stream), ThumbnailPolicy::default());
        let queued = previews.manual.clone();
        let missing = previews.missing_only.clone();
        previews.profile_changed();
        assert_eq!(previews.manual, queued);
        assert_eq!(previews.missing_only, missing);
        assert!(previews.needs_pack_rows(Some(playlist)));
    }

    #[test]
    fn missing_thumbnail_requests_preserve_forced_regeneration() {
        let mut previews = PlaylistPreviews::default();
        let path = PathBuf::from("movie.mp4");
        let request = (path.clone(), Some(0), false, ThumbnailPolicy::default());
        previews.generate_missing(path.clone(), Some(0), ThumbnailPolicy::default());
        previews.generate_missing(path.clone(), Some(0), ThumbnailPolicy::default());
        assert_eq!(previews.manual.len(), 1);
        assert_eq!(previews.missing_only, vec![request.clone()]);
        previews.regenerate(path.clone(), Some(0), ThumbnailPolicy::default());
        previews.generate_missing(path, Some(0), ThumbnailPolicy::default());
        assert_eq!(previews.manual.len(), 1);
        assert!(previews.missing_only.is_empty());
        assert_eq!(previews.manual.pop_front(), Some(request));
    }

    #[test]
    fn compatible_generation_prioritizes_richer_pending_filmstrip() {
        use crate::engine::thumbnails::{ThumbnailFrequency, ThumbnailResolution};
        let mut previews = PlaylistPreviews::default();
        let path = PathBuf::from("movie.mp4");
        let standard = ThumbnailPolicy::default();
        let ultra = ThumbnailPolicy {
            frequency: ThumbnailFrequency::Ultra,
            resolution: ThumbnailResolution::Ultra,
            ..ThumbnailPolicy::default()
        };
        previews.generate_missing(path.clone(), Some(0), standard);
        previews.generate_missing(path.clone(), Some(0), ultra);
        assert_eq!(previews.compatible_generation_index(0), 1);
        assert_eq!(previews.manual.len(), 2);
        assert_eq!(previews.missing_only.len(), 2);
        previews.regenerate(path.clone(), Some(0), ultra);
        assert_eq!(previews.compatible_generation_index(0), 0);

        let mut previews = PlaylistPreviews::default();
        previews.generate_missing(path.clone(), Some(0), standard);
        previews.generate_missing(path.clone(), Some(1), ultra);
        assert_eq!(previews.compatible_generation_index(0), 0);
        previews.generate_missing(
            path.clone(),
            Some(0),
            ThumbnailPolicy {
                frequency: ThumbnailFrequency::Ultra,
                resolution: ThumbnailResolution::Low,
                ..ThumbnailPolicy::default()
            },
        );
        assert_eq!(previews.compatible_generation_index(0), 0);
        previews.generate_missing(path, Some(0), ultra);
        assert_eq!(previews.compatible_generation_index(0), 3);
    }

    #[test]
    fn queued_generation_preserves_distinct_playlist_policies() {
        use crate::engine::thumbnails::ThumbnailResolution;
        let mut previews = PlaylistPreviews::default();
        let path = PathBuf::from("movie.mp4");
        let standard = ThumbnailPolicy::default();
        let ultra = ThumbnailPolicy { resolution: ThumbnailResolution::Ultra, ..standard };
        previews.generate_representative(path.clone(), Some(0), standard);
        previews.generate_missing(path.clone(), Some(0), ultra);
        previews.generate_missing(path.clone(), Some(0), ultra);
        previews.profile_changed();
        assert_eq!(
            previews.manual,
            VecDeque::from([(path.clone(), Some(0), true, standard), (path.clone(), Some(0), false, ultra),])
        );
        previews.regenerate(path.clone(), Some(0), ultra);
        assert_eq!(previews.missing_only, vec![(path, Some(0), true, standard)]);
    }

    #[test]
    fn filmstrip_request_supersedes_pending_single_thumbnail() {
        let mut previews = PlaylistPreviews::default();
        let path = PathBuf::from("movie.mp4");
        previews.generate_representative(path.clone(), Some(0), ThumbnailPolicy::default());
        previews.generate_missing(path.clone(), Some(0), ThumbnailPolicy::default());
        previews.generate_representative(path.clone(), Some(0), ThumbnailPolicy::default());
        assert_eq!(previews.manual, VecDeque::from([(path, Some(0), false, ThumbnailPolicy::default())]));
    }

    #[test]
    fn background_tasks_thumbnail_queue_tracks_supersession_and_removal() {
        let mut previews = PlaylistPreviews::default();
        let mut registry = TaskRegistry::default();
        let path = PathBuf::from("video.mp4");
        let directory = PathBuf::from("cache");
        let policy = ThumbnailPolicy::default();
        previews.generate_representative(path.clone(), Some(0), policy);
        previews.sync_generation_tasks(&directory, &mut registry);
        previews.generate_missing(path.clone(), Some(0), policy);
        previews.sync_generation_tasks(&directory, &mut registry);
        let states: Vec<_> = registry.snapshots().map(|t| (t.info.kind, t.state)).collect();
        assert_eq!(
            states,
            vec![(TaskKind::PlaylistThumbnail, TaskState::Cancelled), (TaskKind::Filmstrip, TaskState::Queued)]
        );
        previews.retain_generation(|_| false);
        previews.sync_generation_tasks(&directory, &mut registry);
        assert!(registry.snapshots().all(|t| t.state == TaskState::Cancelled));
    }

    #[test]
    fn background_tasks_checkpoint_thumbnail_queue() {
        let mut previews = PlaylistPreviews::default();
        let directory = PathBuf::from("cache");
        let policy = ThumbnailPolicy::default();
        previews.generate_missing("a.mp4".into(), Some(0), policy);
        previews.regenerate("b.mp4".into(), Some(1), policy);
        previews.generate_representative("c.mp4".into(), Some(2), policy);
        let (path, stream, single, policy) = previews.manual.pop_front().unwrap();
        let (_tx, result) = std::sync::mpsc::channel();
        previews.worker = Some(Job {
            missing_only: true,
            control: Arc::new(TaskControl::default()),
            kind: JobKind::Generate(path, stream, single, policy),
            cancel: Arc::new(AtomicBool::new(false)),
            progress: None,
            result,
        });
        let jobs = previews.generation_checkpoint_jobs(&directory);
        assert_eq!(
            jobs,
            vec![
                PersistedGeneration::Thumbnail {
                    path: "a.mp4".into(),
                    stream: Some(0),
                    single: false,
                    missing_only: true,
                    policy
                },
                PersistedGeneration::Thumbnail {
                    path: "b.mp4".into(),
                    stream: Some(1),
                    single: false,
                    missing_only: false,
                    policy
                },
                PersistedGeneration::Thumbnail {
                    path: "c.mp4".into(),
                    stream: Some(2),
                    single: true,
                    missing_only: true,
                    policy
                },
            ]
        );
        previews.worker.as_ref().unwrap().cancel.store(true, Ordering::Relaxed);
        assert_eq!(previews.generation_checkpoint_jobs(&directory), jobs[1..]);
        previews.directory = Some("old-cache".into());
        assert!(previews.generation_checkpoint_jobs(&directory).is_empty());
    }

    #[test]
    fn background_tasks_thumbnail_cancel_selected() {
        let mut previews = PlaylistPreviews::default();
        let mut registry = TaskRegistry::default();
        let directory = PathBuf::from("cache");
        let policy = ThumbnailPolicy::default();
        previews.generate_missing("a.mp4".into(), Some(0), policy);
        previews.generate_missing("b.mp4".into(), Some(0), policy);
        previews.sync_generation_tasks(&directory, &mut registry);
        let id = registry.snapshots().next().unwrap().id;
        assert!(previews.cancel_generation_task(id, &mut registry));
        assert!(!previews.cancel_generation_task(id, &mut registry));
        assert_eq!(previews.manual.len(), 1);
        assert_eq!(previews.manual[0].0, PathBuf::from("b.mp4"));
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Cancelled);
        previews.generate_missing("a.mp4".into(), Some(0), policy);
        previews.sync_generation_tasks(&directory, &mut registry);
        assert_eq!(registry.snapshots().count(), 3);
    }

    #[test]
    fn background_tasks_thumbnail_clear_waits_for_worker_acknowledgement() {
        let mut previews = PlaylistPreviews::default();
        let mut registry = TaskRegistry::default();
        let path = PathBuf::from("video.mp4");
        let directory = PathBuf::from("cache");
        let policy = ThumbnailPolicy::default();
        previews.generate_missing(path.clone(), Some(0), policy);
        previews.sync_generation_tasks(&directory, &mut registry);
        let request = previews.manual.pop_front().unwrap();
        let id = previews.queued_task_ids.remove(&request).unwrap();
        registry.transition(id, TaskState::Running, None);
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, result) = std::sync::mpsc::channel();
        previews.active_task_id = Some(id);
        previews.worker = Some(Job {
            missing_only: true,
            control: Arc::new(TaskControl::default()),
            kind: JobKind::Generate(path, Some(0), false, policy),
            cancel: cancel.clone(),
            progress: None,
            result,
        });
        assert!(previews.pause_generation_task(id, &mut registry));
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Pausing);
        assert!(previews.resume_generation_task(id, &mut registry));
        assert!(previews.pause_generation_task(id, &mut registry));
        previews.clear();
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(previews.retiring_workers[0].1.control.status(), ControlStatus::Cancelled);
        previews.sync_generation_tasks(&directory, &mut registry);
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Cancelling);
        assert!(tx.send(Ok(JobOutput::Skipped)).is_ok());
        previews.sync_generation_tasks(&directory, &mut registry);
        assert_eq!(registry.snapshots().next().unwrap().state, TaskState::Cancelled);
        assert!(previews.retiring_workers.is_empty());
    }

    #[test]
    fn import_filmstrip_queue_is_independent_of_display() {
        let mut previews = PlaylistPreviews::default();
        let mut settings = Settings::default();
        settings.timeline_thumbnails = false;
        let path = PathBuf::from("import.mp4");
        previews.generate_missing(path.clone(), Some(0), ThumbnailPolicy::default());
        previews.protect_import_generation(&path);
        let current = PlaybackState { status: Status::Loading, ..Default::default() };
        previews.update(&settings, false, None, &TimelineThumbnails::default(), &current, &mut TaskRegistry::default());
        assert_eq!(previews.manual.len(), 1);
        assert_eq!(previews.missing_only.len(), 1);
        assert_eq!(previews.manual[0].0, path);
    }

    #[test]
    fn import_generation_survives_collection_filter() {
        let mut previews = PlaylistPreviews::default();
        let import = PathBuf::from("import.mp4");
        previews.generate_missing(import.clone(), Some(0), ThumbnailPolicy::default());
        previews.protect_import_generation(&import);
        previews.generate_missing(PathBuf::from("manual.mp4"), Some(0), ThumbnailPolicy::default());
        assert!(previews.retain_generation(|_| false));
        assert_eq!(previews.manual.len(), 1);
        let (path, stream, single, policy) = previews.manual.pop_front().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, result) = std::sync::mpsc::channel();
        previews.worker = Some(Job {
            missing_only: true,
            control: Arc::new(TaskControl::default()),
            kind: JobKind::Generate(path, stream, single, policy),
            cancel: cancel.clone(),
            progress: None,
            result,
        });
        assert!(!previews.retain_generation(|_| false));
        assert!(!cancel.load(Ordering::Relaxed));
        previews.clear();
        assert!(previews.import_paths.is_empty());
    }

    #[test]
    fn removing_media_prunes_queue_and_cancels_active_generation() {
        let mut previews = PlaylistPreviews::default();
        let a = PathBuf::from("a.mp4");
        let b = PathBuf::from("b.mp4");
        let c = PathBuf::from("c.mp4");
        previews.generate_missing(a.clone(), Some(0), ThumbnailPolicy::default());
        let (path, stream, single, policy) = previews.manual.pop_front().unwrap();
        previews.missing_only.clear();
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, result) = std::sync::mpsc::channel();
        previews.worker = Some(Job {
            missing_only: true,
            control: Arc::new(TaskControl::default()),
            kind: JobKind::Generate(path, stream, single, policy),
            cancel: cancel.clone(),
            progress: Some(Arc::new(GenerationProgress::new(20))),
            result,
        });
        previews.generate_missing(b.clone(), Some(0), ThumbnailPolicy::default());
        previews.generate_missing(c.clone(), Some(0), ThumbnailPolicy::default());
        assert!(previews.retain_generation(|p| p == c.as_path()));
        assert!(cancel.load(Ordering::Relaxed));
        assert!(previews.worker.is_some()); // Wait for acknowledgement before starting another job.
        assert_eq!(previews.manual, VecDeque::from([(c.clone(), Some(0), false, ThumbnailPolicy::default())]));
        assert_eq!(previews.missing_only, vec![(c, Some(0), false, ThumbnailPolicy::default())]);
        assert!(previews.progress().is_none());
        previews.generate_missing(a, Some(0), ThumbnailPolicy::default()); // Re-adding a cancelled file is allowed.
        assert_eq!(previews.manual.len(), 2);
    }

    #[test]
    fn queued_thumbnail_requests_do_not_cancel_current_generation() {
        let mut previews = PlaylistPreviews::default();
        let a = PathBuf::from("first.mp4");
        let b = PathBuf::from("second.mp4");
        let c = PathBuf::from("third.mp4");
        previews.regenerate(a.clone(), Some(0), ThumbnailPolicy::default());
        let (path, stream, single, policy) = previews.manual.pop_front().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, result) = std::sync::mpsc::channel();
        previews.worker = Some(Job {
            missing_only: true,
            control: Arc::new(TaskControl::default()),
            kind: JobKind::Generate(path, stream, single, policy),
            cancel: cancel.clone(),
            progress: Some(Arc::new(GenerationProgress::new(20))),
            result,
        });
        previews.regenerate(b.clone(), Some(0), ThumbnailPolicy::default());
        previews.regenerate(c.clone(), Some(0), ThumbnailPolicy::default());
        previews.regenerate(a, Some(0), ThumbnailPolicy::default());
        previews.regenerate(b.clone(), Some(0), ThumbnailPolicy::default());
        assert!(!cancel.load(Ordering::Relaxed));
        assert_eq!(previews.batch_total, 3);
        assert_eq!(previews.manual.pop_front(), Some((b, Some(0), false, ThumbnailPolicy::default())));
        assert_eq!(previews.manual.pop_front(), Some((c, Some(0), false, ThumbnailPolicy::default())));
    }
}
