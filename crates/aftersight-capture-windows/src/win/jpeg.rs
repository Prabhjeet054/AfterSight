//! JPEG decoding through the Windows Imaging Component
//! (`Windows.Graphics.Imaging.BitmapDecoder`), for the image-redaction
//! backfill (ADR 0028). The stream is in memory: plaintext pixels never
//! reach a file.

use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, BitmapTransform, ColorManagementMode,
    ExifOrientationMode,
};
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

use super::util::ComApartment;

/// Largest edge, in pixels, [`decode_jpeg`] accepts. The same bound as on
/// macOS; stored frames are capped well below it.
pub const DECODE_MAX_EDGE: u32 = 16_384;

/// Decodes `jpeg` to packed RGBA, 4 bytes per pixel, no row padding, alpha 255.
///
/// # Errors
///
/// Not a JPEG, larger than [`DECODE_MAX_EDGE`], or a WIC failure. The
/// message does not include pixels.
pub fn decode_jpeg(jpeg: &[u8]) -> Result<(Vec<u8>, u32, u32), &'static str> {
    let _com = ComApartment::mta();
    let failed = |_| "the JPEG could not be decoded";
    let stream = InMemoryRandomAccessStream::new().map_err(failed)?;
    let writer = DataWriter::CreateDataWriter(&stream).map_err(failed)?;
    writer.WriteBytes(jpeg).map_err(failed)?;
    writer.StoreAsync().map_err(failed)?.join().map_err(failed)?;
    // The stream stays open after the writer lets go of it.
    writer.DetachStream().map_err(failed)?;
    stream.Seek(0).map_err(failed)?;
    let decoder =
        BitmapDecoder::CreateWithIdAsync(BitmapDecoder::JpegDecoderId().map_err(failed)?, &stream)
            .map_err(failed)?
            .join()
            .map_err(|_| "the bytes are not a JPEG")?;
    let width = decoder.PixelWidth().map_err(failed)?;
    let height = decoder.PixelHeight().map_err(failed)?;
    if width == 0 || height == 0 || width > DECODE_MAX_EDGE || height > DECODE_MAX_EDGE {
        return Err("the JPEG is empty or too large");
    }
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Ignore,
            &BitmapTransform::new().map_err(failed)?,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )
        .map_err(failed)?
        .join()
        .map_err(failed)?
        .DetachPixelData()
        .map_err(failed)?;
    let mut rgba = pixels.to_vec();
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() != expected {
        return Err("the decoded image has an unexpected size");
    }
    // A JPEG is opaque; `Ignore` leaves alpha unspecified.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[3] = u8::MAX;
    }
    let _ = stream.Close();
    Ok((rgba, width, height))
}

#[cfg(test)]
mod tests {
    use super::decode_jpeg;

    #[test]
    fn garbage_is_refused_without_panicking() {
        assert!(decode_jpeg(b"not a jpeg").is_err());
        assert!(decode_jpeg(&[]).is_err());
    }
}
