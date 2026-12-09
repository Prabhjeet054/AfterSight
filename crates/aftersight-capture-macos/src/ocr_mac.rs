//! On-device text recognition. The image is a `CGImage` in this process.
//!
//! Vision runs on a side thread so a stuck request cannot hold an OCR worker
//! past the deadline. At most two of those calls stay in flight.

use std::ffi::{c_char, CStr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Instant;

use aftersight_capture::{sort_reading_order, CaptureError, Image, OcrEngine, OcrLevel, TextBlock};
use aftersight_core::CoreError;
use objc2::runtime::AnyObject;
use objc2::AnyThread;
use objc2_core_foundation::{CGFloat, CGRect};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo,
};
use objc2_foundation::{NSArray, NSDictionary, NSString};
use objc2_vision::{
    VNImageOption, VNImageRequestHandler, VNRecognizeTextRequest, VNRecognizeTextRequestRevision3,
    VNRequest, VNRequestTextRecognitionLevel,
};

use crate::screen::fit_longest_edge;

/// Longest edge passed to Vision. Matches the stored-frame cap.
pub const OCR_MAX_EDGE: u32 = 2_560;

/// Abandoned Vision calls allowed at once. A third call returns at once.
const IN_FLIGHT_LIMIT: usize = 2;

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Denies outbound network and allows local files, Mach, and devices so Vision
/// can still run. `network-outbound` is not allowed.
const PROFILE: &[u8] = b"\
(version 1)\
(deny default)\
(allow file-read*)\
(allow file-write*)\
(allow ipc-posix-shm)\
(allow mach-lookup)\
(allow mach-register)\
(allow signal)\
(allow sysctl-read)\
(allow system-socket)\
(allow iokit-open)\
\0";

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> i32;
    fn sandbox_free_error(errorbuf: *mut c_char);
}

struct InFlight;

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// On-device OCR. Idle captures use accurate recognition. Other captures use fast.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacOcrEngine;

impl MacOcrEngine {
    /// An engine with no retained model state.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl OcrEngine for MacOcrEngine {
    fn recognize(
        &self,
        image: Image<'_>,
        level: OcrLevel,
        deadline: Instant,
    ) -> Result<Vec<TextBlock>, CoreError> {
        recognize(image, level, deadline)
    }
}

/// Pixel size Vision will see. A 12000×12000 buffer is sampled down, not allocated.
#[must_use]
pub fn ocr_pixel_size(width: u32, height: u32) -> (u32, u32) {
    fit_longest_edge(width, height, OCR_MAX_EDGE)
}

/// Denies outbound sockets in this process.
///
/// The profile is default-deny, then allows local files, Mach, and devices so
/// Vision still runs. It does not allow `network-outbound`. The OCR test
/// installs it, checks that a TCP connect fails, and checks that recognition
/// still returns.
///
/// # Errors
///
/// The sandbox refused the profile. The string is the sandbox message.
pub fn deny_outbound_network() -> Result<(), String> {
    let mut error = std::ptr::null_mut();
    // SAFETY: `PROFILE` is a NUL-terminated sandbox profile. `error` is either
    // left null or set to a buffer this function frees with `sandbox_free_error`.
    // A flags value of 0 applies the profile string.
    let rc = unsafe { sandbox_init(PROFILE.as_ptr().cast(), 0, &raw mut error) };
    if rc == 0 {
        return Ok(());
    }
    if error.is_null() {
        return Err(String::from("sandbox_init failed"));
    }
    // SAFETY: `sandbox_init` wrote a NUL-terminated string into `error`.
    // The copy finishes before `sandbox_free_error` releases it.
    let message = unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned();
    // SAFETY: `error` was returned by `sandbox_init` in this call.
    unsafe { sandbox_free_error(error) };
    Err(message)
}

fn recognize(
    image: Image<'_>,
    level: OcrLevel,
    deadline: Instant,
) -> Result<Vec<TextBlock>, CoreError> {
    if Instant::now() >= deadline {
        return Err(CaptureError::deadline_error());
    }
    let (pixels, width, height) = owned_sample(image)?;
    if IN_FLIGHT.fetch_add(1, Ordering::Relaxed) >= IN_FLIGHT_LIMIT {
        IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
        return Err(CaptureError::deadline_error());
    }
    let flight = InFlight;
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("aftersight-ocr".to_owned()).spawn(move || {
        let result = objc2::rc::autoreleasepool(|_| read_text(&pixels, width, height, level));
        let _ = tx.send(result);
        drop(flight);
    });
    if spawned.is_err() {
        return Err(CaptureError::backend_error());
    }
    let wait = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(wait) {
        Ok(result) => result,
        Err(_timeout) => Err(CaptureError::deadline_error()),
    }
}

