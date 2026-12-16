//! Single-shot `ScreenCaptureKit` grabs. macOS 14 and newer. No `SCStream`.
//!
//! Excluded bundle ids are removed with `SCContentFilter` before pixels are
//! copied. The image is scaled by `SCStreamConfiguration` and then packed into
//! the caller's RGBA buffer.

use std::ptr::NonNull;

use aftersight_capture::ScreenRect;
use aftersight_core::CoreError;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_core_foundation::{CFRetained, CGRect};
use objc2_core_graphics::{
    CGDataProvider, CGDisplayPixelsHigh, CGDisplayPixelsWide, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo,
};
use objc2_foundation::{NSArray, NSBundle, NSError, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCScreenshotManager, SCShareableContent,
    SCStreamConfiguration, SCWindow,
};

use crate::mac::preflight_screen_recording;
use crate::screen::{
    copy_packed_rgba, fit_longest_edge, CapturedFrame, DisplayInfo, FrameGrabber, GrabRequest,
};

/// `kCVPixelFormatType_32BGRA`.
const PIXEL_BGRA: u32 = u32::from_be_bytes(*b"BGRA");

/// `ScreenCaptureKit` grabber. Each call checks Screen Recording without prompting.
#[derive(Clone, Copy, Debug, Default)]
pub struct SckGrabber;

impl FrameGrabber for SckGrabber {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, CoreError> {
        if !preflight_screen_recording() {
            return Err(CoreError::permission("screen recording is not granted"));
        }
        let content = shareable_content()?;
        Ok(displays_from(&content))
    }

    fn grab(&self, request: &GrabRequest) -> Result<CapturedFrame, CoreError> {
        if !preflight_screen_recording() {
            return Err(CoreError::permission("screen recording is not granted"));
        }
        let content = shareable_content()?;
        let display = find_display(&content, request.monitor_id)?;
        let (width, height) = output_size(&display, request.max_edge)?;
        let filter = content_filter(&content, &display, request);
        let config = stream_config(width, height);
        let image = capture_image(&filter, &config)?;
        let mut frame = frame_from_image(&image, request.max_edge)?;
        // The output is the whole display, scaled: its global frame in points
        // is the area the image shows.
        let shown = display_frame(&display);
        frame.shown = Some(ScreenRect {
            x: shown.origin.x,
            y: shown.origin.y,
            width: shown.size.width,
            height: shown.size.height,
        });
        Ok(frame)
    }
}

fn shareable_content() -> Result<Retained<SCShareableContent>, CoreError> {
    let (tx, rx) = std::sync::mpsc::channel();
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let outcome = if error.is_null() {
            // SAFETY: A null content pointer is skipped. A non-null pointer is
            // the object `ScreenCaptureKit` passed for this callback. `retain`
            // keeps it after the callback returns.
            NonNull::new(content).and_then(|ptr| unsafe { Retained::retain(ptr.as_ptr()) })
        } else {
            None
        };
        let _ = tx.send(outcome);
    });
    // SAFETY: `block` stays alive until `rx.recv` returns. The callback's
    // pointers are valid for that call. This does not request permission;
    // the caller already preflighted Screen Recording.
    unsafe {
        SCShareableContent::getShareableContentWithCompletionHandler(&block);
    }
    match rx.recv() {
        Ok(Some(content)) => Ok(content),
        Ok(None) | Err(_) => Err(CoreError::capture("screen content was not available")),
    }
}

fn displays_from(content: &SCShareableContent) -> Vec<DisplayInfo> {
    let focused = front_window(content).map(|(_layer, frame)| frame);
    let mut displays = Vec::new();
    for display in content_displays(content) {
        let id = display_id(&display);
        let (width, height) = pixel_size(&display, id);
        if width == 0 || height == 0 {
            continue;
        }
        let monitor_id = i64::from(id);
        displays.push(DisplayInfo {
            id: monitor_id,
            name: display_name(monitor_id),
            width,
            height,
            focused: focused.is_some_and(|frame| intersects(frame, display_frame(&display))),
        });
    }
    displays
}

fn content_displays(content: &SCShareableContent) -> Vec<Retained<SCDisplay>> {
    // SAFETY: `content` is a live shareable-content snapshot. `displays`
    // retains the array for this call.
    let displays = unsafe { content.displays() };
    displays.to_vec()
}

fn content_windows(content: &SCShareableContent) -> Vec<Retained<SCWindow>> {
    // SAFETY: `content` is a live shareable-content snapshot.
    let windows = unsafe { content.windows() };
    windows.to_vec()
}

