//! Compact, disposable playlist summaries. All disk methods are intended for
//! background workers, and never inspect the source media files themselves.

use super::storage::{PlaylistStore, write_atomic};
use super::{PlaylistId, PlaylistManifest};
use crate::engine::{MediaSource, probe};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 64 * 1024;

/// The known subtotal is exact to a microsecond per occurrence. Unknown
/// durations are counted separately, including live or unprobed sources.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlaylistSummary {
    pub id: PlaylistId,
    pub name: String,
    pub item_count: usize,
    pub known_duration_us: u64,
    pub unknown_duration_count: usize,
    pub has_artwork: bool,
}

fn duration_us(seconds: f64) -> Option<u64> {
    let micros = seconds * 1_000_000.0;
    (seconds.is_finite() && seconds >= 0.0 && micros.round() < u64::MAX as f64).then(|| micros.round() as u64)
}

impl PlaylistSummary {
    pub fn unknown(id: PlaylistId, name: String, item_count: usize, has_artwork: bool) -> Self {
        Self { id, name, item_count, known_duration_us: 0, unknown_duration_count: item_count, has_artwork }
    }

    fn valid(&self) -> bool {
        !self.name.trim().is_empty()
            && self.unknown_duration_count <= self.item_count
            && (self.unknown_duration_count < self.item_count || self.known_duration_us == 0)
    }

    pub fn duration_label(&self) -> String {
        if self.item_count != 0 && self.unknown_duration_count == self.item_count {
            return "—".into();
        }
        let seconds = self.known_duration_us / 1_000_000;
        let suffix = if self.unknown_duration_count != 0 { "+" } else { "" };
        format!("{:02}:{:02}:{:02}{suffix}", seconds / 3600, seconds / 60 % 60, seconds % 60)
    }

    fn matches_header(&self, header: &Self) -> bool {
        self.id == header.id
            && self.name == header.name
            && self.item_count == header.item_count
            && self.has_artwork == header.has_artwork
    }
}

/// A short-lived lookup shared across a background batch of playlists. Runtime
/// results can override provisional disk metadata, including a known zero.
/// Duplicate source occurrences still contribute separately to each total.
#[derive(Default)]
pub(crate) struct DurationLookup {
    values: HashMap<MediaSource, Option<f64>>,
}

impl DurationLookup {
    pub fn remember(&mut self, source: MediaSource, duration: Option<f64>) {
        self.values.insert(source, duration.filter(|&seconds| duration_us(seconds).is_some()));
    }

    pub fn get(&mut self, source: &MediaSource) -> Option<f64> {
        self.get_with(source, probe::cached_duration)
    }

    fn get_with(&mut self, source: &MediaSource, read: impl FnOnce(&MediaSource) -> Option<f64>) -> Option<f64> {
        if let Some(duration) = self.values.get(source) {
            return *duration;
        }
        let duration = read(source).filter(|&seconds| duration_us(seconds).is_some());
        self.values.insert(source.clone(), duration);
        duration
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl FileStamp {
    fn read(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::other("Not a regular playlist file"));
        }
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })
    }
}

/// Identity of a stable JSON/M3U8 pair. Including the manifest path prevents a
/// copied or moved playlist with the same UUID from reusing an unrelated record.
/// This is only cache validation, not a replacement for transaction checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SummaryOrigin {
    manifest: PathBuf,
    json: FileStamp,
    m3u: FileStamp,
}

impl SummaryOrigin {
    pub(super) fn capture(manifest: &Path) -> Option<Self> {
        let manifest = std::path::absolute(manifest).ok()?;
        let pending = manifest.with_extension("pending.json");
        let no_pending = || fs::metadata(&pending).is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
        if !no_pending() {
            return None;
        }
        let origin = Self {
            manifest: manifest.clone(),
            json: FileStamp::read(&manifest).ok()?,
            m3u: FileStamp::read(&manifest.with_extension("m3u8")).ok()?,
        };
        no_pending().then_some(origin)
    }

    pub(super) fn is_current(&self) -> bool {
        Self::capture(&self.manifest).as_ref() == Some(self)
    }
}

