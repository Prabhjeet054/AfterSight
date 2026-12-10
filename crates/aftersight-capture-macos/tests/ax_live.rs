//! Ignored macOS checks for the accessibility walk.
//!
//! Each test activates other apps and restores the previously front app on the
//! way out. They do not request Screen Recording. The screen backend is the
//! in-memory mock, so a failed privacy check still cannot write a screenshot.

// Drives the real macOS frameworks; there is nothing to run elsewhere.
#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_capture::{
    MockOcr, MockScreen, MockSealer, MockSink, MockSystem, Pipeline, PipelineConfig, PipelineParts,
    PipelineStats, SkipReason, TextSource, Trigger, TriggerKind, COALESCE_WINDOW,
};
use aftersight_capture_macos::{accessibility_trusted, MacTextSource};
use aftersight_config::ScrubLevel;
use aftersight_core::Metrics;

const KNOWN_TEXT: &str = "Aftersight fixture sentence 90421.";
const CANARY: &str = "CanaryPass!77";
const SAFARI_PRIVATE_CLOSE: &str = "tell application \"Safari\"\nif (count of windows) > 0 then\nif name of front window contains \"Private\" then close front window\nend if\nend if\nend tell";
const SAFARI_LOGIN_CLOSE: &str = "tell application \"Safari\"\nrepeat with w in windows\nrepeat with t in tabs of w\nif URL of t contains \"aftersight-ax-login\" then close t\nend if\nend repeat\nend repeat\nend tell";
const CHROME_INCOGNITO_FOCUS: &str = "tell application \"Google Chrome\"\nactivate\nif (count of windows) is 0 then return \"no-window\"\nrepeat with w in windows\ntry\nif mode of w is \"incognito\" then\nset index of w to 1\nreturn \"focused\"\nend if\nend try\nend repeat\nreturn \"no-incognito\"\nend tell";
const CHROME_INCOGNITO_CLOSE: &str = "tell application \"Google Chrome\"\nrepeat with w in windows\ntry\nif mode of w is \"incognito\" then close w\nend if\nend try\nend repeat\nend tell";

struct ScriptGuard(&'static str);

impl Drop for ScriptGuard {
    fn drop(&mut self) {
        let _ = osa(self.0);
    }
}

struct RestoreFront(String);

impl Drop for RestoreFront {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let _ = Command::new("open").args(["-a", &self.0]).status();
        }
    }
}

#[test]
#[ignore = "activates TextEdit and replaces the front app"]
fn live_a_textedit_text_matches() {
    let _restore = RestoreFront(front_app());
    let script = format!(
        "tell application \"TextEdit\" to activate\ntell application \"TextEdit\"\nmake new document\nset text of front document to \"{KNOWN_TEXT}\"\nend tell"
    );
    assert!(osa(&script).status, "TextEdit did not open");
    std::thread::sleep(Duration::from_millis(700));
    let source = MacTextSource::start();
    let snapshot =
        source.focused_text(Instant::now() + Duration::from_secs(2)).expect("textedit walk");
    let _ = osa("tell application \"TextEdit\" to close front document saving no");
    let joined = snapshot.text_nodes.join("\n");
    assert!(
        joined.contains(KNOWN_TEXT),
        "known sentence missing, nodes={} bundle={} truncated={}",
        snapshot.text_nodes.len(),
        snapshot.bundle_id,
        snapshot.truncated
    );
}

#[test]
#[ignore = "activates common apps and replaces the front app"]
fn live_b_walk_median() {
    let _restore = RestoreFront(front_app());
    let apps = [
        "Finder",
        "Safari",
        "Google Chrome",
        "TextEdit",
        "Notes",
        "Preview",
        "Calculator",
        "Terminal",
        "Calendar",
        "System Settings",
        "Music",
        "Mail",
    ];
    let source = MacTextSource::start();
    let mut samples = Vec::new();
    for app in apps {
        if samples.len() == 10 {
            break;
        }
        if !activate(app) {
            eprintln!("walk skip {app} (not opened)");
            continue;
        }
        std::thread::sleep(Duration::from_millis(700));
        let started = Instant::now();
        let snapshot = source.focused_text(Instant::now() + Duration::from_secs(2));
        let elapsed = started.elapsed();
        let Ok(snapshot) = snapshot else {
            eprintln!("walk skip {app} (walk failed)");
            continue;
        };
        let ms = elapsed.as_millis();
        eprintln!(
            "walk {app} {ms}ms nodes={} truncated={} secure={} private={} bundle={}",
            snapshot.text_nodes.len(),
            snapshot.truncated,
            snapshot.contains_secure_field,
            snapshot.is_private_window,
            snapshot.bundle_id
        );
        if snapshot.bundle_id != bundle_for(app) {
            eprintln!("walk skip {app} (front bundle {})", snapshot.bundle_id);
            continue;
        }
        samples.push((app, ms));
    }
    assert_eq!(samples.len(), 10, "needed 10 walks, got {}", samples.len());
    let mut times: Vec<u128> = samples.iter().map(|(_, ms)| *ms).collect();
    times.sort_unstable();
    let median = (times[4] + times[5]) / 2;
    eprintln!("walk_median_ms={median} trusted={}", accessibility_trusted());
    assert!(median <= 300, "median walk {median} ms exceeded the 300 ms deadline");
}

