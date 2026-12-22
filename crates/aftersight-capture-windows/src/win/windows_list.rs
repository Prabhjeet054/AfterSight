//! Monitors and top-level windows: `EnumDisplayMonitors`, `EnumWindows`
//! (z-order, top first), the DWM cloaked attribute and extended frame
//! bounds. Titles are read only for the foreground window.

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, MONITORINFOF_PRIMARY,
};

use super::util::{hwnd_id, image_path};
use crate::exclusion::app_id;
use crate::model::{OsDisplay, Rect, WindowInfo};

#[allow(clippy::cast_possible_truncation)]
const SIZE_U32: u32 = std::mem::size_of::<u32>() as u32;
#[allow(clippy::cast_possible_truncation)]
const SIZE_RECT: u32 = std::mem::size_of::<RECT>() as u32;

fn rect(r: RECT) -> Rect {
    Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

/// A monitor and its handle (the handle is only valid inside this process
/// until the display configuration changes; grabs re-list).
pub(crate) struct Monitor {
    pub(crate) handle: HMONITOR,
    pub(crate) display: OsDisplay,
}

/// Stable id for a device name: FNV-1a, positive.
fn display_id(device: &str) -> i64 {
    let hash = device.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    i64::try_from(hash >> 1).unwrap_or(i64::MAX)
}

/// `\\.\DISPLAY3` gives `display-3`.
fn display_name(device: &str) -> String {
    let digits: String = device.chars().rev().take_while(char::is_ascii_digit).collect();
    format!("display-{}", digits.chars().rev().collect::<String>())
}

pub(crate) fn monitors() -> Vec<Monitor> {
    let mut found: Vec<Monitor> = Vec::new();
    // SAFETY: the callback runs synchronously and LPARAM points at `found`,
    // which outlives the call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM(std::ptr::from_mut(&mut found) as isize),
        )
    };
    found
}

unsafe extern "system" fn collect_monitor(
    handle: HMONITOR,
    _: HDC,
    _: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: u32::try_from(std::mem::size_of::<MONITORINFOEXW>()).unwrap_or(0),
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: `info` is a MONITORINFOEXW with cbSize set to its size, which
    // tells Windows it may write the device name too.
    if unsafe { GetMonitorInfoW(handle, (&raw mut info).cast()) }.as_bool() {
        let end = info.szDevice.iter().position(|unit| *unit == 0).unwrap_or(info.szDevice.len());
        let device = String::from_utf16_lossy(&info.szDevice[..end]);
        // SAFETY: `lparam` is the `&mut Vec<Monitor>` monitors() passed,
        // alive for the synchronous enumeration.
        let found = unsafe { &mut *(lparam.0 as *mut Vec<Monitor>) };
        found.push(Monitor {
            handle,
            display: OsDisplay {
                id: display_id(&device),
                name: display_name(&device),
                rect: rect(info.monitorInfo.rcMonitor),
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            },
        });
    }
    BOOL(1)
}

fn read_text(hwnd: HWND, class: bool) -> String {
    let mut buffer = [0_u16; 512];
    // SAFETY: `buffer` is a writable slice; Windows writes at most its
    // length, NUL included, and returns the count without the NUL.
    let len = unsafe {
        if class {
            GetClassNameW(hwnd, &mut buffer)
        } else {
            GetWindowTextW(hwnd, &mut buffer)
        }
    };
    String::from_utf16_lossy(&buffer[..usize::try_from(len).unwrap_or(0).min(buffer.len())])
}

/// Everything about one window but its title.
pub(crate) fn describe(hwnd: HWND) -> WindowInfo {
    let mut pid = 0_u32;
    // SAFETY: valid out pointer; a stale handle gives pid 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    let mut cloaked = 0_u32;
    // SAFETY: DWMWA_CLOAKED writes one DWORD into `cloaked`, whose size is
    // passed.
    let cloak_read =
        unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), SIZE_U32) };
    let mut bounds = RECT::default();
    // SAFETY: DWMWA_EXTENDED_FRAME_BOUNDS writes one RECT into `bounds`.
    let framed = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut bounds).cast(),
            SIZE_RECT,
        )
    };
    if framed.is_err() {
        // SAFETY: valid out pointer.
        let _ = unsafe { GetWindowRect(hwnd, &raw mut bounds) };
    }
    WindowInfo {
        hwnd: hwnd_id(hwnd),
        pid,
        app_id: image_path(pid).map_or_else(String::new, |path| app_id(&path)),
        class: read_text(hwnd, true),
        title: String::new(),
        rect: rect(bounds),
        // SAFETY: plain query.
        visible: unsafe { IsWindowVisible(hwnd) }.as_bool(),
        // SAFETY: plain query.
        minimized: unsafe { IsIconic(hwnd) }.as_bool(),
        // A window whose cloak state cannot be read counts as drawn: for
        // exclusion that is the safe side.
        cloaked: cloak_read.is_ok() && cloaked != 0,
    }
}

/// The foreground window, with its title.
pub(crate) fn foreground() -> Option<WindowInfo> {
    // SAFETY: plain query.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return None;
    }
    let mut window = describe(hwnd);
    window.title = read_text(hwnd, false);
    Some(window)
}

/// Visible top-level windows, top of the z-order first. Hidden windows are
/// skipped before any further query.
pub(crate) fn windows() -> Vec<WindowInfo> {
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: the callback runs synchronously and LPARAM points at
    // `handles`, which outlives the call.
    let _ = unsafe {
        EnumWindows(Some(collect_window), LPARAM(std::ptr::from_mut(&mut handles) as isize))
    };
    handles.into_iter().map(describe).collect()
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: plain query on a handle EnumWindows gave.
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        // SAFETY: `lparam` is the `&mut Vec<HWND>` windows() passed.
        let handles = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        handles.push(hwnd);
    }
    BOOL(1)
}

#[cfg(test)]
mod tests {
    use super::{display_id, display_name, monitors, windows};

    #[test]
    fn names_and_ids_come_from_the_device_name() {
        assert_eq!(display_name(r"\\.\DISPLAY12"), "display-12");
        assert_eq!(display_id(r"\\.\DISPLAY1"), display_id(r"\\.\DISPLAY1"));
        assert_ne!(display_id(r"\\.\DISPLAY1"), display_id(r"\\.\DISPLAY2"));
        assert!(display_id(r"\\.\DISPLAY1") >= 0);
    }

    #[test]
    fn listing_runs_and_reads_no_titles() {
        let _ = monitors();
        assert!(windows().iter().all(|window| window.title.is_empty()));
    }
}
