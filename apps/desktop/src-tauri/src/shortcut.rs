//! The global pause shortcut, default ⌥⌘P (`Alt+Super+P`).
//!
//! The daemon setting `ui.pause_shortcut` is the source of truth, so the CLI
//! and the app agree. The canonical spelling the daemon accepts is also the
//! spelling the shortcut plugin parses. An empty setting means no shortcut.

use std::sync::Arc;

use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutEvent, ShortcutState};

use crate::daemon::Daemon;
use crate::error::CommandError;

/// Parses a canonical, non-empty shortcut.
///
/// # Errors
///
/// [`CommandError::invalid`] when the plugin cannot parse it.
pub fn parse(text: &str) -> Result<Shortcut, CommandError> {
    text.parse::<Shortcut>().map_err(|_| CommandError::invalid("the shortcut is not recognised"))
}

/// Replaces the registered shortcut with `text` (empty: none).
///
/// # Errors
///
/// When the text does not parse or macOS refuses the registration (another
/// app may own it).
pub fn apply<R: Runtime>(app: &AppHandle<R>, text: &str) -> Result<(), CommandError> {
    let shortcuts = app.global_shortcut();
    shortcuts
        .unregister_all()
        .map_err(|_| CommandError::service("the previous shortcut could not be released"))?;
    if text.is_empty() {
        return Ok(());
    }
    shortcuts
        .register(parse(text)?)
        .map_err(|_| CommandError::service("the shortcut is taken by another app"))
}

/// Plugin handler: a press toggles the pause.
pub fn on_shortcut<R: Runtime>(app: &AppHandle<R>, _shortcut: &Shortcut, event: ShortcutEvent) {
    if event.state() != ShortcutState::Pressed {
        return;
    }
    let daemon = Arc::clone(app.state::<Arc<Daemon>>().inner());
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let paused = daemon
            .call(|client| async move { client.health().await })
            .await
            .is_ok_and(|health| health.pause.paused);
        if paused {
            let _ = daemon.call(|client| async move { client.resume().await }).await;
        } else {
            let _ = daemon.call(|client| async move { client.pause(None).await }).await;
        }
        crate::tray::refresh(&handle, &daemon).await;
    });
}

/// Registers the daemon's shortcut, or the default when the daemon is down.
pub async fn load<R: Runtime>(app: &AppHandle<R>, daemon: &Daemon) {
    let text = daemon.call(|client| async move { client.settings().await }).await.map_or_else(
        |_| aftersight_api::DEFAULT_PAUSE_SHORTCUT.to_owned(),
        |s| s.ui.pause_shortcut,
    );
    let _ = apply(app, &text);
}

#[cfg(test)]
mod tests {
    use tauri_plugin_global_shortcut::{Code, Modifiers};

    use super::parse;

    #[test]
    fn the_canonical_spelling_parses() {
        let shortcut = parse(aftersight_api::DEFAULT_PAUSE_SHORTCUT).expect("default");
        assert_eq!(shortcut.mods, Modifiers::ALT | Modifiers::SUPER);
        assert_eq!(shortcut.key, Code::KeyP);
        for text in ["Ctrl+Shift+F1", "Ctrl+Alt+Shift+Super+9", "Super+Z"] {
            assert!(parse(text).is_ok(), "{text}");
        }
    }
}
