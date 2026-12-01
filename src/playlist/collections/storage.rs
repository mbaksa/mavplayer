//! Individual playlist files. All mutations and recovery require exclusive
//! ownership of the collection; acquiring that lock belongs to the caller.
//! A durable pending manifest is the commit intent for the two-file write.

use super::summary::SummaryOrigin;
use super::{CollectionId, CollectionPaths, PlaylistEntry, PlaylistId, PlaylistManifest};
use crate::engine::MediaSource;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn conflict(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, message)
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    let directory = fs::File::open(path)?;
    loop {
        match directory.sync_all() {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

// Windows has no portable directory fsync equivalent. Request write-through
// when publishing a file instead; this does not cover directory creation or deletion.
#[cfg(windows)]
pub(crate) fn rename_durable(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
        let name = path.file_name().ok_or_else(|| invalid("Missing transaction filename"))?;
        let parent = path.parent().ok_or_else(|| invalid("Missing transaction directory"))?;
        let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        // Canonicalize only the parent, not the file being renamed. This also
        // supplies the Windows extended-length prefix for long local/UNC paths.
        let absolute = fs::canonicalize(parent)?.join(name);
        let mut wide: Vec<u16> = absolute.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(invalid("Transaction path contains a null character"));
        }
        wide.push(0);
        Ok(wide)
    }

    let source = wide_path(source)?;
    let destination = wide_path(destination)?;
    // SAFETY: both buffers are null-terminated and remain alive for the call.
    // Do not allow a cross-volume copy/delete fallback.
    let result = unsafe {
        MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
    };
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(not(windows))]
pub(crate) fn rename_durable(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

// Recheck existing ancestors as well: a previous creation may have succeeded
// before its parent synchronization failed (including across process restarts).
pub(crate) fn create_dir_all_durable(path: &Path) -> io::Result<()> {
    create_dir_all_durable_with(path, &mut sync_directory)
}

fn create_dir_all_durable_with(
    path: &Path,
    sync: &mut impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let exists = match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => true,
        Ok(_) => return Err(invalid("Transaction directory is not a directory")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    let Some(parent) = path.parent() else {
        return if exists { Ok(()) } else { Err(invalid("Missing transaction directory parent")) };
    };
    create_dir_all_durable_with(parent, sync)?;
    if !exists {
        match fs::create_dir(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(err) => return Err(err),
        }
    }
    sync(if parent.as_os_str().is_empty() { Path::new(".") } else { parent })
}

// A matching existing receipt may have been published before a failed sync.
// Never acknowledge it to another owner until its directory is durable again.
pub(crate) fn sync_existing_receipt(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| invalid("Missing receipt directory"))?;
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    create_dir_all_durable(parent)?;
    sync_directory(parent)
}

// F_FULLFSYNC asks macOS to flush the storage device's write cache as well.
// Some filesystems (including network mounts) do not implement this command.
#[cfg(target_os = "macos")]
fn sync_transaction_file(file: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    loop {
        // SAFETY: the descriptor belongs to a live File; the command ignores arg.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC, 0) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if full_sync_unsupported(&err) {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                log::warn!("Full storage synchronization unavailable ({err}); using fsync on unsupported filesystems");
            });
            return file.sync_all();
        }
        return Err(err);
    }
}

#[cfg(target_os = "macos")]
fn full_sync_unsupported(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ENOTSUP) | Some(libc::ENOTTY) | Some(libc::EINVAL) | Some(libc::ENOSYS))
}

#[cfg(not(target_os = "macos"))]
fn sync_transaction_file(file: &fs::File) -> io::Result<()> {
    file.sync_all()
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| invalid("Missing playlist directory"))?;
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    create_dir_all_durable(parent)?;
    let temp = parent.join(format!(".playlist-{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    let written = file.write_all(bytes).and_then(|_| sync_transaction_file(&file));
    drop(file);
    let published = written.and_then(|_| rename_durable(&temp, path));
    if let Err(err) = published {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    sync_directory(parent).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("File replaced at '{}', but directory synchronization failed: {err}", path.display()),
        )
    })
}

// The M3U representation must never silently omit or split an entry. Relative
// local sources must be made absolute by the caller before storing a manifest.
fn source_line(source: &MediaSource) -> io::Result<String> {
    let line = match source {
        MediaSource::File(path) => {
            if !path.is_absolute() {
                return Err(invalid("Internal playlists require absolute media paths"));
            }
            path.to_str().ok_or_else(|| invalid("Media path is not UTF-8"))?.to_owned()
        }
        _ => source.key(),
    };
    if line.is_empty() || line.trim() != line || line.starts_with('#') || line.contains(['\r', '\n', '\0']) {
        return Err(invalid("Media source cannot be represented in M3U8"));
    }
    if matches!(source, MediaSource::Url(_)) && !line.contains("://") {
        return Err(invalid("URL cannot be represented in M3U8"));
    }
    Ok(line)
}

pub(super) fn render_m3u(manifest: &PlaylistManifest) -> io::Result<Vec<u8>> {
    let mut text = String::from("#EXTM3U\n");
    for entry in &manifest.entries {
        let line = source_line(&entry.source)?;
        if let Some(title) = &entry.custom_title {
            text.push_str(&format!("#EXTINF:-1,{}\n", title.replace(['\r', '\n', '\0'], " ")));
        }
        text.push_str(&line);
        text.push('\n');
    }
    Ok(text.into_bytes())
}

fn m3u_lines(bytes: &[u8]) -> io::Result<Vec<&str>> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("Playlist is not UTF-8"))?;
    let text = text.trim_start_matches('\u{feff}');
    if text.contains('\0') || text.lines().any(|line| line.trim_start().starts_with("#EXT-X-")) {
        return Err(invalid("Invalid internal playlist or HLS manifest"));
    }
    let lines: Vec<_> = text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
    if lines.is_empty() && !text.lines().any(|line| line.trim() == "#EXTM3U") {
        return Err(invalid("Empty playlist without an M3U header"));
    }
    Ok(lines)
}

// Do not probe a path or require that its drive is online when reconciling.
fn new_source(line: &str, base: &Path) -> io::Result<MediaSource> {
    if let Some(path) = super::super::file_uri_path(line) {
        if !path.is_absolute() {
            return Err(invalid("File URI is not an absolute path"));
        }
        return Ok(MediaSource::File(path));
    }
    for (prefix, dvd) in [("dvd://", true), ("cdda://", false)] {
        if let Some(rest) = line.strip_prefix(prefix) {
            let (number, path) = rest.split_once('/').ok_or_else(|| invalid("Invalid disc source"))?;
            let number = number.parse::<u32>().map_err(|_| invalid("Invalid disc track or title"))?;
            if path.is_empty() {
                return Err(invalid("Missing disc path"));
            }
            return Ok(if dvd {
                MediaSource::Dvd { path: path.into(), title: number, angle: 1 }
            } else {
                MediaSource::Cd { device: path.into(), track: number }
            });
        }
    }
    let path = Path::new(line);
    if path.is_absolute() {
        return Ok(MediaSource::File(path.to_owned()));
    }
    if line.contains("://") {
        return Ok(MediaSource::Url(line.into()));
    }
    Ok(MediaSource::File(std::path::absolute(base.join(path))?))
}

