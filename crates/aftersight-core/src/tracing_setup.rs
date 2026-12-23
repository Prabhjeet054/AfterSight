//! JSON logs on disk, pretty logs on stderr in development, both redacted.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;

use crate::error::CoreError;
use crate::redact::{redact_field, Redactor, StubRedactor};
use crate::sensitive::REDACTED;
use crate::time::{format_utc_timestamp, Clock, SystemClock, TestClock};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

/// macOS `O_NOFOLLOW` from `<sys/fcntl.h>`.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const O_NOFOLLOW: i32 = 0x100;

/// Linux `O_NOFOLLOW` from `<bits/fcntl-linux.h>` (`0400000` octal).
#[cfg(target_os = "linux")]
const O_NOFOLLOW: i32 = 0x20000;

/// Where logs go and which scrubber runs over string fields.
pub struct TracingConfig {
    logs_dir: PathBuf,
    dev: bool,
    redactor: Arc<dyn Redactor>,
}

impl TracingConfig {
    /// Logs into `logs_dir` using [`StubRedactor`].
    ///
    /// Development mode follows `debug_assertions`: pretty stderr is on in debug
    /// builds and off in release builds.
    pub fn new(logs_dir: impl Into<PathBuf>) -> Self {
        Self {
            logs_dir: logs_dir.into(),
            dev: cfg!(debug_assertions),
            redactor: Arc::new(StubRedactor),
        }
    }

    /// Turns pretty stderr on or off.
    ///
    /// The file log stays JSON either way. Release builds still compile out
    /// `trace!` and `debug!` through tracing's `release_max_level_info` feature.
    pub fn dev(mut self, dev: bool) -> Self {
        self.dev = dev;
        self
    }

    /// Replaces the stub scrubber. `aftersight-scrub` passes its own [`Redactor`].
    pub fn with_redactor(mut self, redactor: Arc<dyn Redactor>) -> Self {
        self.redactor = redactor;
        self
    }
}

impl std::fmt::Debug for TracingConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TracingConfig").field("dev", &self.dev).finish()
    }
}

/// Installs the process-wide subscriber.
///
/// JSON lines go to `logs_dir/aftersight.log`, created mode `0600` in a directory
/// mode `0700`, and rotated by UTC date. In development mode the same redacted
/// event is also written to stderr as a single readable line. The runtime filter
/// is `debug` in development and `info` otherwise. A second call returns
/// [`CoreError::config`].
pub fn init_tracing(cfg: TracingConfig) -> Result<(), CoreError> {
    let log = PrivateRollingLog::open(cfg.logs_dir, Arc::new(SystemClock))?;
    let file_layer = RedactingLayer::new(Arc::new(log), Arc::clone(&cfg.redactor), LogStyle::Json);
    if cfg.dev {
        let stderr_layer =
            RedactingLayer::new(Arc::new(StderrSink), cfg.redactor, LogStyle::Pretty);
        tracing_subscriber::registry()
            .with(env_filter(true))
            .with(file_layer)
            .with(stderr_layer)
            .try_init()
            .map_err(|_| CoreError::config("tracing is already initialized"))
    } else {
        tracing_subscriber::registry()
            .with(env_filter(false))
            .with(file_layer)
            .try_init()
            .map_err(|_| CoreError::config("tracing is already initialized"))
    }
}

/// Renders the JSON line the redacting layer would write for events from `emit`.
///
/// The process-wide subscriber is left unchanged. String fields pass through
/// `redactor`. `aftersight-scrub` uses this to prove a secret in a log message
/// does not reach the line.
pub fn render_redacted_json_line(redactor: Arc<dyn Redactor>, emit: impl FnOnce()) -> String {
    let sink = Arc::new(MemorySink::default());
    let layer = RedactingLayer::with_clock(
        Arc::clone(&sink) as Arc<dyn LogSink>,
        redactor,
        Arc::new(TestClock::new(0)),
        LogStyle::Json,
    );
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, emit);
    sink.contents()
}

fn env_filter(dev: bool) -> EnvFilter {
    // The D-Bus stack (Linux key store, session and power) logs every
    // property update at debug; it stays at info even in dev builds.
    let directive = if dev { "debug,zbus=info,zvariant=info,oo7=info" } else { "info" };
    // Both directives are fixed and valid. `EnvFilter::try_new` rejects an empty
    // or malformed directive, which these two are not.
    EnvFilter::try_new(directive).expect("static filter directive")
}

enum LogStyle {
    Json,
    Pretty,
}

