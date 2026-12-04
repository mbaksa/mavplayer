//! Rebuildable, self-contained playlist JPEG pack. Only metadata is scanned
//! on open; JPEG payloads are read on demand. A partial trailing record is
//! discarded on reopening, leaving previously committed records intact.
use super::{PlaylistId, PlaylistItemId};
use crate::engine::thumbnails::FrameSampling;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::SystemTime,
};

const MAGIC: &[u8; 8] = b"MAVPLJ02";
const MAX_META: usize = 64 * 1024;
const MAX_JPEG: usize = 2 * 1024 * 1024;
const MAX_RECORDS: usize = 1_000_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Selection {
    pub path: PathBuf,
    pub stream: usize,
    pub count: u32,
    #[serde(default = "legacy_width")]
    pub width: u32,
    #[serde(default = "legacy_height")]
    pub height: u32,
    #[serde(default, rename = "include_non_keyframes", skip_serializing_if = "FrameSampling::is_fast")]
    pub frame_sampling: FrameSampling,
    pub target: f64,
}

// MAVPLJ02 records written before profile support used these fixed dimensions.
fn legacy_width() -> u32 {
    240
}
fn legacy_height() -> u32 {
    135
}

impl Selection {
    pub(crate) fn spec(&self) -> crate::engine::thumbnails::ThumbnailSpec {
        crate::engine::thumbnails::ThumbnailSpec {
            stream: self.stream,
            count: self.count,
            width: self.width,
            height: self.height,
            frame_sampling: self.frame_sampling,
        }
    }
}

/// Same cheap media identity used by the general thumbnail cache. Missing
/// metadata is not evidence that an offline source has changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SourceStamp {
    size: u64,
    modified: SystemTime,
}

impl SourceStamp {
    fn read(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Some(Self { size: metadata.len(), modified: metadata.modified().ok()? })
    }
}

/// Capture before reading the general cache. A concurrent regeneration must
/// not let an old payload acquire the new generation token on append.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SourceVersion {
    stamp: Option<SourceStamp>,
    generation: Option<uuid::Uuid>,
}

impl SourceVersion {
    pub(crate) fn read(directory: &Path, selection: &Selection) -> io::Result<Self> {
        let stamp = SourceStamp::read(&selection.path);
        let generation = if stamp.is_some() {
            crate::engine::thumbnails::cache::generation_token(
                directory,
                &selection.path,
                selection.stream,
                selection.count == 0,
            )
            .map_err(|err| io::Error::other(err.to_string()))?
        } else {
            None
        };
        Ok(Self { stamp, generation })
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    item: PlaylistItemId,
    selection: Selection,
    time: f64,
    #[serde(default)]
    source_stamp: Option<SourceStamp>,
    #[serde(default)]
    generation: Option<uuid::Uuid>,
}

impl Record {
    fn source_is_current(&self, directory: &Path) -> bool {
        match SourceStamp::read(&self.selection.path) {
            Some(current) => {
                self.source_stamp.as_ref() == Some(&current)
                    && crate::engine::thumbnails::cache::generation_token(
                        directory,
                        &self.selection.path,
                        self.selection.stream,
                        self.selection.count == 0,
                    )
                    .is_ok_and(|token| token == self.generation)
            }
            None => true,
        }
    }
}

struct Entry {
    record: Record,
    offset: u64,
    size: usize,
    start: u64,
}

pub(crate) struct Pack {
    directory: PathBuf,
    file: File,
    entries: HashMap<PlaylistItemId, Entry>,
    end: u64,
    records: usize,
    // Drop after the actual pack handle. The lock identity survives replacement.
    _maintenance_access: Option<(File, File)>,
}

/// Read-only accounting of a complete pack. Unresolved records are retained,
/// not declared dead: other instances and durable transactions may reference them.
/// Superseded bytes include tombstones, which are removable only in a rebuild
/// that also removes the older records they suppress.
#[derive(Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // Consumed by maintenance in a subsequent phase.
pub(crate) struct PackAccounting {
    pub total_bytes: u64,
    pub header_bytes: u64,
    pub referenced_bytes: u64,
    pub unresolved_bytes: u64,
    pub superseded_bytes: u64,
    pub records: usize,
    pub latest_records: usize,
}

/// Coordinated offline inventory of the playlist-v2 directory for one
/// configuration. Unknown current records are never counted as reclaimable.
/// The result is a measurement, not permission to perform a later rewrite.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub(crate) struct CacheInventory {
    pub packs: Vec<(PlaylistId, PackAccounting)>,
    pub total: PackAccounting,
}

impl CacheInventory {
    fn add(&mut self, playlist: PlaylistId, stats: PackAccounting) -> io::Result<()> {
        macro_rules! sum {
            ($($field:ident),+) => { $(
                self.total.$field = self.total.$field.checked_add(stats.$field)
                    .ok_or_else(|| io::Error::other("Playlist cache inventory overflow"))?;
            )+ };
        }
        sum!(total_bytes, header_bytes, referenced_bytes, unresolved_bytes, superseded_bytes, records, latest_records);
        self.packs.push((playlist, stats));
        Ok(())
    }
}

/// Acquire both maintenance barriers in their documented order. There is no
/// attempt to upgrade a normal application's shared workspace access.
/// Other configurations may share the same pack directory, so the latest
/// record for an unknown item remains unresolved even in this snapshot.
#[allow(dead_code)]
pub(crate) fn inspect_cache_inventory(
    config: &Path,
    directory: &Path,
    cancel: &AtomicBool,
) -> io::Result<CacheInventory> {
    fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        Ok(())
    }

    check_cancel(cancel)?;
    let _workspace = super::maintenance_lock::exclusive_workspace(config)?;
    let dir = directory.join("playlist-v2");
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(invalid()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // Validate durable roots even when no pack directory exists.
            super::cache_roots::collect_persistent_roots(config, cancel)?;
            check_cancel(cancel)?;
            return Ok(CacheInventory::default());
        }
        Err(err) => return Err(err),
    }
    let _packs = super::maintenance_lock::exclusive_packs(directory)?;
    let protection = super::cache_roots::collect_persistent_roots(config, cancel)?;
    let mut inventory = CacheInventory::default();
    for entry in fs::read_dir(&dir)? {
        check_cancel(cancel)?;
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("bin") {
            continue;
        }
        let stem = path.file_stem().and_then(|stem| stem.to_str()).ok_or_else(invalid)?;
        let playlist = PlaylistId(uuid::Uuid::parse_str(stem).map_err(|_| invalid())?);
        if !entry.file_type()?.is_file() || path != dir.join(format!("{playlist}.bin")) {
            return Err(invalid());
        }
        let stats = Pack::inspect_with_access(directory, playlist, &protection, cancel, None)
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))?;
        inventory.add(playlist, stats)?;
    }
    check_cancel(cancel)?;
    inventory.packs.sort_unstable_by_key(|(id, _)| id.0);
    check_cancel(cancel)?;
    Ok(inventory)
}

/// A verified staging file, not yet published. Keep the barriers alive until
/// the staging file is discarded or atomically published.
#[allow(dead_code)]
pub(crate) struct StagedPack {
    path: PathBuf,
    source_path: PathBuf,
    source_modified: SystemTime,
    pub original_bytes: u64,
    pub staged_bytes: u64,
    pub retained_records: usize,
    _individual: Option<File>,
    _packs: File,
    _workspace: File,
}

impl Drop for StagedPack {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn reconstruction_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    Ok(())
}

/// Remove only superseded records, never prune unknown latest entries.
/// The original is opened read-only and never repaired or replaced here.
#[allow(dead_code)]
pub(crate) fn stage_pack_reconstruction(
    config: &Path,
    directory: &Path,
    playlist: PlaylistId,
    cancel: &AtomicBool,
) -> io::Result<StagedPack> {
    reconstruction_cancel(cancel)?;
    let workspace = super::maintenance_lock::exclusive_workspace(config)?;
    let dir = directory.join("playlist-v2");
    if !fs::symlink_metadata(&dir)?.is_dir() {
        return Err(invalid());
    }
    let packs = super::maintenance_lock::exclusive_packs(directory)?;
    // Fail closed on unresolved durable transactions, as in inventory.
    super::cache_roots::collect_persistent_roots(config, cancel)?;
    stage_locked_pack(directory, playlist, cancel, workspace, packs, None)
}

