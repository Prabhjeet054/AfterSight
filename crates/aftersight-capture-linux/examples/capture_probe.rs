//! Live probe for the Linux capture backend (`docs/testing/linux-capture.md`).
//! Run inside a desktop session; nothing here is used by the daemon.
//!
//! ```text
//! capture_probe backend
//! capture_probe portal <grabs> <token-file> [out-dir]   # restore token kept in a test file
//! capture_probe x11 window|monitor <grabs> [out-dir]
//! capture_probe apps <seconds>                           # the Wayland app view
//! capture_probe read <seconds> [x11]                     # AT-SPI text of the focused window
//! capture_probe events <seconds> [x11]                   # triggers and idle age
//! capture_probe ocr <image.ppm> <lang.traineddata>
//! ```
//!
//! Images are written as binary PPM. Text reads print counts and the first
//! characters of each entry only.

#[cfg(target_os = "linux")]
mod probe {
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use aftersight_capture_linux::backend::{select, Choice, SessionEnv};
    use aftersight_capture_linux::model::{AppsOs, Frame, ScreenOs, TextOs, TokenStore, TriggerOs};
    use aftersight_capture_linux::sys::{
        atspi, idle, portal, tesseract, toplevel, x11, WaylandApps, WaylandEvents,
    };

    /// A test-only token store in a plain file (the daemon uses
    /// aftersight-secrets).
    struct FileTokens(PathBuf);

    impl TokenStore for FileTokens {
        fn load(&self) -> Option<String> {
            std::fs::read_to_string(&self.0).ok().filter(|t| !t.is_empty())
        }
        fn save(&self, token: Option<&str>) {
            println!(
                "token: {}",
                if token.is_some() { "stored (new, single-use)" } else { "cleared" }
            );
            let _ = std::fs::write(&self.0, token.unwrap_or(""));
        }
    }

    fn write_ppm(dir: Option<&Path>, name: &str, frame: &Frame) {
        let Some(dir) = dir else { return };
        let path = dir.join(format!("{name}.ppm"));
        let Ok(mut file) = std::fs::File::create(&path) else { return };
        let _ = write!(file, "P6\n{} {}\n255\n", frame.width, frame.height);
        let rgb: Vec<u8> =
            frame.rgba.as_chunks::<4>().0.iter().flat_map(|px| [px[0], px[1], px[2]]).collect();
        let _ = file.write_all(&rgb);
        println!("  wrote {}", path.display());
    }