/// An immutable request for one playlist. A working draft has no origin and
/// cannot overwrite the saved summary. No artwork bytes are copied into it.
#[derive(Clone, Debug)]
pub(crate) struct SummaryRequest {
    header: PlaylistSummary,
    sources: Vec<MediaSource>,
    origin: Option<SummaryOrigin>,
    persist: bool,
}

impl SummaryRequest {
    pub fn new(id: PlaylistId, name: String, has_artwork: bool, sources: Vec<MediaSource>) -> Self {
        Self {
            header: PlaylistSummary::unknown(id, name, sources.len(), has_artwork),
            sources,
            origin: None,
            persist: false,
        }
    }

    pub fn from_manifest(manifest: &PlaylistManifest) -> Self {
        Self::new(
            manifest.id,
            manifest.name.clone(),
            manifest.artwork.is_some(),
            manifest.entries.iter().map(|entry| entry.source.clone()).collect(),
        )
    }

    pub fn with_origin(mut self, origin: Option<SummaryOrigin>, persist: bool) -> Self {
        self.origin = origin;
        self.persist = persist;
        self
    }

    pub fn summarize(&self, mut lookup: impl FnMut(&MediaSource) -> Option<f64>) -> PlaylistSummary {
        let mut summary = self.header.clone();
        for source in &self.sources {
            if let Some(total) = lookup(source)
                .and_then(duration_us)
                .and_then(|duration| summary.known_duration_us.checked_add(duration))
            {
                summary.known_duration_us = total;
                summary.unknown_duration_count -= 1;
            }
        }
        summary
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    origin: SummaryOrigin,
    summary: PlaylistSummary,
}

/// One small JSON record per playlist, outside the authoritative manifests.
/// Corruption, missing files and write errors are cache misses, not data loss.
#[derive(Clone, Debug)]
pub(crate) struct SummaryCache {
    directory: PathBuf,
}

impl Default for SummaryCache {
    fn default() -> Self {
        let root = dirs::cache_dir().map(|p| p.join("mavplayer")).unwrap_or_else(crate::settings::config_dir);
        Self::new(&root)
    }
}

impl SummaryCache {
    pub fn new(cache_root: &Path) -> Self {
        Self { directory: cache_root.join("playlist-summaries").join("v1") }
    }

    fn path(&self, id: PlaylistId) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }

    fn read(&self, id: PlaylistId, origin: &SummaryOrigin) -> Option<PlaylistSummary> {
        let mut bytes = Vec::new();
        File::open(self.path(id)).ok()?.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        let record: Record = serde_json::from_slice(&bytes).ok()?;
        (record.version == VERSION
            && record.summary.id == id
            && record.summary.valid()
            && &record.origin == origin
            && origin.is_current())
        .then_some(record.summary)
    }

    /// Fast path for a stored playlist: only the small summary and filesystem
    /// stamps are read, never the manifest's entries or embedded artwork.
    pub fn read_saved(&self, store: &PlaylistStore) -> Option<PlaylistSummary> {
        self.read(store.summary_id(), &store.summary_origin()?)
    }

    /// Explicit refresh bypasses the aggregate after new metadata arrives.
    /// A caller must use a fresh DurationLookup (or update its runtime values)
    /// when refreshing. No new FFmpeg probe is started by this operation.
    pub fn resolve(
        &self,
        request: &SummaryRequest,
        refresh: bool,
        lookup: impl FnMut(&MediaSource) -> Option<f64>,
    ) -> PlaylistSummary {
        if !refresh
            && let Some(origin) = &request.origin
            && let Some(summary) = self.read(request.header.id, origin)
            && summary.matches_header(&request.header)
        {
            return summary;
        }
        let summary = request.summarize(lookup);
        if request.persist
            && let Some(origin) = &request.origin
            && origin.is_current()
        {
            let result = (|| -> io::Result<()> {
                let bytes =
                    serde_json::to_vec(&Record { version: VERSION, origin: origin.clone(), summary: summary.clone() })?;
                if bytes.len() as u64 <= MAX_BYTES {
                    write_atomic(&self.path(summary.id), &bytes)?;
                }
                Ok(())
            })();
            if let Err(err) = result {
                log::debug!("Playlist summary cache: {err}");
            }
        }
        summary
    }

