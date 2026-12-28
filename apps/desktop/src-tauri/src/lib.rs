//! The Aftersight menu-bar app: first-run onboarding, search, frame viewing,
//! and control of the aftersightd `LaunchAgent`.
//!
//! # Invariants
//!
//! - The webview reaches the daemon only through the commands in
//!   [`commands`], each listed in the app manifest and granted by
//!   `capabilities/main.json`. No shell, fs, http, or process plugin is enabled.
//! - The `desktop.admin` bearer is held in Rust memory only ([`daemon`]); no
//!   command returns it. The app never opens the secrets store or keychain.
//! - Every command validates its input ([`validate`]) before calling the daemon.
//! - Frame images are served by `aftersight-frame://localhost/<id>`
//!   ([`frames`]) with `Cache-Control: no-store`.
//! - Devtools are compiled out of release builds; the production webview has no
//!   context menu.
//! - Unsafe code is confined to the `SMAppService` calls in [`service`].

#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::needless_pass_by_value)]

pub mod apps;
pub mod audio;
pub mod commands;
pub mod daemon;
pub mod error;
pub mod frames;
pub mod links;
pub mod service;
pub mod shortcut;
pub mod tray;
pub mod update;
pub mod validate;
pub mod window;

use std::sync::Arc;

use tauri::{Runtime, WindowEvent};

use crate::daemon::Daemon;

/// The commands the app manifest declares, in `build.rs` order. A test keeps
/// this, the manifest, the handler list, and the capability in step.
pub const COMMANDS: &[&str] = &[
    "get_status",
    "search",
    "timeline",
    "get_frame",
    "get_frame_boxes",
    "list_apps",
    "pause",
    "resume",
    "forget_last",
    "get_settings",
    "set_excluded_apps",
    "set_pause_shortcut",
    "get_permissions",
    "request_permission",
    "run_test_capture",
    "enable_capture",
    "daemon_status",
    "start_daemon",
    "stop_daemon",
    "open_login_items",
    "open_link",
    "get_health",
    "timeline_day",
    "forget_range",
    "get_storage",
    "list_tokens",
    "revoke_token",
    "get_privacy",
    "update_privacy",
    "app_catalog",
    "delete_all_data",
    "export_history",
    "check_for_update",
    "install_update",
    "set_mute_shortcut",
    "set_audio_exclusions",
    "audio_status",
    "audio_jurisdictions",
    "audio_consent",
    "audio_permissions",
    "audio_request_permission",
    "audio_install_models",
    "audio_enable",
    "audio_disable",
    "audio_set_mode",
    "audio_set_jurisdiction",
    "audio_set_meeting_notice",
    "audio_mute",
    "meeting_decision",
    "meeting_cloud_stt",
    "list_meetings",
    "get_meeting",
    "forget_meeting",
    "rename_speaker",
    "merge_speakers",
    "audio_preview",
    "list_consent_acks",
    "update_audio_settings",
    "list_chat_sessions",
    "open_chat_session",
    "delete_chat_session",
    "delete_chat_history",
    "ask_chat",
    "cancel_ask",
    "list_models",
    "install_model",
    "remove_model",
    "list_llm_models",
    "select_llm_model",
    "check_llm",
    "get_search_settings",
    "update_search_settings",
    "rebuild_index",
];

