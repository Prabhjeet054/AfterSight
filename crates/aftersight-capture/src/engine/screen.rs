//! Screen grabs with a hard timeout. Each OS backend (`ScreenCaptureKit`,
//! Windows.Graphics.Capture) fills the [`FrameGrabber`].
//!
//! A hung grab is abandoned. The next grab builds a new attempt. Three hangs in
//! a row surface [`DegradeReason::CaptureWedge`].

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{
    CaptureError, DegradeReason, Monitor, RgbaBuffer, ScreenRect, ScreenSource, TriggerKind,
};
use aftersight_core::CoreError;

/// How long one `ScreenCaptureKit` call may run.
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// Consecutive abandoned grabs before the backend reports [`DegradeReason::CaptureWedge`].
pub const WEDGE_LIMIT: u32 = 3;

/// Which displays the operator allowed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AllowedMonitors {
    /// Every display the backend can see.
    All,
    /// Decimal display ids, or the `display-<id>` name.
    List(Vec<String>),
}

/// One display the grabber can see.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayInfo {
    /// Display id stored on the frame row.
    pub id: i64,
    /// `display-<id>`. Window titles are not included.
    pub name: String,
    /// Pixel width before the frame cap.
    pub width: u32,
    /// Pixel height before the frame cap.
    pub height: u32,
    /// The focused window intersects this display.
    pub focused: bool,
}

/// Knobs for one screen backend.
#[derive(Clone, Debug)]
pub struct ScreenOptions {
    /// Longest edge, in pixels, requested from the GPU scaler.
    pub max_frame_dimension: u32,
    /// Bundle ids excluded inside the capture filter.
    pub excluded_bundles: Vec<String>,
    /// Our own bundle ids. They are excluded with the privacy list.
    pub own_bundles: Vec<String>,
    /// Bound for one grab or one display list.
    pub timeout: Duration,
    /// Idle triggers capture every allowed display.
    pub idle_captures_all: bool,
    /// Displays the operator turned on.
    pub allowed: AllowedMonitors,
    /// Omit the capturing process. Production callers leave this set.
    pub exclude_own_process: bool,
}

impl Default for ScreenOptions {
    fn default() -> Self {
        Self {
            max_frame_dimension: 2_560,
            excluded_bundles: Vec::new(),
            own_bundles: Vec::new(),
            timeout: CAPTURE_TIMEOUT,
            idle_captures_all: true,
            allowed: AllowedMonitors::All,
            exclude_own_process: true,
        }
    }
}

impl ScreenOptions {
    /// Builds options from the capture cap, the privacy bundle list, and the monitor allowlist.
    ///
    /// Idle triggers capture every allowed display. `own_bundles` is added to the
    /// capture-time exclusion list.
    #[must_use]
    pub fn new(
        max_frame_dimension: u32,
        excluded_bundles: Vec<String>,
        allowed: AllowedMonitors,
    ) -> Self {
        Self {
            max_frame_dimension,
            excluded_bundles,
            own_bundles: Vec::new(),
            timeout: CAPTURE_TIMEOUT,
            idle_captures_all: true,
            allowed,
            exclude_own_process: true,
        }
    }
}

/// What one grab must apply. The macOS grabber turns this into an `SCContentFilter`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrabRequest {
    /// Display to grab.
    pub monitor_id: i64,
    /// Longest edge the GPU scaler must not exceed.
    pub max_edge: u32,
    /// Bundle ids that must be excluded before pixels are copied.
    pub excluded_bundles: Vec<String>,
    /// Omit the capturing process along with `excluded_bundles`.
    pub exclude_own_process: bool,
}

/// Packed RGBA, 4 bytes per pixel, no row padding.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Length is `width * height * 4`.
    pub rgba: Vec<u8>,
    /// The area of global screen space the frame shows, in points. The
    /// pipeline places accessibility boxes through it (ADR 0028); `None`
    /// means a frame with an accessibility hit is stored without its image.
    pub shown: Option<ScreenRect>,
}

/// Lists displays and grabs one of them. Implementations may block.
pub trait FrameGrabber: Send + Sync {
    /// Displays, including which one holds the focused window.
    ///
    /// # Errors
    ///
    /// The backend failed. The message does not include window contents.
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, CoreError>;

    /// One frame. `request.excluded_bundles` must not appear in the pixels.
    ///
    /// # Errors
    ///
    /// The backend failed, or the frame is larger than `request.max_edge`.
    fn grab(&self, request: &GrabRequest) -> Result<CapturedFrame, CoreError>;

