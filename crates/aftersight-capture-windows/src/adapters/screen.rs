//! `ScreenSource` for Windows.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use aftersight_capture::engine::screen::{
    CapturedFrame, DisplayInfo, FrameGrabber, GrabRequest, ScreenEngine, ScreenOptions,
};
use aftersight_capture::{
    CaptureError, DegradeReason, FaultReason, Monitor, RgbaBuffer, ScreenSource,
};
use aftersight_core::CoreError;

use super::screen_rect;
use crate::exclusion::{excluded_on_monitor, is_excluded};
use crate::model::{Frame, GrabError, OsDisplay, ScreenOs, WindowInfo};

/// `capture_mode` from settings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CaptureMode {
    /// Only the foreground window, by handle (default). No other window's
    /// pixels can be in the frame.
    #[default]
    Window,
    /// The whole monitor, refused while any excluded app's window is on it.
    Monitor,
}

impl CaptureMode {
    /// `"monitor"` is monitor mode; anything else is window mode.
    #[must_use]
    pub fn from_setting(value: &str) -> Self {
        if value.eq_ignore_ascii_case("monitor") {
            Self::Monitor
        } else {
            Self::Window
        }
    }
}

/// The [`FrameGrabber`] for the shared screen engine.
pub struct WindowsGrabber<S: ScreenOs> {
    os: Arc<S>,
    mode: CaptureMode,
    denied: Arc<AtomicBool>,
}

fn find(displays: &[OsDisplay], id: i64) -> Result<&OsDisplay, CoreError> {
    displays
        .iter()
        .find(|display| display.id == id)
        .ok_or_else(|| CoreError::capture("that monitor is not attached"))
}

fn excluded(window: &WindowInfo, request: &GrabRequest) -> bool {
    is_excluded(&window.app_id, &request.excluded_bundles)
        || (request.exclude_own_process && window.pid == std::process::id())
}

impl<S: ScreenOs> WindowsGrabber<S> {
    fn convert(&self, result: Result<Frame, GrabError>) -> Result<CapturedFrame, CoreError> {
        match result {
            Ok(frame) => {
                self.denied.store(false, Ordering::Relaxed);
                Ok(CapturedFrame {
                    width: frame.width,
                    height: frame.height,
                    rgba: frame.rgba,
                    shown: Some(screen_rect(frame.shown)),
                })
            }
            Err(GrabError::AccessDenied) => {
                self.denied.store(true, Ordering::Relaxed);
                Err(CoreError::capture("Windows denied screen capture for this user"))
            }
            Err(GrabError::Gone) => Err(CoreError::capture("the window or monitor went away")),
            Err(GrabError::Failed(why)) => Err(CoreError::capture(why)),
        }
    }

    fn windows(&self) -> Result<Vec<WindowInfo>, CoreError> {
        self.os.windows().map_err(CoreError::capture)
    }
}

impl<S: ScreenOs> FrameGrabber for WindowsGrabber<S> {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, CoreError> {
        let displays = self.os.displays().map_err(CoreError::capture)?;
        let front = self.os.foreground().map(|window| window.rect);
        Ok(displays
            .into_iter()
            .map(|display| DisplayInfo {
                id: display.id,
                name: display.name,
                width: display.rect.width(),
                height: display.rect.height(),
                focused: front.is_some_and(|rect| rect.intersects(&display.rect)),
            })
            .collect())
    }

