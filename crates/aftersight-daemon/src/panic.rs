//! A panic is logged redacted and then the process exits. Launchd starts it again.

use std::panic::{self, PanicHookInfo};
use std::path::PathBuf;
use std::process;
use std::sync::OnceLock;

use aftersight_core::{Redactor, StubRedactor};

/// Installs the process panic hook.
///
/// The payload is passed through [`StubRedactor`] before it is logged. The
/// hook then exits. It does not resume capture and it does not delete a database.
/// A thread panic exits the process so the crash marker is left for the next start.
pub fn install_panic_hook() {
    let _ = panic::take_hook();
    panic::set_hook(Box::new(on_panic));
}

static CRASH_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Where the hook records the crash site class: the runtime directory, once
/// it is known. Before that a panic is recorded without a class.
pub fn record_crash_sites_in(runtime_dir: PathBuf) {
    let _ = CRASH_DIR.set(runtime_dir);
}

fn on_panic(info: &PanicHookInfo<'_>) {
    if let Some(dir) = CRASH_DIR.get() {
        let thread = std::thread::current();
        let site = crate::crash::CrashSite::classify(
            thread.name(),
            info.location().map(std::panic::Location::file),
        );
        crate::crash::note_crash_site(dir, site);
    }
    let scrubbed = redact_panic_message(&payload_text(info));
    eprintln!("aftersightd panicked: {scrubbed}");
    tracing::error!(panic = %scrubbed, "process panicked");
    process::exit(101);
}

/// Redacts a panic payload. The raw string is not returned when it matches a secret shape.
#[must_use]
pub fn redact_panic_message(payload: &str) -> String {
    StubRedactor.scrub_log_field(payload)
}

fn payload_text(info: &PanicHookInfo<'_>) -> String {
    if let Some(message) = info.payload().downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = info.payload().downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::redact_panic_message;

    #[test]
    fn a_panic_payload_is_redacted_before_it_is_logged() {
        let raw = concat!("AKIA", "W3K7M2N4P5R6S7TV");
        let scrubbed = redact_panic_message(&format!("panic at {raw}"));
        assert!(!scrubbed.contains(raw));
        assert!(!scrubbed.contains("AKIA"));
    }
}
