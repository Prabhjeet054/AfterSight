//! Plain types shared by the Linux OS layer (`sys`) and the portable
//! logic, plus the traits the adapters drive. Nothing here calls Linux, so
//! it compiles and is tested on every OS.
//!
//! Coordinates: X11 rectangles are root-window pixels. Portal monitor
//! rectangles are the compositor's logical space (`position` and `size` of
//! each stream); frames are whatever size the stream delivers. AT-SPI
//! extents are screen coordinates where the toolkit knows them, which on
//! Wayland it often does not (ADR 0045 "As built").

/// A rectangle, edges exclusive at `right` and `bottom`.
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
    /// From a position and a size.
    #[must_use]
    pub fn at(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            left: x,
            top: y,
            right: x.saturating_add(width.max(0)),
            bottom: y.saturating_add(height.max(0)),
        }
    }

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
}

/// Which capture path runs (`platform_info.capture_backend`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    /// xdg-desktop-portal `ScreenCast` with a `PipeWire` stream (Wayland).
    Portal,
    /// X11: XComposite + XShm (no isolation between clients).
    X11,
}

impl Backend {
    /// The `platform_info` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Portal => "portal",
            Self::X11 => "x11",
        }
    }
}

/// Who an app is, in every spelling an exclusion entry may use.
///
/// `ids` are lowercase and the first is the primary id (stored as the
/// frame's `bundle_id`): the desktop-file id when known (`org.keepassxc.keepassxc`,
/// from the Flatpak or systemd scope of the process, or the window's
/// `GTK_APPLICATION_ID`), else the executable's file name (`keepassxc`).
/// The rest are the executable name, `comm`, and the X11 `WM_CLASS` parts.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AppIdentity {
    /// Process id, 0 when unknown.
    pub pid: u32,
    /// Lowercase ids, primary first, no duplicates, no empty entries.
    pub ids: Vec<String>,
    /// Display name (AT-SPI application name or the executable name).
    pub name: String,
}

impl AppIdentity {
    /// The identity with `ids` lowercased, deduplicated and empty ones dropped.
    #[must_use]
    pub fn new(pid: u32, ids: impl IntoIterator<Item = String>, name: String) -> Self {
        let mut out: Vec<String> = Vec::new();
        for id in ids {
            let id = id.trim().to_lowercase();
            let id = id.strip_suffix(".desktop").map_or(id.clone(), str::to_owned);
            if !id.is_empty() && !out.contains(&id) {
                out.push(id);
            }
        }
        Self { pid, ids: out, name }
    }

    /// The same app: the same pid, or a shared id.
    #[must_use]
    pub fn same_app(&self, other: &Self) -> bool {
        (self.pid != 0 && self.pid == other.pid) || self.ids.iter().any(|id| other.ids.contains(id))
    }

    /// The primary (most specific) id, empty when none is known.
    #[must_use]
    pub fn primary(&self) -> &str {
        self.ids.first().map_or("", String::as_str)
    }

    /// A compositor helper whose accessible frames stand for other apps'
    /// windows: GNOME's `mutter-x11-frames` draws the title bars of X11
    /// (Xwayland) windows and reports them as its own active frames. Such a
    /// frame says nothing about which app has focus, and its text is only
    /// the other window's title.
    #[must_use]
    pub fn is_frame_helper(&self) -> bool {
        self.ids.iter().any(|id| FRAME_HELPERS.contains(&id.as_str()))
    }

    /// The desktop shell's own stage (GNOME's overview and Alt+Tab
    /// popup): it holds `active` for a moment on every switch, between the
    /// two apps, and is no app the user works in.
    #[must_use]
    pub fn is_desktop_shell(&self) -> bool {
        self.ids.iter().any(|id| DESKTOP_SHELLS.contains(&id.as_str()))
    }
}

/// Ids of the compositor helpers [`AppIdentity::is_frame_helper`] knows.
pub const FRAME_HELPERS: &[&str] = &["mutter-x11-frames"];

/// Ids of the shells [`AppIdentity::is_desktop_shell`] knows.
pub const DESKTOP_SHELLS: &[&str] = &["gnome-shell"];

/// One top-level X11 window, as the OS layer lists it.
///
/// `title` is kept only for the focused window; for every other window the
/// OS layer reads the title just long enough to set `private` and drops it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WindowInfo {
    /// The X11 window id (the client window, not the frame).
    pub id: u64,
    /// The owning app.
    pub app: AppIdentity,
    /// The title, focused window only.
    pub title: String,
    /// Root-window rectangle of the frame.
    pub rect: Rect,
    /// Mapped (`map_state == Viewable`).
    pub viewable: bool,
    /// `_NET_WM_STATE_HIDDEN` (minimized) or on another desktop.
    pub hidden: bool,
    /// The title carries a known browser's private-window marker.
    pub private: bool,
}

impl WindowInfo {
    /// Drawn somewhere a root-window grab would copy it.
    #[must_use]
    pub fn on_screen(&self) -> bool {
        self.viewable && !self.hidden && !self.rect.is_empty()
    }
}

