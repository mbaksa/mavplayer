use image::{ExtendedColorType, ImageBuffer, RgbImage, Rgba, codecs::jpeg::JpegEncoder, imageops};

pub fn encode_thumbnail(bgra: &[u8], width: u32, height: u32, pad: u32) -> Option<Vec<u8>> {
    if width == 0 || height == 0 {
        return None;
    }
    let frame = ImageBuffer::<Rgba<u8>, _>::from_raw(width + 2 * pad, height + 2 * pad, bgra)?;
    let picture = imageops::crop_imm(&frame, pad, pad, width, height);
    let scale = (640.0 / f64::from(width)).min(360.0 / f64::from(height)).min(1.0);
    let thumb = imageops::thumbnail(
        &*picture,
        (f64::from(width) * scale).round().max(1.0) as u32,
        (f64::from(height) * scale).round().max(1.0) as u32,
    );
    let rgb = RgbImage::from_fn(thumb.width(), thumb.height(), |x, y| {
        let [b, g, r, _] = thumb.get_pixel(x, y).0;
        image::Rgb([r, g, b])
    });
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 80)
        .encode(&rgb, rgb.width(), rgb.height(), ExtendedColorType::Rgb8)
        .ok()?;
    Some(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, RgbaImage};

    #[test]
    fn jpeg_crops_the_presentation_border_and_preserves_frame_colors_and_shape() {
        let frame = RgbaImage::from_fn(804, 404, |x, y| {
            if (2..802).contains(&x) && (2..402).contains(&y) {
                Rgba([15, 50, 210, 255])
            } else {
                Rgba([255, 255, 255, 255])
            }
        });
        let jpeg = encode_thumbnail(frame.as_raw(), 800, 400, 2).unwrap();
        let thumbnail = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg).unwrap().to_rgb8();
        assert_eq!(thumbnail.dimensions(), (640, 320));
        for point in [(0, 0), (320, 160), (639, 319)] {
            let [r, g, b] = thumbnail.get_pixel(point.0, point.1).0;
            assert!(r.abs_diff(210) <= 3 && g.abs_diff(50) <= 3 && b.abs_diff(15) <= 3);
        }
    }
}