fn content_apps(content: &SCShareableContent) -> Vec<Retained<SCRunningApplication>> {
    // SAFETY: `content` is a live shareable-content snapshot.
    let apps = unsafe { content.applications() };
    apps.to_vec()
}

fn front_window(content: &SCShareableContent) -> Option<(isize, CGRect)> {
    let mut best: Option<(isize, CGRect)> = None;
    for window in content_windows(content) {
        if !window_on_screen(&window) || !window_active(&window) {
            continue;
        }
        let layer = window_layer(&window);
        if best.as_ref().is_none_or(|(best_layer, _)| layer >= *best_layer) {
            best = Some((layer, window_frame(&window)));
        }
    }
    best
}

fn find_display(
    content: &SCShareableContent,
    monitor_id: i64,
) -> Result<Retained<SCDisplay>, CoreError> {
    content_displays(content)
        .into_iter()
        .find(|display| i64::from(display_id(display)) == monitor_id)
        .ok_or_else(|| CoreError::capture("that display is not attached"))
}

fn output_size(display: &SCDisplay, max_edge: u32) -> Result<(usize, usize), CoreError> {
    let (width, height) = pixel_size(display, display_id(display));
    let (width, height) = fit_longest_edge(width, height, max_edge);
    if width == 0 || height == 0 {
        return Err(CoreError::capture("the display has no pixels"));
    }
    let width =
        usize::try_from(width).map_err(|_| CoreError::capture("the display has no pixels"))?;
    let height =
        usize::try_from(height).map_err(|_| CoreError::capture("the display has no pixels"))?;
    Ok((width, height))
}

fn content_filter(
    content: &SCShareableContent,
    display: &SCDisplay,
    request: &GrabRequest,
) -> Retained<SCContentFilter> {
    let names = excluded_names(request);
    let exclude_own = request.exclude_own_process;
    let excluded: Vec<Retained<SCRunningApplication>> = content_apps(content)
        .into_iter()
        .filter(|app| app_excluded(app, &names, exclude_own))
        .collect();
    let apps = NSArray::from_retained_slice(&excluded);
    let windows = NSArray::<SCWindow>::from_slice(&[]);
    // SAFETY: `display` and `excluded` come from the same shareable-content
    // snapshot and stay retained for this call. `windows` is empty, so an
    // excluded application is not copied back into the image. ScreenCaptureKit
    // retains the filter inputs.
    unsafe {
        SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
            SCContentFilter::alloc(),
            display,
            &apps,
            &windows,
        )
    }
}

fn excluded_names(request: &GrabRequest) -> Vec<Retained<NSString>> {
    let mut names: Vec<Retained<NSString>> = request
        .excluded_bundles
        .iter()
        .filter(|id| !id.is_empty())
        .map(|id| NSString::from_str(id))
        .collect();
    if request.exclude_own_process {
        if let Some(own) = NSBundle::mainBundle().bundleIdentifier() {
            if !names.iter().any(|name| own.isEqualToString(name)) {
                names.push(own);
            }
        }
    }
    names
}

fn app_excluded(
    app: &SCRunningApplication,
    names: &[Retained<NSString>],
    exclude_own: bool,
) -> bool {
    if exclude_own && same_process(app) {
        return true;
    }
    let bundle = app_bundle(app);
    names.iter().any(|name| bundle.isEqualToString(name))
}

fn same_process(app: &SCRunningApplication) -> bool {
    let Ok(ours) = i32::try_from(std::process::id()) else {
        return false;
    };
    // SAFETY: `app` is a live application from the current snapshot. The
    // process id is a plain integer.
    let theirs = unsafe { app.processID() };
    theirs == ours
}

fn app_bundle(app: &SCRunningApplication) -> Retained<NSString> {
    // SAFETY: `app` is a live application from the current snapshot. The
    // returned string is retained.
    unsafe { app.bundleIdentifier() }
}

fn stream_config(width: usize, height: usize) -> Retained<SCStreamConfiguration> {
    // SAFETY: `SCStreamConfiguration::new` returns a retained object. The
    // setters write the documented properties. Width and height are non-zero
    // and already capped. Audio and the cursor stay off so this grab is one
    // scaled BGRA image.
    let config = unsafe { SCStreamConfiguration::new() };
    // SAFETY: `config` was just created and is not shared; each setter writes one documented property with an in-range value.
    unsafe {
        config.setWidth(width);
        config.setHeight(height);
        config.setPixelFormat(PIXEL_BGRA);
        config.setShowsCursor(false);
        config.setCapturesAudio(false);
        config.setQueueDepth(1);
        config.setPreservesAspectRatio(true);
    }
    config
}

