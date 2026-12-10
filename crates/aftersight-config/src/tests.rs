use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use proptest::prelude::*;

use crate::{
    ConfigError, Env, Monitors, Overrides, Rejection, ScrubLevel, Settings,
    DEFAULT_EXCLUDED_BUNDLE_IDS, DEFAULT_OCR_PREFERRED_BUNDLE_IDS,
};

#[test]
fn defaults_validate_and_match_the_snapshot() {
    let settings = Settings::defaults();
    assert!(settings.validate().is_empty());
    insta::assert_snapshot!(settings.to_toml().unwrap());
}

#[test]
fn out_of_range_values_are_reported_together() {
    let mut settings = Settings::defaults();
    settings.capture.idle_capture_interval_secs = 4;
    settings.capture.min_interval_ms = 0;
    settings.capture.jpeg_quality = 29;
    settings.capture.max_frame_dimension = 0;
    settings.retention.keep_days = 0;
    settings.retention.max_storage_gb = 0;
    settings.api.tcp_port = 80;
    settings.ui.show_menu_bar_indicator = false;

    let violations = settings.validate();
    let fields: Vec<&str> = violations.iter().map(|violation| violation.field).collect();
    for field in [
        "capture.idle_capture_interval_secs",
        "capture.min_interval_ms",
        "capture.jpeg_quality",
        "capture.max_frame_dimension",
        "retention.keep_days",
        "retention.max_storage_gb",
        "api.tcp_port",
        "ui.show_menu_bar_indicator",
    ] {
        assert!(fields.contains(&field), "{field} missing from {fields:?}");
    }
    assert!(violations.iter().all(|violation| !violation.message.is_empty()));
}

#[test]
fn each_bound_has_its_own_violation() {
    assert_field(idle(4), "capture.idle_capture_interval_secs");
    assert_field(idle(601), "capture.idle_capture_interval_secs");
    assert_field(jpeg(96), "capture.jpeg_quality");
    assert_field(keep(3_651), "retention.keep_days");
    assert_field(port(65_536), "api.tcp_port");
}

#[test]
fn unknown_privacy_key_fails_to_load() {
    let dir = temp_dir();
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("settings.toml"), "schema_version = 1\n[privacy]\nscrub_levle = \"off\"\n")
        .unwrap();
    let error = Settings::load(&dir, &Env::empty(), &Overrides::default()).unwrap_err();
    let display = error.to_string();
    assert!(display.contains("scrub_levle"), "{display}");
    assert!(!display.contains("off"), "{display}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn env_cannot_weaken_privacy_and_can_set_jpeg_quality() {
    let weakened = Settings::load(
        &temp_dir(),
        &Env::from_pairs([("AFTERSIGHT_PRIVACY_SKIP_PRIVATE_BROWSING", "false")]),
        &Overrides::default(),
    )
    .unwrap_err();
    match weakened {
        ConfigError::Rejected { reasons } => {
            assert!(reasons.iter().any(|reason| matches!(
                reason,
                Rejection::Weakening { field: "privacy.skip_private_browsing" }
            )));
        }
        other => panic!("expected a weakening rejection, got {other}"),
    }

    let dir = temp_dir();
    let loaded = Settings::load(
        &dir,
        &Env::from_pairs([("AFTERSIGHT_CAPTURE_JPEG_QUALITY", "50")]),
        &Overrides::default(),
    )
    .unwrap();
    assert_eq!(loaded.capture.jpeg_quality, 50);
    assert!(loaded.privacy.skip_private_browsing);
}

#[test]
fn env_and_cli_can_add_exclusions_but_not_replace_them() {
    let loaded = Settings::load(
        &temp_dir(),
        &Env::from_pairs([("AFTERSIGHT_PRIVACY_EXCLUDED_BUNDLE_IDS", "com.example.bank")]),
        &Overrides {
            add_excluded_bundle_ids: vec!["com.example.credit".to_string()],
            ..Overrides::default()
        },
    )
    .unwrap();
    for id in DEFAULT_EXCLUDED_BUNDLE_IDS {
        assert!(loaded.privacy.excluded_bundle_ids.iter().any(|have| have == id));
    }
    assert!(loaded.privacy.excluded_bundle_ids.iter().any(|have| have == "com.example.bank"));
    assert!(loaded.privacy.excluded_bundle_ids.iter().any(|have| have == "com.example.credit"));
}

