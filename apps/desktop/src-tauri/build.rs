//! Generates the app's permission set: one `allow-<command>` per command
//! below, and nothing for commands not listed. `capabilities/main.json` grants
//! them to the main window.

const COMMANDS: &[&str] = &[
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
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("tauri build");
}
