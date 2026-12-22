//! Top-level windows, front to back, for meeting signals.

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible,
};

use crate::model::TopWindow;

/// Most windows read in one pass.
const MAX: usize = 512;

fn pid_of(hwnd: HWND) -> u32 {
    let mut pid = 0_u32;
    // SAFETY: `pid` is a valid out pointer; a stale window returns 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    pid
}

fn window(hwnd: HWND) -> TopWindow {
    let mut title = [0_u16; 512];
    // SAFETY: `title` is a writable buffer of its length.
    let len = unsafe { GetWindowTextW(hwnd, &mut title) };
    let mut cloaked = 0_u32;
    // SAFETY: `cloaked` is a u32, the size DWMWA_CLOAKED writes.
    let read = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            u32::try_from(size_of::<u32>()).unwrap_or(0),
        )
    };
    // SAFETY: plain queries on a window handle (stale handles answer false).
    let shown = unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
    TopWindow {
        pid: pid_of(hwnd),
        title: String::from_utf16_lossy(
            &title[..usize::try_from(len).unwrap_or(0).min(title.len())],
        ),
        on_screen: shown && (read.is_err() || cloaked == 0),
    }
}

extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `&mut Vec<HWND>` passed to EnumWindows below,
    // alive for the whole enumeration, which runs on this thread.
    let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    list.push(hwnd);
    BOOL::from(list.len() < MAX)
}

/// Windows in z-order (front first) and the foreground window's process.
pub(crate) fn windows() -> (Vec<TopWindow>, Option<u32>) {
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: `collect` only pushes into `handles`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM((&raw mut handles) as isize)) };
    let windows = handles.into_iter().map(window).collect();
    // SAFETY: plain call.
    let foreground = unsafe { GetForegroundWindow() };
    let pid = (!foreground.is_invalid()).then(|| pid_of(foreground)).filter(|pid| *pid != 0);
    (windows, pid)
}