// External M3U edits own the source sequence, JSON owns item-specific data.
// A duplicate source has no occurrence identity in ordinary M3U, so refuse
// ambiguous edits instead of guessing which occurrence gets a custom title.
fn reconcile(manifest: &mut PlaylistManifest, bytes: &[u8], base: &Path) -> io::Result<bool> {
    let old_lines: Vec<_> =
        manifest.entries.iter().map(|entry| source_line(&entry.source)).collect::<io::Result<_>>()?;
    let new_lines = m3u_lines(bytes)?;
    if old_lines.iter().map(String::as_str).eq(new_lines.iter().copied()) {
        return Ok(false);
    }
    let mut old: HashMap<&str, Vec<&PlaylistEntry>> = HashMap::new();
    for (line, entry) in old_lines.iter().zip(&manifest.entries) {
        old.entry(line.as_str()).or_default().push(entry);
    }
    // A relative path or file URI may refer to exactly the same absolute
    // path. Resolve it lexically, without accessing the media filesystem.
    let normalized = new_lines
        .iter()
        .map(|&line| {
            if old.contains_key(line) {
                Ok((line.to_owned(), None))
            } else {
                let source = new_source(line, base)?;
                Ok((source_line(&source)?, Some(source)))
            }
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut counts = HashMap::new();
    for (line, _) in &normalized {
        *counts.entry(line.as_str()).or_insert(0usize) += 1;
    }
    for (line, entries) in &old {
        if let Some(&count) = counts.get(*line) {
            if entries.len() != 1 || count != 1 {
                return Err(invalid("Ambiguous external edit of duplicate playlist entries"));
            }
        }
    }
    drop(counts);
    let entries: Vec<_> = normalized
        .into_iter()
        .map(|(line, source)| match old.get(line.as_str()) {
            Some(entries) => Ok((*entries[0]).clone()),
            None => source.map(PlaylistEntry::new).ok_or_else(|| invalid("Missing playlist source")),
        })
        .collect::<io::Result<_>>()?;
    manifest.entries = entries;
    if manifest.current.is_some_and(|id| !manifest.entries.iter().any(|entry| entry.id == id)) {
        manifest.current = None;
        manifest.position = None;
    }
    manifest.validate().map_err(invalid)?;
    Ok(true)
}

#[derive(Debug)]
pub(crate) struct LoadedPlaylist {
    pub manifest: PlaylistManifest,
    pub externally_edited: bool,
    pub(crate) summary_origin: Option<SummaryOrigin>,
    // Exact bytes are an optimistic revision check, including edits made by
    // programs that don't understand our JSON revision counter.
    original_json: Vec<u8>,
    original_m3u: Vec<u8>,
}

impl LoadedPlaylist {
    pub(crate) fn same_disk_version(&self, other: &Self) -> bool {
        self.original_json == other.original_json && self.original_m3u == other.original_m3u
    }
}

pub(crate) struct PlaylistStore {
    id: PlaylistId,
    json: PathBuf,
    m3u: PathBuf,
    pending: PathBuf,
}

impl PlaylistStore {
    pub fn new(paths: &CollectionPaths, collection: CollectionId, playlist: PlaylistId) -> Self {
        let json = paths.playlist_manifest(collection, playlist);
        let m3u = paths.playlist_m3u8(collection, playlist);
        let pending = json.with_extension("pending.json");
        Self { id: playlist, json, m3u, pending }
    }

    #[allow(dead_code)] // Used by the Collection panel summary cache.
    pub(super) fn summary_id(&self) -> PlaylistId {
        self.id
    }

    pub(super) fn summary_origin(&self) -> Option<SummaryOrigin> {
        SummaryOrigin::capture(&self.json)
    }

    fn checked_manifest(&self, bytes: &[u8]) -> io::Result<PlaylistManifest> {
        let manifest: PlaylistManifest = serde_json::from_slice(bytes)?;
        self.validate(&manifest)?;
        Ok(manifest)
    }

    fn validate(&self, manifest: &PlaylistManifest) -> io::Result<()> {
        manifest.validate().map_err(invalid)?;
        if manifest.id != self.id {
            return Err(invalid("Playlist ID does not match storage path"));
        }
        Ok(())
    }

    fn ensure_no_pending(&self) -> io::Result<()> {
        match fs::metadata(&self.pending) {
            Ok(_) => Err(conflict("Playlist transaction requires recovery")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Read-only loading never modifies the pair or recovers a transaction.
    pub fn load(&self) -> io::Result<LoadedPlaylist> {
        self.ensure_no_pending()?;
        let summary_origin = self.summary_origin();
        let original_json = fs::read(&self.json)?;
        let original_m3u = fs::read(&self.m3u)?;
        self.ensure_no_pending()?;
        if fs::read(&self.json)? != original_json {
            return Err(conflict("Playlist changed while loading; retry"));
        }
        let mut manifest = self.checked_manifest(&original_json)?;
        let externally_edited = reconcile(&mut manifest, &original_m3u, self.m3u.parent().unwrap_or(Path::new(".")))?;
        let summary_origin = summary_origin.filter(SummaryOrigin::is_current);
        Ok(LoadedPlaylist { manifest, externally_edited, summary_origin, original_json, original_m3u })
    }

    /// Create a new pair without overwriting an existing playlist.
    pub fn create(&self, mut manifest: PlaylistManifest) -> io::Result<LoadedPlaylist> {
        self.ensure_no_pending()?;
        if read_optional(&self.json)?.is_some() || read_optional(&self.m3u)?.is_some() {
            return Err(conflict("Playlist already exists"));
        }
        manifest.revision = 1;
        self.commit(manifest)
    }

    /// Save a previously loaded (or created) playlist. On any failure after
    /// writing the intent, recover and reload before attempting another save.
    pub fn save(&self, loaded: &mut LoadedPlaylist) -> io::Result<()> {
        self.ensure_no_pending()?;
        if fs::read(&self.json)? != loaded.original_json || fs::read(&self.m3u)? != loaded.original_m3u {
            return Err(conflict("Playlist changed on disk; reload before saving"));
        }
        let old = self.checked_manifest(&loaded.original_json)?;
        let mut next = loaded.manifest.clone();
        next.revision = old.revision;
        if next == old && !loaded.externally_edited {
            loaded.manifest.revision = old.revision;
            return Ok(());
        }
        next.revision = old.revision.checked_add(1).ok_or_else(|| invalid("Playlist revision overflow"))?;
        *loaded = self.commit(next)?;
        Ok(())
    }

    fn commit(&self, manifest: PlaylistManifest) -> io::Result<LoadedPlaylist> {
        self.validate(&manifest)?;
        let original_m3u = render_m3u(&manifest)?;
        let original_json = serde_json::to_vec_pretty(&manifest)?;
        write_atomic(&self.pending, &original_json)?;
        self.finish(&original_json, &original_m3u)?;
        let summary_origin = self.summary_origin();
        Ok(LoadedPlaylist { manifest, externally_edited: false, summary_origin, original_json, original_m3u })
    }

    fn finish(&self, json: &[u8], m3u: &[u8]) -> io::Result<()> {
        // Position-only and other JSON-only updates need not rewrite M3U.
        if read_optional(&self.m3u)?.as_deref() != Some(m3u) {
            write_atomic(&self.m3u, m3u)?;
        }
        if read_optional(&self.json)?.as_deref() != Some(json) {
            write_atomic(&self.json, json)?;
        }
        finish_pending_manifest(&self.pending, sync_directory)
    }

    /// Roll forward a committed intent after a process crash. Idempotent as
    /// long as the caller holds exclusive collection ownership.
    pub fn recover(&self) -> io::Result<bool> {
        let Some(json) = read_optional(&self.pending)? else { return Ok(false) };
        let manifest = self.checked_manifest(&json)?;
        if let Some(current) = read_optional(&self.json)? {
            let current = self.checked_manifest(&current)?;
            if current.revision > manifest.revision || (current.revision == manifest.revision && current != manifest) {
                return Err(conflict("Pending transaction conflicts with current playlist revision"));
            }
        }
        let m3u = render_m3u(&manifest)?;
        self.finish(&json, &m3u)?;
        Ok(true)
    }
}

// Both playlist files and the intent share a directory. Even when recovery
// finds matching bytes, a previous rename may not have been synchronized.
fn finish_pending_manifest(pending: &Path, sync: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    let parent = pending.parent().unwrap_or(Path::new("."));
    sync(parent)?;
    fs::remove_file(pending)?;
    sync(parent).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("Playlist saved, but synchronization after removing its transaction record failed: {err}"),
        )
    })
}

// A collection-wide intent coordinates both playlist pairs. Exact before/after
// bytes allow recovery of a partially written pair without overwriting edits.
#[derive(serde::Serialize, serde::Deserialize)]
struct MovePair {
    id: PlaylistId,
    before_json: Vec<u8>,
    before_m3u: Vec<u8>,
    after_json: Vec<u8>,
    after_m3u: Vec<u8>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MoveIntent {
    version: u32,
    transaction: Uuid,
    pairs: [MovePair; 2],
}

fn move_path(paths: &CollectionPaths, collection: CollectionId) -> PathBuf {
    paths.collection_dir(collection).join("move.pending.json")
}

pub(crate) fn recover_move(paths: &CollectionPaths, collection: CollectionId, read_only: bool) -> io::Result<()> {
    let path = move_path(paths, collection);
    let Some(bytes) = read_optional(&path)? else { return Ok(()) };
    if read_only {
        return Err(conflict("Collection move requires writable recovery"));
    }
    let intent: MoveIntent = serde_json::from_slice(&bytes)?;
    if intent.version != 1 || intent.transaction.is_nil() || intent.pairs[0].id == intent.pairs[1].id {
        return Err(invalid("Invalid move intent"));
    }
    // Validate every participant before touching either one.
    let mut manifests = Vec::with_capacity(2);
    for pair in &intent.pairs {
        let store = PlaylistStore::new(paths, collection, pair.id);
        store.ensure_no_pending()?;
        let before = store.checked_manifest(&pair.before_json)?;
        let after = store.checked_manifest(&pair.after_json)?;
        if before.revision.checked_add(1) != Some(after.revision) || render_m3u(&after)? != pair.after_m3u {
            return Err(invalid("Invalid move revision or M3U"));
        }
        manifests.push((before, after));
        for (file, before, after) in
            [(&store.json, &pair.before_json, &pair.after_json), (&store.m3u, &pair.before_m3u, &pair.after_m3u)]
        {
            let current = fs::read(file)?;
            if &current != before && &current != after {
                return Err(conflict("Move conflicts with newer playlist data"));
            }
        }
    }
    let (dst_before, dst_after) = &manifests[0];
    let (src_before, src_after) = &manifests[1];
    let remaining: std::collections::HashSet<_> = src_after.entries.iter().map(|entry| entry.id).collect();
    let mut expected_dst = dst_before.clone();
    expected_dst.revision = dst_after.revision;
    expected_dst.entries.extend(src_before.entries.iter().filter(|entry| !remaining.contains(&entry.id)).cloned());
    let mut expected_src = src_before.clone();
    expected_src.revision = src_after.revision;
    expected_src.entries.retain(|entry| remaining.contains(&entry.id));
    // Playback position may have been updated since the source was saved.
    expected_src.current = src_after.current;
    expected_src.position = src_after.position;
    if expected_dst != *dst_after || expected_src != *src_after || src_before.entries.len() == src_after.entries.len() {
        return Err(invalid("Move intent does not preserve playlist items"));
    }
    // Destination is always first. Source removal follows durable publication.
    for pair in &intent.pairs {
        let store = PlaylistStore::new(paths, collection, pair.id);
        for (file, after) in [(&store.m3u, &pair.after_m3u), (&store.json, &pair.after_json)] {
            if fs::read(file)? != *after {
                write_atomic(file, after)?;
            }
        }
        // A previous attempt may have renamed a file but failed to sync its directory.
        sync_directory(store.json.parent().unwrap_or(Path::new(".")))?;
    }
    fs::remove_file(&path)?;
    sync_directory(path.parent().unwrap_or(Path::new(".")))
}

pub(crate) fn move_items_transaction(
    paths: &CollectionPaths,
    collection: CollectionId,
    destination: &LoadedPlaylist,
    source: &LoadedPlaylist,
    mut destination_next: PlaylistManifest,
    mut source_next: PlaylistManifest,
) -> io::Result<()> {
    let path = move_path(paths, collection);
    if read_optional(&path)?.is_some() {
        return Err(conflict("Previous move requires recovery"));
    }
    fn pair(
        paths: &CollectionPaths,
        collection: CollectionId,
        loaded: &LoadedPlaylist,
        next: &mut PlaylistManifest,
    ) -> io::Result<MovePair> {
        let store = PlaylistStore::new(paths, collection, loaded.manifest.id);
        store.ensure_no_pending()?;
        if loaded.externally_edited
            || fs::read(&store.json)? != loaded.original_json
            || fs::read(&store.m3u)? != loaded.original_m3u
        {
            return Err(conflict("Playlist changed on disk; reload before moving"));
        }
        next.revision = loaded.manifest.revision.checked_add(1).ok_or_else(|| invalid("Playlist revision overflow"))?;
        store.validate(next)?;
        Ok(MovePair {
            id: next.id,
            before_json: loaded.original_json.clone(),
            before_m3u: loaded.original_m3u.clone(),
            after_json: serde_json::to_vec_pretty(next)?,
            after_m3u: render_m3u(next)?,
        })
    }
    let intent = MoveIntent {
        version: 1,
        transaction: Uuid::new_v4(),
        pairs: [
            pair(paths, collection, destination, &mut destination_next)?,
            pair(paths, collection, source, &mut source_next)?,
        ],
    };
    write_atomic(&path, &serde_json::to_vec(&intent)?)?;
    recover_move(paths, collection, false)
}

// A single cross-collection intent lives outside either participant. Both
// collection locks must be held before publishing or replaying it.
#[derive(serde::Serialize, serde::Deserialize)]
struct PlaylistMoveIntent {
    version: u32,
    transaction: Uuid,
    source_before: super::CollectionManifest,
    source_after: super::CollectionManifest,
    destination_before: super::CollectionManifest,
    destination_after: super::CollectionManifest,
    playlist: PlaylistId,
    source_json: Vec<u8>,
    source_m3u: Vec<u8>,
    destination_json: Vec<u8>,
    destination_m3u: Vec<u8>,
}

fn playlist_move_path(paths: &CollectionPaths) -> PathBuf {
    paths.index().with_file_name("playlist-move.pending.json")
}

fn playlist_move_lock(paths: &CollectionPaths) -> io::Result<fs::File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.index().with_file_name("playlist-move.lock"))?;
    file.try_lock().map_err(|err| io::Error::other(format!("Playlist transfer busy: {err}")))?;
    Ok(file)
}

/// Must be called while holding the shared playlist transfer lock.
/// A journal is evidence even if it is empty, malformed or unreadable.
pub(crate) fn ensure_global_transfer_idle(paths: &CollectionPaths) -> io::Result<()> {
    if global_transfer_journal_count(paths)? != 0 {
        return Err(conflict("A previous transfer requires recovery"));
    }
    Ok(())
}

fn global_transfer_journal_count(paths: &CollectionPaths) -> io::Result<usize> {
    let mut count = 0;
    for name in ["playlist-move.pending.json", "item-move.pending.json", "restore-compensation.pending.json"] {
        if paths.index().with_file_name(name).try_exists()? {
            count += 1;
        }
    }
    Ok(count)
}

/// Do not choose an arbitrary recovery order for overlapping global intents.
/// The caller must hold the shared playlist transfer lock.
pub(crate) fn ensure_global_transfer_recovery_unambiguous(paths: &CollectionPaths) -> io::Result<()> {
    if global_transfer_journal_count(paths)? > 1 {
        return Err(conflict("Multiple unfinished transfers require recovery"));
    }
    Ok(())
}

fn finish_playlist_move(paths: &CollectionPaths, intent: &PlaylistMoveIntent) -> io::Result<()> {
    let source = intent.source_before.id;
    let destination = intent.destination_before.id;
    let id = intent.playlist;
    if intent.version != 1
        || intent.transaction.is_nil()
        || source == destination
        || intent.source_after.id != source
        || intent.destination_after.id != destination
        || !intent.source_before.playlist_order.contains(&id)
        || intent.destination_before.playlist_order.contains(&id)
    {
        return Err(invalid("Invalid playlist transfer intent"));
    }
    let mut expected_source = intent.source_before.clone();
    expected_source.playlist_order.retain(|entry| *entry != id);
    if expected_source.active_playlist == Some(id) {
        expected_source.active_playlist = expected_source.playlist_order.first().copied();
    }
    let mut expected_destination = intent.destination_before.clone();
    // A reverse move can insert at the original position, not just append.
    let destination_index = intent
        .destination_after
        .playlist_order
        .iter()
        .position(|entry| *entry == id)
        .filter(|index| *index <= expected_destination.playlist_order.len())
        .ok_or_else(|| invalid("Invalid playlist transfer manifests"))?;
    expected_destination.playlist_order.insert(destination_index, id);
    if expected_source.playlist_order.is_empty()
        || expected_source != intent.source_after
        || expected_destination != intent.destination_after
    {
        return Err(invalid("Invalid playlist transfer manifests"));
    }
    let src = PlaylistStore::new(paths, source, id);
    let dst = PlaylistStore::new(paths, destination, id);
    src.ensure_no_pending()?;
    dst.ensure_no_pending()?;
    let original = src.checked_manifest(&intent.source_json)?;
    let moved = dst.checked_manifest(&intent.destination_json)?;
    let mut expected = original.clone();
    expected.name = moved.name.clone();
    expected.revision = original.revision.checked_add(1).ok_or_else(|| invalid("Playlist revision overflow"))?;
    if expected != moved || render_m3u(&moved)? != intent.destination_m3u {
        return Err(conflict("Playlist transfer conflicts with source data"));
    }
    for (before, after) in
        [(&intent.source_before, &intent.source_after), (&intent.destination_before, &intent.destination_after)]
    {
        before.validate().map_err(invalid)?;
        after.validate().map_err(invalid)?;
        let current: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(before.id))?)?;
        if current != *before && current != *after {
            return Err(conflict("Playlist transfer conflicts with collection data"));
        }
    }
    let source_current: super::CollectionManifest =
        serde_json::from_slice(&fs::read(paths.collection_manifest(source))?)?;
    for (path, bytes) in [(&src.json, &intent.source_json), (&src.m3u, &intent.source_m3u)] {
        match read_optional(path)? {
            Some(current) if current == *bytes => {}
            None if source_current == intent.source_after => {}
            _ => return Err(conflict("Playlist transfer conflicts with source files")),
        }
    }
    for (path, bytes) in [(&dst.json, &intent.destination_json), (&dst.m3u, &intent.destination_m3u)] {
        if let Some(current) = read_optional(path)?
            && current != *bytes
        {
            return Err(conflict("Playlist transfer destination already exists"));
        }
    }
    // Publish the destination pair and membership before removing source
    // membership. Remove source files only after both manifests are durable.
    for (path, bytes) in [(&dst.m3u, &intent.destination_m3u), (&dst.json, &intent.destination_json)] {
        if read_optional(path)?.as_ref() != Some(bytes) {
            write_atomic(path, bytes)?;
        }
    }
    sync_directory(dst.json.parent().unwrap_or(Path::new(".")))?;
    sync_directory(&paths.collection_dir(destination))?;
    for manifest in [&intent.destination_after, &intent.source_after] {
        write_atomic(&paths.collection_manifest(manifest.id), &serde_json::to_vec_pretty(manifest)?)?;
    }
    for path in [&src.json, &src.m3u] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    sync_directory(src.json.parent().unwrap_or(Path::new(".")))?;
    let path = playlist_move_path(paths);
    fs::remove_file(&path)?;
    sync_directory(path.parent().unwrap_or(Path::new(".")))
}

