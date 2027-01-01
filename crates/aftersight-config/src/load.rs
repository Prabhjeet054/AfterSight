//! Defaults, then the file, then environment, then CLI.
//!
//! The file may remove a default exclusion. That is an explicit edit. Environment
//! variables and CLI overrides may only add exclusions or turn privacy booleans
//! toward the stricter value.
//!
//! Phase 1: environment and CLI can turn audio, system audio, semantic
//! indexing, and chat off but never on; can narrow the audio mode and shorten
//! audio retention but not the reverse. `llm.ollama_url` and the `consent`
//! fields can only be set in the file, because the consent flow writes them
//! after the user acknowledges the notice.
//!
//! Phase 2: environment and CLI can turn Offline mode on but never off; can
//! never set a cloud provider (only `none`); cannot turn on unsigned lenses,
//! suggestions, cloud transcripts, or `mcp.share_people`; and may only lower
//! the cloud budget and lens limits. The proxy, the Linux key store, and the
//! Linux capture backend are file-only. Proxy variables such as `HTTPS_PROXY`
//! are not `AFTERSIGHT_*` names and are never read.

use std::fmt;
use std::path::Path;

use crate::error::{ConfigError, Rejection};
use crate::phase1::{AudioMode, MeetingNoticeLevel};
use crate::phase2::{
    CloudApproval, CloudLlmProvider, CloudSttProvider, OsNotifications, WindowsCaptureMode,
};
use crate::settings::{Monitors, ScrubLevel, Settings};

/// `AFTERSIGHT_*` variables supplied by the caller.
///
/// Values are not included in `Debug`.
pub struct Env {
    vars: Vec<(String, String)>,
}

impl Env {
    /// No variables.
    pub fn empty() -> Self {
        Self { vars: Vec::new() }
    }

    /// Copies pairs. Names that do not start with `AFTERSIGHT_` are ignored.
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            vars: pairs
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .filter(|(key, _)| key.starts_with("AFTERSIGHT_"))
                .collect(),
        }
    }

    /// Reads the process environment, keeping only `AFTERSIGHT_*` names.
    pub fn from_process() -> Self {
        Self::from_pairs(std::env::vars())
    }
}

impl fmt::Debug for Env {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Vec<&str> = self.vars.iter().map(|(key, _)| key.as_str()).collect();
        formatter.debug_struct("Env").field("keys", &keys).finish()
    }
}

/// Optional CLI changes applied after the environment.
///
/// Privacy lists are additions. They do not replace the file's list.
#[derive(Clone, Default)]
pub struct Overrides {
    /// Sets `capture.enabled` when present.
    pub capture_enabled: Option<bool>,
    /// Sets `capture.idle_capture_interval_secs` when present.
    pub idle_capture_interval_secs: Option<u32>,
    /// Sets `capture.min_interval_ms` when present.
    pub min_interval_ms: Option<u32>,
    /// Sets `capture.monitors` when present.
    pub monitors: Option<Monitors>,
    /// Sets `capture.jpeg_quality` when present.
    pub jpeg_quality: Option<u32>,
    /// Sets `capture.max_frame_dimension` when present.
    pub max_frame_dimension: Option<u32>,
    /// Bundle ids unioned into the privacy list.
    pub add_excluded_bundle_ids: Vec<String>,
    /// Window-title globs unioned into the privacy list.
    pub add_excluded_window_title_patterns: Vec<String>,
    /// Sets `privacy.skip_private_browsing` when the change is not weaker.
    pub skip_private_browsing: Option<bool>,
    /// Sets `privacy.scrub_level` when the change is not weaker.
    pub scrub_level: Option<ScrubLevel>,
    /// Sets `privacy.pause_on_screen_lock` when the change is not weaker.
    pub pause_on_screen_lock: Option<bool>,
    /// Sets `retention.keep_days` when present.
    pub keep_days: Option<u32>,
    /// Sets `retention.max_storage_gb` when present.
    pub max_storage_gb: Option<u32>,
    /// Sets `api.uds_enabled` when present.
    pub uds_enabled: Option<bool>,
    /// Sets `api.tcp_enabled` when present.
    pub tcp_enabled: Option<bool>,
    /// Sets `api.tcp_port` when present.
    pub tcp_port: Option<u32>,
    /// Sets `ui.launch_at_login` when present.
    pub launch_at_login: Option<bool>,
    /// Sets `ui.show_menu_bar_indicator` when present.
    pub show_menu_bar_indicator: Option<bool>,
    /// Sets `audio.enabled`. Only `false` is accepted; `true` is a weakening.
    pub audio_enabled: Option<bool>,
    /// Sets `llm.enabled`. Only `false` is accepted; `true` is a weakening.
    pub llm_enabled: Option<bool>,
    /// Sets `egress.offline_mode`. Only `true` is accepted; `false` is a weakening.
    pub offline_mode: Option<bool>,
    /// Sets `lenses.allow_unsigned`. Only `false` is accepted.
    pub lenses_allow_unsigned: Option<bool>,
    /// Sets `memory.suggestions_enabled`. Only `false` is accepted.
    pub suggestions_enabled: Option<bool>,
    /// Sets `mcp.share_people`. Only `false` is accepted.
    pub mcp_share_people: Option<bool>,
}

