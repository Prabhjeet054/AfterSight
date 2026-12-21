//! Live `ScreenCaptureKit` checks. `cargo test` starts this binary and returns
//! without grabbing. The ignored `screen_capture_kit_backend` test sets
//! `AFTERSIGHT_SCK_LIVE=1` and is the only caller that captures.

#[cfg(target_os = "macos")]
use std::io::{Read, Write};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use aftersight_capture::ScreenSource;

fn main() {
    if std::env::var("AFTERSIGHT_SCK_LIVE").ok().as_deref() != Some("1") {
        return;
    }
    if let Err(err) = run() {
        eprintln!("sck_live error: {err}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "macos"))]
fn run() -> Result<(), String> {
    Err("ScreenCaptureKit live checks run on macOS".to_owned())
}

#[cfg(target_os = "macos")]
fn run() -> Result<(), String> {
    live()
}

#[cfg(target_os = "macos")]
fn live() -> Result<(), String> {
    use aftersight_capture::RgbaBuffer;
    use aftersight_capture_macos::preflight_screen_recording;

    if !preflight_screen_recording() {
        return Err("screen recording is not granted; live checks do not prompt".to_owned());
    }
    let phase = std::env::var("AFTERSIGHT_SCK_PHASE").unwrap_or_else(|_| "all".to_owned());
    if phase == "conformance" {
        return conformance();
    }
    let checks = phase == "all" || phase == "checks";
    let soak = phase == "all" || phase == "soak";
    if !checks && !soak {
        return Err("AFTERSIGHT_SCK_PHASE must be checks, soak, conformance, or all".to_owned());
    }
    println!("sck_live phase={phase}");
    let _ = std::io::stdout().flush();

    if checks {
        let open = source(Vec::new(), true);
        let monitors = open.list_monitors().map_err(|err| err.message().to_owned())?;
        if monitors.is_empty() {
            return Err("no monitors were listed".to_owned());
        }
        let mut buffer = RgbaBuffer::new();
        for monitor in &monitors {
            capture(&open, monitor.id, &mut buffer)?;
            let nonempty = nonempty_pixels(buffer.bytes());
            println!(
                "monitor id={} {}x{} nonempty_pixels={nonempty} cap={MAX_EDGE}",
                monitor.id,
                buffer.width(),
                buffer.height(),
            );
            let _ = std::io::stdout().flush();
            if buffer.width() == 0 || buffer.height() == 0 {
                return Err(format!("monitor {} was empty", monitor.id));
            }
            if buffer.width() > MAX_EDGE || buffer.height() > MAX_EDGE {
                return Err(format!(
                    "monitor {} is {}x{}, over the {MAX_EDGE} cap",
                    monitor.id,
                    buffer.width(),
                    buffer.height()
                ));
            }
            if nonempty == 0 {
                return Err(format!("monitor {} had no pixels", monitor.id));
            }
        }

        let window = show_own_window()?;
        let textedit_doc = TextEdit::open()?;
        pump(0.6);
        if !window.0.isVisible() {
            return Err("own window was not visible".to_owned());
        }
        println!("own_window visible=true");

        let included = grab_frames(&open, &mut buffer)?;
        let closed = source(vec!["com.apple.TextEdit".to_owned()], true);
        let excluded = grab_frames(&closed, &mut buffer)?;
        let revealed = source(Vec::new(), false);
        let with_self = grab_frames(&revealed, &mut buffer)?;
        window.0.orderOut(None);
        pump(0.3);
        let hidden = grab_frames(&revealed, &mut buffer)?;
        let textedit = removed_color(&included, &excluded, "textedit")?;
        let own = removed_color(&with_self, &hidden, "own")?;
        let own_absent = count_bucket(&included, own.color);
        println!(
            "textedit changed={} color={},{},{} present={} absent={}",
            textedit.changed,
            textedit.color[0],
            textedit.color[1],
            textedit.color[2],
            textedit.present,
            textedit.absent
        );
        println!(
            "own changed={} color={},{},{} present={} absent={own_absent}",
            own.changed, own.color[0], own.color[1], own.color[2], own.present
        );
        let _ = std::io::stdout().flush();
        if textedit.present < PRESENT_MIN {
            return Err(format!(
                "TextEdit color was not on screen before exclusion ({} pixels)",
                textedit.present
            ));
        }
        if textedit.absent > ABSENT_MAX {
            return Err(format!(
                "TextEdit color remained after exclusion ({} pixels)",
                textedit.absent
            ));
        }
        if own.present < PRESENT_MIN {
            return Err(format!(
                "own window was not visible when the process filter was off ({} pixels)",
                own.present
            ));
        }
        if own_absent > ABSENT_MAX {
            return Err(format!("own window color was captured ({own_absent} pixels)"));
        }
        drop(textedit_doc);
        drop(window);
    }

    if soak {
        soak_captures()?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const MAX_EDGE: u32 = 2560;
#[cfg(target_os = "macos")]
const TEXTEDIT: [u8; 3] = [12, 240, 73];
#[cfg(target_os = "macos")]
const OWN: [u8; 3] = [240, 12, 220];
#[cfg(target_os = "macos")]
const PRESENT_MIN: usize = 2_000;
#[cfg(target_os = "macos")]
const ABSENT_MAX: usize = 40;

#[cfg(target_os = "macos")]
struct Removed {
    changed: usize,
    color: [u8; 3],
    present: usize,
    absent: usize,
}

#[cfg(target_os = "macos")]
fn source(
    excluded: Vec<String>,
    exclude_own_process: bool,
) -> aftersight_capture_macos::MacScreenSource {
    let mut options = aftersight_capture_macos::ScreenOptions::new(
        MAX_EDGE,
        excluded,
        aftersight_capture_macos::AllowedMonitors::All,
    );
    options.exclude_own_process = exclude_own_process;
    aftersight_capture_macos::MacScreenSource::new(options)
}

#[cfg(target_os = "macos")]
fn capture(
    source: &aftersight_capture_macos::MacScreenSource,
    id: i64,
    buffer: &mut aftersight_capture::RgbaBuffer,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(2);
    source.capture(id, deadline, buffer).map_err(|err| err.message().to_owned())
}

#[cfg(target_os = "macos")]
fn grab_frames(
    source: &aftersight_capture_macos::MacScreenSource,
    buffer: &mut aftersight_capture::RgbaBuffer,
) -> Result<Vec<(i64, Vec<u8>)>, String> {
    let monitors = source.list_monitors().map_err(|err| err.message().to_owned())?;
    let mut frames = Vec::new();
    for monitor in monitors {
        capture(source, monitor.id, buffer)?;
        frames.push((monitor.id, buffer.bytes().to_vec()));
    }
    Ok(frames)
}

#[cfg(target_os = "macos")]
fn removed_color(
    shown: &[(i64, Vec<u8>)],
    hidden: &[(i64, Vec<u8>)],
    label: &str,
) -> Result<Removed, String> {
    if shown.len() != hidden.len() {
        return Err(format!("{label} captures saw a different monitor count"));
    }
    let mut changed = 0_usize;
    let mut buckets: std::collections::HashMap<[u8; 3], usize> = std::collections::HashMap::new();
    for ((id, before), (other, after)) in shown.iter().zip(hidden) {
        if id != other || before.len() != after.len() {
            return Err(format!("{label} captures did not match"));
        }
        for (px, later) in before.as_chunks::<4>().0.iter().zip(after.as_chunks::<4>().0) {
            let diff = px[0]
                .abs_diff(later[0])
                .max(px[1].abs_diff(later[1]))
                .max(px[2].abs_diff(later[2]));
            let spread = px[0].max(px[1]).max(px[2]) - px[0].min(px[1]).min(px[2]);
            if diff > 24 && spread > 40 {
                changed += 1;
                let key = [px[0] / 8 * 8, px[1] / 8 * 8, px[2] / 8 * 8];
                *buckets.entry(key).or_insert(0) += 1;
            }
        }
    }
    let Some((color, _)) = buckets.iter().max_by_key(|(_, count)| *count) else {
        return Ok(Removed { changed, color: [0, 0, 0], present: 0, absent: 0 });
    };
    let color = *color;
    let present = count_bucket(shown, color);
    let absent = count_bucket(hidden, color);
    Ok(Removed { changed, color, present, absent })
}

#[cfg(target_os = "macos")]
fn count_bucket(frames: &[(i64, Vec<u8>)], color: [u8; 3]) -> usize {
    frames
        .iter()
        .map(|(_, bytes)| bytes.as_chunks::<4>().0.iter().filter(|px| near(px, color, 20)).count())
        .sum()
}

#[cfg(target_os = "macos")]
fn near(px: &[u8; 4], rgb: [u8; 3], tol: u8) -> bool {
    px[0].abs_diff(rgb[0]) <= tol && px[1].abs_diff(rgb[1]) <= tol && px[2].abs_diff(rgb[2]) <= tol
}

#[cfg(target_os = "macos")]
fn soak_captures() -> Result<(), String> {
    use aftersight_capture::RgbaBuffer;

    let source = source(Vec::new(), true);
    let monitors = source.list_monitors().map_err(|err| err.message().to_owned())?;
    let monitor = monitors.first().ok_or("no monitors were listed")?;
    let mut buffer = RgbaBuffer::new();
    let (rss_before, _) = proc_rss()?;
    for _ in 0..5 {
        capture(&source, monitor.id, &mut buffer)?;
    }
    let (rss_warm, time_warm) = proc_rss()?;
    let cpu_before = cpu_seconds();
    let started = Instant::now();
    let mut rss_max = rss_warm;
    let mut done = 0_u32;
    while done < 2_000 {
        if started.elapsed() >= Duration::from_secs(30 * 60) {
            break;
        }
        capture(&source, monitor.id, &mut buffer)?;
        done += 1;
        if done.is_multiple_of(200) {
            let (rss, _) = proc_rss()?;
            rss_max = rss_max.max(rss);
            println!("soak n={done} rss_kb={rss} wall_s={:.1}", started.elapsed().as_secs_f64());
            let _ = std::io::stdout().flush();
        }
    }
    let wall_s = started.elapsed().as_secs_f64();
    let (rss_after, time_after) = proc_rss()?;
    rss_max = rss_max.max(rss_after);
    let cpu_s = cpu_seconds() - cpu_before;
    let growth = rss_after.saturating_sub(rss_warm);
    println!(
        "soak captures={done} wall_s={wall_s:.3} rss_before_kb={rss_before} \
         rss_warm_kb={rss_warm} rss_after_kb={rss_after} rss_max_kb={rss_max} \
         rss_growth_kb={growth} cpu_s={cpu_s:.3} ps_time_warm={time_warm} \
         ps_time_after={time_after} monitor={}",
        monitor.id,
    );
    let _ = std::io::stdout().flush();
    if done < 2_000 {
        return Err(format!("completed {done} captures before 30 minutes"));
    }
    if growth >= 20 * 1024 {
        return Err(format!("rss grew {growth} KB after warmup"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn nonempty_pixels(bytes: &[u8]) -> usize {
    bytes.as_chunks::<4>().0.iter().filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0).count()
}

#[cfg(target_os = "macos")]
fn proc_rss() -> Result<(u64, String), String> {
    let output = Command::new("ps")
        .args(["-o", "rss=,time=", "-p", &std::process::id().to_string()])
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err("ps failed".to_owned());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.split_whitespace();
    let rss =
        parts.next().ok_or("ps rss missing")?.parse::<u64>().map_err(|err| err.to_string())?;
    let time = parts.next().unwrap_or("?").to_owned();
    Ok((rss, time))
}

#[cfg(target_os = "macos")]
fn cpu_seconds() -> f64 {
    let mut buf = [0_u8; 512];
    extern "C" {
        fn getrusage(who: i32, usage: *mut core::ffi::c_void) -> i32;
    }
    // SAFETY: `buf` is 512 bytes, larger than `rusage` on macOS. `RUSAGE_SELF`
    // is 0. Only the first two `timeval` values (32 bytes) are read.
    let rc = unsafe { getrusage(0, buf.as_mut_ptr().cast()) };
    if rc != 0 {
        return f64::NAN;
    }
    let (user_sec, user_usec) = read_timeval(&buf, 0);
    let (system_sec, system_usec) = read_timeval(&buf, 16);
    user_sec as f64 + system_sec as f64 + f64::from(user_usec + system_usec) / 1_000_000.0
}

#[cfg(target_os = "macos")]
fn read_timeval(buf: &[u8], at: usize) -> (i64, i32) {
    #[repr(C)]
    struct Timeval {
        sec: i64,
        usec: i32,
        _pad: i32,
    }
    // SAFETY: `at` is 0 or 16 and `buf` holds 512 bytes. `Timeval` is 16 bytes.
    let timeval: Timeval = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(at).cast()) };
    (timeval.sec, timeval.usec)
}

#[cfg(target_os = "macos")]
struct TextEdit {
    started: bool,
}

#[cfg(target_os = "macos")]
impl TextEdit {
    fn open() -> Result<Self, String> {
        let started = !textedit_running();
        let (red, green, blue) = (
            u16::from(TEXTEDIT[0]) * 257,
            u16::from(TEXTEDIT[1]) * 257,
            u16::from(TEXTEDIT[2]) * 257,
        );
        osascript(&format!(
            "tell application \"TextEdit\"\n\
             activate\n\
             try\n\
             close document \"aftersight-swatch.rtf\" saving no\n\
             end try\n\
             set doc to make new document\n\
             set block to \"█\"\n\
             set row to \"\"\n\
             repeat 40 times\n\
             set row to row & block\n\
             end repeat\n\
             set body to \"AFTERSIGHT-EXCLUSION\" & return\n\
             repeat 28 times\n\
             set body to body & row & return\n\
             end repeat\n\
             set text of doc to body\n\
             set color of text of doc to {{{red}, {green}, {blue}}}\n\
             set size of text of doc to 72\n\
             set font of text of doc to \"Helvetica\"\n\
             set bounds of window 1 to {{40, 30, 1100, 780}}\n\
             end tell"
        ))?;
        println!("textedit_fill=glyphs");
        Ok(Self { started })
    }
}

#[cfg(target_os = "macos")]
impl Drop for TextEdit {
    fn drop(&mut self) {
        let _ = osascript(
            "tell application \"TextEdit\"\n\
             set victims to {{}}\n\
             repeat with doc in documents\n\
             try\n\
             if text of doc contains \"AFTERSIGHT-EXCLUSION\" then set end of victims to doc\n\
             end try\n\
             end repeat\n\
             repeat with doc in victims\n\
             close doc saving no\n\
             end repeat\n\
             end tell",
        );
        if self.started {
            let _ = osascript(
                "tell application \"TextEdit\" to if (count of documents) is 0 then quit",
            );
        }
    }
}

#[cfg(target_os = "macos")]
fn textedit_running() -> bool {
    match osascript(
        "tell application \"System Events\" to (name of processes) contains \"TextEdit\"",
    ) {
        Ok(text) => text.trim() == "true",
        Err(_) => true,
    }
}

#[cfg(target_os = "macos")]
fn osascript(script: &str) -> Result<String, String> {
    let mut child = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("osascript failed to start: {err}"))?;
    let started = Instant::now();
    loop {
        if started.elapsed() > Duration::from_secs(25) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("osascript timed out".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = out.read_to_string(&mut stdout);
                }
                if let Some(mut err) = child.stderr.take() {
                    let _ = err.read_to_string(&mut stderr);
                }
                if status.success() {
                    return Ok(stdout);
                }
                return Err(format!("osascript status {status}: {stderr}"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(err) => return Err(err.to_string()),
        }
    }
}

#[cfg(target_os = "macos")]
fn show_own_window() -> Result<OwnWindow, String> {
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSWindow,
        NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let mtm = MainThreadMarker::new().ok_or("the live runner is not on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let rect = NSRect::new(NSPoint::new(1120.0, 40.0), NSSize::new(480.0, 360.0));
    // SAFETY: `mtm` proves this is the main thread. The window is retained by
    // `OwnWindow` until the color samples finish. `defer` is false so the
    // backing store exists before the grab.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    let color = NSColor::colorWithSRGBRed_green_blue_alpha(
        f64::from(OWN[0]) / 255.0,
        f64::from(OWN[1]) / 255.0,
        f64::from(OWN[2]) / 255.0,
        1.0,
    );
    window.setBackgroundColor(Some(&color));
    window.setOpaque(true);
    window.setHasShadow(false);
    window.setAlphaValue(1.0);
    window.setLevel(3);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::Stationary,
    );
    window.orderFrontRegardless();
    window.makeKeyAndOrderFront(None);
    window.display();
    app.activate();
    Ok(OwnWindow(window))
}

#[cfg(target_os = "macos")]
fn pump(seconds: f64) {
    // SAFETY: `kCFRunLoopDefaultMode` is a process-lifetime Core Foundation
    // constant. The run lasts `seconds` and returns to this caller.
    let mode = unsafe { objc2_core_foundation::kCFRunLoopDefaultMode };
    let _ = objc2_core_foundation::CFRunLoop::run_in_mode(mode, seconds, false);
}

#[cfg(target_os = "macos")]
struct OwnWindow(objc2::rc::Retained<objc2_app_kit::NSWindow>);

#[cfg(target_os = "macos")]
impl Drop for OwnWindow {
    fn drop(&mut self) {
        self.0.orderOut(None);
    }
}

/// The capture conformance suite (ADR 0041) over `MacScreenSource`, run by
/// `tests/conformance.rs` with `AFTERSIGHT_SCK_PHASE=conformance`. On the main
/// thread like the other phases.
#[cfg(target_os = "macos")]
fn conformance() -> Result<(), String> {
    use std::sync::Arc;

    use aftersight_capture::conformance::{privacy_gate, screen_source};

    let screen = source(Vec::new(), true);
    screen_source(&screen);
    println!("conformance screen_source=pass");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    runtime.block_on(privacy_gate(Arc::new(source(Vec::new(), true)) as Arc<dyn ScreenSource>));
    println!("conformance privacy_gate=pass");
    let _ = std::io::stdout().flush();
    Ok(())
}
