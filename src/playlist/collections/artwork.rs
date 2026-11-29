//! Bounded, self-contained playlist artwork. This is user data, not a cache.
//! Keeping the compressed payload in the manifest makes it part of the existing
//! atomic save, copy, move, inbox and recovery protocols.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageFormat, ImageReader, RgbaImage};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Cursor, Read},
    path::Path,
    sync::Arc,
};

const WIDTH: u32 = 480;
const HEIGHT: u32 = 270;
const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
// A lossless RGBA PNG of the maximum dimensions fits comfortably in this bound.
const MAX_PAYLOAD_BYTES: usize = 640 * 1024;
const MAX_ENCODED_BYTES: usize = MAX_PAYLOAD_BYTES.div_ceil(3) * 4;

// Shared immutable payload: routine playback snapshots do not copy the image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlaylistArtwork(Arc<str>);

impl Serialize for PlaylistArtwork {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for PlaylistArtwork {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(String::deserialize(deserializer)?.into()))
    }
}

impl PlaylistArtwork {
    pub(crate) fn history_payload_bytes(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.0.is_empty() || self.0.len() > MAX_ENCODED_BYTES {
            return Err("Invalid playlist thumbnail size");
        }
        Ok(())
    }

    fn read_image(bytes: &[u8], max_width: u32, max_height: u32, max_alloc: u64) -> anyhow::Result<DynamicImage> {
        let format = image::guess_format(bytes)?;
        anyhow::ensure!(
            matches!(format, ImageFormat::Jpeg | ImageFormat::Png),
            "Only JPEG and PNG images are supported"
        );
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(max_width);
        limits.max_image_height = Some(max_height);
        limits.max_alloc = Some(max_alloc);
        reader.limits(limits);
        Ok(reader.decode()?)
    }

    pub(crate) fn from_file(path: &Path) -> anyhow::Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)?.take(MAX_INPUT_BYTES + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_INPUT_BYTES, "The image exceeds the 32 MiB import limit");
        let image = Self::read_image(&bytes, 8192, 8192, 256 * 1024 * 1024)?;
        Self::from_rgba(image.into_rgba8(), image::guess_format(&bytes)? == ImageFormat::Png)
    }

    pub(crate) fn from_bgra(mut pixels: RgbaImage) -> anyhow::Result<Self> {
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        Self::from_rgba(pixels, false)
    }

    fn from_rgba(pixels: RgbaImage, prefer_png: bool) -> anyhow::Result<Self> {
        anyhow::ensure!(pixels.width() > 0 && pixels.height() > 0, "The image is empty");
        let mut image = DynamicImage::ImageRgba8(pixels);
        if image.width() > WIDTH || image.height() > HEIGHT {
            image = image.thumbnail(WIDTH, HEIGHT);
        }
        let mut bytes = Vec::new();
        if prefer_png || image.as_rgba8().is_some_and(|pixels| pixels.pixels().any(|pixel| pixel[3] != 255)) {
            image.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)?;
        } else {
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 88).encode_image(&image.into_rgb8())?;
        }
        anyhow::ensure!(bytes.len() <= MAX_PAYLOAD_BYTES, "The compressed thumbnail is too large");
        Ok(Self(STANDARD.encode(bytes).into()))
    }

    pub(crate) fn decode_bgra(&self) -> anyhow::Result<RgbaImage> {
        self.validate().map_err(anyhow::Error::msg)?;
        let bytes = STANDARD.decode(self.0.as_bytes())?;
        anyhow::ensure!(bytes.len() <= MAX_PAYLOAD_BYTES, "The compressed thumbnail is too large");
        let mut pixels = Self::read_image(&bytes, WIDTH, HEIGHT, 8 * 1024 * 1024)?.into_rgba8();
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        Ok(pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_artwork_jpeg_preserves_color_and_bounds() {
        let artwork =
            PlaylistArtwork::from_bgra(RgbaImage::from_pixel(960, 540, image::Rgba([0, 0, 255, 255]))).unwrap();
        let bytes = STANDARD.decode(artwork.0.as_bytes()).unwrap();
        assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::Jpeg);
        let decoded = artwork.decode_bgra().unwrap();
        assert_eq!(decoded.dimensions(), (480, 270));
        let pixel = decoded.get_pixel(10, 10);
        assert!(pixel[2] > 240 && pixel[0] < 15 && pixel[1] < 15);
    }

    #[test]
    fn playlist_artwork_png_preserves_alpha_and_roundtrips() {
        let pixels = RgbaImage::from_pixel(8, 8, image::Rgba([12, 34, 56, 128]));
        let artwork = PlaylistArtwork::from_bgra(pixels.clone()).unwrap();
        let bytes = STANDARD.decode(artwork.0.as_bytes()).unwrap();
        assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::Png);
        let restored: PlaylistArtwork = serde_json::from_slice(&serde_json::to_vec(&artwork).unwrap()).unwrap();
        assert_eq!(restored, artwork);
        assert_eq!(restored.decode_bgra().unwrap(), pixels);
    }

    #[test]
    fn playlist_artwork_rejects_bad_or_oversized_payload() {
        assert!(PlaylistArtwork("not an image".into()).decode_bgra().is_err());
        assert!(PlaylistArtwork("A".repeat(MAX_ENCODED_BYTES + 1).into()).validate().is_err());
    }
}
