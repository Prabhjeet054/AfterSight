use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use proptest::prelude::*;

use crate::{
    AudioDevices, AudioMode, ConfigError, Env, Monitors, Overrides, Rejection, ScrubLevel,
    Settings, DEFAULT_EXCLUDED_BUNDLE_IDS, DEFAULT_OCR_PREFERRED_BUNDLE_IDS,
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
    (capture, privacy, rest)
        .prop_map(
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
                settings.audio.keep_audio_days = settings.audio.keep_audio_days.min(keep_days);
                settings
            },
        )
        .prop_flat_map(|settings| (Just(settings), phase1_values()))
        .prop_map(
            |(mut settings, (audio_on, mode, devices, alpha, model, tokens, battery, cores))| {
                if audio_on {
                    settings.consent.jurisdiction = "US-CA".to_owned();
                    settings.consent.notice_text_version = 1;
                }
                settings.audio.enabled = audio_on;
                settings.audio.mode = mode;
                settings.audio.devices = devices;
                settings.audio.keep_transcripts_days = Some(settings.retention.keep_days);
                settings.search.hybrid_alpha = alpha;
                settings.llm.enabled = model.is_some();
                settings.llm.model = model;
                settings.llm.max_context_tokens = tokens;
                settings.governor.pause_ml_on_battery_below = battery;
                settings.governor.max_ml_cores = cores;
                settings
            },
        )
}

