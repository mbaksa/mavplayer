//! Versioned, lossless cache of timeline barcode images (BGRA bytes).
use super::Thumbnail;
use image::RgbaImage;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;

pub(super) const MAGIC: &[u8; 8] = b"MAVBAR01";
const DIRECTORY: &str = "barcode-v1";
const OFFSET: u64 = 0xcbf29ce484222325;
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn hash(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3))
}

/// Hash the actual analysis input, not cache timestamps (which change on reads).
/// Call on a worker; reuse the result for all modes of the same sample set.
pub fn fingerprint_bytes<'a>(
    count: usize,
    samples: impl Iterator<Item = (f64, u32, u32, &'a [u8])>,
    stop: &AtomicBool,
) -> Option<u64> {
    let mut h = hash(OFFSET, &(count as u64).to_le_bytes());
    for (time, width, height, bytes) in samples {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        h = hash_sample(h, time, width, height, bytes);
    }
    (!stop.load(Ordering::Relaxed)).then_some(h)
}

fn hash_sample(mut h: u64, time: f64, width: u32, height: u32, bytes: &[u8]) -> u64 {
    h = hash(h, &time.to_bits().to_le_bytes());
    h = hash(h, &width.to_le_bytes());
    h = hash(h, &height.to_le_bytes());
    hash(h, bytes)
}

/// Identical fingerprint to the borrowed BGRA path, without retaining decoded frames.
pub(crate) fn fingerprint_decoded_samples(
    count: usize,
    samples: impl Iterator<Item = anyhow::Result<Thumbnail>>,
    stop: &AtomicBool,
) -> Option<u64> {
    let mut h = hash(OFFSET, &(count as u64).to_le_bytes());
    let mut seen = 0;
    for sample in samples {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let sample = sample.ok()?;
        h = hash_sample(h, sample.time, sample.image.width(), sample.image.height(), sample.image.as_raw());
        seen += 1;
    }
    (seen == count && !stop.load(Ordering::Relaxed)).then_some(h)
}

#[cfg(test)]
fn fingerprint(samples: &[Thumbnail]) -> u64 {
    fingerprint_bytes(
        samples.len(),
        samples.iter().map(|s| (s.time, s.image.width(), s.image.height(), s.image.as_raw().as_slice())),
        &AtomicBool::new(false),
    )
    .unwrap()
}

pub struct Key {
    bytes: [u8; 25],
    width: u32,
    height: u32,
}

impl Key {
    pub fn new(samples: u64, duration: f64, mode: u8, width: u32, height: u32) -> Self {
        let mut bytes = [0; 25];
        bytes[..8].copy_from_slice(&samples.to_le_bytes());
        bytes[8..16].copy_from_slice(&duration.to_bits().to_le_bytes());
        bytes[16] = mode;
        bytes[17..21].copy_from_slice(&width.to_le_bytes());
        bytes[21..25].copy_from_slice(&height.to_le_bytes());
        Self { bytes, width, height }
    }

    fn file(&self, directory: &Path) -> PathBuf {
        directory.join(DIRECTORY).join(format!("{:016x}.bin", hash(OFFSET, &self.bytes)))
    }

    fn byte_len(&self) -> anyhow::Result<usize> {
        anyhow::ensure!(
            (1..=480).contains(&self.width) && (1..=32).contains(&self.height),
            "invalid barcode dimensions"
        );
        Ok((self.width * self.height * 4) as usize)
    }
}

pub fn load(directory: &Path, key: &Key) -> anyhow::Result<RgbaImage> {
    let file = key.file(directory);
    let mut r = fs::File::open(&file)?;
    let len = key.byte_len()?;
    anyhow::ensure!(r.metadata()?.len() == (8 + 25 + 8 + len) as u64, "invalid barcode length");
    let mut magic = [0; 8];
    r.read_exact(&mut magic)?;
    anyhow::ensure!(&magic == MAGIC, "invalid barcode format");
    let mut stored = [0; 25];
    r.read_exact(&mut stored)?;
    anyhow::ensure!(stored == key.bytes, "stale barcode");
    let mut checksum = [0; 8];
    r.read_exact(&mut checksum)?;
    let mut pixels = vec![0; len];
    r.read_exact(&mut pixels)?;
    anyhow::ensure!(hash(OFFSET, &pixels) == u64::from_le_bytes(checksum), "damaged barcode");
    let image =
        RgbaImage::from_raw(key.width, key.height, pixels).ok_or_else(|| anyhow::anyhow!("invalid barcode pixels"))?;
    if let Ok(handle) = OpenOptions::new().write(true).open(&file) {
        let _ = handle.set_modified(SystemTime::now());
    }
    Ok(image)
}

