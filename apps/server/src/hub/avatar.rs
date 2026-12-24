//! Profile pictures: a client uploads a PNG or JPEG of at most `MAX_AVATAR_UPLOAD_BYTES`;
//! the hub decodes it with size limits, centre-crops it to a square, scales it to
//! `AVATAR_SIZE_PX` and stores a freshly encoded PNG. Nothing of the upload is kept verbatim
//! (metadata, extra chunks and any trailing bytes are dropped).

use std::io::Cursor;

use image::imageops::FilterType;
use image::{ImageFormat, ImageReader, Limits};
use inventia_protocol::cloud::{AVATAR_SIZE_PX, MAX_AVATAR_UPLOAD_BYTES};

/// Largest decoded picture side accepted (a 1 MiB file can still announce huge dimensions).
const MAX_SOURCE_SIDE: u32 = 8192;
/// Decoder allocation cap.
const MAX_DECODE_ALLOC: u64 = 192 * 1024 * 1024;

/// Validates and re-encodes an uploaded picture to an `AVATAR_SIZE_PX` square PNG.
/// The error text is shown to the user.
pub(crate) fn normalize_avatar(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.is_empty() {
        return Err("the picture is empty".into());
    }
    if bytes.len() > MAX_AVATAR_UPLOAD_BYTES {
        return Err(format!("the picture is larger than {} KiB", MAX_AVATAR_UPLOAD_BYTES / 1024));
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("cannot read the picture: {e}"))?;
    match reader.format() {
        Some(ImageFormat::Png | ImageFormat::Jpeg) => {}
        _ => return Err("the picture must be a PNG or JPEG file".into()),
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let img = reader.decode().map_err(|e| format!("the picture is not a valid PNG or JPEG: {e}"))?;
    if img.width() == 0 || img.height() == 0 {
        return Err("the picture is empty".into());
    }
    let square = img.resize_to_fill(AVATAR_SIZE_PX, AVATAR_SIZE_PX, FilterType::Triangle).to_rgba8();
    let mut out = Cursor::new(Vec::new());
    square.write_to(&mut out, ImageFormat::Png).map_err(|e| format!("cannot encode the picture: {e}"))?;
    Ok(out.into_inner())
}