pub(crate) fn recover_playlist_move(
    paths: &CollectionPaths,
    collection: CollectionId,
    read_only: bool,
) -> io::Result<()> {
    let _guard = playlist_move_lock(paths)?;
    ensure_global_transfer_recovery_unambiguous(paths)?;
    let Some(bytes) = read_optional(&playlist_move_path(paths))? else { return Ok(()) };
    let intent: PlaylistMoveIntent = serde_json::from_slice(&bytes)?;
    let other = if collection == intent.source_before.id {
        intent.destination_before.id
    } else if collection == intent.destination_before.id {
        intent.source_before.id
    } else {
        return Ok(());
    };
    if read_only {
        return Err(conflict("Playlist transfer requires writable recovery"));
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.collection_dir(other).join("collection.lock"))?;
    lock.try_lock()
        .map_err(|err| io::Error::other(format!("Playlist transfer recovery requires both collections: {err}")))?;
    finish_playlist_move(paths, &intent)
}

pub(crate) fn move_playlist_transaction(
    paths: &CollectionPaths,
    source: &super::CollectionManifest,
    destination: &super::CollectionManifest,
    loaded: &LoadedPlaylist,
    name: String,
    destination_index: usize,
) -> io::Result<(super::CollectionManifest, super::CollectionManifest, LoadedPlaylist, Uuid)> {
    let _guard = playlist_move_lock(paths)?;
    let path = playlist_move_path(paths);
    ensure_global_transfer_idle(paths)?;
    let id = loaded.manifest.id;
    let src = PlaylistStore::new(paths, source.id, id);
    let dst = PlaylistStore::new(paths, destination.id, id);
    src.ensure_no_pending()?;
    dst.ensure_no_pending()?;
    if fs::read(&src.json)? != loaded.original_json
        || fs::read(&src.m3u)? != loaded.original_m3u
        || loaded.externally_edited
        || read_optional(&dst.json)?.is_some()
        || read_optional(&dst.m3u)?.is_some()
    {
        return Err(conflict("Playlist changed on disk or destination files already exist"));
    }
    for manifest in [source, destination] {
        let current: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(manifest.id))?)?;
        if current != *manifest {
            return Err(conflict("Collection changed on disk; reopen before moving"));
        }
    }
    let mut source_after = source.clone();
    source_after.playlist_order.retain(|entry| *entry != id);
    if source_after.active_playlist == Some(id) {
        source_after.active_playlist = source_after.playlist_order.first().copied();
    }
    let mut destination_after = destination.clone();
    if destination_index > destination_after.playlist_order.len() {
        return Err(invalid("The destination playlist position is no longer available"));
    }
    destination_after.playlist_order.insert(destination_index, id);
    source_after.validate().map_err(invalid)?;
    destination_after.validate().map_err(invalid)?;
    if source_after.playlist_order.is_empty() || !source.playlist_order.contains(&id) || source.id == destination.id {
        return Err(invalid("Invalid playlist transfer"));
    }
    let mut manifest = loaded.manifest.clone();
    manifest.name = name;
    manifest.revision = manifest.revision.checked_add(1).ok_or_else(|| invalid("Playlist revision overflow"))?;
    dst.validate(&manifest)?;
    let intent = PlaylistMoveIntent {
        version: 1,
        transaction: Uuid::new_v4(),
        source_before: source.clone(),
        source_after,
        destination_before: destination.clone(),
        destination_after,
        playlist: id,
        source_json: loaded.original_json.clone(),
        source_m3u: loaded.original_m3u.clone(),
        destination_json: serde_json::to_vec_pretty(&manifest)?,
        destination_m3u: render_m3u(&manifest)?,
    };
    write_atomic(&path, &serde_json::to_vec(&intent)?)?;
    finish_playlist_move(paths, &intent)?;
    Ok((intent.source_after, intent.destination_after, dst.load()?, intent.transaction))
}

