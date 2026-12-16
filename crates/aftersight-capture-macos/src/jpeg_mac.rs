//! JPEG decoding through Core Graphics, for the image-redaction backfill
//! (ADR 0028). Plaintext pixels stay in this process; nothing is written.

use std::ffi::c_void;

use aftersight_capture::CaptureError;
use aftersight_core::CoreError;
use objc2_core_foundation::{CFData, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorRenderingIntent, CGColorSpace, CGContext, CGDataProvider,
    CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};

/// Largest edge, in pixels, [`decode_jpeg`] accepts. Stored frames are capped
/// well below this.
pub const DECODE_MAX_EDGE: u32 = 16_384;

/// Decodes `jpeg` to packed RGBA, 4 bytes per pixel, no row padding.
///
/// # Errors
///
/// Not a JPEG, larger than [`DECODE_MAX_EDGE`], or a Core Graphics failure.
/// The message does not include pixels.
pub fn decode_jpeg(jpeg: &[u8]) -> Result<(Vec<u8>, u32, u32), CoreError> {
    let data = CFData::from_bytes(jpeg);
    let provider =
        CGDataProvider::with_cf_data(Some(&data)).ok_or_else(CaptureError::backend_error)?;
    // SAFETY: `provider` is live for this call; a null decode array means no
    // remapping. The image retains the provider it needs.
    let image = unsafe {
        CGImage::with_jpeg_data_provider(
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }
    .ok_or_else(|| CoreError::capture("the stored image is not a JPEG"))?;
    let width = CGImage::width(Some(&image));
    let height = CGImage::height(Some(&image));
    let (Ok(width_px), Ok(height_px)) = (u32::try_from(width), u32::try_from(height)) else {
        return Err(CoreError::capture("the stored image is the wrong size"));
    };
    if width_px == 0 || height_px == 0 || width_px > DECODE_MAX_EDGE || height_px > DECODE_MAX_EDGE
    {
        return Err(CoreError::capture("the stored image is the wrong size"));
    }
    let row = width.checked_mul(4).ok_or_else(CaptureError::backend_error)?;
    let len = row.checked_mul(height).ok_or_else(CaptureError::backend_error)?;
    let mut rgba = vec![0_u8; len];
    let space = CGColorSpace::new_device_rgb().ok_or_else(CaptureError::backend_error)?;
    let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    {
        // SAFETY: `rgba` holds `row * height` bytes, matching the width,
        // height, 8 bits per component and `row` bytes per row given here,
        // and outlives the context, which is dropped at the end of this block.
        let context = unsafe {
            CGBitmapContextCreate(
                rgba.as_mut_ptr().cast::<c_void>(),
                width,
                height,
                8,
                row,
                Some(&space),
                info,
            )
        }
        .ok_or_else(CaptureError::backend_error)?;
        #[allow(clippy::cast_precision_loss)] // at most 16,384, exact in f64
        let rect = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize { width: width as f64, height: height as f64 },
        };
        CGContext::draw_image(Some(&context), rect, Some(&image));
    }
    // A JPEG is opaque: premultiplied RGBA with alpha 255 is plain RGBA.
    Ok((rgba, width_px, height_px))
}

#[cfg(test)]
mod tests {
    use super::decode_jpeg;

    #[test]
    fn a_jpeg_from_the_capture_encoder_round_trips() {
        let mut buffer = aftersight_capture::RgbaBuffer::new();
        buffer.prepare(32, 16);
        for (index, pixel) in buffer.bytes_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *pixel = if index % 32 < 16 { [0, 0, 0, 255] } else { [255, 255, 255, 255] };
        }
        let mut jpeg = Vec::new();
        aftersight_capture::encode_jpeg_into(&buffer, 95, &mut jpeg).expect("encode");
        let (rgba, width, height) = decode_jpeg(&jpeg).expect("decode");
        assert_eq!((width, height), (32, 16));
        assert_eq!(rgba.len(), 32 * 16 * 4);
        // Row 8: far left is near black, far right near white.
        let at = |x: usize| rgba[(8 * 32 + x) * 4];
        assert!(at(2) < 30 && at(29) > 225, "{} {}", at(2), at(29));
        assert!(rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
    }

    #[test]
    fn not_a_jpeg_is_an_error() {
        assert!(decode_jpeg(b"not a jpeg at all").is_err());
        assert!(decode_jpeg(&[]).is_err());
    }
}