impl fmt::Debug for Overrides {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Overrides")
            .field("capture_enabled", &self.capture_enabled)
            .field("jpeg_quality", &self.jpeg_quality)
            .field("added_bundle_ids", &self.add_excluded_bundle_ids.len())
            .field("added_title_patterns", &self.add_excluded_window_title_patterns.len())
            .field("skip_private_browsing", &self.skip_private_browsing)
            .field("scrub_level", &self.scrub_level)
            .field("pause_on_screen_lock", &self.pause_on_screen_lock)
            .field("audio_enabled", &self.audio_enabled)
            .field("llm_enabled", &self.llm_enabled)
            .field("offline_mode", &self.offline_mode)
            .field("lenses_allow_unsigned", &self.lenses_allow_unsigned)
            .field("suggestions_enabled", &self.suggestions_enabled)
            .field("mcp_share_people", &self.mcp_share_people)
            .finish()
    }
}

/// Settings plus the default exclusions the file itself removed.
pub struct LoadReport {
    /// Merged settings that passed validation.
    pub settings: Settings,
    /// Default bundle ids missing from the file, before environment additions.
    ///
    /// The daemon writes these to the audit log. Environment and CLI overrides
    /// cannot produce an entry here.
    pub file_removed_default_bundle_ids: Vec<String>,
}

impl Settings {
    /// Loads `<config_dir>/settings.toml`, then applies `env` and `cli`.
    ///
    /// A missing file uses the secure defaults. `config_dir` is the directory
    /// the daemon resolved; this crate does not look up macOS paths itself.
    pub fn load(config_dir: &Path, env: &Env, cli: &Overrides) -> Result<Self, ConfigError> {
        Ok(Self::load_report(config_dir, env, cli)?.settings)
    }

    /// Same as [`Settings::load`], and reports default exclusions the file dropped.
    pub fn load_report(
        config_dir: &Path,
        env: &Env,
        cli: &Overrides,
    ) -> Result<LoadReport, ConfigError> {
        let from_file = read_file(config_dir)?;
        let removed =
            from_file.removed_default_bundle_ids().into_iter().map(str::to_string).collect();
        let mut settings = from_file;
        let mut rejections = Vec::new();
        apply_env(&mut settings, env, &mut rejections);
        apply_cli(&mut settings, cli, &mut rejections);
        if !rejections.is_empty() {
            return Err(ConfigError::rejected(rejections));
        }
        let violations = settings.validate();
        if !violations.is_empty() {
            return Err(ConfigError::rejected(
                violations.into_iter().map(|violation| Rejection::Invalid { violation }).collect(),
            ));
        }
        Ok(LoadReport { settings, file_removed_default_bundle_ids: removed })
    }
}

fn read_file(config_dir: &Path) -> Result<Settings, ConfigError> {
    let path = config_dir.join("settings.toml");
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Settings::defaults()),
        Err(error) => Err(ConfigError::Io(aftersight_core::CoreError::from_io(&error))),
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(ConfigError::Io(aftersight_core::CoreError::io("settings path is a symlink")))
        }
        Ok(meta) if meta.len() > 1_048_576 => {
            Err(ConfigError::Parse { message: "settings file is too large".to_string() })
        }
        Ok(_) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| ConfigError::Io(aftersight_core::CoreError::from_io(&error)))?;
            Settings::from_toml(&text)
        }
    }
}

