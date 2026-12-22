//! Plain types shared by the Windows OS layer (`win`) and the portable
//! logic, plus the traits the adapters drive. Nothing here calls Windows,
//! so it compiles and is tested on every OS.
//!
//! Coordinates: the process runs per-monitor DPI aware (v2), so window,
//! monitor and UI Automation rectangles, and WGC frames, are all in
//! physical pixels of the virtual screen. That is the space the pipeline's
//! `ScreenRect` uses on Windows (ADR 0044 "As built").

/// A rectangle in physical virtual-screen pixels, edges exclusive at
/// `right` and `bottom`, as `RECT`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub left: i32,
    /// Top edge.
    pub top: i32,
    /// Right edge (exclusive).
    pub right: i32,
    /// Bottom edge (exclusive).
    pub bottom: i32,
}

impl Rect {
    /// Width, zero when inverted.
    #[must_use]
    pub fn width(&self) -> u32 {
        u32::try_from(i64::from(self.right) - i64::from(self.left)).unwrap_or(0)
    }

    /// Height, zero when inverted.
    #[must_use]
    pub fn height(&self) -> u32 {
        u32::try_from(i64::from(self.bottom) - i64::from(self.top)).unwrap_or(0)
    }

    /// True when the rectangle covers no pixel.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.width() == 0 || self.height() == 0
    }

    /// True when the two rectangles share at least one pixel.
    #[must_use]
    pub fn intersects(&self, other: &Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }

    /// The smallest rectangle holding both. An empty side is ignored.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

/// One top-level window, as the OS layer lists it.
///
/// `title` is read only for the foreground window (private-window markers);
/// listing other windows never reads their titles.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WindowInfo {
    /// The `HWND` as an integer. Opaque outside the OS layer.
    pub hwnd: u64,
    /// Owning process.
    pub pid: u32,
    /// App id: the lowercase file name of the process image
    /// (`1password.exe`). Empty when the image could not be read.
    pub app_id: String,
    /// Window class (`Chrome_WidgetWin_1`, `MozillaWindowClass`).
    pub class: String,
    /// Window title. Empty unless this is the foreground window.
    pub title: String,
    /// `DWMWA_EXTENDED_FRAME_BOUNDS`, else `GetWindowRect`.
    pub rect: Rect,
    /// `IsWindowVisible`.
    pub visible: bool,
    /// `IsIconic`.
    pub minimized: bool,
    /// `DWMWA_CLOAKED` is nonzero (another virtual desktop, a suspended app).
    pub cloaked: bool,
}

impl WindowInfo {
    /// Drawn somewhere a monitor capture would copy it.
    #[must_use]
    pub fn on_screen(&self) -> bool {
        self.visible && !self.minimized && !self.cloaked && !self.rect.is_empty()
    }
}

/// One monitor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OsDisplay {
    /// Stable id: a hash of the device name (`\\.\DISPLAY1`).
    pub id: i64,
    /// `display-<n>`, from the device name. No window titles.
    pub name: String,
    /// `rcMonitor`, physical pixels.
    pub rect: Rect,
    /// `MONITORINFOF_PRIMARY`.
    pub primary: bool,
}

/// Packed RGBA pixels from one grab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub rgba: Vec<u8>,
    /// The screen area the frame shows, physical pixels.
    pub shown: Rect,
}

/// Why a grab failed. Messages are fixed text: no titles, no pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrabError {
    /// Windows refused screen capture for this user or app (privacy
    /// setting, policy). Capture fails closed.
    AccessDenied,
    /// The window or monitor is gone.
    Gone,
    /// Another failure.
    Failed(&'static str),
}