// Cross-collection item compensation keeps both existing playlist pairs intact.
// Both collection ownership locks must be held by the caller when publishing.
#[derive(serde::Serialize, serde::Deserialize)]
struct CrossItemMoveIntent {
    version: u32,
    transaction: Uuid,
    collections: [CollectionId; 2],
    pairs: [MovePair; 2],
}

fn cross_item_move_path(paths: &CollectionPaths) -> PathBuf {
    paths.index().with_file_name("item-move.pending.json")
}

fn validate_cross_item_move(paths: &CollectionPaths, intent: &CrossItemMoveIntent) -> io::Result<()> {
    if intent.version != 1 || intent.transaction.is_nil() || intent.collections[0] == intent.collections[1] {
        return Err(invalid("Invalid cross-collection item move"));
    }
    let mut manifests = Vec::new();
    for (collection, pair) in intent.collections.iter().copied().zip(&intent.pairs) {
        let collection_manifest: super::CollectionManifest =
            serde_json::from_slice(&fs::read(paths.collection_manifest(collection))?)?;
        if collection_manifest.id != collection || !collection_manifest.playlist_order.contains(&pair.id) {
            return Err(conflict("Playlist is no longer in the collection"));
        }
        let store = PlaylistStore::new(paths, collection, pair.id);
        store.ensure_no_pending()?;
        let before = store.checked_manifest(&pair.before_json)?;
        let after = store.checked_manifest(&pair.after_json)?;
        if before.revision.checked_add(1) != Some(after.revision) || render_m3u(&after)? != pair.after_m3u {
            return Err(invalid("Invalid item move revision or M3U"));
        }
        for (file, old, new) in
            [(&store.json, &pair.before_json, &pair.after_json), (&store.m3u, &pair.before_m3u, &pair.after_m3u)]
        {
            let current = fs::read(file)?;
            if &current != old && &current != new {
                return Err(conflict("Item move conflicts with newer playlist data"));
            }
        }
        manifests.push((before, after));
    }
    let (dst_before, dst_after) = &manifests[0];
    let (src_before, src_after) = &manifests[1];
    let remaining: std::collections::HashSet<_> = src_after.entries.iter().map(|e| e.id).collect();
    let moved: HashMap<_, _> =
        src_before.entries.iter().filter(|e| !remaining.contains(&e.id)).map(|e| (e.id, e)).collect();
    let mut expected_src = src_before.clone();
    expected_src.entries.retain(|e| remaining.contains(&e.id));
    expected_src.revision = src_after.revision;
    if expected_src.current.is_some_and(|id| moved.contains_key(&id)) {
        expected_src.current = None;
        expected_src.position = None;
    }
    let mut expected_dst = dst_before.clone();
    expected_dst.revision = dst_after.revision;
    let mut found = std::collections::HashSet::new();
    let mut retained = Vec::new();
    for entry in &dst_after.entries {
        if let Some(original) = moved.get(&entry.id) {
            if *original != entry || !found.insert(entry.id) {
                return Err(invalid("Item move modifies or duplicates transferred items"));
            }
        } else {
            retained.push(entry.clone());
        }
    }
    if moved.is_empty() || found.len() != moved.len() || retained != dst_before.entries || expected_src != *src_after {
        return Err(invalid("Item move does not preserve playlist items"));
    }
    expected_dst.entries = dst_after.entries.clone();
    if expected_dst != *dst_after {
        return Err(invalid("Item move modifies destination metadata"));
    }
    Ok(())
}