fn apply_env(settings: &mut Settings, env: &Env, rejections: &mut Vec<Rejection>) {
    for (key, value) in &env.vars {
        apply_env_var(settings, key, value, rejections);
    }
}

fn apply_env_var(settings: &mut Settings, key: &str, value: &str, rejections: &mut Vec<Rejection>) {
    match key {
        "AFTERSIGHT_CAPTURE_ENABLED" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.capture.enabled = parsed;
            }
        }
        "AFTERSIGHT_CAPTURE_IDLE_CAPTURE_INTERVAL_SECS" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.capture.idle_capture_interval_secs = parsed;
            }
        }
        "AFTERSIGHT_CAPTURE_MIN_INTERVAL_MS" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.capture.min_interval_ms = parsed;
            }
        }
        "AFTERSIGHT_CAPTURE_MONITORS" => match parse_monitors(value) {
            Some(monitors) => settings.capture.monitors = monitors,
            None => rejections.push(Rejection::InvalidValue { key: key.to_string() }),
        },
        "AFTERSIGHT_CAPTURE_JPEG_QUALITY" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.capture.jpeg_quality = parsed;
            }
        }
        "AFTERSIGHT_CAPTURE_MAX_FRAME_DIMENSION" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.capture.max_frame_dimension = parsed;
            }
        }
        "AFTERSIGHT_PRIVACY_EXCLUDED_BUNDLE_IDS" => {
            union_strings(&mut settings.privacy.excluded_bundle_ids, split_list(value));
        }
        "AFTERSIGHT_PRIVACY_EXCLUDED_WINDOW_TITLE_PATTERNS" => {
            union_strings(&mut settings.privacy.excluded_window_title_patterns, split_list(value));
        }
        "AFTERSIGHT_PRIVACY_SKIP_PRIVATE_BROWSING" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.privacy.skip_private_browsing = tighten_on(
                    settings.privacy.skip_private_browsing,
                    parsed,
                    "privacy.skip_private_browsing",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_PRIVACY_SCRUB_LEVEL" => match parse_scrub(value) {
            Some(level) => {
                settings.privacy.scrub_level =
                    tighten_scrub(settings.privacy.scrub_level, level, rejections);
            }
            None => rejections.push(Rejection::InvalidValue { key: key.to_string() }),
        },
        "AFTERSIGHT_PRIVACY_PAUSE_ON_SCREEN_LOCK" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.privacy.pause_on_screen_lock = tighten_on(
                    settings.privacy.pause_on_screen_lock,
                    parsed,
                    "privacy.pause_on_screen_lock",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_RETENTION_KEEP_DAYS" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.retention.keep_days = parsed;
            }
        }
        "AFTERSIGHT_RETENTION_MAX_STORAGE_GB" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.retention.max_storage_gb = parsed;
            }
        }
        "AFTERSIGHT_API_UDS_ENABLED" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.api.uds_enabled = parsed;
            }
        }
        "AFTERSIGHT_API_TCP_ENABLED" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.api.tcp_enabled = parsed;
            }
        }
        "AFTERSIGHT_API_TCP_PORT" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.api.tcp_port = parsed;
            }
        }
        "AFTERSIGHT_UI_LAUNCH_AT_LOGIN" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.ui.launch_at_login = parsed;
            }
        }
        "AFTERSIGHT_UI_SHOW_MENU_BAR_INDICATOR" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.ui.show_menu_bar_indicator = parsed;
            }
        }
        _ => apply_phase1_env_var(settings, key, value, rejections),
    }
}

