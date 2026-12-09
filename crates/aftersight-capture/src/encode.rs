//! JPEG encoding into a reused buffer. APP and comment segments are removed.
//!
//! Encryption is a [`crate::MediaSealer`] so the key stays with the caller.

use std::sync::{Mutex, MutexGuard};

use aftersight_core::CoreError;
use jpeg_encoder::{ColorType, Encoder};

use crate::error::CaptureError;
use crate::pool::RgbaBuffer;

const SOI: [u8; 2] = [0xFF, 0xD8];
const SOS: u8 = 0xDA;
const APP0: u8 = 0xE0;

/// A few JPEG buffers reused by the encode stage.
pub(crate) struct JpegPool {
    free: Mutex<Vec<Vec<u8>>>,
}

impl JpegPool {
    pub(crate) fn new() -> Self {
        Self { free: Mutex::new(Vec::new()) }
    }

    pub(crate) fn checkout(&self) -> Vec<u8> {
        lock(&self.free).pop().unwrap_or_default()
    }

    pub(crate) fn checkin(&self, mut buffer: Vec<u8>) {
        buffer.clear();
        let mut free = lock(&self.free);
        if free.len() < 4 {
            free.push(buffer);
        }
    }
}

/// Clears `output` and writes a metadata-free JPEG into it.
///
/// # Errors
///
/// The buffer is empty or the encoder rejects the dimensions.
pub fn encode_jpeg_into(
    buffer: &RgbaBuffer,
    quality: u8,
    output: &mut Vec<u8>,
) -> Result<(), CoreError> {
    if buffer.width() == 0 || buffer.height() == 0 || buffer.bytes().is_empty() {
        return Err(CaptureError::backend_error());
    }
    let width = u16::try_from(buffer.width()).map_err(|_| CaptureError::backend_error())?;
    let height = u16::try_from(buffer.height()).map_err(|_| CaptureError::backend_error())?;
    let quality = quality.clamp(1, 100);
    output.clear();
    let encoder = Encoder::new(&mut *output, quality);
    encoder
        .encode(buffer.bytes(), width, height, ColorType::Rgba)
        .map_err(|_| CaptureError::backend_error())?;
    strip_jpeg_metadata(output);
    Ok(())
}

/// Drops APP0–APP15 and COM segments. Entropy-coded data after SOS is kept.
fn strip_jpeg_metadata(jpeg: &mut Vec<u8>) {
    if jpeg.len() < 4 || jpeg[0] != SOI[0] || jpeg[1] != SOI[1] {
        return;
    }
    let mut cleaned = Vec::with_capacity(jpeg.len());
    cleaned.extend_from_slice(&SOI);
    let mut index = 2;
    while index + 1 < jpeg.len() {
        if jpeg[index] != 0xFF {
            break;
        }
        while index < jpeg.len() && jpeg[index] == 0xFF {
            index += 1;
        }
        if index >= jpeg.len() {
            break;
        }
        let marker = jpeg[index];
        index += 1;
        if marker == 0xD9 || marker == SOS {
            cleaned.push(0xFF);
            cleaned.push(marker);
            cleaned.extend_from_slice(&jpeg[index..]);
            break;
        }
        if index + 1 >= jpeg.len() {
            break;
        }
        let length = usize::from(u16::from_be_bytes([jpeg[index], jpeg[index + 1]]));
        if length < 2 || index + length > jpeg.len() {
            cleaned.extend_from_slice(&jpeg[index - 2..]);
            break;
        }
        let metadata = (APP0..=0xEF).contains(&marker) || marker == 0xFE;
        if !metadata {
            cleaned.push(0xFF);
            cleaned.push(marker);
            cleaned.extend_from_slice(&jpeg[index..index + length]);
        }
        index += length;
    }
    *jpeg = cleaned;
}

fn lock(mutex: &Mutex<Vec<Vec<u8>>>) -> MutexGuard<'_, Vec<Vec<u8>>> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{encode_jpeg_into, strip_jpeg_metadata};
    use crate::pool::RgbaBuffer;

    #[test]
    fn parsers_find_no_exif_in_the_encoded_jpeg() {
        use bytes::Bytes;
        use img_parts::jpeg::Jpeg;
        use img_parts::{ImageEXIF, ImageICC};

        let mut buffer = RgbaBuffer::new();
        buffer.prepare(8, 8);
        buffer.bytes_mut().fill(40);
        let mut clean = Vec::new();
        encode_jpeg_into(&buffer, 70, &mut clean).expect("jpeg");
        let parsed = Jpeg::from_bytes(Bytes::copy_from_slice(&clean)).expect("parse");
        assert!(parsed.exif().is_none());
        assert!(parsed.icc_profile().is_none());
        for segment in parsed.segments() {
            let marker = segment.marker();
            assert!(!(0xE0..=0xEF).contains(&marker) && marker != 0xFE, "{marker:#04x}");
        }
        let mut cursor = std::io::Cursor::new(clean.as_slice());
        match exif::Reader::new().read_from_container(&mut cursor) {
            Err(exif::Error::NotFound(_) | exif::Error::InvalidFormat(_)) => {}
            Ok(_) => panic!("exif attributes were present"),
            Err(err) => panic!("unexpected exif error: {err}"),
        }

        let mut marked = Jpeg::from_bytes(Bytes::copy_from_slice(&clean)).expect("parse");
        marked.set_exif(Some(Bytes::from_static(b"MM\x00\x2a\x00\x00\x00\x08")));
        let mut with_exif = Vec::new();
        marked.encoder().write_to(&mut with_exif).expect("rewrite");
        let injected = Jpeg::from_bytes(Bytes::from(with_exif)).expect("reparse");
        assert!(injected.exif().is_some());
    }

    #[test]
    fn encoded_jpeg_has_no_exif_app_or_comment() {
        let mut buffer = RgbaBuffer::new();
        buffer.prepare(8, 8);
        buffer.bytes_mut().fill(40);
        let mut jpeg = Vec::new();
        encode_jpeg_into(&buffer, 70, &mut jpeg).expect("jpeg");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(!has_marker(&jpeg, 0xE0), "APP0");
        assert!(!has_marker(&jpeg, 0xE1), "EXIF APP1");
        assert!(!has_marker(&jpeg, 0xFE), "comment");
        assert!(!jpeg.windows(4).any(|window| window == b"Exif"));
    }

    #[test]
    fn strip_drops_an_inserted_app_segment() {
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x08];
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0xFF, 0xD9]);
        strip_jpeg_metadata(&mut jpeg);
        assert!(!has_marker(&jpeg, 0xE1));
        assert!(jpeg.windows(2).any(|window| window == [0xFF, 0xDA]));
    }

    fn has_marker(jpeg: &[u8], marker: u8) -> bool {
        let mut index = 2;
        while index + 1 < jpeg.len() && jpeg[index] == 0xFF {
            let kind = jpeg[index + 1];
            if kind == 0xDA || kind == 0xD9 {
                return false;
            }
            if kind == marker {
                return true;
            }
            if index + 3 >= jpeg.len() {
                return false;
            }
            let length = usize::from(u16::from_be_bytes([jpeg[index + 2], jpeg[index + 3]]));
            if length < 2 {
                return false;
            }
            index = index.saturating_add(2).saturating_add(length);
        }
        false
    }
}
