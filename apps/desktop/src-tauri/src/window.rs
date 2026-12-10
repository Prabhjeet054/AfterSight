//! The main window: hidden, not destroyed, when closed, so the tray app and
//! its daemon connection stay up.

use tauri::{AppHandle, Manager, Runtime, WebviewWindow};

/// Label of the only window.
pub const MAIN: &str = "main";

/// The main window, if it exists.
#[must_use]
pub fn main_window<R: Runtime>(app: &AppHandle<R>) -> Option<WebviewWindow<R>> {
    app.get_webview_window(MAIN)
}

/// Shows and focuses the main window.
pub fn show_main<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = main_window(app) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Hides the main window.
pub fn hide_main<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = main_window(app) {
        let _ = window.hide();
    }
}
