//! Lock and fast-user-switch probes (the lock query moved from
//! `aftersight-capture-macos` in P2-04).

use std::ffi::c_char;

use objc2_core_foundation::CFString;
use objc2_core_graphics::CGSessionCopyCurrentDictionary;

use super::cf::dict_bool;
use crate::session::SessionProbe;

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, out_token: *mut i32) -> u32;
    fn notify_get_state(token: i32, state: *mut u64) -> u32;
    fn notify_cancel(token: i32) -> u32;
}

/// The macOS session flags: the `com.apple.screenIsLocked` notify state and
/// `CGSessionCopyCurrentDictionary`'s on-console flag. macOS has no remote
/// session in the RDP sense (Screen Sharing shows the console session), so
/// `remote` is always false.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacSessionProbe;

impl SessionProbe for MacSessionProbe {
    fn locked(&self) -> bool {
        screen_is_locked()
    }

    fn remote(&self) -> bool {
        false
    }

    fn switched_away(&self) -> bool {
        !on_console()
    }
}

/// True while the screen is locked. A failed read reports locked, so a broken
/// probe does not capture.
pub(crate) fn screen_is_locked() -> bool {
    let mut token = 0;
    let mut state = 0_u64;
    let name = c"com.apple.screenIsLocked";
    // SAFETY: `name` is a NUL-terminated literal. `token` and `state` are
    // writable outputs. A non-zero status is reported as locked so a failed
    // read does not capture.
    let registered = unsafe { notify_register_check(name.as_ptr(), &raw mut token) };
    if registered != 0 {
        return true;
    }
    // SAFETY: `token` was returned by the successful register above; `state` is a writable u64.
    let read = unsafe { notify_get_state(token, &raw mut state) };
    // SAFETY: `token` is the value just returned by a successful register.
    unsafe {
        notify_cancel(token);
    }
    read != 0 || state != 0
}

/// True when this login session owns the console. No window-server session
/// (for example over SSH) reads as not on the console.
fn on_console() -> bool {
    let Some(dict) = CGSessionCopyCurrentDictionary() else {
        return false;
    };
    let key = CFString::from_static_str("kCGSSessionOnConsoleKey");
    dict_bool(&dict, &key).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probes_return_without_a_prompt() {
        let _ = screen_is_locked();
        let probe = MacSessionProbe;
        assert!(!probe.remote());
        // A GUI test run is on the console and unlocked; over SSH there is no
        // window-server session and both report the fail-closed value.
        if CGSessionCopyCurrentDictionary().is_none() {
            assert!(probe.switched_away());
        }
    }
}
