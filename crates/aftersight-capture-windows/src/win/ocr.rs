//! [`OcrOs`] on Windows.Media.Ocr: `OcrEngine::TryCreateFromUserProfileLanguages`,
//! `SoftwareBitmap::CreateCopyFromBuffer` (BGRA8, premultiplied is not
//! required for OCR), `RecognizeAsync`. On-device; nothing is uploaded.

use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;

use super::util::ComApartment;
use crate::model::{OcrFailure, OcrLine, OcrOs};
use crate::pixels::rgba_to_bgra;

/// Windows OCR. The engine is created per call: it is cheap, and a user who
/// installs a language pack is picked up without a restart.
#[derive(Debug, Default)]
pub struct WinOcr;

impl WinOcr {
    /// The largest edge Windows OCR accepts (`OcrEngine.MaxImageDimension`).
    #[must_use]
    pub fn max_dimension() -> Option<u32> {
        OcrEngine::MaxImageDimension().ok()
    }
}

impl OcrOs for WinOcr {
    fn recognize(&self, rgba: &[u8], width: u32, height: u32) -> Result<Vec<OcrLine>, OcrFailure> {
        let _com = ComApartment::mta();
        // Returns null (an error here) when no profile language has an OCR
        // pack: Degraded(NoOcrLanguage), not an empty result.
        let engine =
            OcrEngine::TryCreateFromUserProfileLanguages().map_err(|_| OcrFailure::NoLanguage)?;
        let failed = |_| OcrFailure::Failed("Windows OCR failed");
        if let Some(limit) = Self::max_dimension() {
            if width > limit || height > limit {
                return Err(OcrFailure::Failed("the image is larger than Windows OCR accepts"));
            }
        }
        let expected = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4));
        if expected != Some(rgba.len()) || width == 0 || height == 0 {
            return Err(OcrFailure::Failed("the image size does not match its pixels"));
        }
        let writer = DataWriter::new().map_err(failed)?;
        writer.WriteBytes(&rgba_to_bgra(rgba)).map_err(failed)?;
        let buffer = writer.DetachBuffer().map_err(failed)?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &buffer,
            BitmapPixelFormat::Bgra8,
            i32::try_from(width).map_err(|_| OcrFailure::Failed("too wide"))?,
            i32::try_from(height).map_err(|_| OcrFailure::Failed("too tall"))?,
        )
        .map_err(failed)?;
        let result = engine.RecognizeAsync(&bitmap).map_err(failed)?.join().map_err(failed)?;
        let mut lines = Vec::new();
        for line in result.Lines().map_err(failed)? {
            let text = line.Text().map_or_else(|_| String::new(), |text| text.to_string_lossy());
            let words = line.Words().map_or_else(
                |_| Vec::new(),
                |words| {
                    words
                        .into_iter()
                        .filter_map(|word| word.BoundingRect().ok())
                        .map(|rect| (rect.X, rect.Y, rect.Width, rect.Height))
                        .collect()
                },
            );
            lines.push(OcrLine { text, words });
        }
        let _ = bitmap.Close();
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::WinOcr;
    use crate::model::{OcrFailure, OcrOs};

    #[test]
    fn a_blank_image_reads_nothing_or_reports_a_missing_language() {
        let (width, height) = (64_u32, 32_u32);
        let rgba = vec![255_u8; (width * height * 4) as usize];
        match WinOcr.recognize(&rgba, width, height) {
            Ok(lines) => assert!(lines.iter().all(|line| line.text.trim().is_empty())),
            Err(OcrFailure::NoLanguage) => eprintln!("no OCR language on this runner"),
            Err(other) => panic!("{other:?}"),
        }
        assert!(WinOcr.recognize(&rgba[..10], width, height).is_err(), "size mismatch");
    }
}
