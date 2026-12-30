//! `icon.png`: decoded with strict limits and re-encoded as plain RGBA8, so
//! nothing from the publisher's file (ancillary chunks, text, profiles,
//! animation, trailing bytes) reaches the UI (ADR 0051).

use super::PackageError;

/// Largest `icon.png` in a package, bytes.
pub const ICON_MAX_BYTES: usize = 64 * 1024;
/// Largest icon side, pixels.
pub const ICON_MAX_SIDE: u32 = 256;
/// Most memory the decoder may allocate.
const DECODE_LIMIT_BYTES: usize = 1024 * 1024;

/// Decodes `bytes` and returns a freshly encoded RGBA8 PNG of the same image.
///
/// # Errors
///
/// [`PackageError::TooLarge`] past [`ICON_MAX_BYTES`]; [`PackageError::Icon`]
/// for anything that is not one still image of at most 256 × 256 pixels.
pub fn reencode(bytes: &[u8]) -> Result<Vec<u8>, PackageError> {
    if bytes.len() > ICON_MAX_BYTES {
        return Err(PackageError::TooLarge);
    }
    let limits = png::Limits { bytes: DECODE_LIMIT_BYTES };
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(bytes), limits);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|_| PackageError::Icon)?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    if width == 0 || height == 0 || width > ICON_MAX_SIDE || height > ICON_MAX_SIDE {
        return Err(PackageError::Icon);
    }
    if info.animation_control.is_some() {
        return Err(PackageError::Icon);
    }
    let size = reader.output_buffer_size().ok_or(PackageError::Icon)?;
    if size > DECODE_LIMIT_BYTES {
        return Err(PackageError::Icon);
    }
    let mut buf = vec![0u8; size];
    let frame = reader.next_frame(&mut buf).map_err(|_| PackageError::Icon)?;
    if frame.bit_depth != png::BitDepth::Eight {
        return Err(PackageError::Icon);
    }
    let pixels = &buf[..frame.buffer_size()];
    let rgba = to_rgba(pixels, frame.color_type).ok_or(PackageError::Icon)?;
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() != expected {
        return Err(PackageError::Icon);
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|_| PackageError::Icon)?;
    writer.write_image_data(&rgba).map_err(|_| PackageError::Icon)?;
    writer.finish().map_err(|_| PackageError::Icon)?;
    Ok(out)
}

fn to_rgba(pixels: &[u8], color: png::ColorType) -> Option<Vec<u8>> {
    Some(match color {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => {
            pixels.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect()
        }
        png::ColorType::GrayscaleAlpha => {
            pixels.as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect()
        }
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    })
}