fn apply_phase1_env_var(
    settings: &mut Settings,
    key: &str,
    value: &str,
    rejections: &mut Vec<Rejection>,
) {
    match key {
        "AFTERSIGHT_AUDIO_ENABLED" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.audio.enabled =
                    tighten_off(settings.audio.enabled, parsed, "audio.enabled", rejections);
            }
        }
        "AFTERSIGHT_AUDIO_SYSTEM_AUDIO" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.audio.system_audio = tighten_off(
                    settings.audio.system_audio,
                    parsed,
                    "audio.system_audio",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_AUDIO_MODE" => match parse_audio_mode(value) {
            Some(mode) if mode.breadth() <= settings.audio.mode.breadth() => {
                settings.audio.mode = mode;
            }
            Some(_) => rejections.push(Rejection::Weakening { field: "audio.mode" }),
            None => rejections.push(Rejection::InvalidValue { key: key.to_string() }),
        },
        "AFTERSIGHT_AUDIO_REMEMBER_SPEAKERS" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.audio.remember_speakers = tighten_off(
                    settings.audio.remember_speakers,
                    parsed,
                    "audio.remember_speakers",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_AUDIO_EXCLUDED_BUNDLE_IDS_AUDIO" => {
            union_strings(&mut settings.audio.excluded_bundle_ids_audio, split_list(value));
        }
        "AFTERSIGHT_AUDIO_KEEP_AUDIO_DAYS" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                if parsed > settings.audio.keep_audio_days {
                    rejections.push(Rejection::Weakening { field: "audio.keep_audio_days" });
                } else {
                    settings.audio.keep_audio_days = parsed;
                }
            }
        }
        "AFTERSIGHT_SEARCH_SEMANTIC_ENABLED" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.search.semantic_enabled = tighten_off(
                    settings.search.semantic_enabled,
                    parsed,
                    "search.semantic_enabled",
                    rejections,
                );
            }
        }
        // More vectors keep more derived data: env may only lower the cap.
        "AFTERSIGHT_SEARCH_MAX_VECTORS" => {
            if let Some(parsed) = parse_u64(key, value, rejections) {
                if parsed > settings.search.max_vectors {
                    rejections.push(Rejection::Weakening { field: "search.max_vectors" });
                } else {
                    settings.search.max_vectors = parsed;
                }
            }
        }
        "AFTERSIGHT_LLM_ENABLED" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.llm.enabled =
                    tighten_off(settings.llm.enabled, parsed, "llm.enabled", rejections);
            }
        }
        // Governor budgets protect the battery and capture: env may only
        // make them stricter (pause sooner, fewer cores, react to heat).
        "AFTERSIGHT_GOVERNOR_PAUSE_ML_ON_BATTERY_BELOW" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                if parsed < settings.governor.pause_ml_on_battery_below {
                    rejections
                        .push(Rejection::Weakening { field: "governor.pause_ml_on_battery_below" });
                } else {
                    settings.governor.pause_ml_on_battery_below = parsed;
                }
            }
        }
        "AFTERSIGHT_GOVERNOR_MAX_ML_CORES" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                if parsed > settings.governor.max_ml_cores {
                    rejections.push(Rejection::Weakening { field: "governor.max_ml_cores" });
                } else {
                    settings.governor.max_ml_cores = parsed;
                }
            }
        }
        "AFTERSIGHT_GOVERNOR_THERMAL_BACKOFF" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.governor.thermal_backoff = tighten_on(
                    settings.governor.thermal_backoff,
                    parsed,
                    "governor.thermal_backoff",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_LLM_OLLAMA_URL" => {
            rejections.push(Rejection::FileOnly { field: "llm.ollama_url" });
        }
        "AFTERSIGHT_LLM_PROVIDER" => {
            rejections.push(Rejection::FileOnly { field: "llm.provider" });
        }
        "AFTERSIGHT_CONSENT_JURISDICTION" => {
            rejections.push(Rejection::FileOnly { field: "consent.jurisdiction" });
        }
        "AFTERSIGHT_CONSENT_NOTICE_TEXT_VERSION" => {
            rejections.push(Rejection::FileOnly { field: "consent.notice_text_version" });
        }
        "AFTERSIGHT_CONSENT_BIOMETRIC_NOTICE_VERSION" => {
            rejections.push(Rejection::FileOnly { field: "consent.biometric_notice_version" });
        }
        "AFTERSIGHT_CONSENT_ALWAYS_MODE_VERSION" => {
            rejections.push(Rejection::FileOnly { field: "consent.always_mode_version" });
        }
        "AFTERSIGHT_CONSENT_MEETING_NOTICE" => {
            // Stricter only: `always_ask` is accepted; `by_jurisdiction`
            // cannot undo an `always_ask` from the file.
            match value.trim().to_ascii_lowercase().as_str() {
                "always_ask" => settings.consent.meeting_notice = MeetingNoticeLevel::AlwaysAsk,
                "by_jurisdiction" => {
                    if settings.consent.meeting_notice != MeetingNoticeLevel::ByJurisdiction {
                        rejections.push(Rejection::Weakening { field: "consent.meeting_notice" });
                    }
                }
                _ => rejections.push(Rejection::InvalidValue { key: key.to_string() }),
            }
        }
        _ => apply_phase2_env_var(settings, key, value, rejections),
    }
}