    /// True when a window of an app in `excluded` is visible on this display
    /// and a grab would copy the whole display. A grabber that removes
    /// excluded apps before pixels are copied, or grabs one window, returns
    /// `Ok(false)` (the default).
    ///
    /// # Errors
    ///
    /// The window list could not be read. The engine then skips the grab.
    fn excluded_visible(&self, monitor_id: i64, excluded: &[String]) -> Result<bool, CoreError> {
        let _ = (monitor_id, excluded);
        Ok(false)
    }
}

struct BackendState {
    wedged: bool,
    consecutive: u32,
    generation: u64,
}

/// Timeout, wedge count, and monitor choice around a [`FrameGrabber`].
pub struct ScreenEngine<G> {
    grabber: Arc<G>,
    options: ScreenOptions,
    state: Mutex<BackendState>,
}

impl<G: FrameGrabber + 'static> ScreenEngine<G> {
    /// `grabber` performs the platform call. This type abandons it when it hangs.
    #[must_use]
    pub fn new(grabber: G, options: ScreenOptions) -> Self {
        Self {
            grabber: Arc::new(grabber),
            options,
            state: Mutex::new(BackendState { wedged: false, consecutive: 0, generation: 0 }),
        }
    }

    /// `Some` after [`WEDGE_LIMIT`] abandoned grabs in a row.
    #[must_use]
    pub fn degrade_reason(&self) -> Option<DegradeReason> {
        if lock(&self.state).consecutive >= WEDGE_LIMIT {
            Some(DegradeReason::CaptureWedge)
        } else {
            None
        }
    }

    /// Increments when a wedged backend is dropped and the next grab starts.
    #[must_use]
    pub fn generation(&self) -> u64 {
        lock(&self.state).generation
    }

    /// Displays to grab for `kind`.
    ///
    /// Idle grabs every allowed display when [`ScreenOptions::idle_captures_all`]
    /// is set. Every other kind grabs the displays under the focused window.
    ///
    /// # Errors
    ///
    /// The display list did not return before the timeout.
    pub fn monitors_for(&self, kind: TriggerKind) -> Result<Vec<i64>, CoreError> {
        let displays = self.displays()?;
        Ok(select_monitors(kind, &displays, self.options.idle_captures_all, &self.options.allowed))
    }

    fn displays(&self) -> Result<Vec<DisplayInfo>, CoreError> {
        let grabber = Arc::clone(&self.grabber);
        self.run(self.options.timeout, false, move || grabber.list_displays())
    }

    fn run<T: Send + 'static>(
        &self,
        budget: Duration,
        capture: bool,
        work: impl FnOnce() -> Result<T, CoreError> + Send + 'static,
    ) -> Result<T, CoreError> {
        self.rebuild_if_wedged();
        match on_thread(budget, work) {
            ThreadEnd::Done(Ok(value)) => {
                if capture {
                    self.note_success();
                }
                Ok(value)
            }
            ThreadEnd::Done(Err(error)) => Err(error),
            ThreadEnd::TimedOut => {
                self.note_wedge();
                Err(CaptureError::deadline_error())
            }
            ThreadEnd::Died => Err(CoreError::capture("the screen capture thread stopped")),
        }
    }

    fn rebuild_if_wedged(&self) {
        let mut state = lock(&self.state);
        if state.wedged {
            state.wedged = false;
            state.generation = state.generation.saturating_add(1);
        }
    }

    fn note_success(&self) {
        let mut state = lock(&self.state);
        state.wedged = false;
        state.consecutive = 0;
    }

    fn note_wedge(&self) {
        let mut state = lock(&self.state);
        state.wedged = true;
        state.consecutive = state.consecutive.saturating_add(1);
    }
}

impl<G: FrameGrabber + 'static> ScreenSource for ScreenEngine<G> {
    fn list_monitors(&self) -> Result<Vec<Monitor>, CoreError> {
        let displays = self.displays()?;
        Ok(monitors_from(&displays, self.options.max_frame_dimension, &self.options.allowed))
    }

    fn capture(
        &self,
        monitor_id: i64,
        deadline: Instant,
        dest: &mut RgbaBuffer,
    ) -> Result<(), CoreError> {
        let budget = grab_budget(deadline, self.options.timeout)?;
        let request = GrabRequest {
            monitor_id,
            max_edge: self.options.max_frame_dimension,
            excluded_bundles: exclusion_ids(
                &self.options.excluded_bundles,
                &self.options.own_bundles,
            ),
            exclude_own_process: self.options.exclude_own_process,
        };
        let grabber = Arc::clone(&self.grabber);
        let frame = self.run(budget, true, move || grabber.grab(&request))?;
        write_frame(dest, &frame, self.options.max_frame_dimension)
    }

    /// Fails closed: a window list that errors or hangs counts as visible.
    fn excluded_visible(&self, monitor_id: i64) -> bool {
        let excluded = exclusion_ids(&self.options.excluded_bundles, &self.options.own_bundles);
        let grabber = Arc::clone(&self.grabber);
        !matches!(
            self.run(self.options.timeout, false, move || {
                grabber.excluded_visible(monitor_id, &excluded)
            }),
            Ok(false)
        )
    }
}