pub fn save(directory: &Path, key: &Key, image: &RgbaImage, stop: &AtomicBool) -> anyhow::Result<()> {
    anyhow::ensure!(
        image.dimensions() == (key.width, key.height) && image.as_raw().len() == key.byte_len()?,
        "invalid barcode image"
    );
    let _guard = super::cache::CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    super::cancelled(stop)?;
    let file = key.file(directory);
    let parent = directory.join(DIRECTORY);
    super::cache::create_private_dir(&parent)?;
    let temp = parent.join(format!(".tmp-{}-{}", std::process::id(), TEMP_ID.fetch_add(1, Ordering::Relaxed)));
    let mut w = OpenOptions::new().write(true).create_new(true).open(&temp)?;
    let result = (|| -> anyhow::Result<()> {
        w.write_all(MAGIC)?;
        w.write_all(&key.bytes)?;
        w.write_all(&hash(OFFSET, image.as_raw()).to_le_bytes())?;
        w.write_all(image.as_raw())?;
        w.flush()?;
        drop(w);
        super::cancelled(stop)?;
        fs::rename(&temp, &file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Persistent source-frame analysis is independent of thumbnail profiles.
/// The revision covers sampling, pixel conversion and analysis algorithms.
pub(super) const SOURCE_MAGIC: &[u8; 8] = b"MAVBRS01";
const SOURCE_DIRECTORY: &str = "barcode-source-v1";
const SOURCE_REVISION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[allow(dead_code)] // Connected to the source analysis worker in C.5.6.
pub(crate) struct SourceKey {
    revision: u32,
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    stream: usize,
    count: u32,
    mode: crate::settings::TimelineVisualization,
    width: u32,
    height: u32,
}

#[allow(dead_code)]
impl SourceKey {
    pub(crate) fn for_recipe(
        path: &Path,
        stream: usize,
        mode: crate::settings::TimelineVisualization,
        recipe: crate::settings::SourceBarcodeRecipe,
    ) -> anyhow::Result<Self> {
        let (width, height) = recipe.dimensions(mode).ok_or_else(|| anyhow::anyhow!("invalid barcode mode"))?;
        Self::new(path, stream, recipe.sampling.count(), mode, width, height)
    }

    pub(crate) fn new(
        path: &Path,
        stream: usize,
        count: u32,
        mode: crate::settings::TimelineVisualization,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!((2..=super::MAX_THUMBNAILS).contains(&count), "invalid source sample count");
        anyhow::ensure!(crate::settings::BarcodeImportRules::MODES.contains(&mode), "invalid barcode mode");
        let path = path.canonicalize()?;
        let meta = path.metadata()?;
        anyhow::ensure!(meta.is_file(), "not a regular file");
        let key = Self {
            revision: SOURCE_REVISION,
            path,
            size: meta.len(),
            modified: meta.modified()?,
            stream,
            count,
            mode,
            width,
            height,
        };
        key.byte_len()?;
        Ok(key)
    }

    fn byte_len(&self) -> anyhow::Result<usize> {
        anyhow::ensure!(
            (1..=8192).contains(&self.width) && (1..=256).contains(&self.height),
            "invalid source barcode dimensions"
        );
        Ok((self.width * self.height * 4) as usize)
    }

    fn bytes(&self) -> anyhow::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self)?;
        anyhow::ensure!(bytes.len() <= 65536, "source barcode key too long");
        Ok(bytes)
    }

    fn file(&self, directory: &Path) -> anyhow::Result<PathBuf> {
        Ok(directory.join(SOURCE_DIRECTORY).join(format!("{:016x}.bin", hash(OFFSET, &self.bytes()?))))
    }

    fn validate_source(&self) -> anyhow::Result<()> {
        let meta = self.path.metadata()?;
        anyhow::ensure!(
            meta.is_file() && meta.len() == self.size && meta.modified()? == self.modified,
            "source changed during barcode analysis"
        );
        Ok(())
    }
}

#[allow(dead_code)]
pub(crate) fn load_source(directory: &Path, key: &SourceKey) -> anyhow::Result<RgbaImage> {
    key.validate_source()?;
    let file = key.file(directory)?;
    let mut r = fs::File::open(&file)?;
    let bytes = key.bytes()?;
    let len = key.byte_len()?;
    anyhow::ensure!(r.metadata()?.len() == (8 + 4 + bytes.len() + 8 + len) as u64, "invalid source barcode length");
    let mut magic = [0; 8];
    r.read_exact(&mut magic)?;
    anyhow::ensure!(&magic == SOURCE_MAGIC, "invalid source barcode format");
    let mut size = [0; 4];
    r.read_exact(&mut size)?;
    anyhow::ensure!(u32::from_le_bytes(size) as usize == bytes.len(), "invalid source barcode key length");
    let mut stored = vec![0; bytes.len()];
    r.read_exact(&mut stored)?;
    anyhow::ensure!(stored == bytes, "stale source barcode");
    let mut checksum = [0; 8];
    r.read_exact(&mut checksum)?;
    let mut pixels = vec![0; len];
    r.read_exact(&mut pixels)?;
    anyhow::ensure!(hash(OFFSET, &pixels) == u64::from_le_bytes(checksum), "damaged source barcode");
    let image = RgbaImage::from_raw(key.width, key.height, pixels)
        .ok_or_else(|| anyhow::anyhow!("invalid source barcode pixels"))?;
    if let Ok(handle) = OpenOptions::new().write(true).open(&file) {
        let _ = handle.set_modified(SystemTime::now());
    }
    Ok(image)
}

#[allow(dead_code)]
pub(crate) fn save_source(
    directory: &Path,
    key: &SourceKey,
    image: &RgbaImage,
    stop: &AtomicBool,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        image.dimensions() == (key.width, key.height) && image.as_raw().len() == key.byte_len()?,
        "invalid source barcode image"
    );
    let _guard = super::cache::CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    super::cancelled(stop)?;
    key.validate_source()?;
    let file = key.file(directory)?;
    let bytes = key.bytes()?;
    let parent = directory.join(SOURCE_DIRECTORY);
    super::cache::create_private_dir(&parent)?;
    let temp = parent.join(format!(".tmp-{}-{}", std::process::id(), TEMP_ID.fetch_add(1, Ordering::Relaxed)));
    let mut w = OpenOptions::new().write(true).create_new(true).open(&temp)?;
    let result = (|| -> anyhow::Result<()> {
        w.write_all(SOURCE_MAGIC)?;
        w.write_all(&(bytes.len() as u32).to_le_bytes())?;
        w.write_all(&bytes)?;
        w.write_all(&hash(OFFSET, image.as_raw()).to_le_bytes())?;
        w.write_all(image.as_raw())?;
        w.flush()?;
        drop(w);
        super::cancelled(stop)?;
        key.validate_source()?;
        fs::rename(&temp, &file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn concurrent_source_barcode(variant: u8) -> RgbaImage {
        RgbaImage::from_fn(1920, 64, |x, y| image::Rgba([variant, (x % 256) as u8, (y % 256) as u8, 255]))
    }

    #[test]
    fn source_barcode_cache_concurrent_writer_child() -> anyhow::Result<()> {
        let Some(root) = std::env::var_os("MAV_TEST_SOURCE_BARCODE_CONCURRENT_ROOT") else {
            return Ok(());
        };
        let root = PathBuf::from(root);
        let variant: u8 = std::env::var("MAV_TEST_SOURCE_BARCODE_CONCURRENT_VARIANT")?.parse()?;
        anyhow::ensure!([2, 3].contains(&variant), "invalid test variant");
        let key = SourceKey::new(
            &root.join("video.mp4"),
            0,
            240,
            crate::settings::TimelineVisualization::BarcodeCompressed,
            1920,
            64,
        )?;
        let image = concurrent_source_barcode(variant);
        let stop = AtomicBool::new(false);
        for _ in 0..32 {
            save_source(&root, &key, &image, &stop)?;
            std::thread::yield_now();
        }
        Ok(())
    }

    #[test]
    fn source_barcode_cache_concurrent_process_replacement() -> anyhow::Result<()> {
        use std::process::{Command, Stdio};
        let root = std::env::temp_dir().join(format!("mav-source-barcode-concurrent-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let media = root.join("video.mp4");
            fs::write(&media, b"source")?;
            let key =
                SourceKey::new(&media, 0, 240, crate::settings::TimelineVisualization::BarcodeCompressed, 1920, 64)?;
            let variants = [concurrent_source_barcode(1), concurrent_source_barcode(2), concurrent_source_barcode(3)];
            save_source(&root, &key, &variants[0], &AtomicBool::new(false))?;
            let executable = std::env::current_exe()?;
            let spawn = |variant: &str| {
                Command::new(&executable)
                    .arg("source_barcode_cache_concurrent_writer_child")
                    .env("MAV_TEST_SOURCE_BARCODE_CONCURRENT_ROOT", &root)
                    .env("MAV_TEST_SOURCE_BARCODE_CONCURRENT_VARIANT", variant)
                    .stdout(Stdio::null())
                    .spawn()
            };
            let mut first = spawn("2")?;
            let mut second = match spawn("3") {
                Ok(child) => child,
                Err(error) => {
                    let _ = first.kill();
                    let _ = first.wait();
                    return Err(error.into());
                }
            };
            let validate = || -> anyhow::Result<usize> {
                let image = load_source(&root, &key)?;
                variants
                    .iter()
                    .position(|expected| expected == &image)
                    .ok_or_else(|| anyhow::anyhow!("mixed or incomplete barcode payload"))
            };
            let reads = (|| -> anyhow::Result<()> {
                for _ in 0..128 {
                    validate()?;
                    std::thread::yield_now();
                }
                Ok(())
            })();
            // Reap both writers even when validation fails.
            let first_status = first.wait();
            let second_status = second.wait();
            reads?;
            anyhow::ensure!(first_status?.success(), "first barcode writer failed");
            anyhow::ensure!(second_status?.success(), "second barcode writer failed");
            anyhow::ensure!(validate()? != 0, "barcode cache was not replaced");
            assert_eq!(fs::read_dir(root.join(SOURCE_DIRECTORY))?.count(), 1);
            Ok(())
        })();
        let _ = fs::remove_dir_all(&root);
        result
    }

    #[test]
    fn source_barcode_cache_roundtrip() -> anyhow::Result<()> {
        use crate::settings::TimelineVisualization as V;
        let root = std::env::temp_dir().join(format!(
            "mavplayer-source-barcode-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let media = root.join("video.mp4");
            fs::write(&media, b"source")?;
            let stop = AtomicBool::new(false);
            let key = SourceKey::new(&media, 0, 240, V::BarcodeAverage, 1920, 1)?;
            use crate::settings::{SourceBarcodeHeight, SourceBarcodeRecipe, SourceBarcodeSampling};
            let recipe = SourceBarcodeRecipe::default();
            assert_eq!(SourceKey::for_recipe(&media, 0, V::BarcodeAverage, recipe)?, key);
            let taller = SourceBarcodeRecipe { height: SourceBarcodeHeight::Ultra, ..recipe };
            assert_eq!(SourceKey::for_recipe(&media, 0, V::BarcodeAverage, taller)?, key);
            assert_ne!(
                SourceKey::for_recipe(&media, 0, V::BarcodeCompressed, taller)?,
                SourceKey::for_recipe(&media, 0, V::BarcodeCompressed, recipe)?
            );
            let denser = SourceBarcodeRecipe { sampling: SourceBarcodeSampling::Ultra, ..recipe };
            assert_ne!(SourceKey::for_recipe(&media, 0, V::BarcodeAverage, denser)?, key);
            let image = RgbaImage::from_pixel(1920, 1, image::Rgba([1, 2, 3, 255]));
            save_source(&root, &key, &image, &stop)?;
            assert_eq!(load_source(&root, &key)?, image);
            for other in [
                SourceKey::new(&media, 1, 240, V::BarcodeAverage, 1920, 1)?,
                SourceKey::new(&media, 0, 480, V::BarcodeAverage, 1920, 1)?,
                SourceKey::new(&media, 0, 240, V::Luma, 1920, 1)?,
                SourceKey::new(&media, 0, 240, V::BarcodeAverage, 960, 1)?,
            ] {
                assert!(load_source(&root, &other).is_err());
            }
            let original = fs::read(key.file(&root)?)?;
            let replacement = RgbaImage::from_pixel(1920, 1, image::Rgba([90, 80, 70, 255]));
            stop.store(true, Ordering::Relaxed);
            assert!(save_source(&root, &key, &replacement, &stop).is_err());
            assert_eq!(load_source(&root, &key)?, image);
            assert_eq!(fs::read(key.file(&root)?)?, original);
            stop.store(false, Ordering::Relaxed);
            save_source(&root, &key, &replacement, &stop)?;
            assert_eq!(load_source(&root, &key)?, replacement);
            let file = key.file(&root)?;
            let mut bytes = fs::read(&file)?;
            *bytes.last_mut().unwrap() ^= 1;
            fs::write(&file, bytes)?;
            assert!(load_source(&root, &key).is_err());
            stop.store(false, Ordering::Relaxed);
            save_source(&root, &key, &image, &stop)?;
            fs::write(&media, b"changed source")?;
            assert!(load_source(&root, &key).is_err());
            assert!(save_source(&root, &key, &image, &stop).is_err());
            let policy = super::super::cache::Policy { directory: root.clone(), days: 0, mb: 0 };
            assert_eq!(super::super::cache::maintain(&policy, false)?.count, 1);
            assert_eq!(super::super::cache::maintain(&policy, true)?.count, 0);
            assert!(media.exists());
            Ok(())
        })();
        let _ = fs::remove_dir_all(&root);
        result
    }

    #[test]
    fn cache_roundtrip_invalidation_and_clear() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "mavplayer-barcode-test-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| -> anyhow::Result<()> {
            let stop = AtomicBool::new(false);
            let mut samples =
                [Thumbnail { time: 1.0, image: RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255])) }];
            let id = fingerprint(&samples);
            let key = Key::new(id, 10.0, 1, 480, 1);
            let image = RgbaImage::from_pixel(480, 1, image::Rgba([30, 20, 10, 255]));
            save(&root, &key, &image, &stop)?;
            assert_eq!(load(&root, &key)?, image);
            assert!(load(&root, &Key::new(id, 11.0, 1, 480, 1)).is_err());
            assert!(load(&root, &Key::new(id, 10.0, 2, 480, 1)).is_err());
            samples[0].image.put_pixel(0, 0, image::Rgba([9, 2, 3, 255]));
            assert_ne!(fingerprint(&samples), id);
            assert!(load(&root, &Key::new(fingerprint(&samples), 10.0, 1, 480, 1)).is_err());
            samples[0].image.put_pixel(0, 0, image::Rgba([1, 2, 3, 255]));
            assert_eq!(fingerprint(&samples), id);
            samples[0].time = 2.0;
            assert_ne!(fingerprint(&samples), id);
            let policy = super::super::cache::Policy { directory: root.clone(), days: 0, mb: 0 };
            assert_eq!(super::super::cache::maintain(&policy, false)?.count, 1);
            let mut bytes = fs::read(key.file(&root))?;
            *bytes.last_mut().unwrap() ^= 1;
            fs::write(key.file(&root), bytes)?;
            assert!(load(&root, &key).is_err());
            stop.store(true, Ordering::Relaxed);
            assert!(save(&root, &key, &image, &stop).is_err());
            assert_eq!(super::super::cache::maintain(&policy, true)?.count, 0);
            assert!(load(&root, &key).is_err());
            Ok(())
        })();
        let _ = fs::remove_dir_all(&root);
        result
    }
}