/// One monitor (X11 `RandR` output, or one portal stream).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OsDisplay {
    /// Stable id: a hash of the output name (X11) or of the portal stream's
    /// `id` property (it survives a restored session).
    pub id: i64,
    /// `display-<n>` or the output name. No window titles.
    pub name: String,
    /// The monitor's area.
    pub rect: Rect,
    /// The primary output (X11), or the first stream.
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
    /// The screen area the frame shows.
    pub shown: Rect,
}

/// Why a grab failed. Messages are fixed text: no titles, no pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrabError {
    /// The portal dialog was refused, or the portal closed the session
    /// (revoked from the desktop's sharing indicator or settings). Capture
    /// fails closed until the user grants it again.
    Denied,
    /// The window or monitor is gone.
    Gone,
    /// Another failure.
    Failed(&'static str),
}

/// The screen half of the OS layer. Implementations may block; the screen
/// engine runs every call on its own thread with a timeout.
pub trait ScreenOs: Send + Sync + 'static {
    /// Which backend this is.
    fn backend(&self) -> Backend;

    /// Attached monitors (portal: the shared streams).
    ///
    /// # Errors
    ///
    /// The list could not be read.
    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str>;

    /// The focused window, with its title. X11 only; the portal knows no
    /// windows and returns `None`.
    fn focused(&self) -> Option<WindowInfo>;

    /// Top-level windows in stacking order, top first. X11 only; the portal
    /// returns an empty list.
    ///
    /// # Errors
    ///
    /// The list could not be read.
    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str>;

    /// One frame of window `id`, longest edge at most `max_edge`. X11 only.
    ///
    /// # Errors
    ///
    /// See [`GrabError`].
    fn grab_window(&self, id: u64, max_edge: u32) -> Result<Frame, GrabError>;

    /// One frame of monitor `display_id`, longest edge at most `max_edge`.
    ///
    /// # Errors
    ///
    /// See [`GrabError`].
    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError>;

    /// The user refused or stopped screen sharing (portal). Only the user
    /// can grant it again. X11 never is.
    fn denied(&self) -> bool {
        false
    }
}

impl<T: ScreenOs> ScreenOs for std::sync::Arc<T> {
    fn denied(&self) -> bool {
        (**self).denied()
    }
    fn backend(&self) -> Backend {
        (**self).backend()
    }
    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str> {
        (**self).displays()
    }
    fn focused(&self) -> Option<WindowInfo> {
        (**self).focused()
    }
    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str> {
        (**self).windows()
    }
    fn grab_window(&self, id: u64, max_edge: u32) -> Result<Frame, GrabError> {
        (**self).grab_window(id, max_edge)
    }
    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError> {
        (**self).grab_display(display_id, max_edge)
    }
}

/// What a Wayland session lets us know about apps, for the exclusion rule
/// (a portal monitor stream cannot leave windows out).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AppsView {
    /// The focused app: the compositor's `activated` state, or the AT-SPI
    /// frame that is `active`. `None` when no app the source covers is
    /// focused, which, with partial coverage, may mean an uncovered app is.
    pub focused: Option<AppIdentity>,
    /// When focus is ambiguous (several covered windows claim `active`, as
    /// an on-screen keyboard's does on KDE), every claimant, and `focused`
    /// is `None`. Each counts as focused for rule 1.
    pub maybe_focused: Vec<AppIdentity>,
    /// Apps with a window AT-SPI (`showing`, not `iconified`) or the
    /// compositor (not minimized) reports. Holds only covered apps.
    pub visible: Vec<AppIdentity>,
    /// Which apps' windows the source can see at all.
    pub coverage: Coverage,
    /// Processes of this user, from `/proc`. An excluded app here that the
    /// coverage misses is treated as possibly visible and possibly focused.
    pub running: Vec<AppIdentity>,
    /// A visible window's title carries a known browser's private marker.
    pub private_visible: bool,
}

/// Which apps' windows an [`AppsView`] can see.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Coverage {
    /// Nothing (accessibility off, no compositor list, or stale).
    #[default]
    None,
    /// Only these apps: the ones registered on the accessibility bus. On
    /// GNOME, apps that do not expose accessibility (Electron, Chromium
    /// and Firefox until asked, Qt without `IsEnabled`) are missing.
    Observed(Vec<AppIdentity>),
    /// Every app: the compositor's own window list (wlroots, KDE).
    All,
}

impl Coverage {
    /// True when `app`'s windows would show up in the view.
    #[must_use]
    pub fn sees(&self, app: &AppIdentity) -> bool {
        match self {
            Self::None => false,
            Self::Observed(apps) => apps.iter().any(|known| known.same_app(app)),
            Self::All => true,
        }
    }
}

/// The app half of the OS layer on Wayland (AT-SPI, foreign-toplevel,
/// `/proc`). Implementations answer from state they keep current; the call
/// itself must not block on D-Bus.
pub trait AppsOs: Send + Sync + 'static {
    /// The current view.
    fn view(&self) -> AppsView;
}