fn capture_image(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
) -> Result<CFRetained<CGImage>, CoreError> {
    let (tx, rx) = std::sync::mpsc::channel();
    let block = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        let outcome = if !error.is_null() || image.is_null() {
            Err(())
        } else {
            // SAFETY: `image` is non-null and is the CGImage ScreenCaptureKit
            // passed for this callback. `retain` keeps it after the callback.
            Ok(unsafe { CFRetained::retain(NonNull::new_unchecked(image)) })
        };
        let _ = tx.send(outcome);
    });
    // SAFETY: `filter` and `config` outlive this call because this thread
    // waits for the callback. `block` is a heap block held until `recv`
    // returns. The callback pointers are valid for that invocation.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            filter,
            config,
            Some(&block),
        );
    }
    match rx.recv() {
        Ok(Ok(image)) => Ok(image),
        Ok(Err(())) | Err(_) => Err(CoreError::capture("the screen grab failed")),
    }
}

fn frame_from_image(image: &CGImage, max_edge: u32) -> Result<CapturedFrame, CoreError> {
    let width = u32::try_from(CGImage::width(Some(image))).unwrap_or(u32::MAX);
    let height = u32::try_from(CGImage::height(Some(image))).unwrap_or(u32::MAX);
    if width == 0 || height == 0 || width > max_edge || height > max_edge {
        return Err(CoreError::capture("the captured frame is the wrong size"));
    }
    let bgra = bgra_layout(image)?;
    let provider = CGImage::data_provider(Some(image))
        .ok_or_else(|| CoreError::capture("the captured frame has no pixels"))?;
    let data = CGDataProvider::data(Some(&provider))
        .ok_or_else(|| CoreError::capture("the captured frame has no pixels"))?;
    let stride = CGImage::bytes_per_row(Some(image));
    let rgba = copy_packed_rgba(&data.to_vec(), width, height, stride, bgra)
        .ok_or_else(|| CoreError::capture("the captured frame has no pixels"))?;
    Ok(CapturedFrame { width, height, rgba, shown: None })
}

fn bgra_layout(image: &CGImage) -> Result<bool, CoreError> {
    if CGImage::bits_per_pixel(Some(image)) != 32 {
        return Err(CoreError::capture("the captured frame is not 32-bit"));
    }
    let order = CGImage::byte_order_info(Some(image));
    let little =
        matches!(order, CGImageByteOrderInfo::OrderDefault | CGImageByteOrderInfo::Order32Little);
    if !little {
        return Err(CoreError::capture("the captured frame is not 32-bit"));
    }
    let alpha = CGImage::alpha_info(Some(image));
    if matches!(
        alpha,
        CGImageAlphaInfo::PremultipliedFirst
            | CGImageAlphaInfo::NoneSkipFirst
            | CGImageAlphaInfo::First
    ) {
        return Ok(true);
    }
    if matches!(
        alpha,
        CGImageAlphaInfo::PremultipliedLast
            | CGImageAlphaInfo::NoneSkipLast
            | CGImageAlphaInfo::Last
    ) {
        return Ok(false);
    }
    Err(CoreError::capture("the captured frame is not 32-bit"))
}

fn pixel_size(display: &SCDisplay, id: u32) -> (u32, u32) {
    let wide = u32::try_from(CGDisplayPixelsWide(id)).unwrap_or(0);
    let high = u32::try_from(CGDisplayPixelsHigh(id)).unwrap_or(0);
    if wide > 0 && high > 0 {
        return (wide, high);
    }
    (side(display_points_width(display)), side(display_points_height(display)))
}

fn side(value: isize) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

fn display_name(id: i64) -> String {
    let mut name = String::from("display-");
    name.push_str(&id.to_string());
    name
}

fn intersects(window: CGRect, display: CGRect) -> bool {
    if window.size.width <= 0.0 || window.size.height <= 0.0 {
        return false;
    }
    if display.size.width <= 0.0 || display.size.height <= 0.0 {
        return false;
    }
    let window_right = window.origin.x + window.size.width;
    let window_top = window.origin.y + window.size.height;
    let display_right = display.origin.x + display.size.width;
    let display_top = display.origin.y + display.size.height;
    window.origin.x < display_right
        && window_right > display.origin.x
        && window.origin.y < display_top
        && window_top > display.origin.y
}

fn display_id(display: &SCDisplay) -> u32 {
    // SAFETY: `display` is a live SCDisplay from the current snapshot.
    unsafe { display.displayID() }
}

