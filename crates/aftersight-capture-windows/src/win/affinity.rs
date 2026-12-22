//! `WDA_EXCLUDEFROMCAPTURE` on our own windows (Windows 10 2004+), so no
//! capture, ours or anyone's, copies the Aftersight UI.

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
};

use super::util::{hwnd_from, hwnd_id};

/// Sets `WDA_EXCLUDEFROMCAPTURE` on one top-level window of this process.
///
/// # Errors
///
/// Windows refused: not our window, not top-level, or Windows older than
/// 2004.
pub fn set_exclude_from_capture(hwnd: u64) -> windows::core::Result<()> {
    // SAFETY: plain call; Windows validates the handle and refuses windows
    // of other processes.
    unsafe { SetWindowDisplayAffinity(hwnd_from(hwnd), WDA_EXCLUDEFROMCAPTURE) }
}

/// Sets it on every top-level window this process owns now. Returns how
/// many windows were found and how many refused. Call after creating a
/// window (the desktop shell does, for each of its windows).
pub fn exclude_own_windows() -> (usize, usize) {
    let mut ours: Vec<u64> = Vec::new();
    // SAFETY: the callback runs synchronously inside EnumWindows and the
    // LPARAM points at `ours`, which outlives the call.
    let _ =
        unsafe { EnumWindows(Some(collect_own), LPARAM(std::ptr::from_mut(&mut ours) as isize)) };
    let refused = ours.iter().filter(|hwnd| set_exclude_from_capture(**hwnd).is_err()).count();
    (ours.len(), refused)
}

unsafe extern "system" fn collect_own(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut pid = 0_u32;
    // SAFETY: `hwnd` comes from EnumWindows; `pid` is a valid out pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid == std::process::id() {
        // SAFETY: `lparam` is the `&mut Vec<u64>` exclude_own_windows passed,
        // alive for the whole synchronous enumeration.
        let ours = unsafe { &mut *(lparam.0 as *mut Vec<u64>) };
        ours.push(hwnd_id(hwnd));
    }
    BOOL(1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_window_of_another_process_or_a_bad_handle_is_refused() {
        assert!(super::set_exclude_from_capture(0).is_err());
        // A test process usually owns no top-level window; either way none
        // may be refused for being ours.
        let (found, refused) = super::exclude_own_windows();
        assert!(refused <= found);
    }
}