fn finish_cross_item_move(paths: &CollectionPaths, intent: &CrossItemMoveIntent) -> io::Result<()> {
    validate_cross_item_move(paths, intent)?;
    for (collection, pair) in intent.collections.iter().copied().zip(&intent.pairs) {
        let store = PlaylistStore::new(paths, collection, pair.id);
        for (file, after) in [(&store.m3u, &pair.after_m3u), (&store.json, &pair.after_json)] {
            if fs::read(file)? != *after {
                write_atomic(file, after)?;
            }
        }
        sync_directory(store.json.parent().unwrap_or(Path::new(".")))?;
    }
    let path = cross_item_move_path(paths);
    fs::remove_file(&path)?;
    sync_directory(path.parent().unwrap_or(Path::new(".")))
}

pub(crate) fn recover_cross_item_move(
    paths: &CollectionPaths,
    collection: CollectionId,
    read_only: bool,
) -> io::Result<()> {
    let _guard = playlist_move_lock(paths)?;
    ensure_global_transfer_recovery_unambiguous(paths)?;
    let Some(bytes) = read_optional(&cross_item_move_path(paths))? else { return Ok(()) };
    let intent: CrossItemMoveIntent = serde_json::from_slice(&bytes)?;
    let Some(index) = intent.collections.iter().position(|id| *id == collection) else { return Ok(()) };
    if read_only || intent.collections[0] == intent.collections[1] {
        return Err(conflict("Item move requires writable recovery in both collections"));
    }
    let other = intent.collections[1 - index];
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.collection_dir(other).join("collection.lock"))?;
    lock.try_lock().map_err(|err| io::Error::other(format!("Item move recovery requires both collections: {err}")))?;
    finish_cross_item_move(paths, &intent)
}

