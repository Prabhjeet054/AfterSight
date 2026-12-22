//! The `aftersight-capture` traits over the [`crate::model`] OS traits
//! (feature `capture`).
//!
//! - [`WindowsScreen`]: `ScreenSource` through the shared
//!   `ScreenEngine` (thread per call, 2 s timeout, wedge counting), with a
//!   grabber that applies the capture mode and the exclusion rule.
//! - [`WindowsText`]: `TextSource` on a dedicated UI Automation thread.
//! - [`WindowsOcr`]: `OcrEngine` with a deadline and an in-flight cap.
//! - [`WindowsTriggers`]: `TriggerSource` from hook events and idle age
//!   through the shared `TriggerEngine` (500 ms focus debounce).

mod ocr;
mod screen;
mod text;
mod trigger;

pub use ocr::WindowsOcr;
pub use screen::{CaptureMode, WindowsGrabber, WindowsScreen};
pub use text::WindowsText;
pub use trigger::WindowsTriggers;

use aftersight_capture::ScreenRect;

use crate::model::Rect;

/// A physical-pixel rectangle as the pipeline's `ScreenRect`.
#[allow(clippy::cast_lossless)]
pub(crate) fn screen_rect(rect: Rect) -> ScreenRect {
    ScreenRect {
        x: f64::from(rect.left),
        y: f64::from(rect.top),
        width: f64::from(rect.width()),
        height: f64::from(rect.height()),
    }
}
