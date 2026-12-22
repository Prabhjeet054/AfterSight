//! Which windows keep a capture from happening.
//!
//! - **Window mode** grabs only the foreground window, by handle, so no
//!   other window's pixels can be in the frame. The grab is refused when the
//!   foreground window itself belongs to an excluded app (it may have come
//!   to the front after the accessibility read).
//! - **Monitor mode** grabs the whole monitor, so it is refused when **any**
//!   on-screen window of an excluded app intersects that monitor, whatever
//!   its z-order: a window behind others is still refused, because it can
//!   come to the front during the grab. The frame is never captured and then
//!   masked (ADR 0044, S2).

use crate::model::{Rect, WindowInfo};

/// The app id for an image path: its lowercase file name.
#[must_use]
pub fn app_id(image_path: &str) -> String {
    image_path.rsplit(['\\', '/']).next().unwrap_or_default().to_lowercase()
}

/// True when `app` (an app id) is in `excluded` (compared case-insensitively).
#[must_use]
pub fn is_excluded(app: &str, excluded: &[String]) -> bool {
    !app.is_empty() && excluded.iter().any(|id| id.eq_ignore_ascii_case(app))
}

/// True when an excluded app has an on-screen window on `monitor`.
#[must_use]
pub fn excluded_on_monitor(windows: &[WindowInfo], monitor: &Rect, excluded: &[String]) -> bool {
    windows.iter().any(|window| {
        window.on_screen()
            && window.rect.intersects(monitor)
            && is_excluded(&window.app_id, excluded)
    })
}

#[cfg(test)]
mod tests {
    use super::{app_id, excluded_on_monitor, is_excluded};
    use crate::model::{Rect, WindowInfo};

    fn window(app: &str, left: i32, visible: bool, cloaked: bool, minimized: bool) -> WindowInfo {
        WindowInfo {
            hwnd: 1,
            pid: 1,
            app_id: app.to_owned(),
            rect: Rect { left, top: 0, right: left + 500, bottom: 400 },
            visible,
            cloaked,
            minimized,
            ..WindowInfo::default()
        }
    }

    #[test]
    fn app_ids_are_lowercase_file_names() {
        assert_eq!(app_id(r"C:\Program Files\1Password\app\8\1Password.exe"), "1password.exe");
        assert_eq!(app_id("notepad.exe"), "notepad.exe");
        assert!(is_excluded("keepassxc.exe", &["KeePassXC.exe".to_owned()]));
        assert!(!is_excluded("", &[String::new()]), "an unreadable image matches nothing");
    }

    #[test]
    fn any_on_screen_excluded_window_on_the_monitor_refuses_it() {
        let excluded = vec!["1password.exe".to_owned()];
        let primary = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
        let right = Rect { left: 1920, top: 0, right: 3840, bottom: 1080 };
        // Behind another window, on the primary monitor: refused.
        let behind = [
            window("notepad.exe", 0, true, false, false),
            window("1password.exe", 100, true, false, false),
        ];
        assert!(excluded_on_monitor(&behind, &primary, &excluded));
        // Straddling the edge: both monitors are refused.
        let straddle = [window("1password.exe", 1700, true, false, false)];
        assert!(excluded_on_monitor(&straddle, &primary, &excluded));
        assert!(excluded_on_monitor(&straddle, &right, &excluded));
        // Only on the right monitor: the primary is fine.
        let elsewhere = [window("1password.exe", 2000, true, false, false)];
        assert!(!excluded_on_monitor(&elsewhere, &primary, &excluded));
        // Hidden, cloaked (another virtual desktop) or minimized: not drawn.
        for (visible, cloaked, minimized) in
            [(false, false, false), (true, true, false), (true, false, true)]
        {
            let gone = [window("1password.exe", 0, visible, cloaked, minimized)];
            assert!(!excluded_on_monitor(&gone, &primary, &excluded));
        }
    }
}