#[test]
#[ignore = "opens a Safari private window and replaces the front app"]
fn live_c_safari_private_persists_nothing() {
    let _restore = RestoreFront(front_app());
    let opened = osa(
        "tell application \"Safari\" to activate\ndelay 0.4\ntell application \"System Events\" to tell process \"Safari\"\nif exists menu item \"New Private Window\" of menu \"File\" of menu bar 1 then\nclick menu item \"New Private Window\" of menu \"File\" of menu bar 1\nreturn \"opened\"\nelse if exists menu item \"New Private Browsing Window\" of menu \"File\" of menu bar 1 then\nclick menu item \"New Private Browsing Window\" of menu \"File\" of menu bar 1\nreturn \"opened\"\nelse\nreturn \"no-menu\"\nend if\nend tell",
    );
    assert!(opened.status && opened.stdout.contains("opened"), "private window: {}", opened.stdout);
    let _close_private = ScriptGuard(SAFARI_PRIVATE_CLOSE);
    std::thread::sleep(Duration::from_millis(800));
    let source = Arc::new(MacTextSource::start());
    let snapshot =
        source.focused_text(Instant::now() + Duration::from_secs(2)).expect("private walk");
    assert!(snapshot.is_private_window, "Safari private window was not detected");
    let outcome = drive(Arc::clone(&source) as Arc<dyn TextSource>);
    assert_eq!(outcome.screen.calls(), 0);
    assert_eq!(outcome.stats.persisted, 0);
    assert_eq!(outcome.sink.accepted(), 0);
    assert!(outcome.stats.skipped(SkipReason::PrivateWindow) >= 1);
}

#[test]
#[ignore = "opens a Chrome incognito window and replaces the front app"]
fn live_d_chrome_incognito_persists_nothing() {
    let _restore = RestoreFront(front_app());
    let status = Command::new("open")
        .args(["-a", "Google Chrome", "--args", "--incognito", "about:blank"])
        .status()
        .expect("open chrome");
    assert!(status.success(), "Chrome did not open");
    let _close_incognito = ScriptGuard(CHROME_INCOGNITO_CLOSE);
    let focused = osa(CHROME_INCOGNITO_FOCUS);
    assert!(
        focused.status && focused.stdout.contains("focused"),
        "incognito focus: {}",
        focused.stdout
    );
    std::thread::sleep(Duration::from_millis(400));
    let source = Arc::new(MacTextSource::start());
    let snapshot =
        source.focused_text(Instant::now() + Duration::from_secs(2)).expect("incognito walk");
    assert!(snapshot.is_private_window, "Chrome incognito window was not detected");
    let outcome = drive(Arc::clone(&source) as Arc<dyn TextSource>);
    assert_eq!(outcome.screen.calls(), 0);
    assert_eq!(outcome.stats.persisted, 0);
    assert_eq!(outcome.sink.accepted(), 0);
    assert!(outcome.stats.skipped(SkipReason::PrivateWindow) >= 1);
}