// The caller holds either the exclusive directory barrier or the shared
// directory barrier plus an exclusive stable per-pack lock.
fn stage_locked_pack(
    directory: &Path,
    playlist: PlaylistId,
    cancel: &AtomicBool,
    workspace: File,
    packs: File,
    individual: Option<File>,
) -> io::Result<StagedPack> {
    reconstruction_cancel(cancel)?;
    let dir = directory.join("playlist-v2");
    let source_path = dir.join(format!("{playlist}.bin"));
    if !fs::symlink_metadata(&source_path)?.is_file() {
        return Err(invalid());
    }
    let source = File::open(&source_path)?;
    let before = source.metadata()?;
    let mut source = Pack::scan(directory, source, before.len(), false, Some(cancel), None)?;
    if source.end != before.len() {
        return Err(invalid());
    }
    // Preserve physical order and the exact encoded metadata and payload.
    let mut ranges: Vec<_> = source.entries.values().map(|e| (e.start, e.offset + e.size as u64)).collect();
    ranges.sort_unstable();
    reconstruction_cancel(cancel)?;
    let source_modified = before.modified()?;
    let path = dir.join(format!("{playlist}.rebuild-{}.tmp", uuid::Uuid::new_v4()));
    let mut output = OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
    let mut staged = StagedPack {
        path,
        source_path,
        source_modified,
        original_bytes: before.len(),
        staged_bytes: MAGIC.len() as u64,
        retained_records: ranges.len(),
        _individual: individual,
        _packs: packs,
        _workspace: workspace,
    };
    // Keep the output handle inside this closure so it closes before cleanup,
    // including on Windows when any of the following operations fail.
    let result = (move || -> io::Result<u64> {
        output.write_all(MAGIC)?;
        let mut bytes = Vec::new();
        let mut total = MAGIC.len() as u64;
        for &(start, end) in &ranges {
            reconstruction_cancel(cancel)?;
            bytes.resize((end - start) as usize, 0);
            source.file.seek(SeekFrom::Start(start))?;
            source.file.read_exact(&mut bytes)?;
            output.write_all(&bytes)?;
            total += end - start;
        }
        #[cfg(unix)]
        output.set_permissions(before.permissions())?;
        output.sync_all()?;
        reconstruction_cancel(cancel)?;
        let mut verified = Pack::scan(directory, output, total, false, Some(cancel), None)?;
        if verified.end != total
            || verified.file.metadata()?.len() != total
            || verified.records != ranges.len()
            || verified.entries.len() != ranges.len()
        {
            return Err(invalid());
        }
        // Compare the staged bytes with the original, not just parsed lengths.
        verified.file.seek(SeekFrom::Start(MAGIC.len() as u64))?;
        let mut check = Vec::new();
        for &(start, end) in &ranges {
            reconstruction_cancel(cancel)?;
            bytes.resize((end - start) as usize, 0);
            check.resize(bytes.len(), 0);
            source.file.seek(SeekFrom::Start(start))?;
            source.file.read_exact(&mut bytes)?;
            verified.file.read_exact(&mut check)?;
            if bytes != check {
                return Err(invalid());
            }
        }
        let after = source.file.metadata()?;
        if after.len() != before.len() || after.modified()? != before.modified()? {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "playlist cache changed during reconstruction"));
        }
        reconstruction_cancel(cancel)?;
        Ok(total)
    })();
    staged.staged_bytes = result?;
    Ok(staged)
}

/// Publication succeeded even if the directory could not be synced. Do not
/// report that case as an untouched original or retry using the old snapshot.
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct PackCompaction {
    pub original_bytes: u64,
    pub compacted_bytes: u64,
    pub directory_sync_error: Option<io::Error>,
}

impl StagedPack {
    /// Both barriers remain held through rename and directory sync. Cancellation
    /// is honored before publication, never between rename and directory sync.
    #[allow(dead_code)]
    pub(crate) fn publish(self, cancel: &AtomicBool) -> io::Result<PackCompaction> {
        reconstruction_cancel(cancel)?;
        let parent = self.source_path.parent().ok_or_else(invalid)?;
        let current = fs::symlink_metadata(&self.source_path)?;
        if !current.is_file() || current.len() != self.original_bytes || current.modified()? != self.source_modified {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "Playlist cache changed before publication"));
        }
        if self.staged_bytes >= self.original_bytes {
            return Ok(PackCompaction {
                original_bytes: self.original_bytes,
                compacted_bytes: self.original_bytes,
                directory_sync_error: None,
            });
        }
        reconstruction_cancel(cancel)?;
        // Same directory, no remove-then-rename fallback. All pack handles have
        // been closed by staging; a failed rename leaves the original in place.
        fs::rename(&self.path, &self.source_path)?;
        let directory_sync_error = super::storage::sync_directory(parent).err();
        Ok(PackCompaction {
            original_bytes: self.original_bytes,
            compacted_bytes: self.staged_bytes,
            directory_sync_error,
        })
    }
}

/// Latest progress snapshot, bounded independently of the number of packs.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub(crate) struct MaintenanceProgress {
    pub total: usize,
    pub processed: usize,
    pub current: Option<PlaylistId>,
    pub compacted: usize,
    pub unchanged: usize,
    pub skipped_busy: usize,
    pub skipped_protected: usize,
    pub failed: usize,
    pub saved_bytes: u64,
}

#[derive(Debug, Default)]
#[allow(dead_code)]
pub(crate) struct MaintenanceReport {
    pub progress: MaintenanceProgress,
    pub cancelled: bool,
    pub issues: Vec<(PlaylistId, String)>,
}

/// The UI may read progress without waiting for disk I/O. Dropping the handle
/// requests cancellation; it never joins a running worker on the UI thread.
#[allow(dead_code)]
pub(crate) struct MaintenanceJob {
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<MaintenanceProgress>>,
    worker: Option<JoinHandle<io::Result<MaintenanceReport>>>,
}

#[allow(dead_code)]
impl MaintenanceJob {
    pub fn start(config: PathBuf, directory: PathBuf) -> io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(MaintenanceProgress::default()));
        let worker_cancel = Arc::clone(&cancel);
        let worker_progress = Arc::clone(&progress);
        let worker = thread::Builder::new().name("playlist-cache-maintenance".into()).spawn(move || {
            run_online_compaction(&config, &directory, &worker_cancel, |snapshot| {
                *worker_progress.lock().unwrap_or_else(|e| e.into_inner()) = snapshot.clone();
            })
        })?;
        Ok(Self { cancel, progress, worker: Some(worker) })
    }

    pub fn progress(&self) -> MaintenanceProgress {
        self.progress.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(|worker| worker.is_finished())
    }

    /// Call only after is_finished(), or from a background executor.
    pub fn finish(mut self) -> io::Result<MaintenanceReport> {
        self.worker
            .take()
            .expect("maintenance worker missing")
            .join()
            .map_err(|_| io::Error::other("Playlist cache maintenance worker panicked"))?
    }
}

