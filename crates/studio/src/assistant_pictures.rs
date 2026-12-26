//! Pictures the user gives the AI chat: read from a file or the clipboard, made small enough to
//! send. Slow for large photos: call it on a worker thread.

use std::io::Cursor;
use std::path::Path;

use image::{DynamicImage, ImageDecoder, ImageReader, codecs::jpeg::JpegEncoder};

/// Models look at pictures at about this size; more only costs time and money.
const MAX_SIDE: u32 = 1568;
/// A PNG above this is a photo: sent as JPEG.
const MAX_PNG: usize = 700_000;
const THUMB: u32 = 96;

pub struct Picture {
    /// PNG or JPEG file.
    pub bytes: Vec<u8>,
    pub thumb: egui::ColorImage,
}

pub fn from_file(path: &Path) -> Result<Picture, String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let reader = ImageReader::open(path).and_then(ImageReader::with_guessed_format).map_err(|e| format!("\"{name}\" cannot be read: {e}"))?;
    let read = || {
        let mut decoder = reader.into_decoder()?;
        // Phones store photos lying on their side, with a note on how to turn them.
        let turn = decoder.orientation()?;
        let mut i = DynamicImage::from_decoder(decoder)?;
        i.apply_orientation(turn);
        Ok::<_, image::ImageError>(i)
    };
    prepare(read().map_err(|_| format!("\"{name}\" is not a picture the chat can read. Use PNG, JPEG or WebP."))?)
}

/// The picture on the clipboard; `None` when there is text (which is pasted as text) or nothing.
pub fn from_clipboard() -> Result<Option<Picture>, String> {
    let mut c = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    if c.get_text().is_ok_and(|t| !t.is_empty()) {
        return Ok(None);
    }
    let Ok(i) = c.get_image() else { return Ok(None) };
    let Some(i) = image::RgbaImage::from_raw(i.width as u32, i.height as u32, i.bytes.into_owned()) else { return Ok(None) };
    prepare(i.into()).map(Some)
}

fn prepare(mut i: DynamicImage) -> Result<Picture, String> {
    if i.width().max(i.height()) > MAX_SIDE {
        i = i.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Triangle);
    }
    let failed = |e: image::ImageError| format!("The picture cannot be converted: {e}");
    let mut bytes = Vec::new();
    i.write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png).map_err(failed)?;
    if bytes.len() > MAX_PNG {
        // JPEG knows no transparency: what was clear becomes white.
        let mut flat = i.to_rgba8();
        for p in flat.pixels_mut() {
            let a = u32::from(p[3]);
            for c in &mut p.0[..3] {
                *c = ((u32::from(*c) * a + 255 * (255 - a)) / 255) as u8;
            }
        }
        bytes.clear();
        JpegEncoder::new_with_quality(&mut bytes, 88).encode_image(&DynamicImage::from(flat).to_rgb8()).map_err(failed)?;
    }
    let t = i.thumbnail(THUMB, THUMB).to_rgba8();
    let thumb = egui::ColorImage::from_rgba_unmultiplied([t.width() as usize, t.height() as usize], &t);
    Ok(Picture { bytes, thumb })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_made_small_enough_and_other_files_refused() {
        let dir = std::env::temp_dir().join(format!("inventia-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Noise does not compress: a photo.
        let mut n = 7_u32;
        let photo = image::RgbImage::from_fn(2400, 1200, |_, _| {
            n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(n >> 8) as u8, (n >> 16) as u8, (n >> 24) as u8])
        });
        photo.save(dir.join("photo.jpg")).unwrap();
        image::RgbImage::new(300, 200).save(dir.join("drawing.png")).unwrap();
        std::fs::write(dir.join("part.step"), "ISO-10303-21;").unwrap();

        let p = from_file(&dir.join("photo.jpg")).unwrap();
        assert!(p.bytes.starts_with(&[0xFF, 0xD8]), "a photo is sent as JPEG");
        let size = image::load_from_memory(&p.bytes).unwrap();
        assert_eq!((size.width(), size.height()), (1568, 784));
        let p = from_file(&dir.join("drawing.png")).unwrap();
        assert!(p.bytes.starts_with(b"\x89PNG"));
        assert_eq!(p.thumb.size, [96, 64]);
        let e = from_file(&dir.join("part.step")).err().unwrap();
        assert!(e.contains("part.step") && e.contains("not a picture"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