fn owned_sample(image: Image<'_>) -> Result<(Vec<u8>, u32, u32), CoreError> {
    let (width, height) = ocr_pixel_size(image.width, image.height);
    if width == 0 || height == 0 {
        return Err(CaptureError::backend_error());
    }
    let Some(src_bytes) = byte_len(image.width, image.height) else {
        return Err(CaptureError::backend_error());
    };
    if image.rgba.len() < src_bytes {
        return Err(CaptureError::backend_error());
    }
    if width == image.width && height == image.height {
        return Ok((image.rgba[..src_bytes].to_vec(), width, height));
    }
    let Some(dest_bytes) = byte_len(width, height) else {
        return Err(CaptureError::backend_error());
    };
    let mut out = vec![0_u8; dest_bytes];
    for y in 0..height {
        let sy = y * image.height / height;
        for x in 0..width {
            let sx = x * image.width / width;
            let source = offset(sx, sy, image.width);
            let dest = offset(x, y, width);
            out[dest..dest + 4].copy_from_slice(&image.rgba[source..source + 4]);
        }
    }
    Ok((out, width, height))
}

fn byte_len(width: u32, height: u32) -> Option<usize> {
    usize::try_from(width).ok()?.checked_mul(usize::try_from(height).ok()?)?.checked_mul(4)
}

fn offset(x: u32, y: u32, width: u32) -> usize {
    usize::try_from(y)
        .unwrap_or(0)
        .saturating_mul(usize::try_from(width).unwrap_or(0))
        .saturating_add(usize::try_from(x).unwrap_or(0))
        .saturating_mul(4)
}

fn read_text(
    pixels: &[u8],
    width: u32,
    height: u32,
    level: OcrLevel,
) -> Result<Vec<TextBlock>, CoreError> {
    let image = cg_image(pixels, width, height)?;
    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(vision_level(level));
    request.setUsesLanguageCorrection(true);
    // SAFETY: revision 3 is `VNRecognizeTextRequestRevision3`, the first revision
    // that honors automatic language detection. The request was just created.
    unsafe { request.setRevision(VNRecognizeTextRequestRevision3) };
    request.setAutomaticallyDetectsLanguage(true);
    let options = NSDictionary::<VNImageOption, AnyObject>::new();
    // SAFETY: `image` is a live `CGImage` whose bytes are `pixels`, which this
    // function holds until `perform` returns. `options` is an empty dictionary.
    let handler = unsafe {
        VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            &image,
            &options,
        )
    };
    let request_ref: &VNRequest = &request;
    let requests = NSArray::from_slice(&[request_ref]);
    if handler.performRequests_error(&requests).is_err() {
        return Err(CaptureError::backend_error());
    }
    let Some(results) = request.results() else {
        return Ok(Vec::new());
    };
    let mut blocks = Vec::new();
    for index in 0..results.count() {
        let observation = results.objectAtIndex(index);
        let candidates = observation.topCandidates(1);
        if candidates.count() == 0 {
            continue;
        }
        let text = ns_owned(&candidates.objectAtIndex(0).string());
        if text.is_empty() {
            continue;
        }
        // SAFETY: `observation` is a result of the request just performed.
        // `boundingBox` returns the rectangle by value.
        let rect = unsafe { observation.boundingBox() };
        let (x, y, box_width, box_height) = top_left_box(rect);
        blocks.push(TextBlock { text, x, y, width: box_width, height: box_height });
    }
    sort_reading_order(&mut blocks);
    Ok(blocks)
}

fn vision_level(level: OcrLevel) -> VNRequestTextRecognitionLevel {
    match level {
        OcrLevel::Accurate => VNRequestTextRecognitionLevel::Accurate,
        OcrLevel::Fast => VNRequestTextRecognitionLevel::Fast,
    }
}

