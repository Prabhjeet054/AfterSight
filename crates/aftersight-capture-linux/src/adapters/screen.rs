//! `ScreenSource` for Linux: one grabber, two backends.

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
use crate::exclusion::{is_excluded, wayland_refusal, x11_refuses_monitor};
use crate::model::{
    AppIdentity, AppsOs, Backend, Frame, GrabError, OsDisplay, ScreenOs, WindowInfo,
};

/// `platform.linux.capture_mode`, for X11. The portal always shares whole
/// monitors.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CaptureMode {
    /// Only the focused window, by id (default). No other window's pixels
    /// can be in the frame.
    #[default]
    Window,
    /// The root window, refused while an excluded or private window is on
    /// the monitor.
    Monitor,
}

/// How exclusion works on Wayland.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaylandRules {
    /// `platform.linux.skip_while_excluded_visible` (default on).
    pub skip_while_excluded_visible: bool,
}

impl Default for WaylandRules {
    fn default() -> Self {
        Self { skip_while_excluded_visible: true }
    }
}

/// The [`FrameGrabber`] for the shared screen engine.
pub struct LinuxGrabber<S: ScreenOs> {
    os: Arc<S>,
    apps: Option<Arc<dyn AppsOs>>,
    mode: CaptureMode,
    rules: WaylandRules,
    denied: Arc<AtomicBool>,
}

fn find(displays: &[OsDisplay], id: i64) -> Result<&OsDisplay, CoreError> {
    displays
        .iter()
        .find(|display| display.id == id)
        .ok_or_else(|| CoreError::capture("that monitor is not attached"))
}

fn own(app: &AppIdentity, request: &GrabRequest) -> bool {
    request.exclude_own_process && app.pid != 0 && app.pid == std::process::id()
}

/// X11 monitor mode: an excluded, private or own window on the monitor.
fn x11_refuses(windows: &[WindowInfo], display: &OsDisplay, request: &GrabRequest) -> bool {
    x11_refuses_monitor(windows, &display.rect, &request.excluded_bundles)
        || windows.iter().any(|window| {
            own(&window.app, request) && window.on_screen() && window.rect.intersects(&display.rect)
        })
}

impl<S: ScreenOs> LinuxGrabber<S> {
    /// The portal session was refused or stopped: sticky, like a grab
    /// that found it gone (the session may end while no grab runs).
    fn check_denied(&self) -> Result<(), CoreError> {
        if self.os.denied() {
            self.denied.store(true, Ordering::Relaxed);
        }
        if self.denied.load(Ordering::Relaxed) {
            return Err(CoreError::capture("screen sharing was refused or stopped"));
        }
        Ok(())
    }

    fn convert(&self, result: Result<Frame, GrabError>) -> Result<CapturedFrame, CoreError> {
        match result {
            Ok(frame) => Ok(CapturedFrame {
                width: frame.width,
                height: frame.height,
                rgba: frame.rgba,
                shown: Some(screen_rect(frame.shown)),
            }),
            Err(GrabError::Denied) => {
                // Sticky: the portal session is gone, and only the user can
                // grant a new one (Phase 0 rule).
                self.denied.store(true, Ordering::Relaxed);
                Err(CoreError::capture("screen sharing was refused or stopped"))
            }
            Err(GrabError::Gone) => {
                tracing::debug!("grab: the window or monitor went away");
                Err(CoreError::capture("the window or monitor went away"))
            }
            Err(GrabError::Failed(why)) => {
                tracing::debug!(why, "grab failed");
                Err(CoreError::capture(why))
            }
        }
    }

    /// The Wayland rule (exclusion.rs) for every monitor at once.
    fn wayland_refuses(&self, request_excluded: &[String], exclude_own: bool) -> bool {
        let Some(apps) = self.apps.as_ref() else {
            // No app view at all: nothing can be checked, so nothing is
            // captured while any exclusion is configured.
            return !request_excluded.is_empty();
        };
        let mut view = apps.view();
        if exclude_own {
            let me = std::process::id();
            if view.focused.as_ref().is_some_and(|app| app.pid == me)
                || view.visible.iter().any(|app| app.pid == me)
            {
                return true;
            }
            view.running.retain(|app| app.pid != me);
        }
        wayland_refusal(&view, request_excluded, self.rules.skip_while_excluded_visible).is_some()
    }

    fn windows(&self) -> Result<Vec<WindowInfo>, CoreError> {
        self.os.windows().map_err(CoreError::capture)
    }
}

impl<S: ScreenOs> FrameGrabber for LinuxGrabber<S> {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, CoreError> {
        self.check_denied()?;
        let displays = self.os.displays().map_err(|why| {
            tracing::debug!(why, "listing the shared monitors failed");
            CoreError::capture(why)
        })?;
        let front = self.os.focused().map(|window| window.rect);
        let first = displays.first().map(|display| display.id);
        Ok(displays
            .into_iter()
            .map(|display| DisplayInfo {
                focused: front
                    .map_or(Some(display.id) == first, |rect| rect.intersects(&display.rect)),
                id: display.id,
                name: display.name,
                width: display.rect.width(),
                height: display.rect.height(),
            })
            .collect())
    }