#[allow(clippy::type_complexity)]
fn phase1_values(
) -> impl Strategy<Value = (bool, AudioMode, AudioDevices, f64, Option<String>, u32, u32, u32)> {
    (
        any::<bool>(),
        prop_oneof![
            Just(AudioMode::MicOnly),
            Just(AudioMode::MeetingsOnly),
            Just(AudioMode::Always)
        ],
        prop_oneof![
            Just(AudioDevices::Default),
            proptest::collection::vec(id_regex("[0-9a-f]{64}"), 1..3).prop_map(AudioDevices::List)
        ],
        // Multiples of 1/8 are exact in binary and in TOML's decimal form.
        (0u32..=8).prop_map(|n| f64::from(n) / 8.0),
        proptest::option::of(id_regex("[a-z][a-z0-9.:-]{0,20}")),
        512u32..=131_072,
        0u32..=100,
        1u32..=64,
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
    // Tests run in parallel and the clock can repeat: the counter keeps two
    // calls from sharing (and deleting) one directory.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let call = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    std::env::temp_dir().join(format!("aftersight-config-{}-{nanos}-{call}", std::process::id()))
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

// ---------------------------------------------------------------------------
// Phase 1: schema version 2.
// ---------------------------------------------------------------------------

/// The settings file Phase 0 (v0.1.0) wrote with its defaults.
const V1_DEFAULT_FILE: &str =
    include_str!("../../aftersight-db/tests/fixtures/phase0-v0.1.0/settings.toml");

fn codes(settings: &Settings) -> Vec<&'static str> {
    settings.validate().into_iter().map(|violation| violation.code).collect()
}

fn audio_ready() -> Settings {
    let mut settings = Settings::defaults();
    settings.audio.enabled = true;
    settings.consent.jurisdiction = "US-CA".to_owned();
    settings.consent.notice_text_version = 1;
    settings
}

fn load_with_env(file: Option<&str>, pairs: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let dir = temp_dir();
    fs::create_dir_all(&dir).unwrap();
    if let Some(text) = file {
        fs::write(dir.join("settings.toml"), text).unwrap();
    }
    let result =
        Settings::load(&dir, &Env::from_pairs(pairs.iter().copied()), &Overrides::default());
    let _ = fs::remove_dir_all(&dir);
    result
}

fn weakened(result: Result<Settings, ConfigError>, field: &str) -> bool {
    match result {
        Err(ConfigError::Rejected { reasons }) => reasons.iter().any(|reason| {
            matches!(reason, Rejection::Weakening { field: f } | Rejection::FileOnly { field: f } if *f == field)
        }),
        _ => false,
    }
}

#[test]
fn phase_0_settings_file_migrates_to_v2_with_audio_off() {
    assert!(V1_DEFAULT_FILE.contains("schema_version = 1"));
    let migrated = Settings::from_toml(V1_DEFAULT_FILE).unwrap();
    assert_eq!(migrated.schema_version, 2);
    assert!(!migrated.audio.enabled);
    assert!(!migrated.llm.enabled);
    assert_eq!(migrated.consent.jurisdiction, "unset");
    assert!(migrated.validate().is_empty());
    // Every Phase 0 field is unchanged.
    let mut expected = Settings::defaults();
    expected.schema_version = 2;
    assert_eq!(migrated, expected);
    // Saving and loading again is stable at v2.
    let again = Settings::from_toml(&migrated.to_toml().unwrap()).unwrap();
    assert_eq!(again, migrated);
    assert!(migrated.to_toml().unwrap().contains("schema_version = 2"));
}

#[test]
fn phase_1_defaults_are_private() {
    let settings = Settings::defaults();
    assert!(!settings.audio.enabled);
    assert_eq!(settings.audio.mode, AudioMode::MeetingsOnly);
    assert_eq!(settings.audio.devices, AudioDevices::Default);
    assert!(settings.audio.system_audio);
    assert_eq!(settings.audio.language, "auto");
    assert_eq!(settings.audio.stt_model, "whisper-small");
    assert_eq!(settings.audio.keep_audio_days, 7);
    assert_eq!(settings.audio.effective_keep_transcripts_days(settings.retention.keep_days), 30);
    assert_eq!(settings.consent.jurisdiction, "unset");
    assert!(settings.search.semantic_enabled);
    assert!((settings.search.hybrid_alpha - 0.5).abs() < f64::EPSILON);
    assert_eq!(settings.search.max_vectors, 2_000_000);
    assert!(!settings.llm.enabled);
    assert_eq!(settings.llm.ollama_url, "http://127.0.0.1:11434");
    assert_eq!(settings.llm.model, None);
    assert_eq!(settings.llm.max_context_tokens, 8_192);
    assert_eq!(settings.governor.pause_ml_on_battery_below, 30);
    assert_eq!(settings.governor.max_ml_cores, 2);
    assert!(settings.governor.thermal_backoff);
}

#[test]
fn audio_enabled_with_jurisdiction_unset_fails() {
    let mut settings = audio_ready();
    assert!(settings.validate().is_empty(), "{:?}", settings.validate());
    settings.consent.jurisdiction = "unset".to_owned();
    assert!(codes(&settings).contains(&"AS-CONFIG-040"));

    let mut no_notice = audio_ready();
    no_notice.consent.notice_text_version = 0;
    assert!(codes(&no_notice).contains(&"AS-CONFIG-041"));

    let file = "schema_version = 2\n[audio]\nenabled = true\n";
    assert!(matches!(load_with_env(Some(file), &[]), Err(ConfigError::Rejected { .. })));
}

#[test]
fn remembering_speakers_needs_the_biometric_notice() {
    let settings = Settings::defaults();
    assert!(!settings.audio.remember_speakers, "voiceprints are not kept by default");
    assert_eq!(settings.consent.biometric_notice_version, 0);

    let mut remember = audio_ready();
    remember.audio.remember_speakers = true;
    assert!(codes(&remember).contains(&"AS-CONFIG-050"));
    // Acknowledging the audio consent notice is not enough.
    assert!(remember.consent.notice_text_version >= 1);
    remember.consent.biometric_notice_version = crate::BIOMETRIC_NOTICE_VERSION;
    assert!(remember.validate().is_empty(), "{:?}", remember.validate());
    // An older notice version no longer counts.
    remember.consent.biometric_notice_version = crate::BIOMETRIC_NOTICE_VERSION - 1;
    assert!(codes(&remember).contains(&"AS-CONFIG-050"));

    let file = "schema_version = 2\n[audio]\nremember_speakers = true\n";
    assert!(matches!(load_with_env(Some(file), &[]), Err(ConfigError::Rejected { .. })));
}

#[test]
fn env_can_stop_remembering_speakers_but_never_start() {
    assert!(weakened(
        load_with_env(None, &[("AFTERSIGHT_AUDIO_REMEMBER_SPEAKERS", "true")]),
        "audio.remember_speakers"
    ));
    let on = "schema_version = 2\n[audio]\nremember_speakers = true\n\
              [consent]\nbiometric_notice_version = 1\n";
    let loaded =
        load_with_env(Some(on), &[("AFTERSIGHT_AUDIO_REMEMBER_SPEAKERS", "false")]).unwrap();
    assert!(!loaded.audio.remember_speakers);
    assert!(load_with_env(Some(on), &[]).unwrap().audio.remember_speakers);
}

#[test]
fn ollama_url_must_be_loopback() {
    for (url, ok) in [
        ("http://127.0.0.1:11434", true),
        ("http://[::1]:11434", true),
        ("http://localhost:11434", true),
        ("http://192.168.1.5:11434", false),
        ("http://localhost.evil.com:11434", false),
        ("http://127.0.0.1@evil.com:11434", false),
        ("https://127.0.0.1:11434", false),
    ] {
        let mut settings = Settings::defaults();
        settings.llm.ollama_url = url.to_owned();
        assert_eq!(!codes(&settings).contains(&"AS-CONFIG-044"), ok, "{url}");
    }
    let file = "schema_version = 2\n[llm]\nollama_url = \"http://192.168.1.5:11434\"\n";
    assert!(load_with_env(Some(file), &[]).is_err());
}

#[test]
fn env_cannot_turn_audio_or_chat_on() {
    assert!(weakened(
        load_with_env(None, &[("AFTERSIGHT_AUDIO_ENABLED", "true")]),
        "audio.enabled"
    ));
    assert!(weakened(load_with_env(None, &[("AFTERSIGHT_AUDIO_ENABLED", "1")]), "audio.enabled"));
    assert!(weakened(load_with_env(None, &[("AFTERSIGHT_LLM_ENABLED", "true")]), "llm.enabled"));
    // Even with consent already in the file, the environment cannot start recording.
    let consented =
        "schema_version = 2\n[consent]\njurisdiction = \"US-CA\"\nnotice_text_version = 1\n";
    assert!(weakened(
        load_with_env(Some(consented), &[("AFTERSIGHT_AUDIO_ENABLED", "true")]),
        "audio.enabled"
    ));
    let cli = Overrides { audio_enabled: Some(true), ..Overrides::default() };
    let dir = temp_dir();
    let result = Settings::load(&dir, &Env::empty(), &cli);
    assert!(weakened(result, "audio.enabled"));
}

#[test]
fn env_can_turn_audio_off_and_narrow_it() {
    let on = "schema_version = 2\n[audio]\nenabled = true\nmode = \"always\"\n\
              [consent]\njurisdiction = \"US-CA\"\nnotice_text_version = 1\n";
    let loaded = load_with_env(
        Some(on),
        &[
            ("AFTERSIGHT_AUDIO_ENABLED", "false"),
            ("AFTERSIGHT_AUDIO_MODE", "mic_only"),
            ("AFTERSIGHT_AUDIO_KEEP_AUDIO_DAYS", "3"),
            ("AFTERSIGHT_AUDIO_SYSTEM_AUDIO", "false"),
            ("AFTERSIGHT_AUDIO_EXCLUDED_BUNDLE_IDS_AUDIO", "com.example.call"),
        ],
    )
    .unwrap();
    assert!(!loaded.audio.enabled);
    assert_eq!(loaded.audio.mode, AudioMode::MicOnly);
    assert_eq!(loaded.audio.keep_audio_days, 3);
    assert!(!loaded.audio.system_audio);
    assert_eq!(loaded.audio.excluded_bundle_ids_audio, vec!["com.example.call".to_owned()]);

    assert!(weakened(load_with_env(None, &[("AFTERSIGHT_AUDIO_MODE", "always")]), "audio.mode"));
    assert!(weakened(
        load_with_env(None, &[("AFTERSIGHT_AUDIO_KEEP_AUDIO_DAYS", "30")]),
        "audio.keep_audio_days"
    ));
}

#[test]
fn env_cannot_set_ollama_url_or_consent() {
    for (key, value, field) in [
        ("AFTERSIGHT_LLM_OLLAMA_URL", "http://127.0.0.1:11434", "llm.ollama_url"),
        ("AFTERSIGHT_LLM_OLLAMA_URL", "http://evil.com:11434", "llm.ollama_url"),
        ("AFTERSIGHT_CONSENT_JURISDICTION", "US-NY", "consent.jurisdiction"),
        ("AFTERSIGHT_CONSENT_JURISDICTION", "unset", "consent.jurisdiction"),
        ("AFTERSIGHT_CONSENT_NOTICE_TEXT_VERSION", "1", "consent.notice_text_version"),
        ("AFTERSIGHT_CONSENT_BIOMETRIC_NOTICE_VERSION", "1", "consent.biometric_notice_version"),
    ] {
        let result = load_with_env(None, &[(key, value)]);
        let display = result.as_ref().err().map(ToString::to_string).unwrap_or_default();
        assert!(weakened(result, field), "{key}");
        if value.len() > 3 {
            assert!(!display.contains(value), "the rejected value leaked: {display}");
        }
    }
}

#[test]
fn keep_audio_days_cannot_exceed_keep_days() {
    let mut settings = Settings::defaults();
    settings.retention.keep_days = 5;
    settings.audio.keep_audio_days = 6;
    assert!(codes(&settings).contains(&"AS-CONFIG-031"));
    settings.audio.keep_audio_days = 5;
    assert!(settings.validate().is_empty());
    settings.audio.keep_audio_days = 0;
    assert!(codes(&settings).contains(&"AS-CONFIG-030"));
    settings.retention.keep_days = 3_650;
    settings.audio.keep_audio_days = 366;
    assert!(codes(&settings).contains(&"AS-CONFIG-030"));
    settings.audio.keep_audio_days = 7;
    settings.audio.keep_transcripts_days = Some(3_651);
    assert!(codes(&settings).contains(&"AS-CONFIG-032"));
    settings.retention.keep_days = 30;
    settings.audio.keep_transcripts_days = Some(31);
    assert!(codes(&settings).contains(&"AS-CONFIG-033"));
}

#[test]
fn phase_1_values_are_bounded() {
    let mut settings = Settings::defaults();
    settings.audio.devices = AudioDevices::List(vec!["not-a-hash".to_owned()]);
    settings.audio.language = "English".to_owned();
    settings.audio.stt_model = String::new();
    settings.consent.jurisdiction = "california".to_owned();
    settings.search.hybrid_alpha = f64::NAN;
    settings.llm.enabled = true;
    settings.llm.max_context_tokens = 10;
    settings.governor.pause_ml_on_battery_below = 101;
    settings.governor.max_ml_cores = 0;
    let found = codes(&settings);
    for code in [
        "AS-CONFIG-034",
        "AS-CONFIG-037",
        "AS-CONFIG-038",
        "AS-CONFIG-039",
        "AS-CONFIG-043",
        "AS-CONFIG-046",
        "AS-CONFIG-047",
        "AS-CONFIG-048",
        "AS-CONFIG-049",
    ] {
        assert!(found.contains(&code), "{code} missing from {found:?}");
    }
    settings.search.hybrid_alpha = 1.5;
    assert!(codes(&settings).contains(&"AS-CONFIG-043"));
    settings.audio.devices = AudioDevices::List(Vec::new());
    assert!(codes(&settings).contains(&"AS-CONFIG-034"));
}

#[test]
fn unknown_phase_1_keys_and_providers_are_refused() {
    assert!(Settings::from_toml("schema_version = 2\n[llm]\nprovider = \"openai\"\n").is_err());
    assert!(Settings::from_toml("schema_version = 2\n[llm]\napi_key = \"x\"\n").is_err());
    assert!(Settings::from_toml("schema_version = 2\n[audio]\nenabeld = false\n").is_err());
    assert!(Settings::from_toml("schema_version = 2\n[audio]\nmode = \"sometimes\"\n").is_err());
}

#[test]
fn chat_needs_a_pinned_digest_of_the_right_shape() {
    let mut settings = Settings::defaults();
    settings.llm.model = Some("llama3.2:latest".to_owned());
    settings.llm.enabled = true;
    assert!(codes(&settings).contains(&"AS-CONFIG-056"), "enabled without a digest");
    settings.llm.model_digest = Some("A".repeat(64));
    assert!(codes(&settings).contains(&"AS-CONFIG-054"), "uppercase");
    settings.llm.model_digest = Some("ab".repeat(31));
    assert!(codes(&settings).contains(&"AS-CONFIG-054"), "short");
    settings.llm.model_digest = Some("ab".repeat(32));
    assert_eq!(codes(&settings), Vec::<&str>::new());
    settings.llm.model = None;
    settings.llm.enabled = false;
    assert!(codes(&settings).contains(&"AS-CONFIG-055"), "a digest without a model");
}

#[test]
fn turning_phase_1_features_on_is_a_weakening() {
    let current = Settings::defaults();
    let next = audio_ready();
    let fields = current.weakening_fields(&next);
    assert!(fields.contains(&"audio.enabled"));
    assert!(fields.contains(&"consent.jurisdiction"));
    let mut chat = current.clone();
    chat.llm.enabled = true;
    chat.llm.model = Some("llama3.2".to_owned());
    chat.llm.ollama_url = "http://localhost:11434".to_owned();
    chat.llm.model_digest = Some("ab".repeat(32));
    assert_eq!(current.weakening_fields(&chat), vec!["llm.enabled", "llm.ollama_url", "llm.model"]);
    // Re-pinning a model under the same name is a weakening too.
    let mut repinned = chat.clone();
    repinned.llm.model_digest = Some("cd".repeat(32));
    assert_eq!(chat.weakening_fields(&repinned), vec!["llm.model"]);
    let mut narrower = current.clone();
    narrower.audio.mode = AudioMode::MicOnly;
    narrower.audio.keep_audio_days = 1;
    assert!(current.weakening_fields(&narrower).is_empty());
}

#[test]
fn the_indicator_cannot_be_hidden_while_audio_is_enabled() {
    let mut settings = audio_ready();
    settings.capture.enabled = false;
    settings.ui.show_menu_bar_indicator = false;
    assert_eq!(codes(&settings), ["AS-CONFIG-051"]);
    settings.audio.enabled = false;
    assert!(settings.validate().is_empty(), "nothing records, so it may be hidden");
}

#[test]
fn always_mode_needs_its_own_confirmation() {
    let mut settings = audio_ready();
    settings.audio.mode = AudioMode::Always;
    assert_eq!(codes(&settings), ["AS-CONFIG-052"]);
    settings.consent.always_mode_version = crate::ALWAYS_MODE_NOTICE_VERSION;
    assert!(settings.validate().is_empty());
    assert!(weakened(
        load_with_env(None, &[("AFTERSIGHT_CONSENT_ALWAYS_MODE_VERSION", "1")]),
        "consent.always_mode_version"
    ));
}

#[test]
fn the_mute_shortcut_is_checked_and_differs_from_pause() {
    let mut settings = Settings::defaults();
    assert_eq!(settings.ui.mute_audio_shortcut, "Alt+Super+M");
    settings.ui.mute_audio_shortcut = "Super+mute".to_owned();
    assert_eq!(codes(&settings), ["AS-CONFIG-026"]);
    settings.ui.mute_audio_shortcut = settings.ui.pause_shortcut.clone();
    assert_eq!(codes(&settings), ["AS-CONFIG-027"]);
    settings.ui.mute_audio_shortcut = String::new();
    assert!(settings.validate().is_empty(), "empty turns it off");
}

#[test]
fn the_meeting_notice_can_only_be_made_stricter_by_env() {
    use crate::MeetingNoticeLevel;
    let strict =
        load_with_env(None, &[("AFTERSIGHT_CONSENT_MEETING_NOTICE", "always_ask")]).unwrap();
    assert_eq!(strict.consent.meeting_notice, MeetingNoticeLevel::AlwaysAsk);
    let file = "schema_version = 2\n[consent]\nmeeting_notice = \"always_ask\"\n";
    assert!(weakened(
        load_with_env(Some(file), &[("AFTERSIGHT_CONSENT_MEETING_NOTICE", "by_jurisdiction")]),
        "consent.meeting_notice"
    ));
    let same =
        load_with_env(None, &[("AFTERSIGHT_CONSENT_MEETING_NOTICE", "by_jurisdiction")]).unwrap();
    assert_eq!(same.consent.meeting_notice, MeetingNoticeLevel::ByJurisdiction);
}

#[test]
fn governor_budgets_can_only_be_made_stricter_by_env() {
    let strict = load_with_env(
        None,
        &[
            ("AFTERSIGHT_GOVERNOR_PAUSE_ML_ON_BATTERY_BELOW", "50"),
            ("AFTERSIGHT_GOVERNOR_MAX_ML_CORES", "1"),
            ("AFTERSIGHT_GOVERNOR_THERMAL_BACKOFF", "true"),
        ],
    )
    .unwrap();
    assert_eq!(strict.governor.pause_ml_on_battery_below, 50);
    assert_eq!(strict.governor.max_ml_cores, 1);
    assert!(strict.governor.thermal_backoff);
    assert!(weakened(
        load_with_env(None, &[("AFTERSIGHT_GOVERNOR_PAUSE_ML_ON_BATTERY_BELOW", "10")]),
        "governor.pause_ml_on_battery_below"
    ));
    assert!(weakened(
        load_with_env(None, &[("AFTERSIGHT_GOVERNOR_MAX_ML_CORES", "8")]),
        "governor.max_ml_cores"
    ));
    assert!(weakened(
        load_with_env(None, &[("AFTERSIGHT_GOVERNOR_THERMAL_BACKOFF", "false")]),
        "governor.thermal_backoff"
    ));
    // The file may loosen them; env may not loosen the file's values either.
    let file = "schema_version = 2\n[governor]\npause_ml_on_battery_below = 10\nmax_ml_cores = 4\nthermal_backoff = false\n";
    let loose = load_with_env(Some(file), &[("AFTERSIGHT_GOVERNOR_MAX_ML_CORES", "4")]).unwrap();
    assert_eq!(loose.governor.max_ml_cores, 4);
    assert!(!loose.governor.thermal_backoff);
    assert!(weakened(
        load_with_env(Some(file), &[("AFTERSIGHT_GOVERNOR_PAUSE_ML_ON_BATTERY_BELOW", "5")]),
        "governor.pause_ml_on_battery_below"
    ));
    let hotter =
        load_with_env(Some(file), &[("AFTERSIGHT_GOVERNOR_THERMAL_BACKOFF", "true")]).unwrap();
    assert!(hotter.governor.thermal_backoff);
}

#[test]
fn the_vector_cap_is_bounded_and_env_can_only_lower_it() {
    let lower = load_with_env(None, &[("AFTERSIGHT_SEARCH_MAX_VECTORS", "1000")]).unwrap();
    assert_eq!(lower.search.max_vectors, 1_000);
    assert!(weakened(
        load_with_env(None, &[("AFTERSIGHT_SEARCH_MAX_VECTORS", "3000000")]),
        "search.max_vectors"
    ));
    let mut settings = Settings::defaults();
    settings.search.max_vectors = 999;
    assert!(codes(&settings).contains(&"AS-CONFIG-053"));
    settings.search.max_vectors = 50_000_001;
    assert!(codes(&settings).contains(&"AS-CONFIG-053"));
    let file = "schema_version = 2\n[search]\nmax_vectors = 5000\n";
    assert!(weakened(
        load_with_env(Some(file), &[("AFTERSIGHT_SEARCH_MAX_VECTORS", "6000")]),
        "search.max_vectors"
    ));
}
