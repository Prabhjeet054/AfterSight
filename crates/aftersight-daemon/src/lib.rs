//! Supervisor for `aftersightd`.
//!
//! # Purpose
//!
//! Watch capture by the time of the last persisted frame, and stop it when disk,
//! the database, permissions, or a crash loop say to stop.
//!
//! # Invariants
//!
//! - Health is `last_frame_persisted_at` and `last_trigger_at`. A live thread is
//!   not a reason to report healthy.
//! - A stall restarts the pipeline once, then backs off from 30 seconds to 5 minutes.
//! - Below 5 GB free, capture degrades. Below 2 GB it stops until an explicit resume.
//! - A database fault stops capture and leaves the file in place.
//! - Three unclean exits in ten minutes start the next process stopped.
//! - SIGTERM drains for at most 5 seconds, checkpoints the WAL, and ends the session.
//!
//! # Must never
//!
//! - Resume a failed pipeline on its own.
//! - Delete the database while recovering from a fault.
//! - Log a panic payload before it has been redacted.
//! - Treat a live thread as proof that frames are being stored.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

#[cfg(all(not(debug_assertions), feature = "test-keystore"))]
compile_error!("the release daemon cannot be built with the in-memory test keystore");

mod audio_boot;
mod audio_consent;
mod audio_runtime;
mod audio_supervisor;
mod boot;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod chat;
#[cfg(all(test, target_os = "macos"))]
mod chat_e2e;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod cloud;
#[cfg(all(feature = "cloud-providers", any(target_os = "macos", windows, target_os = "linux")))]
mod cloud_chat;
#[cfg(all(
    test,
    feature = "cloud-providers",
    any(target_os = "macos", windows, target_os = "linux")
))]
mod cloud_chat_tests;
#[cfg(all(feature = "cloud-providers", any(target_os = "macos", windows, target_os = "linux")))]
mod cloud_stt;
#[cfg(all(
    test,
    feature = "cloud-providers",
    any(target_os = "macos", windows, target_os = "linux")
))]
mod cloud_stt_e2e_tests;
#[cfg(all(
    test,
    feature = "cloud-providers",
    any(target_os = "macos", windows, target_os = "linux")
))]
mod cloud_stt_tests;
mod crash;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod desktop;
mod egress;
#[cfg(any(target_os = "macos", windows, target_os = "linux", feature = "test-keystore"))]
mod erase;
mod governor;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod image_backfill;
mod indexer;
#[cfg(feature = "test-keystore")]
mod load;
#[cfg(any(target_os = "macos", windows, target_os = "linux", feature = "test-keystore"))]
mod local_api;
#[cfg(all(test, target_os = "macos"))]
mod ml_load_tests;
mod model_api;
#[cfg(all(test, target_os = "macos"))]
mod model_install_api;
mod models;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod onboarding;
#[cfg(target_os = "macos")]
#[path = "os_mac.rs"]
mod os;
#[cfg(windows)]
#[path = "os_win.rs"]
mod os;
#[cfg(target_os = "linux")]
#[path = "os_linux.rs"]
mod os;
mod panic;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod phase1;
#[cfg(all(test, target_os = "macos"))]
mod phase1_tests;
mod report;
#[cfg(all(test, target_os = "macos"))]
mod routes_e2e;
mod shutdown;
mod startup;
mod supervisor;
#[cfg(feature = "test-keystore")]
mod test_api;
#[cfg(target_os = "linux")]
mod unlock;

pub use boot::run;
pub use crash::{
    audio_start_gate, forget_audio_crashes, note_clean_shutdown, note_crash_site, note_start,
    AudioStartGate, CrashSite, StartGate, AUDIO_CRASH_LIMIT, AUDIO_CRASH_WINDOW_MS, CRASH_LIMIT,
    CRASH_WINDOW_MS, DOCTOR_COMMAND,
};
pub use models::{install_model, ModelInstallError};
pub use panic::{install_panic_hook, record_crash_sites_in, redact_panic_message};
pub use report::{publish_health, subscribe_health};
pub use shutdown::{
    graceful_shutdown, shutdown_plan, wait_for_stop, ShutdownPhase, ShutdownSteps, DRAIN_LIMIT,
};
pub use startup::{startup_plan, Boot, PhaseOutcome, StartPhase};
pub use supervisor::{
    Adjustments, Effect, Sample, Supervisor, DEGRADED_JPEG_QUALITY, DISK_FULL_BYTES,
    DISK_LOW_BYTES, DISK_LOW_CLEAR_BYTES,
};

#[cfg(feature = "test-keystore")]
pub use load::{run_load_inspect, run_load_test};
#[cfg(feature = "test-keystore")]
pub use test_api::{print_audit, run_test_api, tamper_audit, TestApiOptions, SEED_BASE_TS};