    /// Build a summary for a playlist not yet loaded by the session. On a hit
    /// this never parses the JSON/M3U8 pair; on a miss load just this playlist.
    pub fn resolve_saved(
        &self,
        store: &PlaylistStore,
        refresh: bool,
        persist: bool,
        lookup: impl FnMut(&MediaSource) -> Option<f64>,
    ) -> io::Result<PlaylistSummary> {
        if !refresh && let Some(summary) = self.read_saved(store) {
            return Ok(summary);
        }
        let loaded = store.load()?;
        let request = SummaryRequest::from_manifest(&loaded.manifest).with_origin(loaded.summary_origin, persist);
        Ok(self.resolve(&request, refresh, lookup))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playlist::collections::{CollectionId, CollectionPaths, PlaylistEntry};

    struct Fixture {
        root: PathBuf,
        store: PlaylistStore,
        cache: SummaryCache,
        manifest: PlaylistManifest,
        paths: CollectionPaths,
        collection: CollectionId,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("mavplayer-summary-{}", uuid::Uuid::new_v4()));
            let paths = CollectionPaths::new(&root);
            let collection = CollectionId::new();
            let mut manifest = PlaylistManifest::new("Test playlist".into());
            // Deliberately nonexistent source: summaries do not touch media.
            let source = MediaSource::File(root.join("offline.mp4"));
            manifest.entries.push(PlaylistEntry::new(source.clone()));
            manifest.entries.push(PlaylistEntry::new(source));
            manifest.entries.push(PlaylistEntry::new(MediaSource::File(root.join("unknown.mp4"))));
            let store = PlaylistStore::new(&paths, collection, manifest.id);
            let cache = SummaryCache::new(&root.join("cache"));
            store.create(manifest.clone()).unwrap();
            Self { root, store, cache, manifest, paths, collection }
        }