struct RedactingLayer {
    sink: Arc<dyn LogSink>,
    redactor: Arc<dyn Redactor>,
    clock: Arc<dyn Clock>,
    style: LogStyle,
}

impl RedactingLayer {
    fn new(sink: Arc<dyn LogSink>, redactor: Arc<dyn Redactor>, style: LogStyle) -> Self {
        Self::with_clock(sink, redactor, Arc::new(SystemClock), style)
    }

    fn with_clock(
        sink: Arc<dyn LogSink>,
        redactor: Arc<dyn Redactor>,
        clock: Arc<dyn Clock>,
        style: LogStyle,
    ) -> Self {
        Self { sink, redactor, clock, style }
    }
}

impl<S> Layer<S> for RedactingLayer
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let timestamp = format_utc_timestamp(self.clock.now_ms());
        let mut visitor = FieldCollector { redactor: self.redactor.as_ref(), fields: Vec::new() };
        event.record(&mut visitor);
        let line = match self.style {
            LogStyle::Json => render_json(event, &timestamp, &visitor.fields),
            LogStyle::Pretty => render_pretty(event, &timestamp, &visitor.fields),
        };
        self.sink.write_line(&line);
    }
}

struct FieldCollector<'a> {
    redactor: &'a dyn Redactor,
    fields: Vec<(String, String)>,
}

impl Visit for FieldCollector<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field.name(), redact_field(field.name(), value, self.redactor));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if crate::redact::is_redacted_field(field.name()) {
            self.push(field.name(), REDACTED.to_string());
            return;
        }
        let rendered = format!("{value:?}");
        self.push(field.name(), self.redactor.scrub_log_field(&rendered));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_plain(field, &value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record_plain(field, &value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_plain(field, if value { "true" } else { "false" });
    }
}

impl FieldCollector<'_> {
    fn record_plain(&mut self, field: &Field, rendered: &str) {
        let value = if crate::redact::is_redacted_field(field.name()) {
            REDACTED.to_string()
        } else {
            rendered.to_string()
        };
        self.push(field.name(), value);
    }

    fn push(&mut self, name: &str, value: String) {
        self.fields.push((name.to_string(), value));
    }
}

fn render_json(event: &Event<'_>, timestamp: &str, fields: &[(String, String)]) -> String {
    let mut body = serde_json::Map::new();
    body.insert("timestamp".to_string(), json_string(timestamp));
    body.insert("level".to_string(), json_string(event.metadata().level().as_str()));
    body.insert("target".to_string(), json_string(event.metadata().target()));
    let mut recorded = serde_json::Map::new();
    for (name, value) in fields {
        recorded.insert(name.clone(), json_string(value));
    }
    body.insert("fields".to_string(), serde_json::Value::Object(recorded));
    serde_json::Value::Object(body).to_string()
}

fn json_string(value: &str) -> serde_json::Value {
    serde_json::Value::String(value.to_string())
}

fn render_pretty(event: &Event<'_>, timestamp: &str, fields: &[(String, String)]) -> String {
    let mut line =
        format!("{timestamp} {} {}", event.metadata().level(), event.metadata().target());
    for (name, value) in fields {
        let flat = value.replace(['\n', '\r'], " ");
        line.push(' ');
        line.push_str(name);
        line.push('=');
        line.push_str(&flat);
    }
    line
}

trait LogSink: Send + Sync {
    fn write_line(&self, line: &str);
}

#[derive(Default)]
struct MemorySink {
    bytes: Mutex<Vec<u8>>,
}

impl LogSink for MemorySink {
    fn write_line(&self, line: &str) {
        let mut guard = self.bytes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.extend_from_slice(line.as_bytes());
        guard.push(b'\n');
    }
}

impl MemorySink {
    fn contents(&self) -> String {
        let guard = self.bytes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        String::from_utf8(guard.clone()).unwrap_or_default()
    }
}

struct StderrSink;

impl LogSink for StderrSink {
    fn write_line(&self, line: &str) {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "{line}");
    }
}

struct OpenLog {
    day: String,
    file: File,
}

struct PrivateRollingLog {
    dir: PathBuf,
    clock: Arc<dyn Clock>,
    state: Mutex<Option<OpenLog>>,
}

impl PrivateRollingLog {
    fn open(dir: impl Into<PathBuf>, clock: Arc<dyn Clock>) -> Result<Self, CoreError> {
        let dir = dir.into();
        ensure_private_dir(&dir)?;
        let log = Self { dir, clock, state: Mutex::new(None) };
        log.ensure_open()?;
        Ok(log)
    }