/// Phase 2 variables. Each one can only make settings stricter.
#[allow(clippy::too_many_lines)]
fn apply_phase2_env_var(
    settings: &mut Settings,
    key: &str,
    value: &str,
    rejections: &mut Vec<Rejection>,
) {
    match key {
        "AFTERSIGHT_EGRESS_OFFLINE_MODE" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                set_offline_mode(settings, parsed, rejections);
            }
        }
        "AFTERSIGHT_EGRESS_UPDATE_CHECKS" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.egress.update_checks = tighten_off(
                    settings.egress.update_checks,
                    parsed,
                    "egress.update_checks",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_EGRESS_PROXY" => rejections.push(Rejection::FileOnly { field: "egress.proxy" }),
        // Only `none` is accepted: environment can switch a provider off, never on.
        "AFTERSIGHT_CLOUD_LLM_PROVIDER" => match value.trim().to_ascii_lowercase().as_str() {
            "none" => settings.cloud.llm_provider = CloudLlmProvider::None,
            _ => rejections.push(Rejection::Weakening { field: "cloud.llm_provider" }),
        },
        "AFTERSIGHT_CLOUD_STT_PROVIDER" => match value.trim().to_ascii_lowercase().as_str() {
            "none" => settings.cloud.stt_provider = CloudSttProvider::None,
            _ => rejections.push(Rejection::Weakening { field: "cloud.stt_provider" }),
        },
        "AFTERSIGHT_CLOUD_APPROVAL" => match value.trim().to_ascii_lowercase().as_str() {
            "preview" => settings.cloud.approval = CloudApproval::Preview,
            "grant" => {
                if settings.cloud.approval != CloudApproval::Grant {
                    rejections.push(Rejection::Weakening { field: "cloud.approval" });
                }
            }
            _ => rejections.push(Rejection::InvalidValue { key: key.to_string() }),
        },
        "AFTERSIGHT_CLOUD_PSEUDONYMIZE" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.cloud.pseudonymize = tighten_on(
                    settings.cloud.pseudonymize,
                    parsed,
                    "cloud.pseudonymize",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_CLOUD_PSEUDONYMIZE_ORGS" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.cloud.pseudonymize_orgs = tighten_on(
                    settings.cloud.pseudonymize_orgs,
                    parsed,
                    "cloud.pseudonymize_orgs",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_CLOUD_SEND_AUDIO_TRANSCRIPTS" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.cloud.send_audio_transcripts = tighten_off(
                    settings.cloud.send_audio_transcripts,
                    parsed,
                    "cloud.send_audio_transcripts",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_CLOUD_LOCAL_ONLY_BUNDLE_IDS" => {
            union_strings(&mut settings.cloud.local_only_bundle_ids, split_list(value));
        }
        "AFTERSIGHT_CLOUD_LOCAL_ONLY_HOSTS" => {
            union_strings(&mut settings.cloud.local_only_hosts, split_list(value));
        }
        "AFTERSIGHT_CLOUD_MONTHLY_BUDGET_USD" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.cloud.monthly_budget_usd = lower_only(
                    settings.cloud.monthly_budget_usd,
                    parsed,
                    "cloud.monthly_budget_usd",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_LENSES_ENABLED" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.lenses.enabled =
                    tighten_off(settings.lenses.enabled, parsed, "lenses.enabled", rejections);
            }
        }
        "AFTERSIGHT_LENSES_ALLOW_UNSIGNED" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.lenses.allow_unsigned = tighten_off(
                    settings.lenses.allow_unsigned,
                    parsed,
                    "lenses.allow_unsigned",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_LENSES_DEFAULT_MEMORY_MB" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.lenses.default_memory_mb = lower_only(
                    settings.lenses.default_memory_mb,
                    parsed,
                    "lenses.default_memory_mb",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_LENSES_DEFAULT_FUEL" => {
            if let Some(parsed) = parse_u64(key, value, rejections) {
                if parsed > settings.lenses.default_fuel {
                    rejections.push(Rejection::Weakening { field: "lenses.default_fuel" });
                } else {
                    settings.lenses.default_fuel = parsed;
                }
            }
        }
        "AFTERSIGHT_LENSES_RESPECT_MCP_EXCLUSIONS" => {
            if let Some(parsed) = parse_bool(key, value, rejections) {
                settings.lenses.respect_mcp_exclusions = tighten_on(
                    settings.lenses.respect_mcp_exclusions,
                    parsed,
                    "lenses.respect_mcp_exclusions",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_LENSES_SUGGESTIONS_PER_DAY" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.lenses.suggestions_per_day = lower_only(
                    settings.lenses.suggestions_per_day,
                    parsed,
                    "lenses.suggestions_per_day",
                    rejections,
                );
            }
        }
        "AFTERSIGHT_LENSES_MAX_RUNS_PER_HOUR" => {
            if let Some(parsed) = parse_u32(key, value, rejections) {
                settings.lenses.max_runs_per_hour = lower_only(
                    settings.lenses.max_runs_per_hour,
                    parsed,
                    "lenses.max_runs_per_hour",
                    rejections,
                );
            }
        }
        _ => apply_phase2_memory_env_var(settings, key, value, rejections),
    }
}