        fn build(&self) -> PlaylistSummary {
            self.cache
                .resolve_saved(&self.store, false, true, |source| {
                    (source == &self.manifest.entries[0].source).then_some(50_000.25)
                })
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn summary_counts_duplicates_and_long_durations() {
        let fixture = Fixture::new();
        let summary = fixture.build();
        assert_eq!(summary.item_count, 3);
        assert_eq!(summary.unknown_duration_count, 1);
        assert_eq!(summary.known_duration_us, 100_000_500_000);
        assert_eq!(summary.duration_label(), "27:46:40+");
    }

    #[test]
    fn summary_empty_zero_unknown_and_invalid() {
        let id = PlaylistId::new();
        let source = MediaSource::Url("https://example.test/stream".into());
        let empty = SummaryRequest::new(id, "Empty".into(), false, vec![]);
        assert_eq!(empty.summarize(|_| panic!("empty playlist")).duration_label(), "00:00:00");
        let one = SummaryRequest::new(id, "One".into(), false, vec![source]);
        assert_eq!(one.summarize(|_| Some(0.0)).duration_label(), "00:00:00");
        assert_eq!(one.summarize(|_| None).duration_label(), "—");
        for invalid in [f64::NAN, f64::INFINITY, -1.0, f64::MAX] {
            assert_eq!(one.summarize(|_| Some(invalid)).unknown_duration_count, 1);
        }
    }

    #[test]
    fn summary_duration_lookup_deduplicates_and_accepts_runtime() {
        let source = MediaSource::File("offline.mp4".into());
        let mut lookup = DurationLookup::default();
        assert_eq!(lookup.get_with(&source, |_| Some(10.0)), Some(10.0));
        assert_eq!(lookup.get_with(&source, |_| panic!("duplicate lookup")), Some(10.0));
        lookup.remember(source.clone(), Some(0.0));
        assert_eq!(lookup.get_with(&source, |_| panic!("runtime override")), Some(0.0));
        lookup.remember(source.clone(), None);
        assert_eq!(lookup.get_with(&source, |_| panic!("known missing")), None);
    }

    #[test]
    fn summary_cache_restart_hit_and_explicit_refresh() {
        let fixture = Fixture::new();
        let expected = fixture.build();
        let cache = SummaryCache::new(&fixture.root.join("cache"));
        assert_eq!(cache.resolve_saved(&fixture.store, false, true, |_| panic!("cache hit")).unwrap(), expected);
        let refreshed = cache.resolve_saved(&fixture.store, true, true, |_| Some(2.0)).unwrap();
        assert_eq!(refreshed.known_duration_us, 6_000_000);
        assert_eq!(cache.read_saved(&fixture.store), Some(refreshed));
    }

    #[test]
    fn summary_cache_invalidates_after_save_and_external_edit() {
        let fixture = Fixture::new();
        fixture.build();
        let mut loaded = fixture.store.load().unwrap();
        loaded.manifest.name = "Renamed playlist".into();
        loaded.manifest.entries.pop();
        fixture.store.save(&mut loaded).unwrap();
        assert!(fixture.cache.read_saved(&fixture.store).is_none());
        let summary = fixture.cache.resolve_saved(&fixture.store, false, true, |_| Some(5.0)).unwrap();
        assert_eq!(summary.name, "Renamed playlist");
        assert_eq!(summary.item_count, 2);
        assert_eq!(summary.known_duration_us, 10_000_000);
        let path = fixture.paths.playlist_m3u8(fixture.collection, fixture.manifest.id);
        fs::write(&path, "#EXTM3U\n").unwrap();
        assert!(fixture.cache.read_saved(&fixture.store).is_none());
    }

    #[test]
    fn summary_cache_corruption_and_pending_transaction_are_misses() {
        let fixture = Fixture::new();
        fixture.build();
        let path = fixture.cache.path(fixture.manifest.id);
        fs::write(&path, b"broken").unwrap();
        assert!(fixture.cache.read_saved(&fixture.store).is_none());
        fixture.build();
        let pending =
            fixture.paths.playlist_manifest(fixture.collection, fixture.manifest.id).with_extension("pending.json");
        fs::write(pending, b"pending").unwrap();
        assert!(fixture.cache.read_saved(&fixture.store).is_none());
        assert!(fixture.cache.resolve_saved(&fixture.store, false, true, |_| None).is_err());
    }

    #[test]
    fn summary_cache_rejects_wrong_version_and_invalid_counts() {
        let fixture = Fixture::new();
        fixture.build();
        let path = fixture.cache.path(fixture.manifest.id);
        let mut record: Record = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record.version += 1;
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(fixture.cache.read_saved(&fixture.store).is_none());
        record.version = VERSION;
        record.summary.unknown_duration_count = record.summary.item_count + 1;
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(fixture.cache.read_saved(&fixture.store).is_none());
    }

    #[test]
    fn summary_draft_and_read_only_refresh_never_replace_saved_record() {
        let fixture = Fixture::new();
        let expected = fixture.build();
        let draft = SummaryRequest::new(fixture.manifest.id, "Draft".into(), true, vec![]);
        assert_eq!(fixture.cache.resolve(&draft, false, |_| None).item_count, 0);
        let readonly = fixture.cache.resolve_saved(&fixture.store, true, false, |_| Some(1.0)).unwrap();
        assert_eq!(readonly.known_duration_us, 3_000_000);
        assert_eq!(fixture.cache.read_saved(&fixture.store), Some(expected));
    }

    #[test]
    fn summary_cache_rejects_outdated_background_request() {
        let fixture = Fixture::new();
        let mut loaded = fixture.store.load().unwrap();
        let stale = SummaryRequest::from_manifest(&loaded.manifest).with_origin(loaded.summary_origin.clone(), true);
        loaded.manifest.entries.clear();
        fixture.store.save(&mut loaded).unwrap();
        let current = fixture.cache.resolve_saved(&fixture.store, false, true, |_| None).unwrap();
        assert_eq!(current.item_count, 0);
        assert_eq!(fixture.cache.resolve(&stale, true, |_| Some(10.0)).item_count, 3);
        assert_eq!(fixture.cache.read_saved(&fixture.store), Some(current));
    }
}