#[test]
#[ignore = "types into a local Safari password field and replaces the front app"]
fn live_e_safari_password_drops_the_frame() {
    let _restore = RestoreFront(front_app());
    let page = std::env::temp_dir().join("aftersight-ax-login.html");
    fs::write(
        &page,
        b"<!doctype html><html><body><form><input type=\"text\" value=\"ada\"><input type=\"password\" id=\"pw\"></form></body></html>",
    )
    .expect("login page");
    let _page = Delete(&page);
    let opened =
        Command::new("open").args(["-a", "Safari", page.to_str().unwrap_or_default()]).status();
    assert!(opened.expect("open").success(), "Safari did not open the login page");
    std::thread::sleep(Duration::from_millis(900));
    let _close_login = ScriptGuard(SAFARI_LOGIN_CLOSE);
    let typed = osa(&format!(
        "tell application \"System Events\" to tell process \"Safari\"\nset frontmost to true\nset target to missing value\nrepeat with w in windows\nrepeat with el in entire contents of w\ntry\nif subrole of el is \"AXSecureTextField\" then\nset target to el\nexit repeat\nend if\nend try\nend repeat\nif target is not missing value then exit repeat\nend repeat\nif target is missing value then return \"no-field\"\nset focused of target to true\ndelay 0.2\nif focused of target is false then return \"unfocused\"\nkeystroke \"{CANARY}\"\nreturn \"typed\"\nend tell"
    ));
    assert!(typed.status && typed.stdout.contains("typed"), "password focus: {}", typed.stdout);
    std::thread::sleep(Duration::from_millis(400));
    let source = Arc::new(MacTextSource::start());
    let snapshot =
        source.focused_text(Instant::now() + Duration::from_secs(2)).expect("password walk");
    let outcome = drive(Arc::clone(&source) as Arc<dyn TextSource>);
    assert!(snapshot.contains_secure_field, "focused password field was not flagged");
    assert!(!snapshot.text_nodes.iter().any(|node| node.contains(CANARY)));
    assert!(snapshot.url.as_deref().is_none_or(|url| !url.contains(CANARY)));
    assert_eq!(outcome.screen.calls(), 0, "screenshot was requested");
    assert_eq!(outcome.stats.persisted, 0);
    assert_eq!(outcome.sink.accepted(), 0);
    assert_eq!(outcome.sealer.frames(), 0);
    assert!(outcome.stats.skipped(SkipReason::SecureField) >= 1);
    let media = std::env::temp_dir().join("aftersight-ax-media");
    let _ = fs::create_dir_all(&media);
    assert!(!dir_has(&media, CANARY.as_bytes()));
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    assert!(!dir_has(&home.join("Library/Application Support/Aftersight"), CANARY.as_bytes()));
    assert!(!dir_has(&home.join("Library/Application Support/AfterSight"), CANARY.as_bytes()));
}

#[test]
#[ignore = "launches a helper that blocks its main thread and replaces the front app"]
fn live_f_hung_app_times_out_and_the_pipeline_continues() {
    let _restore = RestoreFront(front_app());
    let hung = HungApp::launch();
    hung.wait_until_wedged();
    let source = Arc::new(MacTextSource::start());
    let started = Instant::now();
    let first = source.focused_text(Instant::now() + Duration::from_millis(300));
    let elapsed = started.elapsed();
    eprintln!("hung_elapsed_ms={}", elapsed.as_millis());
    assert!(elapsed < Duration::from_millis(350), "walk took {elapsed:?}");
    assert!(
        elapsed >= Duration::from_millis(150),
        "walk returned without waiting for the hung app"
    );
    let during = drive(Arc::clone(&source) as Arc<dyn TextSource>);
    drop(hung);
    std::thread::sleep(Duration::from_millis(600));
    let after = source.focused_text(Instant::now() + Duration::from_secs(2));
    assert!(after.is_ok(), "worker did not accept a walk after the hung app exited");
    assert!(during.stats.balanced(), "pipeline did not account for the trigger during the hang");
    assert_eq!(during.stats.persisted, 0);
    let _ = first;
}

struct Outcome {
    stats: PipelineStats,
    screen: Arc<MockScreen>,
    sink: Arc<MockSink>,
    sealer: Arc<MockSealer>,
}

fn drive(text: Arc<dyn TextSource>) -> Outcome {
    let screen = Arc::new(MockScreen::new(1, 8, 8, 1));
    let sink = Arc::new(MockSink::new());
    let sealer = Arc::new(MockSealer::new());
    let screen_pipe = Arc::clone(&screen);
    let sink_pipe = Arc::clone(&sink);
    let sealer_pipe = Arc::clone(&sealer);
    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    let stats = runtime.block_on(async move {
        let pipeline = Pipeline::start(PipelineParts {
            screen: screen_pipe,
            text,
            ocr: Arc::new(MockOcr::new(Vec::new(), Duration::ZERO)),
            system: Arc::new(MockSystem::new()),
            sink: sink_pipe,
            sealer: sealer_pipe,
            config: config(),
            metrics: Arc::new(Metrics::new()),
        });
        pipeline.push(Trigger::all(TriggerKind::Manual, 1));
        let settled = tokio::time::timeout(Duration::from_secs(8), pipeline.settled()).await;
        assert!(settled.is_ok(), "pipeline did not settle");
        pipeline.stats()
    });
    Outcome { stats, screen, sink, sealer }
}

