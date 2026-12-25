//! Tesseract OCR (libtesseract 5, LSTM engine) from a verified
//! `traineddata` file.
//!
//! The daemon opens the model through the signed manifest (kind `ocr`) and
//! hands over the verified path; the file's bytes are read once and
//! Tesseract is initialised from memory (`TessBaseAPIInit5`), so the path
//! is never reopened after verification. Tesseract instances are not
//! thread-safe; a small pool keeps up to [`POOL`] of them.

use std::ffi::CString;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use tesseract_plumbing::tesseract_sys::{
    TessOcrEngineMode_OEM_LSTM_ONLY, TessPageSegMode_PSM_AUTO,
};
use tesseract_plumbing::TessBaseApi;

use crate::model::{OcrFailure, OcrLine, OcrOs};
use crate::text_logic::parse_tsv;

/// Idle Tesseract instances kept (each holds the model, about 20 MB).
pub const POOL: usize = 2;
/// Largest `traineddata` accepted (tessdata_best English is about 15 MB).
const MAX_DATA: u64 = 64 * 1024 * 1024;

/// The Tesseract `OcrOs`.
pub struct TesseractOcr {
    data: Option<(Arc<Vec<u8>>, CString)>,
    pool: Mutex<Vec<TessBaseApi>>,
}

impl TesseractOcr {
    /// Loads `file` (a verified `<lang>.traineddata`). The language is the
    /// file stem.
    pub fn load(file: &Path) -> Result<Self, &'static str> {
        let language = file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or("the OCR model file has no language name")?;
        let size = std::fs::metadata(file).map_err(|_| "the OCR model file is unreadable")?.len();
        if size == 0 || size > MAX_DATA {
            return Err("the OCR model file has an unexpected size");
        }
        let bytes = std::fs::read(file).map_err(|_| "the OCR model file is unreadable")?;
        let language = CString::new(language).map_err(|_| "the OCR language name is invalid")?;
        let ocr = Self { data: Some((Arc::new(bytes), language)), pool: Mutex::new(Vec::new()) };
        // Fail now, not on the first frame, when the data is unusable.
        let api = ocr.instance().map_err(|_| "Tesseract could not load the OCR model")?;
        ocr.give_back(api);
        Ok(ocr)
    }

    /// No model installed: every call reports [`OcrFailure::NoLanguage`]
    /// (the source shows `Degraded(NoOcrLanguage)`).
    #[must_use]
    pub fn missing() -> Self {
        Self { data: None, pool: Mutex::new(Vec::new()) }
    }

    fn instance(&self) -> Result<TessBaseApi, OcrFailure> {
        if let Some(api) = self.pool.lock().unwrap_or_else(PoisonError::into_inner).pop() {
            return Ok(api);
        }
        let (data, language) = self.data.as_ref().ok_or(OcrFailure::NoLanguage)?;
        let mut api = TessBaseApi::create();
        api.init_1(data, Some(language.as_c_str()), TessOcrEngineMode_OEM_LSTM_ONLY)
            .map_err(|_| OcrFailure::Failed("Tesseract could not load the OCR model"))?;
        api.set_page_seg_mode(TessPageSegMode_PSM_AUTO);
        Ok(api)
    }

    fn give_back(&self, api: TessBaseApi) {
        let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        if pool.len() < POOL {
            pool.push(api);
        }
    }
}

impl OcrOs for TesseractOcr {
    fn recognize(&self, rgba: &[u8], width: u32, height: u32) -> Result<Vec<OcrLine>, OcrFailure> {
        let w =
            i32::try_from(width).map_err(|_| OcrFailure::Failed("the OCR image is too large"))?;
        let h =
            i32::try_from(height).map_err(|_| OcrFailure::Failed("the OCR image is too large"))?;
        let mut api = self.instance()?;
        let result = (|| {
            api.set_image(
                rgba,
                w,
                h,
                4,
                w.checked_mul(4).ok_or(OcrFailure::Failed("the OCR image is too large"))?,
            )
            .map_err(|_| OcrFailure::Failed("the OCR image does not match its size"))?;
            // Screen text is at display resolution; 96 dpi keeps Tesseract
            // from guessing (and warning) per frame.
            api.set_source_resolution(96);
            api.recognize()
                .map_err(|_| OcrFailure::Failed("Tesseract could not recognize the image"))?;
            let tsv = api
                .get_tsv_text(0)
                .map_err(|_| OcrFailure::Failed("Tesseract returned no text layout"))?;
            Ok(parse_tsv(&tsv.as_ref().to_string_lossy()))
        })();
        self.give_back(api);
        result
    }
}
