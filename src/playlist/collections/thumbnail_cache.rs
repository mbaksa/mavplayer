//! Rebuildable, self-contained playlist JPEG pack. Only metadata is scanned
//! on open; JPEG payloads are read on demand. A partial trailing record is
//! discarded on reopening, leaving previously committed records intact.
use super::{PlaylistId, PlaylistItemId};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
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
    pub target: f64,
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
}

pub(crate) struct Pack {
    directory: PathBuf,
    file: File,
    entries: HashMap<PlaylistItemId, Entry>,
    end: u64,
    records: usize,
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

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid playlist JPEG pack")
}

impl Pack {
    pub fn open(directory: &Path, playlist: PlaylistId) -> io::Result<Self> {
        let dir = directory.join("playlist-v2");
        fs::create_dir_all(&dir)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("{playlist}.bin")))?;
        // Never allow two processes to append or repair the same pack concurrently.
        file.try_lock().map_err(|e| io::Error::other(e.to_string()))?;
        let mut len = file.metadata()?.len();
        if len < 8 {
            file.set_len(0)?;
            file.write_all(MAGIC)?;
            len = 8;
        }
        Self::scan(directory, file, len, true, None)
    }

    /// Existing packed images can be browsed without creating, locking for
    /// writing, truncating or otherwise changing another playlist's cache.
    pub fn open_for_browse(directory: &Path, playlist: PlaylistId, cancel: &AtomicBool) -> io::Result<Self> {
        let file = File::open(directory.join("playlist-v2").join(format!("{playlist}.bin")))?;
        let len = file.metadata()?.len();
        if len < 8 {
            return Err(invalid());
        }
        Self::scan(directory, file, len, false, Some(cancel))
    }

    fn scan(directory: &Path, mut file: File, len: u64, repair: bool, cancel: Option<&AtomicBool>) -> io::Result<Self> {
        file.seek(SeekFrom::Start(0))?;
        let mut magic = [0; 8];
        file.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(invalid());
        }
        let mut pack = Self { directory: directory.to_path_buf(), file, entries: HashMap::new(), end: 8, records: 0 };
        while len - pack.end >= 8 {
            if cancel.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            pack.file.seek(SeekFrom::Start(pack.end))?;
            let mut sizes = [0; 8];
            pack.file.read_exact(&mut sizes)?;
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
            pack.file.read_exact(&mut bytes)?;
            let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
                break;
            };
            if !record.time.is_finite() || record.time < 0.0 {
                break;
            }
            if size == 0 {
                pack.entries.remove(&record.item);
            } else {
                pack.entries.insert(record.item, Entry { record, offset, size });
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
        self.file.read_exact(&mut bytes)?;
        let n = u32::from_le_bytes(bytes) as usize;
        if n == 0 || n != entry.size - 4 - 4096 * 4 {
            return Err(invalid());
        }
        let mut png = vec![0; n];
        self.file.read_exact(&mut png)?;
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
        self.file.read_exact(&mut jpeg)?;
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
        self.end = offset + jpeg.len() as u64;
        self.records += 1;
        if jpeg.is_empty() {
            self.entries.remove(&item);
        } else {
            self.entries.insert(item, Entry { record, offset, size: jpeg.len() });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let video_selection = Selection { path: "offline.mp4".into(), stream: 0, count: 20, target: 5.0 };
            let audio_selection = Selection { path: "offline.flac".into(), stream: 0, count: 0, target: 0.0 };
            let peaks = vec![[-100, 200]; 4096];
            let mut reader = Pack::open(&root, source)?;
            reader.append(video, video_selection.clone(), 4.0, b"jpeg")?;
            reader.append_waveform(audio, audio_selection.clone(), b"png", &peaks)?;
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
            let selection = Selection { path: "offline.mp4".into(), stream: 0, count: 20, target: 5.0 };
            let entries = [TransferEntry { source: item, destination: item, selection: selection.clone() }];
            assert_eq!(transfer_entries(&root, source, destination, &entries)?, 0);
            assert!(!root.exists());
            let mut reader = Pack::open(&root, source)?;
            reader.append(item, selection.clone(), 4.0, b"jpeg")?;
            let mut writer = Pack::open(&root, destination)?;
            assert!(transfer_entries(&root, source, destination, &entries).is_err());
            assert!(writer.read(item, &selection)?.is_none());
            drop(writer);
            assert_eq!(transfer_entries(&root, source, destination, &entries)?, 1);
            assert_eq!(reader.read(item, &selection)?, Some((4.0, b"jpeg".to_vec())));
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
            let selection = Selection { path: path.clone(), stream: 0, count: 20, target: 5.0 };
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
            let video = Selection { path: path.clone(), stream: 0, count: 20, target: 5.0 };
            let audio = Selection { path: path.clone(), stream: 0, count: 0, target: 0.0 };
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
            let selection = Selection { path: "offline.flac".into(), stream: 0, count: 0, target: 0.0 };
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
            let selection = Selection { path: "offline.mp4".into(), stream: 0, count: 20, target: 2.0 };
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
    fn packed_jpeg_roundtrip_and_partial_tail() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("mav-pack-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let playlist = PlaylistId::new();
            let item = PlaylistItemId::new();
            let other = PlaylistItemId::new();
            let selection = Selection { path: "unavailable.mp4".into(), stream: 0, count: 20, target: 5.0 };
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