    fn ensure_open(&self) -> Result<(), CoreError> {
        let mut guard = self.lock();
        self.prepare(&mut guard)
    }

    /// Opens today's file, rotating the previous one. The caller holds `guard`'s lock.
    fn prepare(&self, guard: &mut Option<OpenLog>) -> Result<(), CoreError> {
        let today = crate::time::format_utc_date(self.clock.now_ms());
        if guard.as_ref().is_some_and(|open| open.day == today) {
            return Ok(());
        }
        if let Some(open) = guard.take() {
            let previous_day = open.day.clone();
            drop(open);
            rotate_active(&self.dir, &previous_day)?;
        }
        let file = open_private_file(&self.dir.join("aftersight.log"))?;
        *guard = Some(OpenLog { day: today, file });
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<OpenLog>> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl LogSink for PrivateRollingLog {
    fn write_line(&self, line: &str) {
        if let Err(error) = self.write_line_inner(line) {
            // `CoreError` display is the code and a static message, never the line.
            let _ = writeln!(io::stderr(), "aftersight: {error}");
        }
    }
}

impl PrivateRollingLog {
    fn write_line_inner(&self, line: &str) -> Result<(), CoreError> {
        let mut guard = self.lock();
        self.prepare(&mut guard)?;
        let Some(open) = guard.as_mut() else {
            return Err(CoreError::io("log file is not open"));
        };
        writeln!(open.file, "{line}").map_err(|err| CoreError::from_io(&err))?;
        open.file.flush().map_err(|err| CoreError::from_io(&err))?;
        Ok(())
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), CoreError> {
    if is_symlink(dir) {
        return Err(CoreError::io("log directory is a symlink"));
    }
    fs::create_dir_all(dir).map_err(|err| CoreError::from_io(&err))?;
    set_dir_mode(dir)
}

fn open_private_file(path: &Path) -> Result<File, CoreError> {
    if is_symlink(path) {
        return Err(CoreError::io("log path is a symlink"));
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
        options.custom_flags(O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|err| CoreError::from_io(&err))?;
    set_file_mode(path)?;
    Ok(file)
}

fn rotate_active(dir: &Path, previous_day: &str) -> Result<(), CoreError> {
    let active = dir.join("aftersight.log");
    if is_symlink(&active) {
        return Err(CoreError::io("log path is a symlink"));
    }
    if !active.is_file() {
        return Ok(());
    }
    let dest = dir.join(format!("aftersight.log.{previous_day}"));
    if dest.exists() {
        if is_symlink(&dest) {
            return Err(CoreError::io("log path is a symlink"));
        }
        let bytes = fs::read(&active).map_err(|err| CoreError::from_io(&err))?;
        let mut out = open_private_file(&dest)?;
        out.write_all(&bytes).map_err(|err| CoreError::from_io(&err))?;
        fs::remove_file(&active).map_err(|err| CoreError::from_io(&err))?;
    } else {
        fs::rename(&active, &dest).map_err(|err| CoreError::from_io(&err))?;
        set_file_mode(&dest)?;
    }
    Ok(())
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).map(|meta| meta.file_type().is_symlink()).unwrap_or(false)
}

#[cfg(unix)]
fn set_dir_mode(path: &Path) -> Result<(), CoreError> {
    let mut permissions = fs::metadata(path).map_err(|err| CoreError::from_io(&err))?.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(path, permissions).map_err(|err| CoreError::from_io(&err))
}

#[cfg(unix)]
fn set_file_mode(path: &Path) -> Result<(), CoreError> {
    let mut permissions = fs::metadata(path).map_err(|err| CoreError::from_io(&err))?.permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(path, permissions).map_err(|err| CoreError::from_io(&err))
}

#[cfg(not(unix))]
fn set_dir_mode(_path: &Path) -> Result<(), CoreError> {
    Err(CoreError::io("private log files require a unix platform"))
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path) -> Result<(), CoreError> {
    Err(CoreError::io("private log files require a unix platform"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use proptest::prelude::*;

    use super::*;
    use crate::time::TestClock;

    #[derive(Default)]
    struct BufferSink {
        bytes: Mutex<Vec<u8>>,
    }

    impl LogSink for BufferSink {
        fn write_line(&self, line: &str) {
            let mut guard = self.bytes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.extend_from_slice(line.as_bytes());
            guard.push(b'\n');
        }
    }

    impl BufferSink {
        fn contents(&self) -> String {
            let guard = self.bytes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            String::from_utf8(guard.clone()).expect("log lines are utf-8")
        }
    }

    fn capture_with<F>(clock: Arc<dyn Clock>, emit: F) -> String
    where
        F: FnOnce(),
    {
        let sink = Arc::new(BufferSink::default());
        let layer = RedactingLayer::with_clock(
            Arc::clone(&sink) as Arc<dyn LogSink>,
            Arc::new(StubRedactor),
            clock,
            LogStyle::Json,
        );
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, emit);
        sink.contents()
    }

    fn capture(emit: impl FnOnce()) -> String {
        capture_with(Arc::new(TestClock::new(1_700_000_000_000)), emit)
    }

    #[test]
    fn redacts_denylisted_fields_and_secret_shaped_text() {
        let output = capture(|| {
            tracing::info!(
                window_title = "Chase Bank",
                token = "sk-live-abc",
                msg = "user saw sk-live-1234567890abcdef"
            );
        });
        assert!(!output.contains("Chase Bank"), "{output}");
        assert!(!output.contains("sk-live-abc"), "{output}");
        assert!(!output.contains("sk-live-1234567890abcdef"), "{output}");
        assert!(output.contains("user saw [REDACTED]"), "{output}");
        assert!(output.contains("\"window_title\":\"[REDACTED]\""), "{output}");
    }

    #[test]
    fn ordinary_fields_remain() {
        let output = capture(|| {
            tracing::info!(component = "capture");
        });
        assert!(output.contains("capture"), "{output}");
    }

    #[test]
    fn denylist_output_ignores_the_value() {
        let baseline = capture(|| {
            tracing::info!(window_title = "xxxx");
        });
        for secret in ["INFO", "[REDACTED]", "window_title", "Chase Bank", "\"", "target"] {
            let output = capture(|| {
                tracing::info!(window_title = secret);
            });
            assert_eq!(output, baseline, "{secret}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn denylisted_field_never_changes_the_line(secret in proptest::collection::vec(any::<char>(), 4..=32)) {
            let secret: String = secret.into_iter().collect();
            let baseline = capture(|| {
                tracing::info!(window_title = "xxxx");
            });
            let output = capture(|| {
                tracing::info!(window_title = secret.as_str());
            });
            prop_assert_eq!(&output, &baseline);
            prop_assume!(!baseline.contains(secret.as_str()));
            prop_assert!(!output.contains(secret.as_str()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn log_file_is_private_and_rotates() {
        let dir = unique_temp_dir();
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let log = PrivateRollingLog::open(&dir, Arc::clone(&clock) as Arc<dyn Clock>).unwrap();
        log.write_line("first");
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("aftersight.log")), 0o600);
        clock.advance(86_400_000);
        log.write_line("second");
        let rotated = fs::read_to_string(dir.join("aftersight.log.2023-11-14")).unwrap();
        let current = fs::read_to_string(dir.join("aftersight.log")).unwrap();
        assert!(rotated.contains("first"), "{rotated}");
        assert!(!rotated.contains("second"));
        assert!(current.contains("second"), "{current}");
        assert_eq!(mode(&dir.join("aftersight.log.2023-11-14")), 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_log_path_is_refused() {
        let dir = unique_temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.txt");
        std::os::unix::fs::symlink(&target, dir.join("aftersight.log")).unwrap();
        let opened = PrivateRollingLog::open(&dir, Arc::new(TestClock::new(0)));
        assert!(opened.is_err());
        let display = opened.err().unwrap().to_string();
        assert!(display.contains("AS-IO-001"));
        assert!(!display.contains("target.txt"));
        assert!(!target.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn init_tracing_records_a_redacted_line() {
        let dir = unique_temp_dir();
        init_tracing(TracingConfig::new(&dir).dev(false)).unwrap();
        tracing::info!(
            window_title = "Chase Bank",
            token = "sk-live-abc",
            msg = "user saw sk-live-1234567890abcdef"
        );
        let output = fs::read_to_string(dir.join("aftersight.log")).unwrap();
        assert!(!output.contains("Chase Bank"), "{output}");
        assert!(!output.contains("sk-live-abc"), "{output}");
        assert!(!output.contains("sk-live-1234567890abcdef"), "{output}");
        assert!(output.contains("[REDACTED]"), "{output}");
        #[cfg(unix)]
        assert_eq!(mode(&dir.join("aftersight.log")), 0o600);
        let again = init_tracing(TracingConfig::new(&dir).dev(false));
        assert!(again.is_err());
        assert!(again.unwrap_err().to_string().contains("AS-CONFIG-001"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn unique_temp_dir() -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        std::env::temp_dir().join(format!("aftersight-core-{}-{nanos}", std::process::id()))
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }
}