    fn grabs(os: &dyn ScreenOs, count: u32, window: bool, dir: Option<&Path>) {
        for attempt in 0..count {
            let displays = match os.displays() {
                Ok(displays) => displays,
                Err(why) => {
                    println!("displays: {why}");
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            if attempt == 0 {
                for d in &displays {
                    println!(
                        "display id={} name={} rect={:?} primary={}",
                        d.id, d.name, d.rect, d.primary
                    );
                }
            }
            let started = Instant::now();
            let result = if window {
                match os.focused() {
                    Some(focused) => {
                        println!(
                            "focused: app={:?} title_len={} private={} rect={:?}",
                            focused.app.ids,
                            focused.title.chars().count(),
                            focused.private,
                            focused.rect
                        );
                        os.grab_window(focused.id, 1920)
                    }
                    None => {
                        println!("no focused window");
                        continue;
                    }
                }
            } else {
                os.grab_display(displays[0].id, 1920)
            };
            match result {
                Ok(frame) => {
                    let nonzero = frame
                        .rgba
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|px| px[0] | px[1] | px[2] != 0)
                        .count();
                    println!(
                        "grab {attempt}: {}x{} in {} ms, non-black pixels {}%",
                        frame.width,
                        frame.height,
                        started.elapsed().as_millis(),
                        nonzero * 100 / (frame.rgba.len() / 4).max(1)
                    );
                    write_ppm(dir, &format!("grab-{attempt}"), &frame);
                }
                Err(why) => {
                    println!("grab {attempt}: {why:?} after {} ms", started.elapsed().as_millis())
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    fn hub_and_apps() -> (
        Arc<atspi::AtspiHub>,
        std::sync::mpsc::Receiver<aftersight_capture_linux::model::OsEvent>,
        WaylandApps,
    ) {
        let (hub, rx) = atspi::AtspiHub::start();
        let toplevels = toplevel::Toplevels::start(hub.sender());
        let apps = WaylandApps::new(Arc::clone(&hub), toplevels);
        println!("compositor window list: {:?}", apps.protocol());
        (hub, rx, apps)
    }

    pub fn main() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .try_init();
        let args: Vec<String> = std::env::args().collect();
        let arg = |i: usize| args.get(i).map_or("", String::as_str);
        let number = |i: usize, default: u64| arg(i).parse().unwrap_or(default);
        match arg(1) {
            "backend" => {
                let env = SessionEnv::from_process();
                println!(
                    "env: {env:?}\nkind: {:?}\nauto: {:?}",
                    env.kind(),
                    select(Choice::Auto, env.kind())
                );
            }
            "portal" => {
                let tokens: Arc<dyn TokenStore> = Arc::new(FileTokens(PathBuf::from(arg(3))));
                let screen = portal::PortalScreen::start(tokens);
                let started = Instant::now();
                while screen.waiting() && started.elapsed() < Duration::from_secs(300) {
                    std::thread::sleep(Duration::from_millis(100));
                }
                println!(
                    "handshake: {} ms, denied={}, failure={:?}",
                    started.elapsed().as_millis(),
                    screen.denied(),
                    screen.failure()
                );
                let dir = args.get(4).map(PathBuf::from);
                grabs(
                    screen.as_ref(),
                    u32::try_from(number(2, 3)).unwrap_or(3),
                    false,
                    dir.as_deref(),
                );
                println!("denied at end: {}", screen.denied());
                if screen.denied() {
                    println!("asking again (the user's action)");
                    screen.request_again();
                    let started = Instant::now();
                    let mut last = String::new();
                    while started.elapsed() < Duration::from_secs(120) {
                        let now = format!(
                            "waiting={} denied={} failure={:?}",
                            screen.waiting(),
                            screen.denied(),
                            screen.failure()
                        );
                        if now != last {
                            println!("  +{} ms: {now}", started.elapsed().as_millis());
                            last = now;
                        }
                        if screen.displays().is_ok() || screen.denied() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    println!(
                        "again: {} ms, denied={}, failure={:?}",
                        started.elapsed().as_millis(),
                        screen.denied(),
                        screen.failure()
                    );
                    grabs(screen.as_ref(), 2, false, None);
                }
            }
            "x11" => match x11::X11Screen::connect() {
                Ok(screen) => {
                    println!("composite, shm: {:?}", screen.extensions());
                    match screen.windows() {
                        Ok(windows) => {
                            for w in windows {
                                println!("window id={} app={:?} viewable={} hidden={} private={} rect={:?}", w.id, w.app.ids, w.viewable, w.hidden, w.private, w.rect);
                            }
                        }
                        Err(why) => println!("windows: {why}"),
                    }
                    let dir = args.get(4).map(PathBuf::from);
                    grabs(
                        &screen,
                        u32::try_from(number(3, 3)).unwrap_or(3),
                        arg(2) != "monitor",
                        dir.as_deref(),
                    );
                }
                Err(why) => println!("x11: {}", why.0),
            },
            "apps" => {
                let (_hub, _rx, apps) = hub_and_apps();
                for _ in 0..number(2, 10) {
                    std::thread::sleep(Duration::from_secs(1));
                    let view = apps.view();
                    println!(
                        "focused={:?} maybe={:?} visible={:?} coverage={} private_visible={} running={}",
                        view.focused.map(|a| a.ids),
                        view.maybe_focused.iter().map(|a| a.primary().to_owned()).collect::<Vec<_>>(),
                        view.visible.iter().map(|a| a.primary().to_owned()).collect::<Vec<_>>(),
                        match &view.coverage {
                            aftersight_capture_linux::model::Coverage::None => "none".to_owned(),
                            aftersight_capture_linux::model::Coverage::All => "all".to_owned(),
                            aftersight_capture_linux::model::Coverage::Observed(apps) => format!("{:?}", apps.iter().map(|a| a.primary().to_owned()).collect::<Vec<_>>()),
                        },
                        view.private_visible,
                        view.running.len()
                    );
                }
            }
            "read" => {
                let (hub, _rx, _apps) = hub_and_apps();
                let mut reader =
                    atspi::AtspiReader::new(Arc::clone(&hub), arg(3) == "x11").expect("reader");
                for _ in 0..number(2, 5) {
                    std::thread::sleep(Duration::from_secs(2));
                    let deadline = Instant::now() + Duration::from_millis(1500);
                    let started = Instant::now();
                    match reader.read(&|| Instant::now() >= deadline, None) {
                        Ok(Some(read)) => {
                            let w = &read.walked;
                            println!(
                                "read in {} ms: app={:?} title_len={} nodes={} url={:?} secure={} private={} truncated={}",
                                started.elapsed().as_millis(),
                                read.app.ids,
                                read.title.chars().count(),
                                w.text_nodes.len(),
                                w.url,
                                w.secure_focused,
                                w.private_window,
                                w.truncated
                            );
                            for text in w.text_nodes.iter().take(5) {
                                println!("  · {}", text.chars().take(40).collect::<String>());
                            }
                        }
                        Ok(None) => println!("no focused window yet"),
                        Err(why) => println!("read: {why} (enabled={})", hub.enabled()),
                    }
                }
            }
            "events" => {
                let seconds = number(2, 20);
                let os: Box<dyn TriggerOs> = if arg(3) == "x11" {
                    Box::new(x11::X11Events::start().expect("x11 events"))
                } else {
                    let (hub, rx) = atspi::AtspiHub::start();
                    // `events N atspi`: AT-SPI alone, without the compositor list.
                    let _toplevels =
                        (arg(3) != "atspi").then(|| toplevel::Toplevels::start(hub.sender()));
                    let idle = idle::WaylandIdle::start();
                    std::thread::sleep(Duration::from_secs(2));
                    println!("idle source: {:?}", idle.kind());
                    std::mem::forget(hub);
                    Box::new(WaylandEvents::new(rx, idle))
                };
                let until = Instant::now() + Duration::from_secs(seconds);
                let started_events = Instant::now();
                let mut last_age = Instant::now();
                while Instant::now() < until {
                    if let Some(event) = os.next_event(Duration::from_millis(200)) {
                        println!("+{} ms event: {event:?}", started_events.elapsed().as_millis());
                    }
                    if last_age.elapsed() > Duration::from_secs(5) {
                        last_age = Instant::now();
                        println!("idle age: {} ms", os.input_age_ms());
                    }
                }
            }
            "ocr" => {
                let ocr = tesseract::TesseractOcr::load(Path::new(arg(3))).expect("traineddata");
                let data = std::fs::read(arg(2)).expect("ppm");
                let (width, height, rgba) = read_ppm(&data).expect("binary PPM");
                let started = Instant::now();
                let lines =
                    aftersight_capture_linux::model::OcrOs::recognize(&ocr, &rgba, width, height);
                println!("ocr in {} ms", started.elapsed().as_millis());
                match lines {
                    Ok(lines) => {
                        for line in lines.iter().take(20) {
                            println!("  {} ({} words)", line.text, line.words.len());
                        }
                    }
                    Err(why) => println!("ocr: {why:?}"),
                }
            }
            _ => eprintln!("see the module docs for the commands"),
        }
    }

    fn read_ppm(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
        let mut fields = Vec::new();
        let mut at = 0;
        while fields.len() < 4 {
            while data.get(at)?.is_ascii_whitespace() {
                at += 1;
            }
            let start = at;
            while !data.get(at)?.is_ascii_whitespace() {
                at += 1;
            }
            fields.push(std::str::from_utf8(&data[start..at]).ok()?.to_owned());
        }
        if fields[0] != "P6" {
            return None;
        }
        let (w, h): (u32, u32) = (fields[1].parse().ok()?, fields[2].parse().ok()?);
        let pixels = &data[at + 1..];
        let rgba = pixels
            .as_chunks::<3>()
            .0
            .iter()
            .take((w * h) as usize)
            .flat_map(|px| [px[0], px[1], px[2], 255])
            .collect();
        Some((w, h, rgba))
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    probe::main();
}