fn apply_phase2_memory_env_var(
    settings: &mut Settings,
    key: &str,
    value: &str,
    rejections: &mut Vec<Rejection>,
) {
    let memory = &mut settings.memory;
    let off_only = |current: &mut bool, field: &'static str, rejections: &mut Vec<Rejection>| {
        if let Some(parsed) = parse_bool(key, value, rejections) {
            *current = tighten_off(*current, parsed, field, rejections);
        }
    };
    match key {
        "AFTERSIGHT_MEMORY_ENTITIES_ENABLED" => {
            off_only(&mut memory.entities_enabled, "memory.entities_enabled", rejections);
        }
        "AFTERSIGHT_MEMORY_PEOPLE_ENTITIES" => {
            off_only(&mut memory.people_entities, "memory.people_entities", rejections);
        }
        "AFTERSIGHT_MEMORY_EPISODES_ENABLED" => {
            off_only(&mut memory.episodes_enabled, "memory.episodes_enabled", rejections);
        }
        "AFTERSIGHT_MEMORY_SUGGESTIONS_ENABLED" => {
            off_only(&mut memory.suggestions_enabled, "memory.suggestions_enabled", rejections);
        }
        "AFTERSIGHT_MEMORY_EPISODE_SUMMARIES" => match value.trim().to_ascii_lowercase().as_str() {
            "off" => memory.episode_summaries = crate::phase2::EpisodeSummaries::Off,
            "local" => {
                if memory.episode_summaries != crate::phase2::EpisodeSummaries::Local {
                    rejections.push(Rejection::Weakening { field: "memory.episode_summaries" });
                }
            }
            _ => rejections.push(Rejection::InvalidValue { key: key.to_string() }),
        },
        "AFTERSIGHT_MEMORY_OS_NOTIFICATIONS" => match value.trim().to_ascii_lowercase().as_str() {
            "off" => memory.os_notifications = OsNotifications::Off,
            "generic" => {
                if memory.os_notifications != OsNotifications::Generic {
                    rejections.push(Rejection::Weakening { field: "memory.os_notifications" });
                }
            }
            _ => rejections.push(Rejection::InvalidValue { key: key.to_string() }),
        },
        "AFTERSIGHT_VISION_ENABLED" => {
            off_only(&mut settings.vision.enabled, "vision.enabled", rejections);
        }
        "AFTERSIGHT_VISION_INDEX_ON_BATTERY" => {
            off_only(&mut settings.vision.index_on_battery, "vision.index_on_battery", rejections);
        }
        "AFTERSIGHT_MCP_SHARE_PEOPLE" => {
            off_only(&mut settings.mcp.share_people, "mcp.share_people", rejections);
        }
        "AFTERSIGHT_MCP_SHARE_ENTITIES" => {
            off_only(&mut settings.mcp.share_entities, "mcp.share_entities", rejections);
        }
        "AFTERSIGHT_MCP_VISUAL_SEARCH" => {
            off_only(&mut settings.mcp.visual_search, "mcp.visual_search", rejections);
        }
        // Monitor mode captures more than the foreground window: narrowing only.
        "AFTERSIGHT_PLATFORM_WINDOWS_CAPTURE_MODE" => {
            match value.trim().to_ascii_lowercase().as_str() {
                "window" => settings.platform.windows.capture_mode = WindowsCaptureMode::Window,
                "monitor" => {
                    if settings.platform.windows.capture_mode != WindowsCaptureMode::Monitor {
                        rejections
                            .push(Rejection::Weakening { field: "platform.windows.capture_mode" });
                    }
                }
                _ => rejections.push(Rejection::InvalidValue { key: key.to_string() }),
            }
        }
        "AFTERSIGHT_PLATFORM_LINUX_CAPTURE_BACKEND" => {
            rejections.push(Rejection::FileOnly { field: "platform.linux.capture_backend" });
        }
        "AFTERSIGHT_PLATFORM_LINUX_KEYSTORE" => {
            rejections.push(Rejection::FileOnly { field: "platform.linux.keystore" });
        }
        _ => rejections.push(Rejection::UnknownEnv { key: key.to_string() }),
    }
}