    fn grab(&self, request: &GrabRequest) -> Result<CapturedFrame, CoreError> {
        self.check_denied()?;
        let displays = self.os.displays().map_err(CoreError::capture)?;
        let display = find(&displays, request.monitor_id)?;
        match (self.os.backend(), self.mode) {
            (Backend::Portal, _) => {
                if self.wayland_refuses(&request.excluded_bundles, request.exclude_own_process) {
                    tracing::debug!("grab refused: an excluded app is focused or may be visible");
                    return Err(CaptureError::excluded_visible_error());
                }
                let frame = self.convert(self.os.grab_display(display.id, request.max_edge))?;
                // Focus moved to an excluded app during the grab: dropped,
                // never masked.
                if self.wayland_refuses(&request.excluded_bundles, request.exclude_own_process) {
                    return Err(CaptureError::excluded_visible_error());
                }
                Ok(frame)
            }
            (Backend::X11, CaptureMode::Window) => {
                let window = self
                    .os
                    .focused()
                    .filter(WindowInfo::on_screen)
                    .ok_or_else(|| CoreError::capture("no focused window to capture"))?;
                if window.private
                    || is_excluded(&window.app, &request.excluded_bundles)
                    || own(&window.app, request)
                {
                    return Err(CaptureError::excluded_visible_error());
                }
                if !window.rect.intersects(&display.rect) {
                    return Err(CoreError::capture("the focused window is not on that monitor"));
                }
                self.convert(self.os.grab_window(window.id, request.max_edge))
            }
            (Backend::X11, CaptureMode::Monitor) => {
                if x11_refuses(&self.windows()?, display, request) {
                    return Err(CaptureError::excluded_visible_error());
                }
                let frame = self.convert(self.os.grab_display(display.id, request.max_edge))?;
                if x11_refuses(&self.windows()?, display, request) {
                    return Err(CaptureError::excluded_visible_error());
                }
                Ok(frame)
            }
        }
    }

    fn excluded_visible(&self, monitor_id: i64, excluded: &[String]) -> Result<bool, CoreError> {
        match (self.os.backend(), self.mode) {
            (Backend::Portal, _) => Ok(self.wayland_refuses(excluded, false)),
            // One window by id: grab() refuses an excluded focused app.
            (Backend::X11, CaptureMode::Window) => Ok(false),
            (Backend::X11, CaptureMode::Monitor) => {
                let displays = self.os.displays().map_err(CoreError::capture)?;
                let display = find(&displays, monitor_id)?;
                Ok(x11_refuses_monitor(&self.windows()?, &display.rect, excluded))
            }
        }
    }
}

/// `ScreenSource` on the portal or X11.
pub struct LinuxScreen<S: ScreenOs> {
    engine: ScreenEngine<LinuxGrabber<S>>,
    denied: Arc<AtomicBool>,
    backend: Backend,
}

impl<S: ScreenOs> LinuxScreen<S> {
    /// `apps` is the Wayland app view (AT-SPI, foreign-toplevel, `/proc`);
    /// unused on X11. `options.idle_captures_all` is forced off in X11
    /// window mode: an idle trigger grabs the focused window once.
    #[must_use]
    pub fn new(
        os: S,
        apps: Option<Arc<dyn AppsOs>>,
        mode: CaptureMode,
        rules: WaylandRules,
        mut options: ScreenOptions,
    ) -> Self {
        let backend = os.backend();
        let mode = if backend == Backend::Portal { CaptureMode::Monitor } else { mode };
        options.idle_captures_all = options.idle_captures_all && mode == CaptureMode::Monitor;
        let denied = Arc::new(AtomicBool::new(false));
        let grabber =
            LinuxGrabber { os: Arc::new(os), apps, mode, rules, denied: Arc::clone(&denied) };
        Self { engine: ScreenEngine::new(grabber, options), denied, backend }
    }

    /// The backend in use.
    #[must_use]
    pub const fn backend(&self) -> Backend {
        self.backend
    }

    /// The engine, for `monitors_for` and the wedge counters.
    #[must_use]
    pub const fn engine(&self) -> &ScreenEngine<LinuxGrabber<S>> {
        &self.engine
    }

    /// `PermissionRevoked` once the portal refused or closed the session.
    /// It stays until [`clear_denial`](Self::clear_denial), which the
    /// daemon calls only after the user granted capture again.
    #[must_use]
    pub fn fault_reason(&self) -> Option<FaultReason> {
        self.denied.load(Ordering::Relaxed).then_some(FaultReason::PermissionRevoked)
    }

    /// Forgets a denial after the user granted a new portal session.
    pub fn clear_denial(&self) {
        self.denied.store(false, Ordering::Relaxed);
    }

    /// `CaptureWedge` after three abandoned grabs in a row.
    #[must_use]
    pub fn degrade_reason(&self) -> Option<DegradeReason> {
        self.engine.degrade_reason()
    }
}

impl<S: ScreenOs> ScreenSource for LinuxScreen<S> {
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