/// Longest edge at or below `max_edge`, keeping the aspect ratio.
#[must_use]
pub fn fit_longest_edge(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_edge == 0 {
        return (0, 0);
    }
    let long = width.max(height);
    if long <= max_edge {
        return (width, height);
    }
    let width =
        u32::try_from(u64::from(width) * u64::from(max_edge) / u64::from(long)).unwrap_or(1);
    let height =
        u32::try_from(u64::from(height) * u64::from(max_edge) / u64::from(long)).unwrap_or(1);
    (width.max(1), height.max(1))
}

/// Privacy bundle ids plus our own bundle ids, without empties or duplicates.
#[must_use]
pub fn exclusion_ids(excluded: &[String], own: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    for id in excluded.iter().chain(own) {
        if id.is_empty() || ids.iter().any(|have| have == id) {
            continue;
        }
        ids.push(id.clone());
    }
    ids
}

/// Idle grabs every allowed display when `idle_captures_all` is set.
/// Other triggers grab the focused display only.
#[must_use]
pub fn select_monitors(
    kind: TriggerKind,
    displays: &[DisplayInfo],
    idle_captures_all: bool,
    allowed: &AllowedMonitors,
) -> Vec<i64> {
    let allowed_displays: Vec<&DisplayInfo> =
        displays.iter().filter(|display| monitor_allowed(display, allowed)).collect();
    if kind == TriggerKind::Idle && idle_captures_all {
        return allowed_displays.iter().map(|display| display.id).collect();
    }
    allowed_displays.iter().filter(|display| display.focused).map(|display| display.id).collect()
}

fn monitors_from(
    displays: &[DisplayInfo],
    max_edge: u32,
    allowed: &AllowedMonitors,
) -> Vec<Monitor> {
    displays
        .iter()
        .filter(|display| monitor_allowed(display, allowed))
        .filter_map(|display| {
            let (width, height) = fit_longest_edge(display.width, display.height, max_edge);
            if width == 0 || height == 0 {
                return None;
            }
            Some(Monitor { id: display.id, name: display.name.clone(), width, height })
        })
        .collect()
}

fn monitor_allowed(display: &DisplayInfo, allowed: &AllowedMonitors) -> bool {
    match allowed {
        AllowedMonitors::All => true,
        AllowedMonitors::List(ids) => {
            ids.iter().any(|id| id == &display.name || id == &display.id.to_string())
        }
    }
}

fn grab_budget(deadline: Instant, cap: Duration) -> Result<Duration, CoreError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(CaptureError::deadline_error());
    }
    Ok(remaining.min(cap))
}

fn write_frame(
    dest: &mut RgbaBuffer,
    frame: &CapturedFrame,
    max_edge: u32,
) -> Result<(), CoreError> {
    let (width, height) = (frame.width, frame.height);
    if width == 0 || height == 0 || width > max_edge || height > max_edge {
        return Err(CoreError::capture("the captured frame is the wrong size"));
    }
    let Some(pixels) = usize::try_from(width)
        .ok()
        .and_then(|width| usize::try_from(height).ok().and_then(|height| width.checked_mul(height)))
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return Err(CoreError::capture("the captured frame is the wrong size"));
    };
    if frame.rgba.len() != pixels {
        return Err(CoreError::capture("the captured frame is the wrong size"));
    }
    dest.prepare(width, height);
    dest.bytes_mut().copy_from_slice(&frame.rgba);
    dest.set_shown(frame.shown);
    Ok(())
}

/// Copies one BGRA or RGBA image into tightly packed RGBA.
///
/// `None` means the stride or the length cannot hold `width * height` pixels.
#[must_use]
pub fn copy_packed_rgba(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    bgra: bool,
) -> Option<Vec<u8>> {
    let row = usize::try_from(width).ok()?.checked_mul(4)?;
    let rows = usize::try_from(height).ok()?;
    if width == 0 || height == 0 || stride < row {
        return None;
    }
    let needed = stride.checked_mul(rows)?;
    if src.len() < needed {
        return None;
    }
    let mut rgba = vec![0_u8; row * rows];
    for y in 0..rows {
        let from = y * stride;
        let to = y * row;
        if bgra {
            let pixels = width;
            for x in 0..usize::try_from(pixels).ok()? {
                let source = from + x * 4;
                let dest = to + x * 4;
                rgba[dest] = src[source + 2];
                rgba[dest + 1] = src[source + 1];
                rgba[dest + 2] = src[source];
                rgba[dest + 3] = src[source + 3];
            }
        } else {
            rgba[to..to + row].copy_from_slice(&src[from..from + row]);
        }
    }
    Some(rgba)
}