impl<T: AppsOs> AppsOs for std::sync::Arc<T> {
    fn view(&self) -> AppsView {
        (**self).view()
    }
}

/// Stores the portal's restore token. The daemon backs it with
/// `aftersight-secrets` (encrypted), never with settings.
pub trait TokenStore: Send + Sync + 'static {
    /// The stored token, if any.
    fn load(&self) -> Option<String>;
    /// Replaces the token; `None` deletes it. Tokens are single-use, so
    /// every successful start stores the new one.
    fn save(&self, token: Option<&str>);
}

/// One recognized line, in image pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct OcrLine {
    /// The line's text.
    pub text: String,
    /// Word boxes `(x, y, width, height)` in image pixels; the line box is
    /// their union.
    pub words: Vec<(f32, f32, f32, f32)>,
}

/// Why OCR failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OcrFailure {
    /// No verified `traineddata` is installed (model kind `ocr`).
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

/// What the trigger half saw: window focus and titles only, never input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OsEvent {
    /// A window of app `app` became active (X11 `_NET_ACTIVE_WINDOW`
    /// changed; AT-SPI `window:activate`; the compositor's window list).
    /// `app` is an opaque key used only to tell an app switch from a window
    /// switch: the pid wherever it is known, so every source names an app
    /// the same way (KDE reports one switch through both AT-SPI and its
    /// window list); else the bus name or app id.
    Activated {
        /// Opaque per-app key.
        app: String,
    },
    /// Focus moved inside the active window (AT-SPI `focus`), or a window
    /// was restored.
    Focus,
    /// The active window's title changed (X11 `PropertyNotify` on
    /// `_NET_WM_NAME` / `WM_NAME`; AT-SPI `object:property-change:accessible-name`
    /// on the frame).
    Title,
}

/// The trigger half of the OS layer.
pub trait TriggerOs: Send + Sync + 'static {
    /// Waits up to `timeout` for the next event.
    fn next_event(&self, timeout: std::time::Duration) -> Option<OsEvent>;

    /// Milliseconds since the last user input in this session, from the
    /// display server's idle counter (X11 `MIT-SCREEN-SAVER`, Mutter's idle
    /// monitor, `org.freedesktop.ScreenSaver.GetSessionIdleTime`, or
    /// `ext-idle-notify-v1`). A timestamp only, never the input; 0 when
    /// unknown (the user counts as present).
    fn input_age_ms(&self) -> i64;
}

/// What the text half read from the focused window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusedRead {
    /// The focused app.
    pub app: AppIdentity,
    /// The window title (the frame's accessible name). Empty when none.
    pub title: String,
    /// The walk.
    pub walked: crate::atspi_walk::Walked,
}

/// The text half of the OS layer. Lives on one worker thread.
pub trait TextOs {
    /// Reads the focused window. `Ok(None)`: no focused window.
    ///
    /// # Errors
    ///
    /// AT-SPI failed. Fixed text.
    fn read(
        &mut self,
        expired: &dyn Fn() -> bool,
        hits: Option<crate::atspi_walk::HitPicker<'_>>,
    ) -> Result<Option<FocusedRead>, &'static str>;

    /// The focused window as known without accessibility (the compositor's
    /// window list), with no text: used while accessibility is off, so an
    /// OCR-only frame still names its app where the desktop says.
    fn without_accessibility(&self) -> Option<FocusedRead> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{AppIdentity, Rect};

    #[test]
    fn identities_are_lowercase_unique_and_drop_the_desktop_suffix() {
        let app = AppIdentity::new(
            7,
            [
                "org.KeePassXC.KeePassXC.desktop".into(),
                "keepassxc".into(),
                String::new(),
                "KeePassXC".into(),
            ],
            "KeePassXC".into(),
        );
        assert_eq!(app.ids, vec!["org.keepassxc.keepassxc", "keepassxc"]);
        assert_eq!(app.primary(), "org.keepassxc.keepassxc");
        assert_eq!(AppIdentity::default().primary(), "");
    }

    #[test]
    fn rects_intersect_only_when_they_share_a_pixel() {
        let a = Rect::at(0, 0, 100, 100);
        assert!(a.intersects(&Rect::at(99, 99, 10, 10)));
        assert!(!a.intersects(&Rect::at(100, 0, 10, 10)));
        assert!(!a.intersects(&Rect::at(10, 10, 0, 10)));
        assert_eq!(Rect::at(5, 5, -3, 4).width(), 0);
    }

    #[test]
    fn mutters_x11_frame_helper_is_not_an_app() {
        let helper = AppIdentity::new(812, ["mutter-x11-frames".to_owned()], String::new());
        assert!(helper.is_frame_helper());
        let editor =
            AppIdentity::new(900, ["org.gnome.TextEditor".to_owned()], "Text Editor".to_owned());
        assert!(!editor.is_frame_helper());
        assert!(!editor.is_desktop_shell());
        let shell = AppIdentity::new(1189, vec!["gnome-shell".into()], "gnome-shell".into());
        assert!(shell.is_desktop_shell() && !shell.is_frame_helper());
    }
}