/// Offline mode on is the stricter value. Turning it on also turns background
/// update checks off, so the merged settings stay valid.
fn set_offline_mode(settings: &mut Settings, requested: bool, rejections: &mut Vec<Rejection>) {
    settings.egress.offline_mode =
        tighten_on(settings.egress.offline_mode, requested, "egress.offline_mode", rejections);
    if settings.egress.offline_mode {
        settings.egress.update_checks = false;
    }
}

/// A smaller number is stricter. A request to raise it is recorded and ignored.
fn lower_only(
    current: u32,
    requested: u32,
    field: &'static str,
    rejections: &mut Vec<Rejection>,
) -> u32 {
    if requested > current {
        rejections.push(Rejection::Weakening { field });
        current
    } else {
        requested
    }
}

fn apply_cli(settings: &mut Settings, cli: &Overrides, rejections: &mut Vec<Rejection>) {
    if let Some(value) = cli.capture_enabled {
        settings.capture.enabled = value;
    }
    if let Some(value) = cli.idle_capture_interval_secs {
        settings.capture.idle_capture_interval_secs = value;
    }
    if let Some(value) = cli.min_interval_ms {
        settings.capture.min_interval_ms = value;
    }
    if let Some(value) = cli.monitors.clone() {
        settings.capture.monitors = value;
    }
    if let Some(value) = cli.jpeg_quality {
        settings.capture.jpeg_quality = value;
    }
    if let Some(value) = cli.max_frame_dimension {
        settings.capture.max_frame_dimension = value;
    }
    union_strings(
        &mut settings.privacy.excluded_bundle_ids,
        cli.add_excluded_bundle_ids.iter().cloned(),
    );
    union_strings(
        &mut settings.privacy.excluded_window_title_patterns,
        cli.add_excluded_window_title_patterns.iter().cloned(),
    );
    if let Some(value) = cli.skip_private_browsing {
        settings.privacy.skip_private_browsing = tighten_on(
            settings.privacy.skip_private_browsing,
            value,
            "privacy.skip_private_browsing",
            rejections,
        );
    }
    if let Some(value) = cli.scrub_level {
        settings.privacy.scrub_level =
            tighten_scrub(settings.privacy.scrub_level, value, rejections);
    }
    if let Some(value) = cli.pause_on_screen_lock {
        settings.privacy.pause_on_screen_lock = tighten_on(
            settings.privacy.pause_on_screen_lock,
            value,
            "privacy.pause_on_screen_lock",
            rejections,
        );
    }
    if let Some(value) = cli.keep_days {
        settings.retention.keep_days = value;
    }
    if let Some(value) = cli.max_storage_gb {
        settings.retention.max_storage_gb = value;
    }
    if let Some(value) = cli.uds_enabled {
        settings.api.uds_enabled = value;
    }
    if let Some(value) = cli.tcp_enabled {
        settings.api.tcp_enabled = value;
    }
    if let Some(value) = cli.tcp_port {
        settings.api.tcp_port = value;
    }
    if let Some(value) = cli.launch_at_login {
        settings.ui.launch_at_login = value;
    }
    if let Some(value) = cli.show_menu_bar_indicator {
        settings.ui.show_menu_bar_indicator = value;
    }
    if let Some(value) = cli.audio_enabled {
        settings.audio.enabled =
            tighten_off(settings.audio.enabled, value, "audio.enabled", rejections);
    }
    if let Some(value) = cli.llm_enabled {
        settings.llm.enabled = tighten_off(settings.llm.enabled, value, "llm.enabled", rejections);
    }
    if let Some(value) = cli.offline_mode {
        set_offline_mode(settings, value, rejections);
    }
    if let Some(value) = cli.lenses_allow_unsigned {
        settings.lenses.allow_unsigned =
            tighten_off(settings.lenses.allow_unsigned, value, "lenses.allow_unsigned", rejections);
    }
    if let Some(value) = cli.suggestions_enabled {
        settings.memory.suggestions_enabled = tighten_off(
            settings.memory.suggestions_enabled,
            value,
            "memory.suggestions_enabled",
            rejections,
        );
    }
    if let Some(value) = cli.mcp_share_people {
        settings.mcp.share_people =
            tighten_off(settings.mcp.share_people, value, "mcp.share_people", rejections);
    }
}

