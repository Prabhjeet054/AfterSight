//! `OcrEngine` on Tesseract (`sys::tesseract`), bounded like the other
//! backends: a deadline per call and a cap on recognitions in flight.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use aftersight_capture::{CaptureError, DegradeReason, Image, OcrEngine, OcrLevel, TextBlock};
use aftersight_core::CoreError;

use crate::model::{OcrFailure, OcrOs};
use crate::pixels::{fit, to_rgba, PixelFormat};
use crate::text_logic::normalize_lines;

/// Recognitions running at once, abandoned ones included. Past this a call
/// fails with the deadline error instead of starting another thread.
pub const IN_FLIGHT_LIMIT: usize = 4;

/// Longest edge handed to Tesseract. Larger frames cost time without
/// helping screen text, which is already at its display size.
pub const OCR_MAX_EDGE: u32 = 2_600;

/// `OcrEngine` for Linux. Both levels run the same recognizer (the
/// `tessdata_fast` LSTM model).
pub struct LinuxOcr<O: OcrOs> {
    os: Arc<O>,
    max_edge: u32,
    no_language: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
}

impl<O: OcrOs> LinuxOcr<O> {
    /// `max_edge` caps the image handed to Tesseract (`None`: [`OCR_MAX_EDGE`]).
    #[must_use]
    pub fn new(os: O, max_edge: Option<u32>) -> Self {
        Self {
            os: Arc::new(os),
            max_edge: max_edge.unwrap_or(OCR_MAX_EDGE).clamp(64, OCR_MAX_EDGE),
            no_language: Arc::new(AtomicBool::new(false)),
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// `NoOcrLanguage` while no verified `traineddata` (model kind `ocr`)
    /// is installed. Cleared by the next successful recognition.
    #[must_use]
    pub fn degrade_reason(&self) -> Option<DegradeReason> {
        self.no_language.load(Ordering::Relaxed).then_some(DegradeReason::NoOcrLanguage)
    }
}

impl<O: OcrOs> OcrEngine for LinuxOcr<O> {
    fn recognize(
        &self,
        image: Image<'_>,
        _level: OcrLevel,
        deadline: Instant,
    ) -> Result<Vec<TextBlock>, CoreError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CaptureError::deadline_error());
        }
        let (width, height) = fit(image.width, image.height, self.max_edge);
        let pixels = if (width, height) == (image.width, image.height) {
            image.rgba.to_vec()
        } else {
            let stride = usize::try_from(image.width).unwrap_or(0).saturating_mul(4);
            to_rgba(image.rgba, image.width, image.height, stride, PixelFormat::Rgba, width, height)
                .ok_or_else(|| CoreError::capture("the OCR image does not match its size"))?
        };
        if self.in_flight.fetch_add(1, Ordering::AcqRel) >= IN_FLIGHT_LIMIT {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return Err(CaptureError::deadline_error());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let os = Arc::clone(&self.os);
        let in_flight = Arc::clone(&self.in_flight);
        let spawned =
            std::thread::Builder::new().name("aftersight-ocr".to_owned()).spawn(move || {
                let result = os.recognize(&pixels, width, height);
                in_flight.fetch_sub(1, Ordering::AcqRel);
                let _ = tx.send(result);
            });
        if spawned.is_err() {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return Err(CaptureError::backend_error());
        }
        match rx.recv_timeout(remaining) {
            Ok(Ok(lines)) => {
                self.no_language.store(false, Ordering::Relaxed);
                Ok(normalize_lines(lines, width, height)
                    .into_iter()
                    .map(|line| TextBlock {
                        text: line.text,
                        x: line.x,
                        y: line.y,
                        width: line.width,
                        height: line.height,
                    })
                    .collect())
            }
            Ok(Err(OcrFailure::NoLanguage)) => {
                self.no_language.store(true, Ordering::Relaxed);
                Err(CoreError::capture(
                    "no OCR language data is installed (aftersight models install tesseract-eng)",
                ))
            }
            Ok(Err(OcrFailure::Failed(why))) => Err(CoreError::capture(why)),
            Err(_) => Err(CaptureError::deadline_error()),
        }
    }
}