/// The screen half of the OS layer. Implementations may block; the screen
/// engine runs every call on its own thread with a timeout.
pub trait ScreenOs: Send + Sync + 'static {
    /// Attached monitors.
    ///
    /// # Errors
    ///
    /// The list could not be read.
    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str>;

    /// The foreground window, with its title.
    fn foreground(&self) -> Option<WindowInfo>;

    /// Top-level windows in z-order, top first, without titles.
    ///
    /// # Errors
    ///
    /// The list could not be read.
    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str>;

    /// One frame of window `hwnd`, longest edge at most `max_edge`.
    ///
    /// # Errors
    ///
    /// See [`GrabError`].
    fn grab_window(&self, hwnd: u64, max_edge: u32) -> Result<Frame, GrabError>;

    /// One frame of monitor `display_id`, longest edge at most `max_edge`.
    ///
    /// # Errors
    ///
    /// See [`GrabError`].
    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError>;
}

impl<T: ScreenOs> ScreenOs for std::sync::Arc<T> {
    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str> {
        (**self).displays()
    }
    fn foreground(&self) -> Option<WindowInfo> {
        (**self).foreground()
    }
    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str> {
        (**self).windows()
    }
    fn grab_window(&self, hwnd: u64, max_edge: u32) -> Result<Frame, GrabError> {
        (**self).grab_window(hwnd, max_edge)
    }
    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError> {
        (**self).grab_display(display_id, max_edge)
    }
}

/// One recognized line, in image pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct OcrLine {
    /// The line's text.
    pub text: String,
    /// Word boxes `(x, y, width, height)` in image pixels. `OcrLine` has no
    /// box of its own; the line box is their union.
    pub words: Vec<(f32, f32, f32, f32)>,
}

/// Why OCR failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OcrFailure {
    /// No OCR language pack for any of the user's profile languages
    /// (`TryCreateFromUserProfileLanguages` returned null).
    NoLanguage,
    /// Another failure. Fixed text.
    Failed(&'static str),
}

/// The OCR half of the OS layer. Blocking; the adapter bounds it.
pub trait OcrOs: Send + Sync + 'static {
    /// Recognizes packed RGBA. Never sends pixels anywhere.
    ///
    /// # Errors
    ///
    /// See [`OcrFailure`].
    fn recognize(&self, rgba: &[u8], width: u32, height: u32) -> Result<Vec<OcrLine>, OcrFailure>;
}

impl<T: OcrOs> OcrOs for std::sync::Arc<T> {
    fn recognize(&self, rgba: &[u8], width: u32, height: u32) -> Result<Vec<OcrLine>, OcrFailure> {
        (**self).recognize(rgba, width, height)
    }
}

/// What a `WinEvent` hook saw. The hook callback reads handles and process
/// ids only: never a title, a value, or a keystroke.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookEvent {
    /// `EVENT_SYSTEM_FOREGROUND`: a new foreground window of process `pid`.
    Foreground {
        /// Owning process of the new foreground window.
        pid: u32,
    },
    /// `EVENT_OBJECT_NAMECHANGE` on the foreground window itself (the
    /// callback drops every other object and window).
    ForegroundTitle,
    /// `EVENT_SYSTEM_MINIMIZEEND`: a window was restored.
    Restored,
}

/// The trigger half of the OS layer.
pub trait TriggerOs: Send + Sync + 'static {
    /// Waits up to `timeout` for the next hook event.
    fn next_hook(&self, timeout: std::time::Duration) -> Option<HookEvent>;

    /// Milliseconds since the last keyboard or mouse input in this session
    /// (`GetLastInputInfo`). Reads a timestamp only, never the input.
    fn input_age_ms(&self) -> i64;
}

/// What the text half read from the foreground window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusedRead {
    /// Lowercase image name of the foreground process.
    pub app_id: String,
    /// Display name: the image name without `.exe`.
    pub app_name: String,
    /// The window title. Empty when the window has none.
    pub title: String,
    /// The walk.
    pub walked: crate::uia_walk::Walked,
}

/// The text half of the OS layer. Lives on one worker thread (UI
/// Automation objects stay on the thread that made them).
pub trait TextOs {
    /// Reads the foreground window. `Ok(None)`: no foreground window.
    ///
    /// # Errors
    ///
    /// UI Automation failed. Fixed text.
    fn read(
        &mut self,
        expired: &dyn Fn() -> bool,
        hits: Option<crate::uia_walk::HitPicker<'_>>,
    ) -> Result<Option<FocusedRead>, &'static str>;
}