/// `false` is the stricter value. A request to turn it on is recorded and ignored.
fn tighten_off(
    current: bool,
    requested: bool,
    field: &'static str,
    rejections: &mut Vec<Rejection>,
) -> bool {
    if !current && requested {
        rejections.push(Rejection::Weakening { field });
        current
    } else {
        requested
    }
}

fn parse_audio_mode(value: &str) -> Option<AudioMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "mic_only" => Some(AudioMode::MicOnly),
        "meetings_only" => Some(AudioMode::MeetingsOnly),
        "always" => Some(AudioMode::Always),
        _ => None,
    }
}

/// `true` is the stricter value. A request to turn it off is recorded and ignored.
fn tighten_on(
    current: bool,
    requested: bool,
    field: &'static str,
    rejections: &mut Vec<Rejection>,
) -> bool {
    if current && !requested {
        rejections.push(Rejection::Weakening { field });
        current
    } else {
        requested
    }
}

fn tighten_scrub(
    current: ScrubLevel,
    requested: ScrubLevel,
    rejections: &mut Vec<Rejection>,
) -> ScrubLevel {
    if current == ScrubLevel::Strict && requested == ScrubLevel::Standard {
        rejections.push(Rejection::Weakening { field: "privacy.scrub_level" });
        current
    } else {
        requested
    }
}

fn union_strings(dest: &mut Vec<String>, extra: impl IntoIterator<Item = String>) {
    for item in extra {
        let item = item.trim().to_string();
        if item.is_empty() || dest.iter().any(|have| have == &item) {
            continue;
        }
        dest.push(item);
    }
}

fn split_list(value: &str) -> impl Iterator<Item = String> + '_ {
    value.split(',').map(|part| part.trim().to_string()).filter(|part| !part.is_empty())
}

fn parse_bool(key: &str, value: &str, rejections: &mut Vec<Rejection>) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => {
            rejections.push(Rejection::InvalidValue { key: key.to_string() });
            None
        }
    }
}

fn parse_u32(key: &str, value: &str, rejections: &mut Vec<Rejection>) -> Option<u32> {
    match value.trim().parse() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            rejections.push(Rejection::InvalidValue { key: key.to_string() });
            None
        }
    }
}

fn parse_u64(key: &str, value: &str, rejections: &mut Vec<Rejection>) -> Option<u64> {
    match value.trim().parse() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            rejections.push(Rejection::InvalidValue { key: key.to_string() });
            None
        }
    }
}

fn parse_monitors(value: &str) -> Option<Monitors> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("all") {
        return Some(Monitors::All);
    }
    let ids: Vec<String> = split_list(value).collect();
    if ids.is_empty() {
        None
    } else {
        Some(Monitors::List(ids))
    }
}

fn parse_scrub(value: &str) -> Option<ScrubLevel> {
    match value.trim().to_ascii_lowercase().as_str() {
        "strict" => Some(ScrubLevel::Strict),
        "standard" => Some(ScrubLevel::Standard),
        _ => None,
    }
}
