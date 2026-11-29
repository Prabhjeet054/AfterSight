//! JPEG encoding. Encryption is a [`crate::MediaSealer`] so the key stays with the caller.

use aftersight_core::CoreError;
use jpeg_encoder::{ColorType, Encoder};

use crate::error::CaptureError;
use crate::pool::RgbaBuffer;

/// Encodes `buffer` as a JPEG at `quality` (1 through 100).
///
/// # Errors
///
/// The buffer is empty or the encoder rejects the dimensions.
pub fn encode_jpeg(buffer: &RgbaBuffer, quality: u8) -> Result<Vec<u8>, CoreError> {
    if buffer.width() == 0 || buffer.height() == 0 || buffer.bytes().is_empty() {
        return Err(CaptureError::backend_error());
    }
    let width = u16::try_from(buffer.width()).map_err(|_| CaptureError::backend_error())?;
    let height = u16::try_from(buffer.height()).map_err(|_| CaptureError::backend_error())?;
    let quality = quality.clamp(1, 100);
    let mut output = Vec::new();
    let encoder = Encoder::new(&mut output, quality);
    encoder
        .encode(buffer.bytes(), width, height, ColorType::Rgba)
        .map_err(|_| CaptureError::backend_error())?;
    Ok(output)
}