fn cg_image(
    pixels: &[u8],
    width: u32,
    height: u32,
) -> Result<objc2_core_foundation::CFRetained<CGImage>, CoreError> {
    let width = usize::try_from(width).unwrap_or(0);
    let height = usize::try_from(height).unwrap_or(0);
    let row = width.saturating_mul(4);
    if pixels.len() < row.saturating_mul(height) {
        return Err(CaptureError::backend_error());
    }
    // SAFETY: `pixels` outlives the image. The release callback is null, so
    // Core Graphics does not free the buffer. This function drops the image
    // before returning, after Vision has finished reading it. The caller of
    // `read_text` keeps `pixels` for that whole call.
    let provider = unsafe {
        CGDataProvider::with_data(std::ptr::null_mut(), pixels.as_ptr().cast(), pixels.len(), None)
    }
    .ok_or_else(CaptureError::backend_error)?;
    let space = CGColorSpace::new_device_rgb().ok_or_else(CaptureError::backend_error)?;
    let info = CGBitmapInfo(CGImageAlphaInfo::Last.0 | CGImageByteOrderInfo::Order32Big.0);
    // SAFETY: `provider` borrows `pixels` until the image is released. `decode`
    // is null. The bitmap is 8 bits per channel, 32 bits per pixel, device RGB,
    // with the alpha byte last.
    unsafe {
        CGImage::new(
            width,
            height,
            8,
            32,
            row,
            Some(&space),
            info,
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }
    .ok_or_else(CaptureError::backend_error)
}

fn top_left_box(rect: CGRect) -> (f32, f32, f32, f32) {
    let x = unit(rect.origin.x);
    let height = unit(rect.size.height);
    let y = (1.0 - unit(rect.origin.y) - height).clamp(0.0, 1.0);
    (x, y, unit(rect.size.width), height)
}

#[allow(clippy::cast_possible_truncation)]
fn unit(value: CGFloat) -> f32 {
    let value = value as f32;
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn ns_owned(value: &NSString) -> String {
    let ptr = value.UTF8String();
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: `UTF8String` is a NUL-terminated view of `value` for this call.
    // The bytes are copied before `value` is released.
    unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use aftersight_capture::{Image, OcrEngine, OcrLevel};

    use super::{ocr_pixel_size, MacOcrEngine, OCR_MAX_EDGE};

    #[test]
    fn a_twelve_thousand_pixel_edge_is_capped_before_ocr() {
        assert_eq!(ocr_pixel_size(12_000, 12_000), (OCR_MAX_EDGE, OCR_MAX_EDGE));
        assert_eq!(ocr_pixel_size(12_000, 1_000).0, OCR_MAX_EDGE);
        assert!(ocr_pixel_size(12_000, 1_000).1 < OCR_MAX_EDGE);
        assert_eq!(ocr_pixel_size(80, 40), (80, 40));
    }

    #[test]
    fn a_twelve_k_frame_misses_a_past_deadline_before_sampling() {
        let rgba = [0_u8; 4];
        let started = Instant::now();
        let result = MacOcrEngine::new().recognize(
            Image { rgba: &rgba, width: 12_000, height: 12_000 },
            OcrLevel::Fast,
            Instant::now(),
        );
        let elapsed = started.elapsed();
        eprintln!("12k past deadline {elapsed:?}");
        assert!(result.is_err(), "a passed deadline must not return text");
        assert!(elapsed < Duration::from_millis(200), "deadline check took {elapsed:?}");
    }

    #[test]
    fn accurate_recognition_returns() {
        let rgba = vec![255_u8; 64 * 64 * 4];
        let engine = MacOcrEngine::new();
        let started = Instant::now();
        let cold = engine.recognize(
            Image { rgba: &rgba, width: 64, height: 64 },
            OcrLevel::Accurate,
            Instant::now() + Duration::from_secs(90),
        );
        let cold_elapsed = started.elapsed();
        eprintln!("accurate cold {cold_elapsed:?}");
        assert!(cold.is_ok(), "accurate recognition failed: {cold:?}");
        let warm = Instant::now();
        let again = engine.recognize(
            Image { rgba: &rgba, width: 64, height: 64 },
            OcrLevel::Accurate,
            Instant::now() + Duration::from_secs(3),
        );
        let warm_elapsed = warm.elapsed();
        eprintln!("accurate warm {warm_elapsed:?}");
        assert!(again.is_ok(), "warm accurate recognition failed: {again:?}");
        assert!(warm_elapsed < Duration::from_secs(3), "warm accurate took {warm_elapsed:?}");
    }

    #[test]
    fn recognition_returns_inside_three_seconds() {
        let rgba = vec![255_u8; 64 * 64 * 4];
        let started = Instant::now();
        let result = MacOcrEngine::new().recognize(
            Image { rgba: &rgba, width: 64, height: 64 },
            OcrLevel::Fast,
            Instant::now() + Duration::from_secs(3),
        );
        let elapsed = started.elapsed();
        eprintln!("fast blank {elapsed:?}");
        assert!(result.is_ok(), "recognition failed: {result:?}");
        assert!(elapsed < Duration::from_secs(3), "recognition took {elapsed:?}");
    }
}