#[test]
fn cli_cannot_turn_off_screen_lock_pause() {
    let error = Settings::load(
        &temp_dir(),
        &Env::empty(),
        &Overrides { pause_on_screen_lock: Some(false), ..Overrides::default() },
    )
    .unwrap_err();
    assert!(error.to_string().contains("privacy.pause_on_screen_lock"));
}

#[test]
fn file_may_drop_a_default_exclusion() {
    let dir = temp_dir();
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("settings.toml"),
        "schema_version = 1\n[privacy]\nexcluded_bundle_ids = [\"com.example.only\"]\n",
    )
    .unwrap();
    let report = Settings::load_report(&dir, &Env::empty(), &Overrides::default()).unwrap();
    assert_eq!(report.settings.privacy.excluded_bundle_ids, ["com.example.only"]);
    assert!(report.file_removed_default_bundle_ids.len() >= DEFAULT_EXCLUDED_BUNDLE_IDS.len() - 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_overrides_env_overrides_file() {
    let dir = temp_dir();
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("settings.toml"), "schema_version = 1\n[capture]\njpeg_quality = 40\n")
        .unwrap();
    let loaded = Settings::load(
        &dir,
        &Env::from_pairs([("AFTERSIGHT_CAPTURE_JPEG_QUALITY", "50")]),
        &Overrides { jpeg_quality: Some(60), ..Overrides::default() },
    )
    .unwrap();
    assert_eq!(loaded.capture.jpeg_quality, 60);
    assert_eq!(loaded.capture.idle_capture_interval_secs, 30);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hidden_menu_bar_while_recording_fails_validation() {
    let mut settings = Settings::defaults();
    settings.capture.enabled = true;
    settings.ui.show_menu_bar_indicator = false;
    let violations = settings.validate();
    assert!(violations.iter().any(|violation| {
        violation.field == "ui.show_menu_bar_indicator" && violation.code == "AS-CONFIG-021"
    }));

    settings.capture.enabled = false;
    assert!(settings.validate().is_empty());
}

#[test]
fn a_missing_ocr_preferred_key_keeps_the_default_list() {
    let loaded = Settings::from_toml("schema_version = 1\n").unwrap();
    assert_eq!(
        loaded.privacy.ocr_preferred_bundle_ids,
        DEFAULT_OCR_PREFERRED_BUNDLE_IDS.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>()
    );
    let cleared =
        Settings::from_toml("schema_version = 1\n[privacy]\nocr_preferred_bundle_ids = []\n")
            .unwrap();
    assert!(cleared.privacy.ocr_preferred_bundle_ids.is_empty());
    let mut empty = Settings::defaults();
    empty.privacy.ocr_preferred_bundle_ids = vec![String::new()];
    assert!(empty.validate().iter().any(|violation| violation.code == "AS-CONFIG-022"));
}

#[test]
fn serialized_settings_have_no_auth_boolean() {
    let value: toml::Value = toml::from_str(&Settings::defaults().to_toml().unwrap()).unwrap();
    assert_no_auth_bool(&value);
}

#[cfg(unix)]
#[test]
fn save_is_private_atomic_and_refuses_a_symlink() {
    let dir = temp_dir();
    let settings = Settings::defaults();
    settings.save(&dir).unwrap();
    let file = dir.join("settings.toml");
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&file), 0o600);
    assert!(fs::read_dir(&dir).unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        let name = name.to_string_lossy();
        !name.contains(".tmp.")
    }));
    let loaded = Settings::load(&dir, &Env::empty(), &Overrides::default()).unwrap();
    assert_eq!(loaded, settings);

    let link_dir = temp_dir();
    fs::create_dir_all(&link_dir).unwrap();
    let target = link_dir.join("target.toml");
    fs::write(&target, "original").unwrap();
    std::os::unix::fs::symlink(&target, link_dir.join("settings.toml")).unwrap();
    assert!(settings.save(&link_dir).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "original");
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&link_dir);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn valid_settings_round_trip_through_toml(settings in valid_settings()) {
        let text = settings.to_toml().unwrap();
        let parsed = Settings::from_toml(&text).unwrap();
        prop_assert_eq!(parsed, settings);
    }
}

