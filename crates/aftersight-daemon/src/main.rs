//! `aftersightd`, the supervisor that wires capture, storage, and the local API.
//!
//! # Purpose
//!
//! Start the pipeline, watch its progress, and stop it when a safety check fails.
//! Health is the time of the last frame that was persisted, not a live thread.
//!
//! # Invariants
//!
//! - Permission loss, a full disk, a missing key, or a database fault stops capture.
//! - Capture stays stopped until recovery is explicit.
//! - Captured data stays on this device.
//!
//! # Must never
//!
//! - Resume a failed pipeline on its own.
//! - Send frames, captured text, or keys to another machine.
//! - Weaken encryption, scrubbing, or authentication in order to keep running.

#![forbid(unsafe_code)]

#[cfg(all(not(debug_assertions), feature = "test-keystore"))]
compile_error!("the release daemon cannot be built with the in-memory test keystore");

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use aftersight_capture::{CaptureState, StopReason};
use aftersight_core::{init_tracing, Clock, CoreError, SystemClock, TracingConfig};
use aftersight_daemon::{
    install_panic_hook, note_clean_shutdown, note_start, publish_health, record_crash_sites_in,
    run, wait_for_stop, StartGate, Supervisor,
};
#[cfg(feature = "test-keystore")]
use aftersight_daemon::{print_audit, run_load_inspect, run_load_test, run_test_api, tamper_audit};
use aftersight_fs::{cleanup_stale_tmp, AppPaths};

fn main() -> ExitCode {
    install_panic_hook();
    match run_process() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("aftersightd: {err}");
            ExitCode::from(1)
        }
    }
}

fn run_process() -> Result<(), CoreError> {
    // Linux: no core dump or same-user ptrace can copy the master key or
    // the passphrase-derived key out of this process (ADR 0043). Before
    // anything reads a secret; refused to start if it cannot be set.
    #[cfg(target_os = "linux")]
    aftersight_platform::disable_core_dumps()
        .map_err(|_| CoreError::config("core dumps could not be disabled"))?;
    let args = parse_args()?;
    if args.panic_on_start {
        let runtime = if let Some(dir) = args.runtime_dir {
            ensure_runtime(&dir)?;
            dir
        } else {
            let paths = AppPaths::system()?;
            paths.prepare()?;
            paths.runtime_dir().to_path_buf()
        };
        let _gate = note_start(&runtime, SystemClock.now_ms())?;
        record_crash_sites_in(runtime);
        panic!("supervisor test panic");
    }
    let paths = match &args.data_root {
        Some(root) => AppPaths::from_root(root)?,
        None => AppPaths::system()?,
    };
    paths.prepare()?;
    init_tracing(TracingConfig::new(paths.logs_dir()))?;
    let runtime = args.runtime_dir.clone().unwrap_or_else(|| paths.runtime_dir().to_path_buf());
    ensure_runtime(&runtime)?;
    sweep_stale_tmp(&runtime);
    let gate = note_start(&runtime, SystemClock.now_ms())?;
    record_crash_sites_in(runtime.clone());
    let runtime_for_stop = runtime.clone();
    let load_test = args.load_test;
    let load_inspect = args.load_inspect;
    let load_sweep = args.load_sweep;
    let test_mode = args.test_mode;
    #[cfg(feature = "test-keystore")]
    let test_api = args.test_api;
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| CoreError::io("the runtime could not start"))?
        .block_on(async move {
            if gate == StartGate::CrashLoop {
                let supervisor = Supervisor::new(CaptureState::Stopped(StopReason::CrashLoop), 70);
                publish_health(supervisor.health(SystemClock.now_ms()));
                tracing::error!("capture stayed stopped after repeated crashes");
                wait_for_stop().await?;
                note_clean_shutdown(&runtime_for_stop)?;
                return Ok(());
            }
            if let Some(mode) = test_mode {
                #[cfg(feature = "test-keystore")]
                return run_test_mode(&paths, mode, &test_api).await;
                #[cfg(not(feature = "test-keystore"))]
                return run_test_mode(&paths, mode).await;
            }
            if load_test || load_inspect {
                return run_load(&paths, load_inspect, load_sweep).await;
            }
            run(&paths).await
        });
    result
}

/// Removes `*.tmp.*` files that a crash left between write and rename.
///
/// Only this daemon writes in the runtime directory, and nothing in this
/// process has started writing yet, so every temporary file there is left
/// over. Best effort: a failure is logged and start continues.
fn sweep_stale_tmp(runtime: &Path) {
    if cleanup_stale_tmp(runtime, Duration::ZERO).is_err() {
        tracing::warn!("stale temporary files in the runtime directory could not be removed");
    }
}

