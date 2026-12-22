//! Live checks for `docs/testing/windows-capture.md`. Windows only.
//!
//! ```text
//! cargo run -p aftersight-capture-windows --example capture_probe -- <command>
//!   access                       capture support and access answers
//!   settings programmatic|borderless   open the privacy page
//!   windows                      top-level windows: app id, class, visible, cloaked, rect
//!   grab window [max] [out.ppm]  grab the foreground window (after a 3 s delay)
//!   grab monitor <id> [max] [out.ppm]
//!   uia [secs]                   read the foreground window every second; counts, url, flags
//!   ocr <in.ppm>                 recognize a P6 PPM; prints lines and boxes
//!   hooks [secs]                 hook events and idle age, timestamped
//! ```
//!
//! `uia` prints the URL and the number of text entries, never the text, so
//! a run log can be shared. Exit codes: 0 ok, 1 failed, 2 usage.

#[cfg(windows)]
fn main() {
    std::process::exit(probe::run(std::env::args().skip(1).collect()));
}

#[cfg(not(windows))]
fn main() {
    eprintln!("capture_probe: Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
mod probe {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    use aftersight_capture_windows::model::{OcrOs, ScreenOs, TextOs, TriggerOs};
    use aftersight_capture_windows::win::{
        capture_access, open_settings, request_borderless, UiaReader, WinHooks, WinOcr, WinScreen,
        BORDERLESS_SETTINGS_URI, PROGRAMMATIC_SETTINGS_URI,
    };

    fn stamp(start: Instant) -> String {
        format!("{:>8.3}s", start.elapsed().as_secs_f64())
    }

    pub fn run(args: Vec<String>) -> i32 {
        let arg = |n: usize| args.get(n).map(String::as_str);
        match arg(0) {
            Some("access") => {
                println!("{:?}", capture_access());
                0
            }
            Some("settings") => {
                let uri = if arg(1) == Some("borderless") {
                    BORDERLESS_SETTINGS_URI
                } else {
                    PROGRAMMATIC_SETTINGS_URI
                };
                i32::from(!open_settings(uri))
            }
            Some("windows") => {
                let screen = WinScreen::new(false);
                for display in screen.displays().unwrap_or_default() {
                    println!(
                        "display id={} name={} rect={:?} primary={}",
                        display.id, display.name, display.rect, display.primary
                    );
                }
                for window in screen.windows().unwrap_or_default() {
                    println!(
                        "hwnd={:#x} pid={} app={} class={} on_screen={} cloaked={} minimized={} rect={:?}",
                        window.hwnd, window.pid, window.app_id, window.class, window.on_screen(), window.cloaked, window.minimized, window.rect
                    );
                }
                0
            }
            Some("grab") => grab(&args[1..]),
            Some("uia") => uia(arg(1).and_then(|s| s.parse().ok()).unwrap_or(10)),
            Some("ocr") => arg(1).map_or(2, ocr),
            Some("hooks") => hooks(arg(1).and_then(|s| s.parse().ok()).unwrap_or(30)),
            _ => {
                eprintln!("usage: capture_probe access|settings|windows|grab|uia|ocr|hooks");
                2
            }
        }
    }

    fn grab(args: &[String]) -> i32 {
        let borderless = request_borderless();
        let screen = WinScreen::new(borderless);
        let started = Instant::now();
        let (result, rest) = match args.first().map(String::as_str) {
            Some("window") => {
                println!("bring the window to capture to the front; grabbing in 3 s");
                std::thread::sleep(Duration::from_secs(3));
                let Some(front) = screen.foreground() else {
                    eprintln!("no foreground window");
                    return 1;
                };
                println!("foreground app={} class={}", front.app_id, front.class);
                let max = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(2560);
                (screen.grab_window(front.hwnd, max), args.get(2))
            }
            Some("monitor") => {
                let Some(id) = args.get(1).and_then(|s| s.parse().ok()) else { return 2 };
                let max = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2560);
                (screen.grab_display(id, max), args.get(3))
            }
            _ => return 2,
        };
        match result {
            Ok(frame) => {
                println!(
                    "ok {}x{} shown={:?} borderless={borderless} in {:?}",
                    frame.width,
                    frame.height,
                    frame.shown,
                    started.elapsed()
                );
                if let Some(path) = rest {
                    let mut out =
                        format!("P6\n{} {}\n255\n", frame.width, frame.height).into_bytes();
                    out.extend(
                        frame.rgba.as_chunks::<4>().0.iter().flat_map(|px| [px[0], px[1], px[2]]),
                    );
                    if std::fs::write(path, out).is_err() {
                        return 1;
                    }
                    println!("wrote {path}");
                }
                0
            }
            Err(error) => {
                println!("failed {error:?} in {:?}", started.elapsed());
                1
            }
        }
    }

    fn uia(seconds: u64) -> i32 {
        let Ok(mut reader) = UiaReader::new() else {
            eprintln!("UI Automation unavailable");
            return 1;
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(seconds) {
            let began = Instant::now();
            let deadline = began + Duration::from_millis(250);
            match reader.read(&|| Instant::now() >= deadline, None) {
                Ok(Some(read)) => println!(
                    "{} app={} entries={} chars={} url={:?} secure={} private={} truncated={} took={:?}",
                    stamp(start),
                    read.app_id,
                    read.walked.text_nodes.len(),
                    read.walked.text_nodes.iter().map(String::len).sum::<usize>(),
                    read.walked.url,
                    read.walked.secure_focused,
                    read.walked.private_window,
                    read.walked.truncated,
                    began.elapsed()
                ),
                Ok(None) => println!("{} no foreground window", stamp(start)),
                Err(why) => println!("{} failed: {why}", stamp(start)),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        0
    }

    fn ocr(path: &str) -> i32 {
        let mut bytes = Vec::new();
        if std::fs::File::open(path).and_then(|mut file| file.read_to_end(&mut bytes)).is_err() {
            return 1;
        }
        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(64)]).into_owned();
        let mut fields = text.split_ascii_whitespace();
        let (Some("P6"), Some(w), Some(h), Some("255")) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            eprintln!("not a P6 PPM written by this probe");
            return 2;
        };
        let (Ok(width), Ok(height)) = (w.parse::<u32>(), h.parse::<u32>()) else { return 2 };
        let header = format!("P6\n{width} {height}\n255\n").len();
        let rgba: Vec<u8> = bytes[header..]
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[1], px[2], 255])
            .collect();
        let started = Instant::now();
        match WinOcr.recognize(&rgba, width, height) {
            Ok(lines) => {
                for line in &lines {
                    println!("{:?} words={}", line.text, line.words.len());
                }
                println!("{} lines in {:?}", lines.len(), started.elapsed());
                0
            }
            Err(error) => {
                println!("failed {error:?}");
                1
            }
        }
    }

    fn hooks(seconds: u64) -> i32 {
        let Ok(hooks) = WinHooks::start() else {
            eprintln!("hooks did not start");
            return 1;
        };
        let start = Instant::now();
        let mut last_idle = Instant::now();
        while start.elapsed() < Duration::from_secs(seconds) {
            if let Some(event) = hooks.next_hook(Duration::from_millis(200)) {
                println!("{} {event:?}", stamp(start));
            }
            if last_idle.elapsed() >= Duration::from_secs(5) {
                last_idle = Instant::now();
                println!("{} input_age_ms={}", stamp(start), hooks.input_age_ms());
            }
            let _ = std::io::stdout().flush();
        }
        println!("dropped={}", hooks.dropped());
        0
    }
}