fn valid_settings() -> impl Strategy<Value = Settings> {
    let capture = (
        any::<bool>(),
        5u32..=600,
        1u32..=60_000,
        prop_oneof![
            Just(Monitors::All),
            proptest::collection::vec(id_regex("[a-z0-9]{1,8}"), 0..3).prop_map(Monitors::List)
        ],
        30u32..=95,
        1u32..=16_384,
    );
    let privacy = (
        proptest::collection::vec(id_regex("[a-z][a-z0-9.]{0,16}"), 0..4),
        proptest::collection::vec(id_regex("[A-Za-z?*]{1,12}"), 0..3),
        any::<bool>(),
        prop_oneof![Just(ScrubLevel::Strict), Just(ScrubLevel::Standard)],
        any::<bool>(),
    );
    let rest = (
        1u32..=3_650,
        1u32..=100_000,
        any::<bool>(),
        any::<bool>(),
        1_024u32..=65_535,
        any::<bool>(),
        any::<bool>(),
    );
    (capture, privacy, rest).prop_map(
        |(
            (enabled, idle, min_interval, monitors, jpeg, dimension),
            (bundles, patterns, skip_private, scrub, pause_on_lock),
            (keep_days, max_storage, uds, tcp, port, launch, menu),
        )| {
            let mut settings = Settings::defaults();
            settings.capture.enabled = enabled;
            settings.capture.idle_capture_interval_secs = idle;
            settings.capture.min_interval_ms = min_interval;
            settings.capture.monitors = monitors;
            settings.capture.jpeg_quality = jpeg;
            settings.capture.max_frame_dimension = dimension;
            settings.privacy.excluded_bundle_ids = bundles;
            settings.privacy.excluded_window_title_patterns = patterns;
            settings.privacy.skip_private_browsing = skip_private;
            settings.privacy.scrub_level = scrub;
            settings.privacy.pause_on_screen_lock = pause_on_lock;
            settings.retention.keep_days = keep_days;
            settings.retention.max_storage_gb = max_storage;
            settings.api.uds_enabled = uds;
            settings.api.tcp_enabled = tcp;
            settings.api.tcp_port = port;
            settings.ui.launch_at_login = launch;
            settings.ui.show_menu_bar_indicator = menu || enabled;
            settings
        },
    )
}

fn id_regex(pattern: &str) -> impl Strategy<Value = String> {
    // The patterns above are fixed literals checked by this test.
    proptest::string::string_regex(pattern).expect("static id pattern")
}

fn assert_no_auth_bool(value: &toml::Value) {
    let toml::Value::Table(table) = value else {
        return;
    };
    for (key, child) in table {
        if key.to_ascii_lowercase().contains("auth") {
            assert!(!matches!(child, toml::Value::Boolean(_)), "{key} is a boolean");
        }
        if let toml::Value::Table(_) = child {
            assert_no_auth_bool(child);
        }
    }
}

#[cfg(unix)]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn assert_field(settings: Settings, field: &str) {
    let violations = settings.validate();
    assert!(
        violations.iter().any(|violation| violation.field == field),
        "{field} missing from {violations:?}"
    );
}

fn idle(value: u32) -> Settings {
    let mut settings = Settings::defaults();
    settings.capture.idle_capture_interval_secs = value;
    settings
}

fn jpeg(value: u32) -> Settings {
    let mut settings = Settings::defaults();
    settings.capture.jpeg_quality = value;
    settings
}

fn keep(value: u32) -> Settings {
    let mut settings = Settings::defaults();
    settings.retention.keep_days = value;
    settings
}

fn port(value: u32) -> Settings {
    let mut settings = Settings::defaults();
    settings.api.tcp_port = value;
    settings
}

fn temp_dir() -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    std::env::temp_dir().join(format!("aftersight-config-{}-{nanos}", std::process::id()))
}

#[test]
fn pause_shortcuts_are_canonical_and_need_a_real_modifier() {
    use crate::valid_shortcut;
    for good in ["", "Alt+Super+P", "Ctrl+Alt+Shift+Super+F12", "Super+0", "Ctrl+F1", "Alt+Shift+Z"]
    {
        assert!(valid_shortcut(good), "{good}");
    }
    for bad in [
        "P",
        "Shift+P",
        "Super+Alt+P",
        "Alt+Alt+P",
        "alt+super+p",
        "Alt+Super+p",
        "Alt+Super+F13",
        "Alt+Super+F0",
        "Alt+Super+F01",
        "Alt+Super+",
        "+P",
        "Alt+Super+PP",
        "Alt+Super+Space",
        "Cmd+P",
        "Alt+Super+P+",
        "Alt++P",
    ] {
        assert!(!valid_shortcut(bad), "{bad}");
    }
    let mut settings = crate::Settings::default();
    settings.ui.pause_shortcut = "Shift+P".to_owned();
    assert!(
        settings.validate().iter().any(|v| v.code == "AS-CONFIG-025"),
        "{:?}",
        settings.validate()
    );
}
