//! The global shortcuts: pause (default ⌥⌘P, `Alt+Super+P`) and audio mute
//! (default ⌥⌘M, `Alt+Super+M`, Prompt 12).
//!
//! The daemon settings `ui.pause_shortcut` and `ui.mute_audio_shortcut` are
//! the source of truth, so the CLI and the app agree. The canonical spelling
//! the daemon accepts is also the spelling the shortcut plugin parses. An
//! empty setting means no shortcut. Mute goes straight to the daemon, which
//! closes its audio gate before it answers.

use std::sync::{Arc, Mutex, PoisonError};

use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutEvent, ShortcutState};

use crate::daemon::Daemon;
use crate::error::CommandError;

/// What a registered shortcut does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// Toggle the capture pause.
    Pause,
    /// Toggle the audio mute.
    MuteAudio,
}

/// The shortcuts registered now.
#[derive(Default)]
pub struct Registered(Mutex<Vec<(Shortcut, Action)>>);

impl Registered {
    /// The action bound to `shortcut`.
    #[must_use]
    pub fn action(&self, shortcut: &Shortcut) -> Option<Action> {
        let bound = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        bound.iter().find(|(key, _)| key.id() == shortcut.id()).map(|(_, action)| *action)
    }
}

/// Parses a canonical, non-empty shortcut.
///
/// # Errors
///
/// [`CommandError::invalid`] when the plugin cannot parse it.
pub fn parse(text: &str) -> Result<Shortcut, CommandError> {
    text.parse::<Shortcut>().map_err(|_| CommandError::invalid("the shortcut is not recognised"))
}

/// The shortcuts to register for the two settings (empty: none). The same
/// key for both is refused, as the daemon refuses it (AS-CONFIG-027).
///
/// # Errors
///
/// When a text does not parse, or both name the same key.
pub fn plan(pause: &str, mute: &str) -> Result<Vec<(Shortcut, Action)>, CommandError> {
    let mut out = Vec::new();
    for (text, action) in [(pause, Action::Pause), (mute, Action::MuteAudio)] {
        if !text.is_empty() {
            out.push((parse(text)?, action));
        }
    }
    if let [(first, _), (second, _)] = out.as_slice() {
        if first.id() == second.id() {
            return Err(CommandError::invalid("the mute and pause shortcuts must differ"));
        }
    }
    Ok(out)
}

/// Replaces the registered shortcuts with `pause` and `mute`.
///
/// # Errors
///
/// When a text does not parse or macOS refuses a registration (another app
/// may own it).
pub fn apply<R: Runtime>(app: &AppHandle<R>, pause: &str, mute: &str) -> Result<(), CommandError> {
    let wanted = plan(pause, mute)?;
    let shortcuts = app.global_shortcut();
    shortcuts
        .unregister_all()
        .map_err(|_| CommandError::service("the previous shortcut could not be released"))?;
    let registered = app.state::<Registered>();
    let mut bound = registered.0.lock().unwrap_or_else(PoisonError::into_inner);
    bound.clear();
    for (shortcut, action) in wanted {
        shortcuts
            .register(shortcut)
            .map_err(|_| CommandError::service("the shortcut is taken by another app"))?;
        bound.push((shortcut, action));
    }
    Ok(())
}

/// Plugin handler: a press toggles the pause or the audio mute.
pub fn on_shortcut<R: Runtime>(app: &AppHandle<R>, shortcut: &Shortcut, event: ShortcutEvent) {
    if event.state() != ShortcutState::Pressed {
        return;
    }
    let daemon = Arc::clone(app.state::<Arc<Daemon>>().inner());
    let handle = app.clone();
    match app.state::<Registered>().action(shortcut) {
        Some(Action::MuteAudio) => toggle_mute(handle, daemon),
        Some(Action::Pause) => toggle_pause(handle, daemon),
        None => {}
    }
}

fn toggle_pause<R: Runtime>(handle: AppHandle<R>, daemon: Arc<Daemon>) {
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

/// Toggles the audio mute in the daemon, then refreshes the tray. When the
/// daemon's state cannot be read the press mutes: the safer direction.
pub fn toggle_mute<R: Runtime>(handle: AppHandle<R>, daemon: Arc<Daemon>) {
    tauri::async_runtime::spawn(async move {
        let muted = daemon
            .call(|client| async move { client.audio_status().await })
            .await
            .is_ok_and(|status| status.muted);
        let next = !muted;
        let _ = daemon.call(|client| async move { client.audio_mute(next).await }).await;
        crate::tray::refresh(&handle, &daemon).await;
    });
}

/// Registers the daemon's shortcuts, or the defaults when the daemon is down.
pub async fn load<R: Runtime>(app: &AppHandle<R>, daemon: &Daemon) {
    let (pause, mute) =
        daemon.call(|client| async move { client.settings().await }).await.map_or_else(
            |_| {
                (
                    aftersight_api::DEFAULT_PAUSE_SHORTCUT.to_owned(),
                    aftersight_api::DEFAULT_MUTE_AUDIO_SHORTCUT.to_owned(),
                )
            },
            |s| (s.ui.pause_shortcut, s.ui.mute_audio_shortcut),
        );
    let _ = apply(app, &pause, &mute);
}

#[cfg(test)]
mod tests {
    use tauri_plugin_global_shortcut::{Code, Modifiers};

    use super::{parse, plan, Action};

    #[test]
    fn the_canonical_spelling_parses() {
        let shortcut = parse(aftersight_api::DEFAULT_PAUSE_SHORTCUT).expect("default");
        assert_eq!(shortcut.mods, Modifiers::ALT | Modifiers::SUPER);
        assert_eq!(shortcut.key, Code::KeyP);
        for text in ["Ctrl+Shift+F1", "Ctrl+Alt+Shift+Super+9", "Super+Z"] {
            assert!(parse(text).is_ok(), "{text}");
        }
    }

    #[test]
    fn the_mute_shortcut_defaults_to_option_command_m_and_differs_from_pause() {
        let mute = parse(aftersight_api::DEFAULT_MUTE_AUDIO_SHORTCUT).expect("default");
        assert_eq!((mute.mods, mute.key), (Modifiers::ALT | Modifiers::SUPER, Code::KeyM));
        let both = plan("Alt+Super+P", "Alt+Super+M").expect("plan");
        assert_eq!(
            both.iter().map(|(_, action)| *action).collect::<Vec<_>>(),
            [Action::Pause, Action::MuteAudio]
        );
        assert!(plan("Alt+Super+P", "Alt+Super+P").is_err());
        assert_eq!(plan("", "Alt+Super+M").expect("mute only").len(), 1);
        assert_eq!(plan("", "").expect("none").len(), 0);
    }
}