/// Publish a compensating transfer with explicit destination placement.
/// The caller must reload both libraries after any failure once publication begins.
#[allow(dead_code)] // Library/history integration follows separately.
pub(crate) fn cross_item_move_transaction(
    paths: &CollectionPaths,
    destination_collection: CollectionId,
    source_collection: CollectionId,
    destination: &LoadedPlaylist,
    source: &LoadedPlaylist,
    destination_next: PlaylistManifest,
    source_next: PlaylistManifest,
) -> io::Result<Uuid> {
    let _guard = playlist_move_lock(paths)?;
    let path = cross_item_move_path(paths);
    ensure_global_transfer_idle(paths)?;
    fn pair(
        paths: &CollectionPaths,
        collection: CollectionId,
        loaded: &LoadedPlaylist,
        mut next: PlaylistManifest,
    ) -> io::Result<MovePair> {
        let store = PlaylistStore::new(paths, collection, loaded.manifest.id);
        store.ensure_no_pending()?;
        if loaded.externally_edited
            || fs::read(&store.json)? != loaded.original_json
            || fs::read(&store.m3u)? != loaded.original_m3u
        {
            return Err(conflict("Playlist changed on disk; reload before moving"));
        }
        next.revision = loaded.manifest.revision.checked_add(1).ok_or_else(|| invalid("Playlist revision overflow"))?;
        store.validate(&next)?;
        Ok(MovePair {
            id: next.id,
            before_json: loaded.original_json.clone(),
            before_m3u: loaded.original_m3u.clone(),
            after_json: serde_json::to_vec_pretty(&next)?,
            after_m3u: render_m3u(&next)?,
        })
    }
    let intent = CrossItemMoveIntent {
        version: 1,
        transaction: Uuid::new_v4(),
        collections: [destination_collection, source_collection],
        pairs: [
            pair(paths, destination_collection, destination, destination_next)?,
            pair(paths, source_collection, source, source_next)?,
        ],
    };
    validate_cross_item_move(paths, &intent)?;
    write_atomic(&path, &serde_json::to_vec(&intent)?)?;
    finish_cross_item_move(paths, &intent)?;
    Ok(intent.transaction)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
        store: PlaylistStore,
        manifest: PlaylistManifest,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("mavplayer-playlist-test-{}", Uuid::new_v4()));
            let paths = CollectionPaths::new(&root);
            let mut manifest = PlaylistManifest::new("Test playlist".into());
            let mut a = PlaylistEntry::new(MediaSource::File(root.join("Šuma.mp4")));
            a.custom_title = Some("Forest".into());
            manifest.current = Some(a.id);
            manifest.position = Some(12.5);
            manifest.entries = vec![a, PlaylistEntry::new(MediaSource::Url("https://example.com/video".into()))];
            let store = PlaylistStore::new(&paths, CollectionId::new(), manifest.id);
            Self { root, store, manifest }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn move_pair(loaded: &LoadedPlaylist, mut next: PlaylistManifest) -> MovePair {
        next.revision += 1;
        MovePair {
            id: next.id,
            before_json: loaded.original_json.clone(),
            before_m3u: loaded.original_m3u.clone(),
            after_json: serde_json::to_vec_pretty(&next).unwrap(),
            after_m3u: render_m3u(&next).unwrap(),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn transaction_full_sync_fallback_only_for_unsupported_commands() {
        for code in [libc::ENOTSUP, libc::ENOTTY, libc::EINVAL, libc::ENOSYS] {
            assert!(full_sync_unsupported(&io::Error::from_raw_os_error(code)));
        }
        for code in [libc::EIO, libc::ENOSPC, libc::EACCES, libc::EBADF, libc::EINTR] {
            assert!(!full_sync_unsupported(&io::Error::from_raw_os_error(code)));
        }
    }

    #[test]
    fn durable_directory_retry_resyncs_existing_ancestors() {
        let f = Fixture::new();
        let outer = f.root.join("outer");
        let inner = outer.join("inner");
        let mut failed = false;
        let result = create_dir_all_durable_with(&inner, &mut |parent| {
            if parent == f.root && outer.is_dir() {
                failed = true;
                return Err(io::Error::other("simulated directory sync failure"));
            }
            Ok(())
        });
        assert!(result.is_err());
        assert!(failed);
        assert!(outer.is_dir());
        assert!(!inner.exists());
        let mut synced = Vec::new();
        create_dir_all_durable_with(&inner, &mut |parent| {
            synced.push(parent.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(inner.is_dir());
        assert!(synced.ends_with(&[f.root.clone(), outer]));
    }

    #[test]
    fn atomic_write_creates_nested_directories_and_replaces_file() {
        let f = Fixture::new();
        let path = f.root.join("outer").join("inner").join("receipt.json");
        write_atomic(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        write_atomic(&path, b"replacement").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        assert!(write_atomic(&path.join("impossible.json"), b"invalid").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
    }

    #[test]
    fn transaction_rename_preserves_unicode_and_existing_destination_on_failure() {
        let f = Fixture::new();
        let source = f.root.join("zahtjev-čć.json");
        let destination = f.root.join("potvrda-žš.json");
        write_atomic(&source, b"new").unwrap();
        write_atomic(&destination, b"old").unwrap();
        rename_durable(&source, &destination).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(&destination).unwrap(), b"new");
        assert!(rename_durable(&source, &destination).is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"new");
    }

    #[test]
    fn global_transfer_journals_exclude_new_moves_and_overlapping_recovery() {
        let f = Fixture::new();
        let paths = CollectionPaths::new(&f.root);
        let source = super::super::CollectionManifest::new("Source".into());
        let destination = super::super::CollectionManifest::new("Destination".into());
        let loaded = f.store.create(f.manifest.clone()).unwrap();
        let restore = paths.index().with_file_name("restore-compensation.pending.json");
        write_atomic(&restore, b"unfinished restore").unwrap();
        let err = move_playlist_transaction(&paths, &source, &destination, &loaded, "Moved".into(), 0)
            .err()
            .unwrap();
        assert_eq!(err.to_string(), "A previous transfer requires recovery");
        let err = cross_item_move_transaction(
            &paths,
            destination.id,
            source.id,
            &loaded,
            &loaded,
            loaded.manifest.clone(),
            loaded.manifest.clone(),
        )
        .err()
        .unwrap();
        assert_eq!(err.to_string(), "A previous transfer requires recovery");
        assert!(!playlist_move_path(&paths).exists());
        assert!(!cross_item_move_path(&paths).exists());
        assert_eq!(fs::read(&restore).unwrap(), b"unfinished restore");
        for other in [playlist_move_path(&paths), cross_item_move_path(&paths)] {
            write_atomic(&other, b"unfinished move").unwrap();
            for result in [
                recover_playlist_move(&paths, source.id, false),
                recover_cross_item_move(&paths, source.id, false),
                super::super::trash::recover_restore_compensation(&paths, source.id, false),
            ] {
                assert_eq!(result.unwrap_err().to_string(), "Multiple unfinished transfers require recovery");
            }
            assert_eq!(fs::read(&other).unwrap(), b"unfinished move");
            assert_eq!(fs::read(&restore).unwrap(), b"unfinished restore");
            fs::remove_file(other).unwrap();
        }
        fs::remove_file(restore).unwrap();
        let _guard = playlist_move_lock(&paths).unwrap();
        ensure_global_transfer_idle(&paths).unwrap();
        ensure_global_transfer_recovery_unambiguous(&paths).unwrap();
    }

    #[test]
    fn cross_item_move_recovery_at_every_write_boundary() {
        for stage in 0..=4 {
            let f = Fixture::new();
            let paths = CollectionPaths::new(&f.root);
            let mut destination = super::super::CollectionManifest::new("Destination".into());
            let mut source = super::super::CollectionManifest::new("Source".into());
            let mut a_manifest = PlaylistManifest::new("Destination playlist".into());
            a_manifest.entries.push(PlaylistEntry::new(f.manifest.entries[0].source.clone()));
            destination.playlist_order = vec![a_manifest.id];
            destination.active_playlist = Some(a_manifest.id);
            source.playlist_order = vec![f.manifest.id];
            source.active_playlist = Some(f.manifest.id);
            let dst = PlaylistStore::new(&paths, destination.id, a_manifest.id);
            let src = PlaylistStore::new(&paths, source.id, f.manifest.id);
            let a = dst.create(a_manifest).unwrap();
            let b = src.create(f.manifest.clone()).unwrap();
            for manifest in [&destination, &source] {
                write_atomic(&paths.collection_manifest(manifest.id), &serde_json::to_vec_pretty(manifest).unwrap())
                    .unwrap();
            }
            let mut a_next = a.manifest.clone();
            let mut b_next = b.manifest.clone();
            a_next.entries.insert(0, b_next.entries.remove(0));
            b_next.current = None;
            b_next.position = None;
            let intent = CrossItemMoveIntent {
                version: 1,
                transaction: Uuid::new_v4(),
                collections: [destination.id, source.id],
                pairs: [move_pair(&a, a_next.clone()), move_pair(&b, b_next.clone())],
            };
            validate_cross_item_move(&paths, &intent).unwrap();
            let journal = cross_item_move_path(&paths);
            write_atomic(&journal, &serde_json::to_vec(&intent).unwrap()).unwrap();
            let writes = [
                (&dst.m3u, &intent.pairs[0].after_m3u),
                (&dst.json, &intent.pairs[0].after_json),
                (&src.m3u, &intent.pairs[1].after_m3u),
                (&src.json, &intent.pairs[1].after_json),
            ];
            for (file, bytes) in writes.into_iter().take(stage) {
                write_atomic(file, bytes).unwrap();
            }
            assert!(recover_cross_item_move(&paths, source.id, true).is_err());
            recover_cross_item_move(&paths, source.id, false).unwrap();
            recover_cross_item_move(&paths, source.id, false).unwrap();
            assert!(!journal.exists());
            assert_eq!(dst.load().unwrap().manifest.entries, a_next.entries);
            assert_eq!(src.load().unwrap().manifest.entries, b_next.entries);
        }
    }

    #[test]
    fn item_move_recovery_at_every_write_boundary() {
        for stage in 0..=4 {
            let f = Fixture::new();
            let paths = CollectionPaths::new(&f.root);
            let collection = CollectionId::new();
            let mut destination = PlaylistManifest::new("Destination".into());
            destination.entries.push(PlaylistEntry::new(f.manifest.entries[0].source.clone()));
            let dst = PlaylistStore::new(&paths, collection, destination.id);
            let src = PlaylistStore::new(&paths, collection, f.manifest.id);
            let a = dst.create(destination).unwrap();
            let b = src.create(f.manifest.clone()).unwrap();
            let mut a_next = a.manifest.clone();
            let mut b_next = b.manifest.clone();
            a_next.entries.extend(b_next.entries.drain(..));
            b_next.current = None;
            b_next.position = None;
            let intent = MoveIntent {
                version: 1,
                transaction: Uuid::new_v4(),
                pairs: [move_pair(&a, a_next), move_pair(&b, b_next)],
            };
            let journal = move_path(&paths, collection);
            write_atomic(&journal, &serde_json::to_vec(&intent).unwrap()).unwrap();
            let writes = [
                (&dst.m3u, &intent.pairs[0].after_m3u),
                (&dst.json, &intent.pairs[0].after_json),
                (&src.m3u, &intent.pairs[1].after_m3u),
                (&src.json, &intent.pairs[1].after_json),
            ];
            for (file, bytes) in writes.into_iter().take(stage) {
                write_atomic(file, bytes).unwrap();
            }
            assert!(recover_move(&paths, collection, true).is_err());
            assert!(journal.exists());
            recover_move(&paths, collection, false).unwrap();
            recover_move(&paths, collection, false).unwrap();
            assert!(!journal.exists());
            assert_eq!(dst.load().unwrap().manifest.entries, [a.manifest.entries, b.manifest.entries].concat());
            assert!(src.load().unwrap().manifest.entries.is_empty());
            assert_eq!(fs::read(&dst.json).unwrap(), intent.pairs[0].after_json);
            assert_eq!(fs::read(&src.json).unwrap(), intent.pairs[1].after_json);
        }
    }

    #[test]
    fn item_move_recovery_rejects_conflict_and_invalid_intent() {
        let f = Fixture::new();
        let paths = CollectionPaths::new(&f.root);
        let collection = CollectionId::new();
        let destination = PlaylistManifest::new("Destination".into());
        let dst = PlaylistStore::new(&paths, collection, destination.id);
        let src = PlaylistStore::new(&paths, collection, f.manifest.id);
        let a = dst.create(destination).unwrap();
        let b = src.create(f.manifest.clone()).unwrap();
        let mut a_next = a.manifest.clone();
        let mut b_next = b.manifest.clone();
        a_next.entries.push(b_next.entries.pop().unwrap());
        let mut intent = MoveIntent {
            version: 1,
            transaction: Uuid::new_v4(),
            pairs: [move_pair(&a, a_next), move_pair(&b, b_next.clone())],
        };
        let journal = move_path(&paths, collection);
        write_atomic(&journal, &serde_json::to_vec(&intent).unwrap()).unwrap();
        write_atomic(&src.m3u, b"#EXTM3U\nhttps://example.com/new\n").unwrap();
        assert!(recover_move(&paths, collection, false).is_err());
        assert_eq!(fs::read(&dst.json).unwrap(), a.original_json);
        assert_eq!(fs::read(&src.m3u).unwrap(), b"#EXTM3U\nhttps://example.com/new\n");
        assert!(journal.exists());
        write_atomic(&src.m3u, &b.original_m3u).unwrap();
        // A syntactically valid journal must not silently discard an entry.
        b_next.entries.clear();
        b_next.current = None;
        b_next.position = None;
        intent.pairs[1] = move_pair(&b, b_next);
        write_atomic(&journal, &serde_json::to_vec(&intent).unwrap()).unwrap();
        assert!(recover_move(&paths, collection, false).is_err());
        assert_eq!(fs::read(&src.json).unwrap(), b.original_json);
        assert_eq!(fs::read(&dst.json).unwrap(), a.original_json);
        assert!(journal.exists());
    }

    #[test]
    fn playlist_move_recovery_at_every_write_boundary() {
        for (stage, destination_index) in (0..=6).flat_map(|stage| [(stage, 0), (stage, 1)]) {
            let f = Fixture::new();
            let paths = CollectionPaths::new(&f.root);
            let mut source = super::super::CollectionManifest::new("Source".into());
            let mut destination = super::super::CollectionManifest::new("Destination".into());
            let id = f.manifest.id;
            source.playlist_order = vec![id, PlaylistId::new()];
            source.active_playlist = Some(id);
            destination.playlist_order = vec![PlaylistId::new()];
            destination.active_playlist = destination.playlist_order.first().copied();
            let src = PlaylistStore::new(&paths, source.id, id);
            let dst = PlaylistStore::new(&paths, destination.id, id);
            let loaded = src.create(f.manifest.clone()).unwrap();
            let mut moved = loaded.manifest.clone();
            moved.name = "Renamed".into();
            moved.revision += 1;
            let mut source_after = source.clone();
            source_after.playlist_order.remove(0);
            source_after.active_playlist = source_after.playlist_order.first().copied();
            let mut destination_after = destination.clone();
            destination_after.playlist_order.insert(destination_index, id);
            for manifest in [&source, &destination] {
                write_atomic(&paths.collection_manifest(manifest.id), &serde_json::to_vec_pretty(manifest).unwrap())
                    .unwrap();
            }
            let intent = PlaylistMoveIntent {
                version: 1,
                transaction: Uuid::new_v4(),
                source_before: source.clone(),
                source_after,
                destination_before: destination.clone(),
                destination_after,
                playlist: id,
                source_json: loaded.original_json,
                source_m3u: loaded.original_m3u,
                destination_json: serde_json::to_vec_pretty(&moved).unwrap(),
                destination_m3u: render_m3u(&moved).unwrap(),
            };
            let journal = playlist_move_path(&paths);
            write_atomic(&journal, &serde_json::to_vec(&intent).unwrap()).unwrap();
            let writes = [
                (dst.m3u.clone(), intent.destination_m3u.clone()),
                (dst.json.clone(), intent.destination_json.clone()),
                (
                    paths.collection_manifest(destination.id),
                    serde_json::to_vec_pretty(&intent.destination_after).unwrap(),
                ),
                (paths.collection_manifest(source.id), serde_json::to_vec_pretty(&intent.source_after).unwrap()),
            ];
            for (file, bytes) in writes.into_iter().take(stage) {
                write_atomic(&file, &bytes).unwrap();
            }
            if stage >= 5 {
                fs::remove_file(&src.json).unwrap();
            }
            if stage >= 6 {
                fs::remove_file(&src.m3u).unwrap();
            }
            let other_lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(paths.collection_dir(destination.id).join("collection.lock"))
                .unwrap();
            other_lock.try_lock().unwrap();
            assert!(recover_playlist_move(&paths, source.id, false).is_err());
            assert!(journal.exists());
            drop(other_lock);
            assert!(recover_playlist_move(&paths, source.id, true).is_err());
            // Caller owns the current collection, just as Library::open_storage does.
            let current_lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(paths.collection_dir(source.id).join("collection.lock"))
                .unwrap();
            current_lock.try_lock().unwrap();
            recover_playlist_move(&paths, source.id, false).unwrap();
            recover_playlist_move(&paths, source.id, false).unwrap();
            assert!(!journal.exists());
            assert!(!src.json.exists() && !src.m3u.exists());
            assert_eq!(dst.load().unwrap().manifest, moved);
            for expected in [&intent.source_after, &intent.destination_after] {
                let actual: super::super::CollectionManifest =
                    serde_json::from_slice(&fs::read(paths.collection_manifest(expected.id)).unwrap()).unwrap();
                assert_eq!(&actual, expected);
            }
        }
    }

    #[test]
    fn roundtrip_and_internal_reorder_preserve_occurrence_ids() {
        let f = Fixture::new();
        let mut manifest = f.manifest.clone();
        let mut duplicate = PlaylistEntry::new(manifest.entries[0].source.clone());
        duplicate.custom_title = Some("Different title".into());
        let duplicate_id = duplicate.id;
        manifest.entries.push(duplicate);
        let mut loaded = f.store.create(manifest).unwrap();
        assert_eq!(loaded.manifest.revision, 1);
        f.store.save(&mut loaded).unwrap();
        assert_eq!(loaded.manifest.revision, 1);
        assert_eq!(f.store.load().unwrap().manifest, loaded.manifest);
        loaded.manifest.entries.swap(0, 2);
        loaded.manifest.autosave = true;
        f.store.save(&mut loaded).unwrap();
        let restored = f.store.load().unwrap();
        assert_eq!(restored.manifest, loaded.manifest);
        assert_eq!(restored.manifest.revision, 2);
        assert_eq!(restored.manifest.entries[0].id, duplicate_id);
        assert_eq!(restored.manifest.entries[0].custom_title.as_deref(), Some("Different title"));
        assert_eq!(restored.manifest.current, f.manifest.current);
        assert_eq!(restored.manifest.position, Some(12.5));
        assert!(!restored.externally_edited);
        assert!(f.store.create(f.manifest.clone()).is_err());
    }

    #[test]
    fn external_reorder_and_new_entries_preserve_unambiguous_metadata() {
        let f = Fixture::new();
        f.store.create(f.manifest.clone()).unwrap();
        let old = &f.manifest.entries[0];
        let line = source_line(&old.source).unwrap();
        let m3u = format!("\u{feff}#EXTM3U\r\nhttps://example.com/video\r\n{line}\r\nnew.mp4\r\n");
        fs::write(&f.store.m3u, m3u.as_bytes()).unwrap();
        let mut loaded = f.store.load().unwrap();
        assert!(loaded.externally_edited);
        assert_eq!(&loaded.manifest.entries[1], old);
        assert_eq!(loaded.manifest.current, Some(old.id));
        assert_eq!(loaded.manifest.entries[2].source, MediaSource::File(f.store.m3u.parent().unwrap().join("new.mp4")));
        assert_eq!(fs::read(&f.store.m3u).unwrap(), m3u.as_bytes());
        f.store.save(&mut loaded).unwrap();
        assert!(!f.store.load().unwrap().externally_edited);
        assert_eq!(f.store.load().unwrap().manifest, loaded.manifest);
    }

    #[test]
    fn relative_external_path_preserves_existing_item() {
        let f = Fixture::new();
        let mut manifest = f.manifest.clone();
        manifest.entries[0].source = MediaSource::File(f.store.m3u.parent().unwrap().join("clip.mp4"));
        let id = manifest.entries[0].id;
        f.store.create(manifest).unwrap();
        fs::write(&f.store.m3u, "#EXTM3U\nclip.mp4\nhttps://example.com/video\n").unwrap();
        let loaded = f.store.load().unwrap();
        assert!(loaded.externally_edited);
        assert_eq!(loaded.manifest.entries[0].id, id);
        assert_eq!(loaded.manifest.entries[0].custom_title.as_deref(), Some("Forest"));
    }

    #[test]
    fn external_removal_clears_resume_position() {
        let f = Fixture::new();
        f.store.create(f.manifest.clone()).unwrap();
        fs::write(&f.store.m3u, "#EXTM3U\n").unwrap();
        let loaded = f.store.load().unwrap();
        assert!(loaded.externally_edited);
        assert!(loaded.manifest.entries.is_empty());
        assert_eq!(loaded.manifest.current, None);
        assert_eq!(loaded.manifest.position, None);
    }

    #[test]
    fn ambiguous_external_duplicate_edit_is_not_written() {
        let f = Fixture::new();
        let mut manifest = f.manifest.clone();
        let duplicate = PlaylistEntry::new(manifest.entries[0].source.clone());
        manifest.entries.push(duplicate);
        let loaded = f.store.create(manifest).unwrap();
        let line = source_line(&loaded.manifest.entries[0].source).unwrap();
        let m3u = format!("#EXTM3U\n{line}\nhttps://example.com/video\n");
        fs::write(&f.store.m3u, &m3u).unwrap();
        assert_eq!(f.store.load().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&f.store.json).unwrap(), loaded.original_json);
        assert_eq!(fs::read_to_string(&f.store.m3u).unwrap(), m3u);
    }

    #[test]
    fn save_rejects_stale_load_and_external_edits() {
        let f = Fixture::new();
        let mut first = f.store.create(f.manifest.clone()).unwrap();
        let mut stale = f.store.load().unwrap();
        first.manifest.name = "Renamed".into();
        f.store.save(&mut first).unwrap();
        assert!(f.store.save(&mut stale).is_err());
        fs::write(&f.store.m3u, "#EXTM3U\n").unwrap();
        assert!(f.store.save(&mut first).is_err());
        assert!(!f.store.pending.exists());
    }

    #[test]
    fn pending_transaction_recovers_after_only_m3u_was_replaced() {
        let f = Fixture::new();
        let mut next = f.store.create(f.manifest.clone()).unwrap().manifest;
        next.revision += 1;
        next.entries.swap(0, 1);
        let json = serde_json::to_vec_pretty(&next).unwrap();
        write_atomic(&f.store.pending, &json).unwrap();
        write_atomic(&f.store.m3u, &render_m3u(&next).unwrap()).unwrap();
        assert!(f.store.load().is_err());
        assert!(f.store.recover().unwrap());
        assert!(!f.store.recover().unwrap());
        assert_eq!(f.store.load().unwrap().manifest, next);
    }

    #[test]
    fn pending_manifest_sync_failure_preserves_recovery_evidence() {
        let f = Fixture::new();
        let mut next = f.store.create(f.manifest.clone()).unwrap().manifest;
        next.revision += 1;
        next.entries.swap(0, 1);
        let json = serde_json::to_vec_pretty(&next).unwrap();
        write_atomic(&f.store.pending, &json).unwrap();
        write_atomic(&f.store.m3u, &render_m3u(&next).unwrap()).unwrap();
        write_atomic(&f.store.json, &json).unwrap();

        let err = finish_pending_manifest(&f.store.pending, |_| Err(io::Error::other("simulated sync failure")))
            .unwrap_err();
        assert_eq!(err.to_string(), "simulated sync failure");
        assert_eq!(fs::read(&f.store.pending).unwrap(), json);
        assert!(f.store.recover().unwrap());
        assert!(!f.store.recover().unwrap());
        assert_eq!(f.store.load().unwrap().manifest, next);
    }

    #[test]
    fn pending_manifest_sync_failure_after_cleanup_reports_saved_state() {
        let f = Fixture::new();
        let loaded = f.store.create(f.manifest.clone()).unwrap();
        let json = serde_json::to_vec_pretty(&loaded.manifest).unwrap();
        write_atomic(&f.store.pending, &json).unwrap();
        let calls = std::cell::Cell::new(0);
        let err = finish_pending_manifest(&f.store.pending, |parent| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                sync_directory(parent)
            } else {
                Err(io::Error::other("simulated cleanup sync failure"))
            }
        })
        .unwrap_err();
        assert_eq!(calls.get(), 2);
        assert!(err.to_string().contains("Playlist saved"));
        assert!(!f.store.pending.exists());
        assert_eq!(f.store.load().unwrap().manifest, loaded.manifest);
    }

    #[test]
    fn pending_create_recovers_and_corrupt_intent_is_not_overwritten() {
        let f = Fixture::new();
        let mut manifest = f.manifest.clone();
        manifest.revision = 1;
        write_atomic(&f.store.pending, &serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
        assert!(f.store.recover().unwrap());
        assert_eq!(f.store.load().unwrap().manifest, manifest);
        write_atomic(&f.store.pending, b"invalid JSON").unwrap();
        assert!(f.store.recover().is_err());
        assert_eq!(fs::read(&f.store.pending).unwrap(), b"invalid JSON");
    }

    #[test]
    fn disc_source_parameters_survive_json_roundtrip() {
        let f = Fixture::new();
        let mut manifest = f.manifest.clone();
        manifest.entries.push(PlaylistEntry::new(MediaSource::Dvd { path: "/dev/sr0".into(), title: 2, angle: 3 }));
        manifest.entries.push(PlaylistEntry::new(MediaSource::Cd { device: "/dev/sr0".into(), track: 4 }));
        let loaded = f.store.create(manifest).unwrap();
        assert_eq!(f.store.load().unwrap().manifest, loaded.manifest);
    }

    #[test]
    fn invalid_sources_and_hls_are_rejected_without_writing() {
        let f = Fixture::new();
        let mut manifest = f.manifest.clone();
        manifest.entries.push(PlaylistEntry::new(MediaSource::File("relative.mp4".into())));
        assert!(f.store.create(manifest).is_err());
        assert!(!f.store.pending.exists());
        assert!(m3u_lines(b"#EXTM3U\n#EXT-X-VERSION:3\n").is_err());
        assert!(m3u_lines(b"").is_err());
        assert!(m3u_lines(b"\xff").is_err());
    }
}
