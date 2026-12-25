//! The `aftersight-capture` traits over the [`crate::model`] OS traits
//! (feature `capture`).
//!
//! - [`LinuxScreen`]: `ScreenSource` through the shared `ScreenEngine`
//!   (thread per call, 2 s timeout, wedge counting), with a grabber that
//!   applies the backend's exclusion rule.
//! - [`LinuxText`]: `TextSource` on a dedicated AT-SPI thread.
//! - [`LinuxOcr`]: `OcrEngine` with a deadline and an in-flight cap.
//! - [`LinuxTriggers`]: `TriggerSource` from focus events and the idle
//!   counter through the shared `TriggerEngine` (500 ms focus debounce).

mod ocr;
mod screen;
mod text;
mod trigger;

pub use ocr::LinuxOcr;
pub use screen::{CaptureMode, LinuxGrabber, LinuxScreen, WaylandRules};
pub use text::{LinuxText, NO_AX, UNKNOWN_APP_ID, UNKNOWN_APP_NAME};
pub use trigger::LinuxTriggers;

use aftersight_capture::ScreenRect;

use crate::model::Rect;

/// A rectangle as the pipeline's `ScreenRect`.
#[allow(clippy::cast_lossless)]
pub(crate) fn screen_rect(rect: Rect) -> ScreenRect {
    ScreenRect {
        x: f64::from(rect.left),
        y: f64::from(rect.top),
        width: f64::from(rect.width()),
        height: f64::from(rect.height()),
    }
}
