//! Screen Recording and Accessibility. The prompt functions are not used by the poll.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use aftersight_core::CoreError;
use objc2_app_kit::NSWorkspace;
use objc2_application_services::{kAXTrustedCheckOptionPrompt, AXIsProcessTrustedWithOptions};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::{ns_string, NSURL};

use crate::source::{PermissionSnapshot, PermissionSource};

/// System Settings → Privacy & Security → Accessibility.
pub const ACCESSIBILITY_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// Passed to `AXIsProcessTrustedWithOptions`. `false` means do not prompt.
const AX_PROMPT: bool = false;
const _: () = assert!(!AX_PROMPT);

/// How long an Accessibility or System Settings call may block the caller.
const OS_DEADLINE: Duration = Duration::from_secs(2);

/// `true` while an Accessibility query is still running past its deadline.
static AX_QUERY_RUNNING: Mutex<bool> = Mutex::new(false);

/// Screen Recording preflight. This does not show a prompt.
#[must_use]
pub fn preflight_screen_recording() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Shows the Screen Recording prompt.
///
/// Call this from the onboarding button only. The permission monitor and
/// daemon startup must not call it.
#[must_use]
pub fn request_screen_recording() -> bool {
    CGRequestScreenCaptureAccess()
}

/// Accessibility trust with the prompt forced off.
///
/// Safe to call from the poll and from daemon startup. A query that is still
/// running, or that does not return within [`OS_DEADLINE`], is treated as not
/// trusted.
#[must_use]
pub fn accessibility_trusted() -> bool {
    {
        let mut running = lock(&AX_QUERY_RUNNING);
        if *running {
            return false;
        }
        *running = true;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned =
        std::thread::Builder::new().name("aftersight-ax-trust".to_owned()).spawn(move || {
            let answer = query_accessibility();
            let _ = tx.send(answer);
            *lock(&AX_QUERY_RUNNING) = false;
        });
    if spawned.is_err() {
        *lock(&AX_QUERY_RUNNING) = false;
        return false;
    }
    rx.recv_timeout(OS_DEADLINE).unwrap_or(false)
}

/// Shows the Accessibility prompt, which offers to open System Settings, and
/// returns the trust state at the moment of the call.
///
/// Call this from the onboarding route only. The permission monitor and daemon
/// startup use [`accessibility_trusted`], which forces the prompt off.
#[must_use]
pub fn prompt_accessibility() -> bool {
    ask_accessibility(true)
}

fn query_accessibility() -> bool {
    ask_accessibility(AX_PROMPT)
}

fn ask_accessibility(prompt: bool) -> bool {
    let value = CFBoolean::new(prompt);
    // SAFETY: `kAXTrustedCheckOptionPrompt` is a process-lifetime framework
    // string. The dictionary retains that key and `value` for the call.
    // The poll passes `AX_PROMPT` (false), so it does not present UI; only
    // `prompt_accessibility` passes true. `options` is a live
    // dictionary whose key and value are the types the function documents.
    unsafe {
        let key: &CFString = kAXTrustedCheckOptionPrompt;
        let options = CFDictionary::<CFString, CFBoolean>::from_slices(&[key], &[value]);
        AXIsProcessTrustedWithOptions(Some(options.as_opaque()))
    }
}

/// Opens the Accessibility pane in System Settings.
///
/// The onboarding button calls this. Daemon startup does not.
///
/// # Errors
///
/// The URL could not be opened, or System Settings did not return within
/// 2 seconds. The error text does not include the URL.
pub fn open_accessibility_settings() -> Result<(), CoreError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("aftersight-settings".to_owned())
        .spawn(move || {
            let _ = tx.send(open_settings_url());
        })
        .map_err(|_| CoreError::permission("could not open accessibility settings"))?;
    match rx.recv_timeout(OS_DEADLINE) {
        Ok(true) => Ok(()),
        Ok(false) | Err(_) => Err(CoreError::permission("could not open accessibility settings")),
    }
}

fn open_settings_url() -> bool {
    let Some(url) = NSURL::URLWithString(ns_string!(ACCESSIBILITY_SETTINGS_URL)) else {
        return false;
    };
    NSWorkspace::sharedWorkspace().openURL(&url)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Production [`PermissionSource`]. `snapshot` preflights and does not request.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacPermissions;

impl PermissionSource for MacPermissions {
    fn snapshot(&self) -> PermissionSnapshot {
        PermissionSnapshot {
            screen_recording: preflight_screen_recording(),
            accessibility: accessibility_trusted(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{accessibility_trusted, preflight_screen_recording, ACCESSIBILITY_SETTINGS_URL};

    #[test]
    fn checks_do_not_ask_for_a_prompt() {
        assert!(ACCESSIBILITY_SETTINGS_URL.contains("Privacy_Accessibility"));
        let _ = preflight_screen_recording();
        let _ = accessibility_trusted();
    }

    #[test]
    #[ignore = "shows the Screen Recording prompt; onboarding button only"]
    fn request_screen_recording_is_manual() {
        let _ = super::request_screen_recording();
    }
}