enum ThreadEnd<T> {
    Done(Result<T, CoreError>),
    TimedOut,
    Died,
}

fn on_thread<T, F>(timeout: Duration, work: F) -> ThreadEnd<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, CoreError> + Send + 'static,
{
    if timeout.is_zero() {
        return ThreadEnd::TimedOut;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned: std::io::Result<JoinHandle<()>> =
        std::thread::Builder::new().name("aftersight-sck".to_owned()).spawn(move || {
            let _ = tx.send(work());
        });
    if spawned.is_err() {
        return ThreadEnd::Died;
    }
    match rx.recv_timeout(timeout) {
        Ok(result) => ThreadEnd::Done(result),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => ThreadEnd::TimedOut,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => ThreadEnd::Died,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use crate::{DegradeReason, RgbaBuffer, ScreenSource, TriggerKind};

    use super::{
        copy_packed_rgba, exclusion_ids, fit_longest_edge, select_monitors, AllowedMonitors,
        CapturedFrame, DisplayInfo, FrameGrabber, GrabRequest, ScreenEngine, ScreenOptions,
        CAPTURE_TIMEOUT, WEDGE_LIMIT,
    };

    fn display(id: i64, width: u32, height: u32, focused: bool) -> DisplayInfo {
        DisplayInfo { id, name: format!("display-{id}"), width, height, focused }
    }

    struct Script {
        displays: Vec<DisplayInfo>,
        seen: std::sync::Arc<std::sync::Mutex<Option<GrabRequest>>>,
        oversized: bool,
    }

    impl FrameGrabber for Script {
        fn list_displays(&self) -> Result<Vec<DisplayInfo>, aftersight_core::CoreError> {
            Ok(self.displays.clone())
        }

        fn grab(&self, request: &GrabRequest) -> Result<CapturedFrame, aftersight_core::CoreError> {
            *self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(request.clone());
            let display =
                self.displays.iter().find(|display| display.id == request.monitor_id).ok_or_else(
                    || aftersight_core::CoreError::capture("that display is not attached"),
                )?;
            let (width, height) = if self.oversized {
                (request.max_edge.saturating_add(1), 1)
            } else {
                fit_longest_edge(display.width, display.height, request.max_edge)
            };
            let pixels = usize::try_from(width).unwrap_or(0) * usize::try_from(height).unwrap_or(0);
            Ok(CapturedFrame { width, height, rgba: vec![7_u8; pixels * 4], shown: None })
        }
    }

    struct HangThen {
        left: AtomicU32,
        displays: Vec<DisplayInfo>,
    }

    impl FrameGrabber for HangThen {
        fn list_displays(&self) -> Result<Vec<DisplayInfo>, aftersight_core::CoreError> {
            Ok(self.displays.clone())
        }

        fn grab(&self, request: &GrabRequest) -> Result<CapturedFrame, aftersight_core::CoreError> {
            if self.left.fetch_sub(1, Ordering::Relaxed) > 0 {
                std::thread::sleep(Duration::from_secs(30));
            }
            let _ = request;
            Ok(CapturedFrame {
                width: 2,
                height: 2,
                rgba: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                shown: None,
            })
        }
    }

    #[test]
    fn longest_edge_fits_and_keeps_the_ratio() {
        assert_eq!(fit_longest_edge(4000, 1000, 2560), (2560, 640));
        assert_eq!(fit_longest_edge(800, 600, 2560), (800, 600));
        assert_eq!(fit_longest_edge(0, 10, 100), (0, 0));
    }

    #[test]
    fn packed_copy_swizzles_bgra_and_skips_padding() {
        let src = [1_u8, 2, 3, 4, 9, 9, 5, 6, 7, 8];
        let rgba = copy_packed_rgba(&src, 1, 2, 5, true).expect("rows");
        assert_eq!(rgba, vec![3, 2, 1, 4, 6, 5, 9, 7]);
        assert!(copy_packed_rgba(&src, 2, 2, 4, false).is_none());
    }

    #[test]
    fn exclusion_list_includes_our_bundle_once() {
        let ids = exclusion_ids(
            &["com.1password.1password".to_owned(), String::new()],
            &["com.aftersight.app".to_owned(), "com.1password.1password".to_owned()],
        );
        assert_eq!(ids, ["com.1password.1password", "com.aftersight.app"]);
    }

    #[test]
    fn idle_grabs_every_allowed_display_and_focus_grabs_one() {
        let displays = vec![
            display(1, 100, 100, false),
            display(2, 100, 100, true),
            display(3, 100, 100, false),
        ];
        let idle = select_monitors(TriggerKind::Idle, &displays, true, &AllowedMonitors::All);
        assert_eq!(idle, [1, 2, 3]);
        let focus =
            select_monitors(TriggerKind::WindowFocus, &displays, true, &AllowedMonitors::All);
        assert_eq!(focus, [2]);
        let limited = select_monitors(
            TriggerKind::Idle,
            &displays,
            true,
            &AllowedMonitors::List(vec!["1".to_owned()]),
        );
        assert_eq!(limited, [1]);
        let idle_focused =
            select_monitors(TriggerKind::Idle, &displays, false, &AllowedMonitors::All);
        assert_eq!(idle_focused, [2]);
    }

    #[test]
    fn grab_requests_the_cap_and_refuses_a_larger_frame() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let engine = ScreenEngine::new(
            Script {
                displays: vec![display(7, 4000, 1000, true)],
                seen: std::sync::Arc::clone(&seen),
                oversized: false,
            },
            ScreenOptions {
                max_frame_dimension: 2560,
                excluded_bundles: vec!["com.agilebits.onepassword".to_owned()],
                own_bundles: vec!["com.aftersight.app".to_owned()],
                timeout: Duration::from_secs(2),
                ..ScreenOptions::default()
            },
        );
        let mut buffer = RgbaBuffer::new();
        engine
            .capture(7, std::time::Instant::now() + Duration::from_secs(2), &mut buffer)
            .expect("grab");
        assert_eq!((buffer.width(), buffer.height()), (2560, 640));
        assert!(buffer.bytes().iter().all(|byte| *byte == 7));
        let request = seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let request = request.expect("request");
        assert_eq!(request.max_edge, 2560);
        assert_eq!(request.excluded_bundles, ["com.agilebits.onepassword", "com.aftersight.app"]);
        let oversized = ScreenEngine::new(
            Script {
                displays: vec![display(7, 100, 100, true)],
                seen: std::sync::Arc::new(std::sync::Mutex::new(None)),
                oversized: true,
            },
            ScreenOptions {
                max_frame_dimension: 64,
                timeout: Duration::from_secs(2),
                ..ScreenOptions::default()
            },
        );
        let mut rejected = RgbaBuffer::new();
        assert!(oversized
            .capture(7, std::time::Instant::now() + Duration::from_secs(2), &mut rejected)
            .is_err());
        assert_eq!(rejected.width(), 0);
    }

    #[test]
    fn timeout_rebuilds_and_three_wedges_degrade() {
        let engine = ScreenEngine::new(
            HangThen { left: AtomicU32::new(1), displays: vec![display(1, 10, 10, true)] },
            ScreenOptions { timeout: CAPTURE_TIMEOUT, ..ScreenOptions::default() },
        );
        let started = std::time::Instant::now();
        let mut buffer = RgbaBuffer::new();
        let err =
            engine.capture(1, started + Duration::from_secs(3), &mut buffer).expect_err("hang");
        let elapsed = started.elapsed();
        eprintln!("sck_timeout_ms={}", elapsed.as_millis());
        assert_eq!(err.message(), "the capture stage missed its deadline");
        assert!(elapsed < Duration::from_millis(2_200), "elapsed {elapsed:?}");
        assert_eq!(engine.generation(), 0);
        engine
            .capture(1, std::time::Instant::now() + Duration::from_secs(2), &mut buffer)
            .expect("rebuild");
        assert_eq!(engine.generation(), 1);
        assert_eq!(buffer.width(), 2);
        assert!(engine.degrade_reason().is_none());

        let wedges = ScreenEngine::new(
            HangThen {
                left: AtomicU32::new(WEDGE_LIMIT),
                displays: vec![display(1, 10, 10, true)],
            },
            ScreenOptions { timeout: Duration::from_millis(20), ..ScreenOptions::default() },
        );
        for _ in 0..WEDGE_LIMIT {
            let mut ignored = RgbaBuffer::new();
            assert!(wedges
                .capture(1, std::time::Instant::now() + Duration::from_secs(1), &mut ignored)
                .is_err());
        }
        assert_eq!(wedges.degrade_reason(), Some(DegradeReason::CaptureWedge));
    }
}