/// The app without its OS integrations: the frame protocol, the daemon
/// connection, the commands, and the close-to-hide rule. [`run`] adds the
/// tray and the global shortcut; tests build this on Tauri's mock runtime so
/// IPC calls pass through the real capability and argument handling.
pub fn builder<R: Runtime>(base: tauri::Builder<R>, daemon: Arc<Daemon>) -> tauri::Builder<R> {
    base.register_asynchronous_uri_scheme_protocol(frames::SCHEME, frames::handle)
        .register_asynchronous_uri_scheme_protocol(audio::SCHEME, audio::handle)
        .manage(daemon)
        .manage(update::PendingUpdate::default())
        .manage(shortcut::Registered::default())
        .manage(commands::AskStop::default())
        .invoke_handler(tauri::generate_handler![
            commands::get_status,
            commands::search,
            commands::timeline,
            commands::get_frame,
            commands::get_frame_boxes,
            commands::list_apps,
            commands::pause,
            commands::resume,
            commands::forget_last,
            commands::get_settings,
            commands::set_excluded_apps,
            commands::set_pause_shortcut,
            commands::get_permissions,
            commands::request_permission,
            commands::run_test_capture,
            commands::enable_capture,
            commands::daemon_status,
            commands::start_daemon,
            commands::stop_daemon,
            commands::open_login_items,
            commands::open_link,
            commands::get_health,
            commands::timeline_day,
            commands::forget_range,
            commands::get_storage,
            commands::list_tokens,
            commands::revoke_token,
            commands::get_privacy,
            commands::update_privacy,
            commands::app_catalog,
            commands::delete_all_data,
            commands::export_history,
            update::check_for_update,
            update::install_update,
            commands::set_mute_shortcut,
            commands::set_audio_exclusions,
            commands::audio_status,
            commands::audio_jurisdictions,
            commands::audio_consent,
            commands::audio_permissions,
            commands::audio_request_permission,
            commands::audio_install_models,
            commands::audio_enable,
            commands::audio_disable,
            commands::audio_set_mode,
            commands::audio_set_jurisdiction,
            commands::audio_set_meeting_notice,
            commands::audio_mute,
            commands::meeting_decision,
            commands::meeting_cloud_stt,
            commands::list_meetings,
            commands::get_meeting,
            commands::forget_meeting,
            commands::rename_speaker,
            commands::merge_speakers,
            commands::audio_preview,
            commands::list_consent_acks,
            commands::update_audio_settings,
            commands::list_chat_sessions,
            commands::open_chat_session,
            commands::delete_chat_session,
            commands::delete_chat_history,
            commands::ask_chat,
            commands::cancel_ask,
            commands::list_models,
            commands::install_model,
            commands::remove_model,
            commands::list_llm_models,
            commands::select_llm_model,
            commands::check_llm,
            commands::get_search_settings,
            commands::update_search_settings,
            commands::rebuild_index,
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == window::MAIN {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
}

/// Starts the app.
///
/// # Panics
///
/// When the socket path cannot be found (no home directory) or Tauri cannot
/// start; there is no app to report to in either case.
pub fn run() {
    let socket = aftersight_api::default_socket_path().expect("the daemon socket path");
    let daemon = Arc::new(Daemon::new(socket));
    builder(tauri::Builder::default(), Arc::clone(&daemon))
        // Rust-side only: no `updater:*` permission reaches the webview.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(shortcut::on_shortcut)
                .build(),
        )
        .setup(move |app| {
            let handle = app.handle().clone();
            // Windows: WDA_EXCLUDEFROMCAPTURE (tao's content protection), so
            // no capture, ours or another app's, copies this window
            // (docs/adr/0044-windows-capture-api.md). macOS excludes our
            // bundle in the ScreenCaptureKit filter instead.
            #[cfg(windows)]
            if let Some(main) = window::main_window(&handle) {
                let _ = main.set_content_protected(true);
            }
            tray::install(&handle, Arc::clone(&daemon))?;
            tauri::async_runtime::spawn(async move {
                shortcut::load(&handle, &daemon).await;
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("the Aftersight app failed to start");
}

#[cfg(test)]
mod tests {
    //! Static checks on the security configuration.

    use serde_json::Value;

    use super::COMMANDS;

    fn json(text: &str) -> Value {
        serde_json::from_str(text).expect("json")
    }

    #[test]
    fn the_capability_grants_our_commands_and_event_listening_only() {
        let capability = json(include_str!("../capabilities/main.json"));
        let granted: Vec<&str> = capability["permissions"]
            .as_array()
            .expect("permissions")
            .iter()
            .map(|permission| permission.as_str().expect("string permission"))
            .collect();
        let mut expected = vec!["core:event:allow-listen", "core:event:allow-unlisten"];
        let commands: Vec<String> =
            COMMANDS.iter().map(|command| format!("allow-{}", command.replace('_', "-"))).collect();
        expected.extend(commands.iter().map(String::as_str));
        assert_eq!(granted, expected);
        assert_eq!(capability["windows"], serde_json::json!(["main"]));
        assert!(capability.get("remote").is_none(), "no remote origin may call commands");
        for denied in ["shell:", "fs:", "http:", "process:", "global-shortcut:", "core:default"] {
            assert!(!granted.iter().any(|p| p.starts_with(denied)), "{denied} is granted");
        }
    }

    #[test]
    fn no_capability_file_grants_a_dangerous_plugin_or_a_remote_origin() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
        let mut files = 0;
        for entry in std::fs::read_dir(&dir).expect("capabilities") {
            let path = entry.expect("entry").path();
            files += 1;
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some("main.json"),
                "unexpected capability {}",
                path.display()
            );
            let text = std::fs::read_to_string(&path).expect("read");
            for denied in [
                "shell:",
                "fs:",
                "http:",
                "process:",
                "dialog:",
                "opener:",
                // The updater runs from Rust only, behind `install_update`.
                "updater:",
                "core:webview:allow-internal-toggle-devtools",
            ] {
                assert!(!text.contains(denied), "{} grants {denied}", path.display());
            }
            assert!(!text.contains("\"remote\""), "{} allows a remote origin", path.display());
        }
        assert_eq!(files, 1);
        let release = json(include_str!("../tauri.release.conf.json"));
        assert!(
            release.get("app").is_none(),
            "the release config must not change app or security settings"
        );
        let config = json(include_str!("../tauri.conf.json"));
        let plugins = config["plugins"].as_object().expect("plugins");
        assert_eq!(
            plugins.keys().collect::<Vec<_>>(),
            ["updater"],
            "only the updater is configured"
        );
    }

    #[test]
    fn the_updater_is_https_signed_version_bound_and_never_downgrades() {
        let config = json(include_str!("../tauri.conf.json"));
        let updater = config["plugins"]["updater"].as_object().expect("updater");
        let mut keys: Vec<&str> = updater.keys().map(String::as_str).collect();
        keys.sort_unstable();
        // No `dangerous*` flag, no `allowDowngrades`, nothing else.
        assert_eq!(keys, ["endpoints", "pubkey", "requireSignedVersion"]);
        assert_eq!(updater["requireSignedVersion"], true);
        assert_eq!(updater["endpoints"], serde_json::json!([crate::update::ENDPOINT]));
        assert!(crate::update::ENDPOINT.starts_with("https://github.com/"));
        let pubkey = updater["pubkey"].as_str().expect("pubkey");
        assert!(
            pubkey == crate::update::PUBKEY_PLACEHOLDER || pubkey.len() > 100,
            "the pubkey is the placeholder or a minisign public key in base64"
        );
        // The bundle does not make the plugin's own artifacts: the release
        // script signs the notarized app (scripts/release/updater-artifacts.sh).
        assert!(config["bundle"].get("createUpdaterArtifacts").is_none_or(|v| v == false));
    }

    #[test]
    fn the_manifest_and_the_handler_list_match_the_commands() {
        let build = include_str!("../build.rs");
        let lib = include_str!("lib.rs");
        for command in COMMANDS {
            assert!(build.contains(&format!("\"{command}\",")), "{command} not in build.rs");
            assert!(
                lib.contains(&format!("commands::{command},"))
                    || lib.contains(&format!("update::{command},")),
                "{command} not handled"
            );
        }
        assert_eq!(build.matches("\",\n").count(), COMMANDS.len(), "build.rs lists extra commands");
        let start = lib.find("generate_handler![").expect("handler list");
        let handlers = &lib[start..start + lib[start..].find("])").expect("end of list")];
        let listed: Vec<&str> = handlers
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                line.strip_prefix("commands::").or_else(|| line.strip_prefix("update::"))
            })
            .map(|name| name.trim_end_matches(','))
            .collect();
        assert_eq!(listed, COMMANDS, "handler list order or contents differ");
    }

    #[test]
    fn the_csp_loads_nothing_remote() {
        let config = json(include_str!("../tauri.conf.json"));
        let security = &config["app"]["security"];
        let csp = &security["csp"];
        assert_eq!(csp["default-src"], "'self'");
        assert_eq!(csp["script-src"], "'self'");
        assert_eq!(csp["style-src"], "'self'", "no unsafe-inline in production");
        assert_eq!(csp["connect-src"], "ipc: http://ipc.localhost");
        assert_eq!(csp["img-src"], "'self' asset: blob: aftersight-frame:");
        assert_eq!(csp["media-src"], "'self' aftersight-audio:");
        assert_eq!(csp["frame-ancestors"], "'none'");
        assert_eq!(csp["object-src"], "'none'");
        for (directive, value) in csp.as_object().expect("csp") {
            let value = value.as_str().expect("string");
            assert!(!value.contains("https:") && !value.contains('*'), "{directive}: {value}");
            assert!(!value.contains("unsafe-eval"), "{directive}");
        }
        assert_eq!(security["freezePrototype"], true);
        assert_eq!(security["assetProtocol"]["enable"], false);
        assert_eq!(security["capabilities"], serde_json::json!(["main"]));
        assert_eq!(config["app"]["withGlobalTauri"], false);
        assert_eq!(config["app"]["windows"][0]["devtools"], false);
        assert_eq!(config["identifier"], "com.aftersight.app");
        let plist =
            &config["bundle"]["macOS"]["files"]["Library/LaunchAgents/com.aftersight.daemon.plist"];
        assert_eq!(plist, "./launchd/com.aftersight.daemon.plist");
    }

    #[test]
    fn devtools_are_not_compiled_into_release_builds() {
        let manifest = include_str!("../Cargo.toml");
        let tauri = manifest.lines().find(|line| line.starts_with("tauri = ")).expect("tauri");
        assert!(!tauri.contains("devtools"), "{tauri}");
    }
}