    fn grab(&self, request: &GrabRequest) -> Result<CapturedFrame, CoreError> {
        let displays = self.os.displays().map_err(CoreError::capture)?;
        let display = find(&displays, request.monitor_id)?;
        match self.mode {
            CaptureMode::Window => {
                let window = self
                    .os
                    .foreground()
                    .filter(WindowInfo::on_screen)
                    .ok_or_else(|| CoreError::capture("no foreground window to capture"))?;
                if excluded(&window, request) {
                    // No capture item is ever created for an excluded app.
                    return Err(CaptureError::excluded_visible_error());
                }
                if !window.rect.intersects(&display.rect) {
                    return Err(CoreError::capture("the foreground window is not on that monitor"));
                }
                self.convert(self.os.grab_window(window.hwnd, request.max_edge))
            }
            CaptureMode::Monitor => {
                let refuse = |windows: &[WindowInfo]| {
                    excluded_on_monitor(windows, &display.rect, &request.excluded_bundles)
                        || (request.exclude_own_process
                            && windows.iter().any(|window| {
                                window.pid == std::process::id()
                                    && window.on_screen()
                                    && window.rect.intersects(&display.rect)
                            }))
                };
                if refuse(&self.windows()?) {
                    return Err(CaptureError::excluded_visible_error());
                }
                let frame = self.convert(self.os.grab_display(display.id, request.max_edge))?;
                // An excluded window that appeared during the grab: the frame
                // is dropped, never masked.
                if refuse(&self.windows()?) {
                    return Err(CaptureError::excluded_visible_error());
                }
                Ok(frame)
            }
        }
    }

    fn excluded_visible(&self, monitor_id: i64, excluded: &[String]) -> Result<bool, CoreError> {
        if self.mode == CaptureMode::Window {
            // One window by handle: grab() refuses an excluded foreground app.
            return Ok(false);
        }
        let displays = self.os.displays().map_err(CoreError::capture)?;
        let display = find(&displays, monitor_id)?;
        Ok(excluded_on_monitor(&self.windows()?, &display.rect, excluded))
    }
}

/// `ScreenSource` on Windows.Graphics.Capture.
pub struct WindowsScreen<S: ScreenOs> {
    engine: ScreenEngine<WindowsGrabber<S>>,
    denied: Arc<AtomicBool>,
}

impl<S: ScreenOs> WindowsScreen<S> {
    /// `options.idle_captures_all` is forced off in window mode: an idle
    /// trigger grabs the foreground window once, not once per monitor.
    #[must_use]
    pub fn new(os: S, mode: CaptureMode, mut options: ScreenOptions) -> Self {
        options.idle_captures_all = options.idle_captures_all && mode == CaptureMode::Monitor;
        let denied = Arc::new(AtomicBool::new(false));
        let grabber = WindowsGrabber { os: Arc::new(os), mode, denied: Arc::clone(&denied) };
        Self { engine: ScreenEngine::new(grabber, options), denied }
    }

    /// The engine, for `monitors_for` and the wedge counters.
    #[must_use]
    pub const fn engine(&self) -> &ScreenEngine<WindowsGrabber<S>> {
        &self.engine
    }

    /// `PermissionRevoked` after Windows denied a grab (privacy setting or
    /// policy). Capture fails closed until a grab succeeds again.
    #[must_use]
    pub fn fault_reason(&self) -> Option<FaultReason> {
        self.denied.load(Ordering::Relaxed).then_some(FaultReason::PermissionRevoked)
    }

    /// Forgets a denial so the next grab asks Windows again. A faulted
    /// pipeline grabs nothing, so without this a user who turns capture
    /// back on in Settings would stay faulted; the daemon calls it on a
    /// slow timer, and a grab that is still denied sets the fault again.
    pub fn clear_denial(&self) {
        self.denied.store(false, Ordering::Relaxed);
    }

    /// `CaptureWedge` after three abandoned grabs in a row.
    #[must_use]
    pub fn degrade_reason(&self) -> Option<DegradeReason> {
        self.engine.degrade_reason()
    }
}

impl<S: ScreenOs> ScreenSource for WindowsScreen<S> {
    fn list_monitors(&self) -> Result<Vec<Monitor>, CoreError> {
        self.engine.list_monitors()
    }

    fn capture(
        &self,
        monitor_id: i64,
        deadline: Instant,
        dest: &mut RgbaBuffer,
    ) -> Result<(), CoreError> {
        self.engine.capture(monitor_id, deadline, dest)
    }

    fn excluded_visible(&self, monitor_id: i64) -> bool {
        self.engine.excluded_visible(monitor_id)
    }
}