async fn run_load(paths: &AppPaths, inspect: bool, sweep: bool) -> Result<(), CoreError> {
    #[cfg(feature = "test-keystore")]
    {
        if inspect {
            return run_load_inspect(paths, sweep).await;
        }
        let _ = sweep;
        return run_load_test(paths).await;
    }
    #[cfg(not(feature = "test-keystore"))]
    {
        let _ = (paths, inspect, sweep);
        Err(CoreError::config("the load test is not in this build"))
    }
}

#[derive(Clone, Copy)]
enum TestMode {
    Api,
    Audit,
    TamperAudit,
}

#[cfg(feature = "test-keystore")]
async fn run_test_mode(
    paths: &AppPaths,
    mode: TestMode,
    options: &aftersight_daemon::TestApiOptions,
) -> Result<(), CoreError> {
    let result = match mode {
        TestMode::Api => return run_test_api(paths, options).await,
        TestMode::Audit => print_audit(paths),
        TestMode::TamperAudit => tamper_audit(paths),
    };
    note_clean_shutdown(paths.runtime_dir())?;
    result
}

#[cfg(not(feature = "test-keystore"))]
async fn run_test_mode(paths: &AppPaths, mode: TestMode) -> Result<(), CoreError> {
    let _ = (paths, mode);
    Err(CoreError::config("the test daemon is not in this build"))
}

struct Args {
    test_mode: Option<TestMode>,
    #[cfg(feature = "test-keystore")]
    test_api: aftersight_daemon::TestApiOptions,
    panic_on_start: bool,
    runtime_dir: Option<PathBuf>,
    data_root: Option<PathBuf>,
    load_test: bool,
    load_inspect: bool,
    load_sweep: bool,
}

fn parse_args() -> Result<Args, CoreError> {
    let mut parsed = Args {
        test_mode: None,
        #[cfg(feature = "test-keystore")]
        test_api: aftersight_daemon::TestApiOptions::default(),
        panic_on_start: false,
        runtime_dir: None,
        data_root: None,
        load_test: false,
        load_inspect: false,
        load_sweep: false,
    };
    if env::var_os("AFTERSIGHT_SUPERVISOR_PANIC").is_some_and(|value| value == "1") {
        parsed.panic_on_start = true;
    }
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--panic-on-start" => parsed.panic_on_start = true,
            "--runtime-dir" => {
                let Some(dir) = args.next() else {
                    return Err(CoreError::config("runtime dir is missing"));
                };
                parsed.runtime_dir = Some(PathBuf::from(dir));
            }
            "--data-root" => {
                let Some(dir) = args.next() else {
                    return Err(CoreError::config("data root is missing"));
                };
                parsed.data_root = Some(PathBuf::from(dir));
            }
            "--load-test" => parsed.load_test = true,
            "--load-inspect" => parsed.load_inspect = true,
            "--load-sweep" => parsed.load_sweep = true,
            "--test-api" => parsed.test_mode = Some(TestMode::Api),
            #[cfg(feature = "test-keystore")]
            "--test-audio" => parsed.test_api.audio = true,
            #[cfg(feature = "test-keystore")]
            "--test-chat" => parsed.test_api.chat = true,
            #[cfg(feature = "test-keystore")]
            "--test-chat-slow" => {
                parsed.test_api.chat = true;
                parsed.test_api.chat_delay_ms = 80;
            }
            #[cfg(feature = "test-keystore")]
            "--test-models" => parsed.test_api.models = true,
            #[cfg(feature = "test-keystore")]
            "--test-plant" => {
                let Some(kind) = args.next() else {
                    return Err(CoreError::config("test plant is missing"));
                };
                match kind.as_str() {
                    "ollama" => parsed.test_api.plant_ollama = true,
                    "consent" => parsed.test_api.plant_consent = true,
                    "index" => parsed.test_api.plant_index_lag = true,
                    "corrupt" => parsed.test_api.plant_corrupt_model = true,
                    _ => return Err(CoreError::config("unknown test plant")),
                }
            }
            "--test-audit" => parsed.test_mode = Some(TestMode::Audit),
            "--test-tamper-audit" => parsed.test_mode = Some(TestMode::TamperAudit),
            _ => return Err(CoreError::config("unknown argument")),
        }
    }
    Ok(parsed)
}

fn ensure_runtime(dir: &std::path::Path) -> Result<(), CoreError> {
    std::fs::create_dir_all(dir).map_err(|err| CoreError::from_io(&err))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|err| CoreError::from_io(&err))?;
    }
    Ok(())
}