impl Drop for MaintenanceJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Online maintenance is deliberately limited to removing superseded records.
/// Durable roots are an advisory conservative exclusion, not a stable snapshot:
/// no latest record may be dropped even if a manifest changes during this pass.
/// All participating processes must use the stable per-pack lock protocol.
fn run_online_compaction(
    config: &Path,
    directory: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&MaintenanceProgress),
) -> io::Result<MaintenanceReport> {
    let mut report = MaintenanceReport::default();
    let result = (|| -> io::Result<()> {
        reconstruction_cancel(cancel)?;
        let workspace = super::maintenance_lock::workspace_access(config)?;
        let dir = directory.join("playlist-v2");
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(invalid()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
        let _job = super::maintenance_lock::online_job(directory)?;
        let protection = super::cache_roots::collect_persistent_roots(config, cancel)?;
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&dir)? {
            reconstruction_cancel(cancel)?;
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("bin") {
                continue;
            }
            let stem = path.file_stem().and_then(|stem| stem.to_str()).ok_or_else(invalid)?;
            let playlist = PlaylistId(uuid::Uuid::parse_str(stem).map_err(|_| invalid())?);
            if !entry.file_type()?.is_file() || path != dir.join(format!("{playlist}.bin")) {
                return Err(invalid());
            }
            candidates.push(playlist);
        }
        candidates.sort_unstable_by_key(|id| id.0);
        report.progress.total = candidates.len();
        progress(&report.progress);
        for playlist in candidates {
            reconstruction_cancel(cancel)?;
            report.progress.current = Some(playlist);
            progress(&report.progress);
            if protection.playlists.contains(&playlist) {
                report.progress.skipped_protected += 1;
            } else {
                let attempt = (|| -> io::Result<Option<PackCompaction>> {
                    let (global, individual) = super::maintenance_lock::exclusive_pack(directory, playlist)?;
                    let stats = Pack::inspect_with_access(directory, playlist, &protection, cancel, None)?;
                    if stats.superseded_bytes == 0 {
                        return Ok(None);
                    }
                    let staged = stage_locked_pack(
                        directory,
                        playlist,
                        cancel,
                        workspace.try_clone()?,
                        global,
                        Some(individual),
                    )?;
                    staged.publish(cancel).map(Some)
                })();
                match attempt {
                    Ok(None) => report.progress.unchanged += 1,
                    Ok(Some(compaction)) => {
                        report.progress.compacted += 1;
                        report.progress.saved_bytes += compaction.original_bytes - compaction.compacted_bytes;
                        if let Some(err) = compaction.directory_sync_error {
                            report
                                .issues
                                .push((playlist, format!("Replacement succeeded; directory sync failed: {err}")));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) => {
                        return Err(err);
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => report.progress.skipped_busy += 1,
                    Err(err) => {
                        report.progress.failed += 1;
                        report.issues.push((playlist, err.to_string()));
                    }
                }
            }
            report.progress.processed += 1;
            report.progress.current = None;
            progress(&report.progress);
        }
        Ok(())
    })();
    report.progress.current = None;
    progress(&report.progress);
    match result {
        Ok(()) => Ok(report),
        Err(err) if err.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) => {
            report.cancelled = true;
            Ok(report)
        }
        Err(err) => Err(err),
    }
}

/// A crashed staging operation never authorizes publication. Remove only our
/// exact staging names, under both barriers, with an existing regular original.
/// If the original is absent or not a regular file, preserve the staging file
/// for manual investigation. No other temporary files are touched.
#[allow(dead_code)]
pub(crate) fn recover_pack_staging(config: &Path, directory: &Path, cancel: &AtomicBool) -> io::Result<usize> {
    reconstruction_cancel(cancel)?;
    let _workspace = super::maintenance_lock::exclusive_workspace(config)?;
    let dir = directory.join("playlist-v2");
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(invalid()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    }
    let _packs = super::maintenance_lock::exclusive_packs(directory)?;
    let mut removed = 0;
    for entry in fs::read_dir(&dir)? {
        reconstruction_cancel(cancel)?;
        let entry = entry?;
        let name = entry.file_name();
        let Some((playlist, token)) =
            name.to_str().and_then(|n| n.strip_suffix(".tmp")).and_then(|n| n.split_once(".rebuild-"))
        else {
            continue;
        };
        let (Ok(id), Ok(token_id)) = (uuid::Uuid::parse_str(playlist), uuid::Uuid::parse_str(token)) else { continue };
        if id.to_string() != playlist || token_id.to_string() != token || !entry.file_type()?.is_file() {
            continue;
        }
        let original = dir.join(format!("{id}.bin"));
        match fs::symlink_metadata(&original) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
        // Keep the staging artifact if the original is damaged. Never repair
        // or promote it automatically, since staging may have been interrupted.
        let file = File::open(&original)?;
        let len = file.metadata()?.len();
        let pack = Pack::scan(directory, file, len, false, Some(cancel), None)?;
        if pack.end != len {
            return Err(invalid());
        }
        drop(pack);
        fs::remove_file(entry.path())?;
        removed += 1;
    }
    if removed != 0 {
        super::storage::sync_directory(&dir)?;
    }
    Ok(removed)
}

/// A cache-only transfer, bound to the exact representative selection.
pub(crate) struct TransferEntry {
    pub source: PlaylistItemId,
    pub destination: PlaylistItemId,
    pub selection: Selection,
}

/// Transfer complete compressed records without decoding or touching media.
/// The destination may already have been populated by its own worker; never
/// replace such a record with an older snapshot from the source pack.
pub(crate) fn transfer_entries(
    directory: &Path,
    source: PlaylistId,
    destination: PlaylistId,
    entries: &[TransferEntry],
) -> io::Result<usize> {
    if source == destination || entries.is_empty() {
        return Ok(0);
    }
    let mut reader = match Pack::open_for_browse(directory, source, &AtomicBool::new(false)) {
        Ok(pack) => pack,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    if !entries.iter().any(|entry| reader.contains(entry.source, &entry.selection)) {
        return Ok(0);
    }
    let mut writer = Pack::open(directory, destination)?;
    let mut copied = 0;
    for entry in entries {
        if writer.entries.get(&entry.destination).is_some_and(|e| e.record.source_is_current(directory)) {
            continue;
        }
        if let Some((time, bytes)) = reader.read(entry.source, &entry.selection)? {
            // Preserve the original fingerprint, especially for offline transfers.
            let record = &reader.entries[&entry.source].record;
            writer.write_record_with_stamp(
                entry.destination,
                entry.selection.clone(),
                time,
                &bytes,
                record.source_stamp.clone(),
                record.generation,
            )?;
            copied += 1;
        }
    }
    Ok(copied)
}

/// Resolve the representative again on each attempt, including when the
/// source itself was temporarily unavailable during maintenance.
pub(crate) fn transfer_restored_entries(
    directory: &Path,
    source: PlaylistId,
    destination: PlaylistId,
    items: &[(PlaylistItemId, PathBuf)],
) -> io::Result<usize> {
    let mapped: Vec<_> = items.iter().map(|(id, path)| (*id, *id, path.clone())).collect();
    transfer_mapped_entries(directory, source, destination, &mapped)
}

pub(crate) fn transfer_mapped_entries(
    directory: &Path,
    source: PlaylistId,
    destination: PlaylistId,
    items: &[(PlaylistItemId, PlaylistItemId, PathBuf)],
) -> io::Result<usize> {
    if source == destination || items.is_empty() {
        return Ok(0);
    }
    let pack = match Pack::open_for_browse(directory, source, &AtomicBool::new(false)) {
        Ok(pack) => pack,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let entries: Vec<_> = items
        .iter()
        .filter_map(|(id, destination, path)| {
            let selection = pack.browse_selection(*id, path)?;
            Some(TransferEntry { source: *id, destination: *destination, selection })
        })
        .collect();
    // Keep the source stable while the transfer opens its own browse handle.
    transfer_entries(directory, source, destination, &entries)
}

// Windows byte-range locks also affect reads through independently opened handles.
// Treat contention as retryable, without hiding other I/O failures.
fn pack_io_error(err: io::Error) -> io::Error {
    #[cfg(windows)]
    if err.raw_os_error() == Some(33) {
        return io::Error::new(io::ErrorKind::WouldBlock, err);
    }
    err
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid playlist JPEG pack")
}

impl Pack {
    pub fn open(directory: &Path, playlist: PlaylistId) -> io::Result<Self> {
        let dir = directory.join("playlist-v2");
        fs::create_dir_all(&dir)?;
        let access = super::maintenance_lock::pack_access(directory, playlist)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("{playlist}.bin")))?;
        // Never allow two processes to append or repair the same pack concurrently.
        file.try_lock().map_err(|err| match err {
            fs::TryLockError::WouldBlock => {
                io::Error::new(io::ErrorKind::WouldBlock, "Playlist cache is being written")
            }
            fs::TryLockError::Error(err) => pack_io_error(err),
        })?;
        let mut len = file.metadata()?.len();
        if len < 8 {
            file.set_len(0)?;
            file.write_all(MAGIC)?;
            len = 8;
        }
        Self::scan(directory, file, len, true, None, Some(access))
    }

    /// Browse without creating or changing the pack itself. A shared stable
    /// maintenance lock protects the open handle against pack replacement.
    pub fn open_for_browse(directory: &Path, playlist: PlaylistId, cancel: &AtomicBool) -> io::Result<Self> {
        let access = super::maintenance_lock::pack_access(directory, playlist)?;
        let file = File::open(directory.join("playlist-v2").join(format!("{playlist}.bin")))?;
        let len = file.metadata()?.len();
        if len < 8 {
            return Err(invalid());
        }
        Self::scan(directory, file, len, false, Some(cancel), Some(access))
    }

    /// Advisory measurement only. Never open the pack for repair, create packs,
    /// consult source media or treat an unreferenced item as reclaimable. A later
    /// compactor must establish a fresh, coordinated snapshot before writing.
    #[allow(dead_code)]
    pub(crate) fn inspect_accounting(
        directory: &Path,
        playlist: PlaylistId,
        protection: &crate::playlist::HistoryCacheProtection,
        cancel: &AtomicBool,
    ) -> io::Result<PackAccounting> {
        let access = super::maintenance_lock::pack_access(directory, playlist)?;
        Self::inspect_with_access(directory, playlist, protection, cancel, Some(access))
    }

    // None is permitted only while the caller holds the exclusive directory
    // barrier or the exclusive stable individual pack lock.
    fn inspect_with_access(
        directory: &Path,
        playlist: PlaylistId,
        protection: &crate::playlist::HistoryCacheProtection,
        cancel: &AtomicBool,
        access: Option<(File, File)>,
    ) -> io::Result<PackAccounting> {
        let file = File::open(directory.join("playlist-v2").join(format!("{playlist}.bin")))?;
        let before = file.metadata()?;
        let len = before.len();
        if len < MAGIC.len() as u64 {
            return Err(invalid());
        }
        let pack = Self::scan(directory, file, len, false, Some(cancel), access)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let after = pack.file.metadata()?;
        if after.len() != len || after.modified()? != before.modified()? {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "playlist cache changed during inspection"));
        }
        if pack.end != len {
            return Err(invalid());
        }
        let mut result = PackAccounting {
            total_bytes: len,
            header_bytes: MAGIC.len() as u64,
            referenced_bytes: 0,
            unresolved_bytes: 0,
            superseded_bytes: 0,
            records: pack.records,
            latest_records: pack.entries.len(),
        };
        for (item, entry) in &pack.entries {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let bytes = entry.offset + entry.size as u64 - entry.start;
            if protection.playlists.contains(&playlist) || protection.items.contains(&(playlist, *item)) {
                result.referenced_bytes += bytes;
            } else {
                result.unresolved_bytes += bytes;
            }
        }
        result.superseded_bytes = len - result.header_bytes - result.referenced_bytes - result.unresolved_bytes;
        Ok(result)
    }

    fn scan(
        directory: &Path,
        mut file: File,
        len: u64,
        repair: bool,
        cancel: Option<&AtomicBool>,
        access: Option<(File, File)>,
    ) -> io::Result<Self> {
        file.seek(SeekFrom::Start(0))?;
        let mut magic = [0; 8];
        file.read_exact(&mut magic).map_err(pack_io_error)?;
        if &magic != MAGIC {
            return Err(invalid());
        }
        let mut pack = Self {
            directory: directory.to_path_buf(),
            file,
            entries: HashMap::new(),
            end: 8,
            records: 0,
            _maintenance_access: access,
        };
        while len - pack.end >= 8 {
            if cancel.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            pack.file.seek(SeekFrom::Start(pack.end))?;
            let mut sizes = [0; 8];
            pack.file.read_exact(&mut sizes).map_err(pack_io_error)?;
            let meta = u32::from_le_bytes(sizes[..4].try_into().unwrap()) as usize;
            let size = u32::from_le_bytes(sizes[4..].try_into().unwrap()) as usize;
            if meta == 0 || meta > MAX_META || size > MAX_JPEG {
                break;
            }
            let offset = pack.end + 8 + meta as u64;
            let next = offset + size as u64;
            if next > len {
                break;
            }
            let mut bytes = vec![0; meta];
            pack.file.read_exact(&mut bytes).map_err(pack_io_error)?;
            let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
                break;
            };
            if !record.time.is_finite() || record.time < 0.0 {
                break;
            }
            if size == 0 {
                pack.entries.remove(&record.item);
            } else {
                pack.entries.insert(record.item, Entry { record, offset, size, start: pack.end });
            }
            pack.end = next;
            pack.records += 1;
            if pack.records > MAX_RECORDS {
                return Err(invalid());
            }
        }
        if repair && pack.end != len {
            pack.file.set_len(pack.end)?;
        }
        Ok(pack)
    }

    // Audio-only rows use count zero (video sample counts are always positive).
    // The payload is a PNG length, the PNG itself, then little-endian peak pairs.
    pub fn read_waveform(
        &mut self,
        item: PlaylistItemId,
        selection: &Selection,
    ) -> io::Result<Option<(Vec<u8>, crate::engine::waveform::Peaks)>> {
        let Some((_, data)) = self.read(item, selection)? else {
            return Ok(None);
        };
        if selection.count != 0 || data.len() < 4 {
            return Err(invalid());
        }
        let n = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
        let end = 4usize.checked_add(n).ok_or_else(invalid)?;
        if n == 0 || end > data.len() || data.len() - end != 4096 * 4 {
            return Err(invalid());
        }
        let peaks = data[end..]
            .chunks_exact(4)
            .map(|p| [i16::from_le_bytes([p[0], p[1]]), i16::from_le_bytes([p[2], p[3]])])
            .collect();
        Ok(Some((data[4..end].to_vec(), peaks)))
    }

    /// The static browser needs the PNG only, not the 4096 peak pairs.
    pub fn read_browse_waveform_png(
        &mut self,
        item: PlaylistItemId,
        selection: &Selection,
    ) -> io::Result<Option<Vec<u8>>> {
        let Some(entry) = self
            .entries
            .get(&item)
            .filter(|e| &e.record.selection == selection && e.record.source_is_current(&self.directory))
        else {
            return Ok(None);
        };
        if selection.count != 0 || entry.size < 4 + 4096 * 4 {
            return Err(invalid());
        }
        self.file.seek(SeekFrom::Start(entry.offset))?;
        let mut bytes = [0; 4];
        self.file.read_exact(&mut bytes).map_err(pack_io_error)?;
        let n = u32::from_le_bytes(bytes) as usize;
        if n == 0 || n != entry.size - 4 - 4096 * 4 {
            return Err(invalid());
        }
        let mut png = vec![0; n];
        self.file.read_exact(&mut png).map_err(pack_io_error)?;
        Ok(Some(png))
    }

    #[cfg(test)]
    pub fn append_waveform(
        &mut self,
        item: PlaylistItemId,
        selection: Selection,
        png: &[u8],
        peaks: &crate::engine::waveform::Peaks,
    ) -> io::Result<()> {
        let version = SourceVersion::read(&self.directory, &selection)?;
        self.append_waveform_versioned(item, selection, png, peaks, &version)
    }

    pub fn append_waveform_versioned(
        &mut self,
        item: PlaylistItemId,
        selection: Selection,
        png: &[u8],
        peaks: &crate::engine::waveform::Peaks,
        version: &SourceVersion,
    ) -> io::Result<()> {
        if selection.count != 0 || png.is_empty() || png.len() > MAX_JPEG - 4 - 4096 * 4 || peaks.len() != 4096 {
            return Err(invalid());
        }
        let mut data = Vec::with_capacity(4 + png.len() + peaks.len() * 4);
        data.extend_from_slice(&(png.len() as u32).to_le_bytes());
        data.extend_from_slice(png);
        for p in peaks {
            data.extend_from_slice(&p[0].to_le_bytes());
            data.extend_from_slice(&p[1].to_le_bytes());
        }
        self.append_versioned(item, selection, 0.0, &data, version)
    }

    /// The last complete cached record, usable for offline browsing when
    /// cached stream metadata is unavailable. Still require the source path.
    pub fn browse_selection(&self, item: PlaylistItemId, path: &Path) -> Option<Selection> {
        self.entries
            .get(&item)
            .filter(|entry| entry.record.selection.path == path && entry.record.source_is_current(&self.directory))
            .map(|entry| entry.record.selection.clone())
    }

    pub fn contains(&self, item: PlaylistItemId, selection: &Selection) -> bool {
        self.entries.get(&item).is_some_and(|entry| {
            &entry.record.selection == selection && entry.record.source_is_current(&self.directory)
        })
    }

    /// Reuse a video representative only for the same source and requested
    /// frame choice. Audio and single-frame recipes retain exact matching.
    pub(crate) fn compatible_selection(&self, item: PlaylistItemId, requested: &Selection) -> Option<Selection> {
        let stored = self.browse_selection(item, &requested.path)?;
        if stored == *requested
            || (stored.count > 1
                && requested.count > 1
                && stored.target == requested.target
                && stored.spec().satisfies(requested.spec()))
        {
            Some(stored)
        } else {
            None
        }
    }

    pub fn invalidate_path(&mut self, path: &Path) -> io::Result<()> {
        let affected: Vec<_> = self
            .entries
            .values()
            .filter(|e| e.record.selection.path == path)
            .map(|e| (e.record.item, e.record.selection.clone()))
            .collect();
        for (item, selection) in affected {
            self.write_record_with_stamp(item, selection, 0.0, &[], None, None)?;
        }
        Ok(())
    }

    pub fn read(&mut self, item: PlaylistItemId, selection: &Selection) -> io::Result<Option<(f64, Vec<u8>)>> {
        let Some(entry) = self
            .entries
            .get(&item)
            .filter(|e| &e.record.selection == selection && e.record.source_is_current(&self.directory))
        else {
            return Ok(None);
        };
        self.file.seek(SeekFrom::Start(entry.offset))?;
        let mut jpeg = vec![0; entry.size];
        self.file.read_exact(&mut jpeg).map_err(pack_io_error)?;
        Ok(Some((entry.record.time, jpeg)))
    }

    #[cfg(test)]
    pub fn append(&mut self, item: PlaylistItemId, selection: Selection, time: f64, jpeg: &[u8]) -> io::Result<()> {
        let version = SourceVersion::read(&self.directory, &selection)?;
        self.append_versioned(item, selection, time, jpeg, &version)
    }

    pub fn append_versioned(
        &mut self,
        item: PlaylistItemId,
        selection: Selection,
        time: f64,
        jpeg: &[u8],
        version: &SourceVersion,
    ) -> io::Result<()> {
        if jpeg.is_empty() {
            return Err(invalid());
        }
        if SourceVersion::read(&self.directory, &selection)? != *version {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "thumbnail source or generation changed during cache read",
            ));
        }
        // Persist the captured version, not a second snapshot taken after
        // the payload was read. A later change will invalidate this record.
        self.write_record_with_stamp(item, selection, time, jpeg, version.stamp.clone(), version.generation)
    }

    fn write_record_with_stamp(
        &mut self,
        item: PlaylistItemId,
        selection: Selection,
        time: f64,
        jpeg: &[u8],
        source_stamp: Option<SourceStamp>,
        generation: Option<uuid::Uuid>,
    ) -> io::Result<()> {
        let record = Record { item, selection, time, source_stamp, generation };
        let meta = serde_json::to_vec(&record).map_err(io::Error::other)?;
        if meta.len() > MAX_META
            || jpeg.len() > MAX_JPEG
            || !time.is_finite()
            || time < 0.0
            || self.records >= MAX_RECORDS
        {
            return Err(invalid());
        }
        let offset = self.end + 8 + meta.len() as u64;
        // Publish the in-memory index only after the entire record is written.
        self.file.seek(SeekFrom::Start(self.end))?;
        let result = (|| {
            self.file.write_all(&(meta.len() as u32).to_le_bytes())?;
            self.file.write_all(&(jpeg.len() as u32).to_le_bytes())?;
            self.file.write_all(&meta)?;
            self.file.write_all(jpeg)?;
            self.file.flush()
        })();
        if let Err(err) = result {
            let _ = self.file.set_len(self.end);
            return Err(err);
        }
        let start = self.end;
        self.end = offset + jpeg.len() as u64;
        self.records += 1;
        if jpeg.is_empty() {
            self.entries.remove(&item);
        } else {
            self.entries.insert(item, Entry { record, offset, size: jpeg.len(), start });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_accounting_preserves_unresolved_and_offline_records() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-pack-accounting-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let playlist = PlaylistId::new();
            let live = PlaylistItemId::new();
            let unknown = PlaylistItemId::new();
            let invalidated = PlaylistItemId::new();
            let selection = Selection {
                path: root.join("offline.mp4"),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let mut pack = Pack::open(&root, playlist)?;
            pack.append(live, selection.clone(), 4.0, b"old")?;
            let obsolete = pack.end - 8;
            pack.append(live, selection.clone(), 5.0, b"new")?;
            let live_bytes = pack.end - 8 - obsolete;
            pack.append(unknown, selection.clone(), 5.0, b"unknown")?;
            let unknown_bytes = pack.end - 8 - obsolete - live_bytes;
            pack.append(invalidated, selection.clone(), 5.0, b"gone")?;
            pack.write_record_with_stamp(invalidated, selection.clone(), 0.0, &[], None, None)?;
            drop(pack);
            let path = root.join("playlist-v2").join(format!("{playlist}.bin"));
            let before = fs::read(&path)?;
            let mut protection = crate::playlist::HistoryCacheProtection::default();
            protection.items.insert((playlist, live));
            let cancel = AtomicBool::new(false);
            let stats = Pack::inspect_accounting(&root, playlist, &protection, &cancel)?;
            assert_eq!(stats.total_bytes, before.len() as u64);
            assert_eq!(stats.referenced_bytes, live_bytes);
            assert_eq!(stats.unresolved_bytes, unknown_bytes);
            assert_eq!(stats.superseded_bytes, stats.total_bytes - 8 - live_bytes - unknown_bytes);
            assert_eq!((stats.records, stats.latest_records), (5, 2));
            protection.playlists.insert(playlist);
            let stats = Pack::inspect_accounting(&root, playlist, &protection, &cancel)?;
            assert_eq!(stats.referenced_bytes, live_bytes + unknown_bytes);
            assert_eq!(stats.unresolved_bytes, 0);
            assert_eq!(fs::read(&path)?, before);
            let mut incomplete = before;
            incomplete.push(1);
            fs::write(&path, &incomplete)?;
            assert_eq!(
                Pack::inspect_accounting(&root, playlist, &protection, &cancel).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read(&path)?, incomplete);
            cancel.store(true, Ordering::Relaxed);
            assert_eq!(
                Pack::inspect_accounting(&root, playlist, &protection, &cancel).unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn transfer_entries_remaps_ids_and_preserves_existing_records() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-transfer-pack-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let source = PlaylistId::new();
            let destination = PlaylistId::new();
            let video = PlaylistItemId::new();
            let audio = PlaylistItemId::new();
            let copied_video = PlaylistItemId::new();
            let copied_audio = PlaylistItemId::new();
            let missing = PlaylistItemId::new();
            let video_selection = Selection {
                path: "offline.mp4".into(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let audio_selection = Selection {
                path: "offline.flac".into(),
                stream: 0,
                count: 0,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 0.0,
            };
            let peaks = vec![[-100, 200]; 4096];
            let mut reader = Pack::open(&root, source)?;
            reader.append(video, video_selection.clone(), 4.0, b"jpeg")?;
            reader.append_waveform(audio, audio_selection.clone(), b"png", &peaks)?;
            drop(reader);
            let entries = [
                TransferEntry { source: video, destination: copied_video, selection: video_selection.clone() },
                TransferEntry { source: audio, destination: copied_audio, selection: audio_selection.clone() },
                TransferEntry {
                    source: video,
                    destination: missing,
                    selection: Selection { target: 9.0, ..video_selection.clone() },
                },
            ];
            assert_eq!(transfer_entries(&root, source, destination, &entries)?, 2);
            let mut writer = Pack::open(&root, destination)?;
            assert_eq!(writer.read(copied_video, &video_selection)?, Some((4.0, b"jpeg".to_vec())));
            assert_eq!(writer.read_waveform(copied_audio, &audio_selection)?, Some((b"png".to_vec(), peaks)));
            assert!(writer.browse_selection(missing, &video_selection.path).is_none());
            writer.append(copied_video, video_selection.clone(), 5.0, b"newer")?;
            drop(writer);
            assert_eq!(transfer_entries(&root, source, destination, &entries)?, 0);
            let mut writer = Pack::open(&root, destination)?;
            assert_eq!(writer.read(copied_video, &video_selection)?, Some((5.0, b"newer".to_vec())));
            let mut reader = Pack::open_for_browse(&root, source, &AtomicBool::new(false))?;
            assert_eq!(reader.read(video, &video_selection)?, Some((4.0, b"jpeg".to_vec())));
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn transfer_entries_missing_or_busy_pack_is_non_destructive() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-transfer-busy-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let source = PlaylistId::new();
            let destination = PlaylistId::new();
            let item = PlaylistItemId::new();
            let selection = Selection {
                path: "offline.mp4".into(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let entries = [TransferEntry { source: item, destination: item, selection: selection.clone() }];
            assert_eq!(transfer_entries(&root, source, destination, &entries)?, 0);
            assert!(!root.exists());
            let mut reader = Pack::open(&root, source)?;
            reader.append(item, selection.clone(), 4.0, b"jpeg")?;
            #[cfg(windows)]
            assert_eq!(
                transfer_entries(&root, source, destination, &entries).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            drop(reader);
            let mut writer = Pack::open(&root, destination)?;
            assert_eq!(
                transfer_entries(&root, source, destination, &entries).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert!(writer.read(item, &selection)?.is_none());
            drop(writer);
            assert_eq!(transfer_entries(&root, source, destination, &entries)?, 1);
            let mut reader = Pack::open_for_browse(&root, source, &AtomicBool::new(false))?;
            assert_eq!(reader.read(item, &selection)?, Some((4.0, b"jpeg".to_vec())));
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn transfer_entries_retries_after_maintenance_access() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-transfer-maintenance-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let source = PlaylistId::new();
            let destination = PlaylistId::new();
            let item = PlaylistItemId::new();
            let selection = Selection {
                path: "offline.mp4".into(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let mut writer = Pack::open(&root, source)?;
            writer.append(item, selection.clone(), 4.0, b"jpeg")?;
            drop(writer);
            let items = [(item, selection.path.clone())];
            for id in [source, destination] {
                let guard = super::super::maintenance_lock::exclusive_pack(&root, id)?;
                assert_eq!(
                    transfer_restored_entries(&root, source, destination, &items).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                drop(guard);
            }
            assert_eq!(transfer_restored_entries(&root, source, destination, &items)?, 1);
            assert_eq!(transfer_restored_entries(&root, source, destination, &items)?, 0);
            assert_eq!(Pack::open(&root, destination)?.read(item, &selection)?, Some((4.0, b"jpeg".to_vec())));
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn changed_media_invalidates_packed_records_but_offline_media_stays_browsable() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-stamp-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            fs::create_dir_all(&root)?;
            let path = root.join("media.mp4");
            fs::write(&path, b"original")?;
            let playlist = PlaylistId::new();
            let item = PlaylistItemId::new();
            let selection = Selection {
                path: path.clone(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let mut pack = Pack::open(&root, playlist)?;
            pack.append(item, selection.clone(), 5.0, b"jpeg")?;
            assert!(pack.contains(item, &selection));
            fs::remove_file(&path)?;
            assert!(pack.contains(item, &selection));
            fs::write(&path, b"replacement with a different size")?;
            assert!(!pack.contains(item, &selection));
            assert!(pack.read(item, &selection)?.is_none());
            assert!(pack.browse_selection(item, &path).is_none());
            pack.append(item, selection.clone(), 5.0, b"updated")?;
            drop(pack);
            let mut pack = Pack::open(&root, playlist)?;
            assert_eq!(pack.read(item, &selection)?, Some((5.0, b"updated".to_vec())));
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn regeneration_invalidates_all_packs_and_rejects_inflight_old_payloads() -> anyhow::Result<()> {
        use crate::engine::thumbnails::cache::mark_regenerated;
        let root = std::env::temp_dir().join(format!("mav-generation-{}", uuid::Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            fs::create_dir_all(&root)?;
            let path = root.join("media.mp4");
            fs::write(&path, b"unchanged media")?;
            let video = Selection {
                path: path.clone(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let audio = Selection {
                path: path.clone(),
                stream: 0,
                count: 0,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 0.0,
            };
            let other_stream = Selection { stream: 1, ..video.clone() };
            let item = PlaylistItemId::new();
            let audio_item = PlaylistItemId::new();
            let other_item = PlaylistItemId::new();
            let first = PlaylistId::new();
            let second = PlaylistId::new();
            let peaks = vec![[-100, 200]; 4096];
            let mut a = Pack::open(&root, first)?;
            let mut b = Pack::open(&root, second)?;
            a.append(item, video.clone(), 5.0, b"old")?;
            b.append(item, video.clone(), 5.0, b"old")?;
            a.append_waveform(audio_item, audio.clone(), b"mask", &peaks)?;
            a.append(other_item, other_stream.clone(), 5.0, b"other")?;
            let old = SourceVersion::read(&root, &video)?;
            mark_regenerated(&root, &path, 0, false)?;
            assert!(a.read(item, &video)?.is_none());
            assert!(!b.contains(item, &video));
            assert!(a.contains(audio_item, &audio));
            assert!(a.contains(other_item, &other_stream));
            assert_eq!(
                a.append_versioned(item, video.clone(), 5.0, b"old", &old).unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            a.append(item, video.clone(), 5.0, b"new")?;
            drop(a);
            drop(b);
            let mut a = Pack::open(&root, first)?;
            assert_eq!(a.read(item, &video)?, Some((5.0, b"new".to_vec())));
            let mut b = Pack::open(&root, second)?;
            assert!(b.read(item, &video)?.is_none());
            drop(a);
            drop(b);
            let entries = [TransferEntry { source: item, destination: item, selection: video.clone() }];
            assert_eq!(transfer_entries(&root, first, second, &entries)?, 1);
            let mut b = Pack::open(&root, second)?;
            assert_eq!(b.read(item, &video)?, Some((5.0, b"new".to_vec())));
            mark_regenerated(&root, &path, 0, true)?;
            let mut a = Pack::open(&root, first)?;
            assert!(a.read_waveform(audio_item, &audio)?.is_none());
            assert!(a.contains(item, &video));
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn audio_payload_roundtrip() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-audio-pack-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let playlist = PlaylistId::new();
            let item = PlaylistItemId::new();
            let selection = Selection {
                path: "offline.flac".into(),
                stream: 0,
                count: 0,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 0.0,
            };
            let peaks = vec![[-100, 200]; 4096];
            let mut pack = Pack::open(&root, playlist)?;
            pack.append_waveform(item, selection.clone(), b"mask", &peaks)?;
            drop(pack);
            let mut pack = Pack::open(&root, playlist)?;
            assert_eq!(pack.read_waveform(item, &selection)?, Some((b"mask".to_vec(), peaks)));
            assert_eq!(pack.read_browse_waveform_png(item, &selection)?, Some(b"mask".to_vec()));
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn playlist_browse_pack_does_not_create_or_repair_files() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-browse-pack-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let playlist = PlaylistId::new();
            let cancel = AtomicBool::new(false);
            assert!(Pack::open_for_browse(&root, playlist, &cancel).is_err());
            assert!(!root.exists());
            let item = PlaylistItemId::new();
            let selection = Selection {
                path: "offline.mp4".into(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 2.0,
            };
            let mut writer = Pack::open(&root, playlist)?;
            writer.append(item, selection.clone(), 2.0, b"jpeg")?;
            writer.file.seek(SeekFrom::End(0))?;
            writer.file.write_all(&[1, 2, 3])?;
            writer.file.flush()?;
            let len = writer.file.metadata()?.len();
            // Windows byte-range locks can prevent reading a separately opened
            // handle. On Unix an advisory writer lock need not block browsing.
            #[cfg(not(unix))]
            drop(writer);
            cancel.store(true, Ordering::Relaxed);
            assert!(Pack::open_for_browse(&root, playlist, &cancel).is_err());
            cancel.store(false, Ordering::Relaxed);
            let mut reader = Pack::open_for_browse(&root, playlist, &cancel)?;
            assert_eq!(reader.browse_selection(item, &selection.path), Some(selection.clone()));
            assert!(reader.browse_selection(item, Path::new("other.mp4")).is_none());
            assert_eq!(reader.read(item, &selection)?, Some((2.0, b"jpeg".to_vec())));
            assert_eq!(fs::metadata(root.join("playlist-v2").join(format!("{playlist}.bin")))?.len(), len);
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn background_compaction_skips_busy_packs_and_preserves_latest() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-online-compaction-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let config = root.join("config");
            let cache = root.join("cache");
            let busy = PlaylistId::new();
            let ready = PlaylistId::new();
            let clean = PlaylistId::new();
            let broken = PlaylistId::new();
            let item = PlaylistItemId::new();
            let selection = Selection {
                path: root.join("offline.mp4"),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let cancel = AtomicBool::new(false);
            let _normal_workspace = super::super::maintenance_lock::workspace_access(&config)?;
            let mut active = Pack::open(&cache, busy)?;
            active.append(item, selection.clone(), 4.0, b"old")?;
            active.append(item, selection.clone(), 5.0, b"new")?;
            drop(active);
            let busy_path = cache.join("playlist-v2").join(format!("{busy}.bin"));
            let before = fs::read(&busy_path)?;
            let active = Pack::open(&cache, busy)?;
            let mut pack = Pack::open(&cache, ready)?;
            pack.append(item, selection.clone(), 4.0, b"old")?;
            pack.append(item, selection.clone(), 5.0, b"new")?;
            drop(pack);
            drop(Pack::open(&cache, clean)?);
            fs::write(cache.join("playlist-v2").join(format!("{broken}.bin")), b"broken")?;

            let ready_path = cache.join("playlist-v2").join(format!("{ready}.bin"));
            let ready_len = fs::metadata(&ready_path)?.len();
            let job = MaintenanceJob::start(config.clone(), cache.clone())?;
            // Blocking join is allowed in a test, never in the UI event handler.
            let report = job.finish()?;
            assert_eq!(report.progress.total, 4);
            assert_eq!(report.progress.processed, 4);
            assert_eq!(report.progress.compacted, 1);
            assert_eq!(report.progress.unchanged, 1);
            assert_eq!(report.progress.skipped_busy, 1);
            assert_eq!(report.progress.failed, 1);
            assert_eq!(report.progress.saved_bytes, ready_len - fs::metadata(&ready_path)?.len());
            drop(active);
            assert_eq!(fs::read(&busy_path)?, before);
            let mut reader = Pack::open_for_browse(&cache, ready, &cancel)?;
            assert_eq!(reader.read(item, &selection)?, Some((5.0, b"new".to_vec())));
            drop(reader);
            let (_global, _individual) = super::super::maintenance_lock::exclusive_pack(&cache, ready)?;
            assert_eq!(Pack::open_for_browse(&cache, ready, &cancel).err().unwrap().kind(), io::ErrorKind::WouldBlock);
            assert!(Pack::open_for_browse(&cache, clean, &cancel).is_ok());
            drop((_global, _individual));

            cancel.store(true, Ordering::Relaxed);
            let report = run_online_compaction(&config, &cache, &cancel, |_| {})?;
            assert!(report.cancelled);
            assert_eq!(report.progress.processed, 0);
            assert_eq!(fs::read(&busy_path)?, before);
            cancel.store(false, Ordering::Relaxed);
            let _job = super::super::maintenance_lock::online_job(&cache)?;
            assert_eq!(
                run_online_compaction(&config, &cache, &cancel, |_| {}).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn pack_reconstruction_preserves_latest_bytes_and_original() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-pack-rebuild-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let config = root.join("config");
            let cache = root.join("cache");
            let playlist = PlaylistId::new();
            let live = PlaylistItemId::new();
            let gone = PlaylistItemId::new();
            let selection = Selection {
                path: root.join("offline.mp4"),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let cancel = AtomicBool::new(false);
            let mut pack = Pack::open(&cache, playlist)?;
            pack.append(live, selection.clone(), 4.0, b"old")?;
            pack.append(gone, selection.clone(), 4.0, b"removed")?;
            pack.append(live, selection.clone(), 5.0, b"new")?;
            pack.write_record_with_stamp(gone, selection, 0.0, &[], None, None)?;
            let entry = &pack.entries[&live];
            let range = entry.start as usize..(entry.offset + entry.size as u64) as usize;
            assert!(
                matches!(stage_pack_reconstruction(&config, &cache, playlist, &cancel), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
            );
            drop(pack);
            let path = cache.join("playlist-v2").join(format!("{playlist}.bin"));
            let original = fs::read(&path)?;
            let staged = stage_pack_reconstruction(&config, &cache, playlist, &cancel)?;
            assert_eq!(staged.retained_records, 1);
            assert_eq!(staged.original_bytes, original.len() as u64);
            let mut expected = MAGIC.to_vec();
            expected.extend_from_slice(&original[range]);
            assert_eq!(fs::read(&staged.path)?, expected);
            assert_eq!(staged.staged_bytes, expected.len() as u64);
            assert_eq!(fs::read(&path)?, original);
            assert!(matches!(Pack::open(&cache, playlist), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
            let temporary = staged.path.clone();
            drop(staged);
            assert!(!temporary.exists());
            cancel.store(true, Ordering::Relaxed);
            assert!(
                matches!(stage_pack_reconstruction(&config, &cache, playlist, &cancel), Err(e) if e.kind() == io::ErrorKind::Interrupted)
            );
            cancel.store(false, Ordering::Relaxed);
            let mut broken = original;
            broken.push(1);
            fs::write(&path, &broken)?;
            assert!(
                matches!(stage_pack_reconstruction(&config, &cache, playlist, &cancel), Err(e) if e.kind() == io::ErrorKind::InvalidData)
            );
            assert_eq!(fs::read(&path)?, broken);
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn pack_publication_and_staging_recovery() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-pack-publish-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let config = root.join("config");
            let cache = root.join("cache");
            let dir = cache.join("playlist-v2");
            let playlist = PlaylistId::new();
            let item = PlaylistItemId::new();
            let selection = Selection {
                path: root.join("offline.mp4"),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let cancel = AtomicBool::new(false);
            let mut pack = Pack::open(&cache, playlist)?;
            pack.append(item, selection.clone(), 4.0, b"old")?;
            pack.append(item, selection.clone(), 5.0, b"new")?;
            drop(pack);
            let path = dir.join(format!("{playlist}.bin"));
            let original = fs::read(&path)?;
            let staged = stage_pack_reconstruction(&config, &cache, playlist, &cancel)?;
            assert_eq!(recover_pack_staging(&config, &cache, &cancel).unwrap_err().kind(), io::ErrorKind::WouldBlock);
            cancel.store(true, Ordering::Relaxed);
            assert_eq!(staged.publish(&cancel).unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(fs::read(&path)?, original);
            cancel.store(false, Ordering::Relaxed);
            let staged = stage_pack_reconstruction(&config, &cache, playlist, &cancel)?;
            let expected = fs::read(&staged.path)?;
            let report = staged.publish(&cancel)?;
            assert!(report.directory_sync_error.is_none());
            assert!(report.compacted_bytes < report.original_bytes);
            assert_eq!(fs::read(&path)?, expected);
            let mut pack = Pack::open(&cache, playlist)?;
            assert_eq!(pack.read(item, &selection)?, Some((5.0, b"new".to_vec())));
            drop(pack);
            let report = stage_pack_reconstruction(&config, &cache, playlist, &cancel)?.publish(&cancel)?;
            assert_eq!(report.original_bytes, report.compacted_bytes);
            let stale = dir.join(format!("{playlist}.rebuild-{}.tmp", uuid::Uuid::new_v4()));
            let orphan = dir.join(format!("{}.rebuild-{}.tmp", PlaylistId::new(), uuid::Uuid::new_v4()));
            let unrelated = dir.join("unrelated.tmp");
            for file in [&stale, &orphan, &unrelated] {
                fs::write(file, b"partial")?;
            }
            assert_eq!(recover_pack_staging(&config, &cache, &cancel)?, 1);
            assert!(!stale.exists());
            assert!(orphan.exists() && unrelated.exists());
            assert_eq!(fs::read(&path)?, expected);
            fs::write(&stale, b"partial")?;
            fs::write(&path, b"broken")?;
            assert!(recover_pack_staging(&config, &cache, &cancel).is_err());
            assert!(stale.exists());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn cache_inventory_offline_snapshot() -> io::Result<()> {
        use super::super::{CollectionManifest, CollectionPaths, PlaylistEntry, PlaylistManifest};
        use crate::engine::MediaSource;

        let root = std::env::temp_dir().join(format!("mav-cache-inventory-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let config = root.join("config");
            let cache = root.join("cache");
            let cancel = AtomicBool::new(false);
            let paths = CollectionPaths::new(&config);
            let mut collection = CollectionManifest::new("Videos".into());
            let mut playlist = PlaylistManifest::new("Offline".into());
            let media = root.join("offline.mp4");
            let item = PlaylistEntry::new(MediaSource::File(media.clone()));
            playlist.entries.push(item.clone());
            collection.playlist_order.push(playlist.id);
            fs::create_dir_all(paths.playlists_dir(collection.id))?;
            fs::write(paths.collection_manifest(collection.id), serde_json::to_vec(&collection)?)?;
            fs::write(paths.playlist_manifest(collection.id, playlist.id), serde_json::to_vec(&playlist)?)?;
            assert!(inspect_cache_inventory(&config, &cache, &cancel)?.packs.is_empty());
            let selection = Selection {
                path: media,
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let mut pack = Pack::open(&cache, playlist.id)?;
            pack.append(item.id, selection.clone(), 4.0, b"old")?;
            pack.append(item.id, selection.clone(), 5.0, b"new")?;
            assert_eq!(
                inspect_cache_inventory(&config, &cache, &cancel).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            drop(pack);
            let unknown = PlaylistId::new();
            let mut pack = Pack::open(&cache, unknown)?;
            pack.append(PlaylistItemId::new(), selection, 5.0, b"unknown")?;
            drop(pack);
            let workspace = super::super::maintenance_lock::workspace_access(&config)?;
            assert_eq!(
                inspect_cache_inventory(&config, &cache, &cancel).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            drop(workspace);
            let inventory = inspect_cache_inventory(&config, &cache, &cancel)?;
            assert_eq!(inventory.packs.len(), 2);
            let total = inventory.total;
            assert_eq!(total.header_bytes, 16);
            assert_eq!((total.records, total.latest_records), (3, 2));
            assert!(total.referenced_bytes > 0 && total.unresolved_bytes > 0 && total.superseded_bytes > 0);
            assert_eq!(
                total.total_bytes,
                total.header_bytes + total.referenced_bytes + total.unresolved_bytes + total.superseded_bytes
            );
            let path = cache.join("playlist-v2").join(format!("{unknown}.bin"));
            let mut bytes = fs::read(&path)?;
            bytes.push(1);
            fs::write(&path, &bytes)?;
            assert_eq!(
                inspect_cache_inventory(&config, &cache, &cancel).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read(&path)?, bytes);
            cancel.store(true, Ordering::Relaxed);
            assert_eq!(
                inspect_cache_inventory(&config, &cache, &cancel).unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn cache_maintenance_pack_barrier() -> io::Result<()> {
        use super::super::maintenance_lock::exclusive_packs;
        let root = std::env::temp_dir().join(format!("mav-pack-barrier-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let playlist = PlaylistId::new();
            let cancel = AtomicBool::new(false);
            let writer = Pack::open(&root, playlist)?;
            assert_eq!(exclusive_packs(&root).unwrap_err().kind(), io::ErrorKind::WouldBlock);
            drop(writer);
            let reader = Pack::open_for_browse(&root, playlist, &cancel)?;
            assert_eq!(exclusive_packs(&root).unwrap_err().kind(), io::ErrorKind::WouldBlock);
            drop(reader);
            let guard = exclusive_packs(&root)?;
            assert_eq!(Pack::open(&root, playlist).err().unwrap().kind(), io::ErrorKind::WouldBlock);
            assert_eq!(
                Pack::open_for_browse(&root, playlist, &cancel).err().unwrap().kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(
                Pack::inspect_accounting(&root, playlist, &Default::default(), &cancel).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            drop(guard);
            assert!(Pack::open(&root, playlist).is_ok());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn pack_profile_legacy_selection_and_resolution_identity() -> io::Result<()> {
        let legacy = serde_json::json!({"path": "offline.mp4", "stream": 0, "count": 20, "target": 5.0});
        let selection: Selection = serde_json::from_value(legacy).unwrap();
        assert_eq!(selection.spec(), crate::engine::thumbnails::ThumbnailSpec::standard(0, 20));
        let high = Selection { width: 640, height: 360, ..selection.clone() };
        let roundtrip: Selection = serde_json::from_value(serde_json::to_value(&high).unwrap()).unwrap();
        assert_eq!(roundtrip, high);
        assert_ne!(selection, high);
        let root = std::env::temp_dir().join(format!("mav-pack-profile-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let playlist = PlaylistId::new();
            let item = PlaylistItemId::new();
            let mut pack = Pack::open(&root, playlist)?;
            pack.append(item, selection.clone(), 5.0, b"standard jpeg")?;
            assert!(pack.contains(item, &selection));
            assert!(!pack.contains(item, &high));
            assert!(pack.read(item, &high)?.is_none());
            pack.append(item, high.clone(), 5.0, b"high jpeg")?;
            drop(pack);
            let mut pack = Pack::open(&root, playlist)?;
            assert_eq!(pack.browse_selection(item, &high.path), Some(high.clone()));
            assert_eq!(pack.read(item, &high)?, Some((5.0, b"high jpeg".to_vec())));
            assert!(pack.read(item, &selection)?.is_none());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn pack_compatible_profile_preserves_actual_recipe_and_target() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-pack-compatible-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let item = PlaylistItemId::new();
            let mut pack = Pack::open(&root, PlaylistId::new())?;
            let requested = Selection {
                path: root.join("offline.mp4"),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let rich = Selection { count: 80, width: 640, height: 360, ..requested.clone() };
            pack.append(item, rich.clone(), 5.0, b"jpeg")?;
            assert_eq!(pack.compatible_selection(item, &requested), Some(rich.clone()));
            assert_eq!(pack.read(item, &rich)?, Some((5.0, b"jpeg".to_vec())));
            for incompatible in [
                Selection { target: 6.0, ..requested.clone() },
                Selection { stream: 1, ..requested.clone() },
                Selection { count: 0, ..requested.clone() },
                Selection { count: 1, ..requested.clone() },
                Selection { count: 120, ..requested.clone() },
                Selection { path: root.join("other.mp4"), ..requested.clone() },
            ] {
                assert!(pack.compatible_selection(item, &incompatible).is_none());
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }

    #[test]
    fn packed_jpeg_roundtrip_and_partial_tail() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-pack-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let playlist = PlaylistId::new();
            let item = PlaylistItemId::new();
            let other = PlaylistItemId::new();
            let selection = Selection {
                path: "unavailable.mp4".into(),
                stream: 0,
                count: 20,
                width: 240,
                height: 135,
                frame_sampling: FrameSampling::Fast,
                target: 5.0,
            };
            let mut pack = Pack::open(&root, playlist)?;
            pack.append(item, selection.clone(), 4.0, b"first jpeg")?;
            pack.append(other, selection.clone(), 6.0, b"other jpeg")?;
            pack.append(item, selection.clone(), 5.0, b"new jpeg")?;
            assert!(Pack::open(&root, playlist).is_err());
            let end = pack.end;
            pack.file.seek(SeekFrom::End(0))?;
            pack.file.write_all(&[1, 2, 3])?;
            drop(pack);
            let mut pack = Pack::open(&root, playlist)?;
            assert_eq!(pack.file.metadata()?.len(), end);
            assert_eq!(pack.read(item, &selection)?, Some((5.0, b"new jpeg".to_vec())));
            assert_eq!(pack.read(other, &selection)?, Some((6.0, b"other jpeg".to_vec())));
            assert!(pack.read(item, &Selection { target: 9.0, ..selection.clone() })?.is_none());
            pack.invalidate_path(&selection.path)?;
            drop(pack);
            let mut pack = Pack::open(&root, playlist)?;
            assert!(pack.read(item, &selection)?.is_none());
            assert!(pack.read(other, &selection)?.is_none());
            Ok(())
        })();
        let _ = fs::remove_dir_all(root);
        result
    }
}
