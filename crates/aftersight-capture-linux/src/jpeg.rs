//! JPEG decoding for the stored-image backfill (ADR 0028), in safe Rust
//! (`zune-jpeg` without its SIMD paths, so `forbid(unsafe_code)`). The
//! stored frames are the daemon's own JPEGs, but they are read back from
//! disk, so the size is bounded before any pixel is decoded.

use std::io::Cursor;

use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

/// The longest edge accepted, above any `capture.max_frame_dimension`.
pub const MAX_EDGE: usize = 16_384;

/// Decodes `jpeg` to packed RGBA: `(pixels, width, height)`.
///
/// # Errors
///
/// Fixed text when the data is not a JPEG this decoder reads, or an edge
/// is over [`MAX_EDGE`].
pub fn decode_jpeg(jpeg: &[u8]) -> Result<(Vec<u8>, u32, u32), &'static str> {
    let options = DecoderOptions::default()
        .set_max_width(MAX_EDGE)
        .set_max_height(MAX_EDGE)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(Cursor::new(jpeg), options);
    let pixels = decoder.decode().map_err(|_| "the stored image could not be decoded")?;
    let (width, height) = decoder.dimensions().ok_or("the stored image has no size")?;
    let expected = width.checked_mul(height).and_then(|area| area.checked_mul(4));
    if expected != Some(pixels.len()) {
        return Err("the stored image decoded to an unexpected size");
    }
    let width = u32::try_from(width).map_err(|_| "the stored image is too large")?;
    let height = u32::try_from(height).map_err(|_| "the stored image is too large")?;
    Ok((pixels, width, height))
}

#[cfg(test)]
mod tests {
    use super::decode_jpeg;

    /// A 2x1 baseline JPEG (left red, right blue), quality 100.
    fn sample() -> Vec<u8> {
        let mut out = Vec::new();
        let encoder = jpeg_encoder::Encoder::new(&mut out, 100);
        encoder.encode(&[255, 0, 0, 0, 0, 255], 2, 1, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    #[test]
    fn decodes_to_rgba() {
        let (pixels, width, height) = decode_jpeg(&sample()).unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(pixels.len(), 8);
        assert!(pixels[0] > 200 && pixels[2] < 60, "left is red: {pixels:?}");
        assert!(pixels[6] > 200 && pixels[4] < 60, "right is blue: {pixels:?}");
        assert_eq!((pixels[3], pixels[7]), (255, 255));
    }

    #[test]
    fn refuses_what_is_not_a_jpeg() {
        assert!(decode_jpeg(b"not a jpeg").is_err());
        assert!(decode_jpeg(&[]).is_err());
        assert!(decode_jpeg(&sample()[..4]).is_err(), "a header alone");
    }
}