fn display_frame(display: &SCDisplay) -> CGRect {
    // SAFETY: `display` is a live SCDisplay from the current snapshot.
    unsafe { display.frame() }
}

fn display_points_width(display: &SCDisplay) -> isize {
    // SAFETY: `display` is a live SCDisplay from the current snapshot.
    unsafe { display.width() }
}

fn display_points_height(display: &SCDisplay) -> isize {
    // SAFETY: `display` is a live SCDisplay from the current snapshot.
    unsafe { display.height() }
}

fn window_on_screen(window: &SCWindow) -> bool {
    // SAFETY: `window` is a live SCWindow from the current snapshot.
    unsafe { window.isOnScreen() }
}

fn window_active(window: &SCWindow) -> bool {
    // SAFETY: `window` is a live SCWindow from the current snapshot.
    unsafe { window.isActive() }
}

fn window_layer(window: &SCWindow) -> isize {
    // SAFETY: `window` is a live SCWindow from the current snapshot.
    unsafe { window.windowLayer() }
}

fn window_frame(window: &SCWindow) -> CGRect {
    // SAFETY: `window` is a live SCWindow from the current snapshot.
    unsafe { window.frame() }
}

/// Screen source used by the daemon. Prompts stay on the onboarding button.
pub struct MacScreenSource {
    engine: crate::screen::ScreenEngine<SckGrabber>,
}

impl MacScreenSource {
    /// `options.timeout` defaults to 2 seconds when built with [`crate::screen::ScreenOptions::new`].
    #[must_use]
    pub fn new(options: crate::screen::ScreenOptions) -> Self {
        Self { engine: crate::screen::ScreenEngine::new(SckGrabber, options) }
    }

    /// `Some(CaptureWedge)` after three abandoned grabs in a row.
    #[must_use]
    pub fn degrade_reason(&self) -> Option<aftersight_capture::DegradeReason> {
        self.engine.degrade_reason()
    }

    /// Displays for this trigger. Idle can include every allowed display.
    ///
    /// # Errors
    ///
    /// Screen Recording is missing, or the display list did not return in time.
    pub fn monitors_for(
        &self,
        kind: aftersight_capture::TriggerKind,
    ) -> Result<Vec<i64>, CoreError> {
        self.engine.monitors_for(kind)
    }
}

impl aftersight_capture::ScreenSource for MacScreenSource {
    fn list_monitors(&self) -> Result<Vec<aftersight_capture::Monitor>, CoreError> {
        self.engine.list_monitors()
    }

    fn capture(
        &self,
        monitor_id: i64,
        deadline: std::time::Instant,
        dest: &mut aftersight_capture::RgbaBuffer,
    ) -> Result<(), CoreError> {
        self.engine.capture(monitor_id, deadline, dest)
    }

    fn protected_content(&self, _monitor_id: i64) -> bool {
        crate::trigger_mac::front_window_refuses_capture()
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::SystemTime;

    /// Runs `tests/sck_live.rs` on its main thread. That binary grabs the
    /// screen only when this ignored test sets `AFTERSIGHT_SCK_LIVE`.
    #[test]
    #[ignore = "grabs the screen; needs Screen Recording and does not prompt"]
    fn screen_capture_kit_backend() {
        let mut command = Command::new(live_bin());
        command.env("AFTERSIGHT_SCK_LIVE", "1");
        if let Ok(phase) = std::env::var("AFTERSIGHT_SCK_PHASE") {
            command.env("AFTERSIGHT_SCK_PHASE", phase);
        }
        let output = command.output().expect("sck_live");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("{stdout}{stderr}");
        assert!(output.status.success(), "sck_live status {}", output.status);
    }

    fn live_bin() -> std::path::PathBuf {
        let exe = std::env::current_exe().expect("current exe");
        let mut found = Vec::new();
        if let Some(dir) = exe.parent() {
            push_live(&mut found, dir);
            // `build/<crate>/<hash>/out/<bin>`, and the sibling hash for sck_live.
            if let Some(crate_dir) = dir.parent().and_then(|hash| hash.parent()) {
                if let Ok(hashes) = std::fs::read_dir(crate_dir) {
                    for hash in hashes.filter_map(Result::ok) {
                        push_live(&mut found, &hash.path().join("out"));
                    }
                }
            }
        }
        found.sort_by_key(|path| {
            std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        });
        found.pop().expect("sck_live binary")
    }

    fn push_live(found: &mut Vec<std::path::PathBuf>, dir: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        found.extend(entries.filter_map(Result::ok).map(|entry| entry.path()).filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sck_live-") && !name.contains('.'))
        }));
    }
}