fn config() -> PipelineConfig {
    PipelineConfig {
        min_interval_ms: 0,
        coalesce: COALESCE_WINDOW,
        excluded_bundles: Vec::new(),
        excluded_title_globs: Vec::new(),
        ocr_preferred: Vec::new(),
        skip_private: true,
        pause_on_lock: true,
        enabled: true,
        scrub_level: ScrubLevel::Standard,
        jpeg_quality: 40,
        ax_deadline: Duration::from_millis(300),
        grab_deadline: Duration::from_secs(2),
        ocr_deadline: Duration::from_secs(3),
        scrub_deadline: Duration::from_millis(100),
        encode_deadline: Duration::from_secs(1),
        persist_deadline: Duration::from_secs(5),
    }
}

struct Script {
    status: bool,
    stdout: String,
}

fn osa(script: &str) -> Script {
    let output = Command::new("osascript").args(["-e", script]).output();
    let Ok(output) = output else {
        return Script { status: false, stdout: String::from("osascript failed") };
    };
    let mut stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() {
        stdout.push(' ');
        stdout.push_str(String::from_utf8_lossy(&output.stderr).trim());
    }
    Script { status: output.status.success(), stdout }
}

fn front_app() -> String {
    osa("tell application \"System Events\" to get name of first application process whose frontmost is true").stdout
}

fn bundle_for(app: &str) -> &'static str {
    match app {
        "Finder" => "com.apple.finder",
        "Safari" => "com.apple.Safari",
        "Google Chrome" => "com.google.Chrome",
        "TextEdit" => "com.apple.TextEdit",
        "Notes" => "com.apple.Notes",
        "Preview" => "com.apple.Preview",
        "Calculator" => "com.apple.calculator",
        "Terminal" => "com.apple.Terminal",
        "Calendar" => "com.apple.iCal",
        "System Settings" => "com.apple.systempreferences",
        "Music" => "com.apple.Music",
        "Mail" => "com.apple.mail",
        _ => "",
    }
}

fn activate(app: &str) -> bool {
    Command::new("open").args(["-a", app]).status().is_ok_and(|status| status.success())
}

fn dir_has(dir: &Path, needle: &[u8]) -> bool {
    if needle.is_empty() || !dir.is_dir() {
        return false;
    }
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if bytes.windows(needle.len()).any(|window| window == needle) {
                return true;
            }
        }
    }
    false
}

struct Delete<'a>(&'a Path);

impl Drop for Delete<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

struct HungApp {
    child: std::process::Child,
}

impl HungApp {
    fn launch() -> Self {
        let _ = Command::new("killall").arg("AftersightHung").status();
        let root = std::env::temp_dir();
        let source = root.join("aftersight-hung.swift");
        let binary = root.join("AftersightHung");
        fs::write(
            &source,
            r#"import Cocoa
let app = NSApplication.shared
app.setActivationPolicy(.regular)
let window = NSWindow(contentRect: NSRect(x: 200, y: 200, width: 320, height: 160), styleMask: [.titled], backing: .buffered, defer: false)
window.title = "AftersightHung"
window.makeKeyAndOrderFront(nil)
app.activate(ignoringOtherApps: true)
DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { Thread.sleep(forTimeInterval: 25) }
app.run()
"#,
        )
        .expect("hung source");
        let compiled = Command::new("swiftc")
            .args([source.to_str().unwrap_or_default(), "-o", binary.to_str().unwrap_or_default()])
            .status()
            .expect("swiftc");
        assert!(compiled.success(), "hung helper did not compile");
        let child = Command::new(&binary)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("hung helper");
        Self { child }
    }

    fn wait_until_wedged(&self) {
        let started = Instant::now();
        while front_app() != "AftersightHung" && started.elapsed() < Duration::from_secs(6) {
            let _ = osa(
                "tell application \"System Events\" to set frontmost of process \"AftersightHung\" to true",
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(front_app(), "AftersightHung", "hung helper did not become frontmost");
        std::thread::sleep(Duration::from_millis(800));
    }
}

impl Drop for HungApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
