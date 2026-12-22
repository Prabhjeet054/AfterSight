//! [`ScreenOs`] on Windows.

use std::sync::atomic::{AtomicBool, Ordering};

use super::dpi::ensure_per_monitor_v2;
use super::util::ComApartment;
use super::wgc::{grab, GpuSlot, Target};
use super::windows_list::{foreground, monitors, windows};
use crate::model::{Frame, GrabError, OsDisplay, ScreenOs, WindowInfo};

/// Windows.Graphics.Capture behind [`ScreenOs`].
pub struct WinScreen {
    gpu: GpuSlot,
    borderless: AtomicBool,
}

impl WinScreen {
    /// Sets per-monitor DPI awareness v2 first, so every rectangle is in
    /// physical pixels. `borderless` comes from
    /// [`request_borderless`](super::request_borderless); without it
    /// Windows draws the yellow capture border during each grab.
    #[must_use]
    pub fn new(borderless: bool) -> Self {
        ensure_per_monitor_v2();
        Self { gpu: GpuSlot::new(), borderless: AtomicBool::new(borderless) }
    }

    /// As [`new`](Self::new), with the Direct3D 11 debug layer, for leak
    /// tests. Grabs fail when the "Graphics Tools" optional feature is not
    /// installed. Never used in production.
    #[must_use]
    pub fn with_debug_layer(borderless: bool) -> Self {
        ensure_per_monitor_v2();
        Self { gpu: GpuSlot::debug(), borderless: AtomicBool::new(borderless) }
    }

    /// Direct3D objects still alive on the kept device, one line each
    /// (`Live ID3D11Texture2D at ...`), the device itself left out. Needs
    /// [`with_debug_layer`](Self::with_debug_layer). Waits for a grab in
    /// progress.
    ///
    /// # Errors
    ///
    /// Without the debug layer, or when the report cannot be read.
    pub fn live_d3d_objects(&self) -> Result<Vec<String>, &'static str> {
        self.gpu.live_objects()
    }
}

impl ScreenOs for WinScreen {
    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str> {
        let list: Vec<OsDisplay> = monitors().into_iter().map(|monitor| monitor.display).collect();
        if list.is_empty() {
            Err("no monitors are attached")
        } else {
            Ok(list)
        }
    }

    fn foreground(&self) -> Option<WindowInfo> {
        foreground()
    }

    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str> {
        Ok(windows())
    }

    fn grab_window(&self, hwnd: u64, max_edge: u32) -> Result<Frame, GrabError> {
        let _com = ComApartment::mta();
        let window = super::windows_list::describe(super::util::hwnd_from(hwnd));
        let borderless = self.borderless.load(Ordering::Relaxed);
        self.gpu.with(|gpu| grab(gpu, Target::Window(hwnd), max_edge, borderless, window.rect))
    }

    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError> {
        let _com = ComApartment::mta();
        let monitor = monitors()
            .into_iter()
            .find(|monitor| monitor.display.id == display_id)
            .ok_or(GrabError::Gone)?;
        let borderless = self.borderless.load(Ordering::Relaxed);
        self.gpu.with(|gpu| {
            grab(gpu, Target::Monitor(monitor.handle), max_edge, borderless, monitor.display.rect)
        })
    }
}
