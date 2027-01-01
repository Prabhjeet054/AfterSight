//! Range and combination checks. Every failure is returned together.

use std::fmt;
use std::ops::RangeInclusive;

use crate::migrate::CURRENT_SCHEMA_VERSION;
use crate::phase1::{
    is_loopback_http_url, valid_jurisdiction, valid_language, valid_model_id, valid_uid_hash,
    AudioDevices, AudioMode, ALWAYS_MODE_NOTICE_VERSION, AUDIO_NOTICE_VERSION,
    BIOMETRIC_NOTICE_VERSION, JURISDICTION_UNSET, MAX_AUDIO_EXCLUDED_BUNDLE_IDS,
};
use crate::phase2::{
    valid_clock_time, valid_host_pattern, valid_proxy_url, ProxySetting, MAX_LOCAL_ONLY_ENTRIES,
};
use crate::settings::{Monitors, Settings};

/// Allowed `capture.idle_capture_interval_secs`.
pub const IDLE_CAPTURE_INTERVAL_RANGE: RangeInclusive<u32> = 5..=600;
/// Allowed `capture.min_interval_ms`.
pub const MIN_INTERVAL_MS_RANGE: RangeInclusive<u32> = 1..=60_000;
/// Allowed `capture.jpeg_quality`.
pub const JPEG_QUALITY_RANGE: RangeInclusive<u32> = 30..=95;
/// Allowed `capture.max_frame_dimension`.
pub const MAX_FRAME_DIMENSION_RANGE: RangeInclusive<u32> = 1..=16_384;
/// Allowed `retention.keep_days`.
pub const KEEP_DAYS_RANGE: RangeInclusive<u32> = 1..=3_650;
/// Allowed `retention.max_storage_gb`.
pub const MAX_STORAGE_GB_RANGE: RangeInclusive<u32> = 1..=100_000;
/// Allowed `api.tcp_port`.
pub const TCP_PORT_RANGE: RangeInclusive<u32> = 1_024..=65_535;

/// Allowed `audio.keep_audio_days`. Also never more than `retention.keep_days`.
pub const KEEP_AUDIO_DAYS_RANGE: RangeInclusive<u32> = 1..=365;
/// Allowed `llm.max_context_tokens`.
pub const MAX_CONTEXT_TOKENS_RANGE: RangeInclusive<u32> = 512..=131_072;
/// Allowed `governor.pause_ml_on_battery_below`, a percentage.
pub const BATTERY_PERCENT_RANGE: RangeInclusive<u32> = 0..=100;
/// Allowed `governor.max_ml_cores`.
pub const MAX_ML_CORES_RANGE: RangeInclusive<u32> = 1..=64;

/// Allowed `lenses.default_memory_mb`.
pub const LENS_MEMORY_MB_RANGE: RangeInclusive<u32> = 16..=512;
/// Allowed `lenses.default_fuel`.
pub const LENS_FUEL_RANGE: RangeInclusive<u64> = 1_000_000..=50_000_000_000;
/// Allowed `lenses.max_runs_per_hour`.
pub const LENS_RUNS_PER_HOUR_RANGE: RangeInclusive<u32> = 1..=3_600;
/// Allowed `lenses.suggestions_per_day`.
pub const LENS_SUGGESTIONS_PER_DAY_RANGE: RangeInclusive<u32> = 1..=50;
/// Allowed `memory.max_suggestions_per_day`.
pub const SUGGESTIONS_PER_DAY_RANGE: RangeInclusive<u32> = 1..=50;
/// Allowed `cloud.monthly_budget_usd`.
pub const MONTHLY_BUDGET_USD_RANGE: RangeInclusive<u32> = 0..=100_000;

/// One setting that failed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Dotted field name.
    pub field: &'static str,
    /// Stable id for this class of failure.
    pub code: &'static str,
    /// User-safe explanation. It does not include the rejected value.
    pub message: &'static str,
}

impl Violation {
    const fn new(field: &'static str, code: &'static str, message: &'static str) -> Self {
        Self { field, code, message }
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.field, self.message)
    }
}

impl Settings {
    /// Checks every constraint and returns each violation.
    ///
    /// An empty vector means the value is safe to load and save.
    pub fn validate(&self) -> Vec<Violation> {
        let mut violations = Vec::new();
        if self.schema_version != CURRENT_SCHEMA_VERSION {
            violations.push(Violation::new(
                "schema_version",
                "AS-CONFIG-010",
                "schema_version is not supported by this build",
            ));
        }
        check_range(
            &mut violations,
            "capture.idle_capture_interval_secs",
            "AS-CONFIG-011",
            "idle capture interval must be from 5 to 600 seconds",
            self.capture.idle_capture_interval_secs,
            IDLE_CAPTURE_INTERVAL_RANGE,
        );
        check_range(
            &mut violations,
            "capture.min_interval_ms",
            "AS-CONFIG-012",
            "minimum capture interval must be from 1 to 60000 milliseconds",
            self.capture.min_interval_ms,
            MIN_INTERVAL_MS_RANGE,
        );
        check_range(
            &mut violations,
            "capture.jpeg_quality",
            "AS-CONFIG-013",
            "jpeg quality must be from 30 to 95",
            self.capture.jpeg_quality,
            JPEG_QUALITY_RANGE,
        );
        check_range(
            &mut violations,
            "capture.max_frame_dimension",
            "AS-CONFIG-014",
            "max frame dimension must be from 1 to 16384 pixels",
            self.capture.max_frame_dimension,
            MAX_FRAME_DIMENSION_RANGE,
        );
        if let Monitors::List(ids) = &self.capture.monitors {
            if ids.iter().any(String::is_empty) {
                violations.push(Violation::new(
                    "capture.monitors",
                    "AS-CONFIG-015",
                    "a monitor id must not be empty",
                ));
            }
        }
        if self.privacy.excluded_bundle_ids.iter().any(String::is_empty) {
            violations.push(Violation::new(
                "privacy.excluded_bundle_ids",
                "AS-CONFIG-016",
                "a bundle id must not be empty",
            ));
        }
        if self.privacy.ocr_preferred_bundle_ids.iter().any(String::is_empty) {
            violations.push(Violation::new(
                "privacy.ocr_preferred_bundle_ids",
                "AS-CONFIG-022",
                "a bundle id must not be empty",
            ));
        }
        if self.mcp.excluded_bundle_ids.iter().any(String::is_empty) {
            violations.push(Violation::new(
                "mcp.excluded_bundle_ids",
                "AS-CONFIG-023",
                "a bundle id must not be empty",
            ));
        }
        if self.mcp.excluded_bundle_ids.len() > crate::MAX_MCP_EXCLUDED_BUNDLE_IDS {
            violations.push(Violation::new(
                "mcp.excluded_bundle_ids",
                "AS-CONFIG-024",
                "at most 512 bundle ids",
            ));
        }
        if self.privacy.excluded_window_title_patterns.iter().any(String::is_empty) {
            violations.push(Violation::new(
                "privacy.excluded_window_title_patterns",
                "AS-CONFIG-017",
                "a window title pattern must not be empty",
            ));
        }
        check_range(
            &mut violations,
            "retention.keep_days",
            "AS-CONFIG-018",
            "retention must be from 1 to 3650 days",
            self.retention.keep_days,
            KEEP_DAYS_RANGE,
        );
        check_range(
            &mut violations,
            "retention.max_storage_gb",
            "AS-CONFIG-019",
            "storage cap must be from 1 to 100000 gigabytes",
            self.retention.max_storage_gb,
            MAX_STORAGE_GB_RANGE,
        );
        check_range(
            &mut violations,
            "api.tcp_port",
            "AS-CONFIG-020",
            "tcp port must be from 1024 to 65535",
            self.api.tcp_port,
            TCP_PORT_RANGE,
        );
        if !crate::valid_shortcut(&self.ui.pause_shortcut) {
            violations.push(Violation::new(
                "ui.pause_shortcut",
                "AS-CONFIG-025",
                "the shortcut must be empty or like Alt+Super+P",
            ));
        }
        if !crate::valid_shortcut(&self.ui.mute_audio_shortcut) {
            violations.push(Violation::new(
                "ui.mute_audio_shortcut",
                "AS-CONFIG-026",
                "the shortcut must be empty or like Alt+Super+M",
            ));
        }
        if !self.ui.mute_audio_shortcut.is_empty()
            && self.ui.mute_audio_shortcut == self.ui.pause_shortcut
        {
            violations.push(Violation::new(
                "ui.mute_audio_shortcut",
                "AS-CONFIG-027",
                "the mute and pause shortcuts must differ",
            ));
        }
        if self.capture.enabled && !self.ui.show_menu_bar_indicator {
            violations.push(Violation::new(
                "ui.show_menu_bar_indicator",
                "AS-CONFIG-021",
                "the menu bar indicator must stay visible while recording",
            ));
        }
        self.validate_phase1(&mut violations);
        self.validate_phase2(&mut violations);
        violations
    }

    fn validate_phase1(&self, violations: &mut Vec<Violation>) {
        let audio = &self.audio;
        check_range(
            violations,
            "audio.keep_audio_days",
            "AS-CONFIG-030",
            "audio retention must be from 1 to 365 days",
            audio.keep_audio_days,
            KEEP_AUDIO_DAYS_RANGE,
        );
        if audio.keep_audio_days > self.retention.keep_days {
            violations.push(Violation::new(
                "audio.keep_audio_days",
                "AS-CONFIG-031",
                "audio cannot be kept longer than retention.keep_days",
            ));
        }
        if let Some(days) = audio.keep_transcripts_days {
            check_range(
                violations,
                "audio.keep_transcripts_days",
                "AS-CONFIG-032",
                "transcript retention must be from 1 to 3650 days",
                days,
                KEEP_DAYS_RANGE,
            );
            if days > self.retention.keep_days {
                violations.push(Violation::new(
                    "audio.keep_transcripts_days",
                    "AS-CONFIG-033",
                    "transcripts cannot be kept longer than retention.keep_days",
                ));
            }
        }
        if let AudioDevices::List(ids) = &audio.devices {
            if ids.is_empty() || !ids.iter().all(|id| valid_uid_hash(id)) {
                violations.push(Violation::new(
                    "audio.devices",
                    "AS-CONFIG-034",
                    "devices must be \"default\" or a non-empty list of 64-character uid hashes",
                ));
            }
        }
        if audio.excluded_bundle_ids_audio.iter().any(String::is_empty) {
            violations.push(Violation::new(
                "audio.excluded_bundle_ids_audio",
                "AS-CONFIG-035",
                "a bundle id must not be empty",
            ));
        }
        if audio.excluded_bundle_ids_audio.len() > MAX_AUDIO_EXCLUDED_BUNDLE_IDS {
            violations.push(Violation::new(
                "audio.excluded_bundle_ids_audio",
                "AS-CONFIG-036",
                "at most 512 bundle ids",
            ));
        }
        if !valid_language(&audio.language) {
            violations.push(Violation::new(
                "audio.language",
                "AS-CONFIG-037",
                "language must be \"auto\" or a lowercase ISO 639 code",
            ));
        }
        if !valid_model_id(&audio.stt_model) {
            violations.push(Violation::new(
                "audio.stt_model",
                "AS-CONFIG-038",
                "model id must be 1 to 128 letters, digits, or . _ - : /",
            ));
        }
        if !valid_jurisdiction(&self.consent.jurisdiction) {
            violations.push(Violation::new(
                "consent.jurisdiction",
                "AS-CONFIG-039",
                "jurisdiction must be \"unset\" or an ISO 3166 code such as US-CA",
            ));
        }
        if audio.enabled && self.consent.jurisdiction == JURISDICTION_UNSET {
            violations.push(Violation::new(
                "consent.jurisdiction",
                "AS-CONFIG-040",
                "audio cannot be enabled until a jurisdiction is chosen",
            ));
        }
        if audio.enabled && self.consent.notice_text_version < AUDIO_NOTICE_VERSION {
            violations.push(Violation::new(
                "consent.notice_text_version",
                "AS-CONFIG-041",
                "audio cannot be enabled until the consent notice is acknowledged",
            ));
        }
        if audio.enabled && !self.ui.show_menu_bar_indicator {
            violations.push(Violation::new(
                "ui.show_menu_bar_indicator",
                "AS-CONFIG-051",
                "the menu bar indicator must stay visible while audio is enabled",
            ));
        }
        if audio.enabled
            && audio.mode == AudioMode::Always
            && self.consent.always_mode_version < ALWAYS_MODE_NOTICE_VERSION
        {
            violations.push(Violation::new(
                "audio.mode",
                "AS-CONFIG-052",
                "always mode can record conversations you are not part of: confirm it first",
            ));
        }
        if audio.remember_speakers
            && self.consent.biometric_notice_version < BIOMETRIC_NOTICE_VERSION
        {
            violations.push(Violation::new(
                "consent.biometric_notice_version",
                "AS-CONFIG-050",
                "remember_speakers keeps voiceprints (biometric data): acknowledge the biometric notice first",
            ));
        }
        if !valid_model_id(&self.search.embed_model) {
            violations.push(Violation::new(
                "search.embed_model",
                "AS-CONFIG-042",
                "model id must be 1 to 128 letters, digits, or . _ - : /",
            ));
        }
        let alpha = self.search.hybrid_alpha;
        if !alpha.is_finite() || !(0.0..=1.0).contains(&alpha) {
            violations.push(Violation::new(
                "search.hybrid_alpha",
                "AS-CONFIG-043",
                "hybrid alpha must be from 0.0 to 1.0",
            ));
        }
        if !crate::phase1::MAX_VECTORS_RANGE.contains(&self.search.max_vectors) {
            violations.push(Violation::new(
                "search.max_vectors",
                "AS-CONFIG-053",
                "max vectors must be from 1000 to 50000000",
            ));
        }
        if !is_loopback_http_url(&self.llm.ollama_url) {
            violations.push(Violation::new(
                "llm.ollama_url",
                "AS-CONFIG-044",
                "ollama url must be http:// on 127.0.0.1, [::1], or localhost",
            ));
        }
        match &self.llm.model {
            Some(model) if !valid_model_id(model) => violations.push(Violation::new(
                "llm.model",
                "AS-CONFIG-045",
                "model id must be 1 to 128 letters, digits, or . _ - : /",
            )),
            None if self.llm.enabled => violations.push(Violation::new(
                "llm.model",
                "AS-CONFIG-046",
                "chat cannot be enabled until a model is chosen",
            )),
            _ => {}
        }
        match (&self.llm.model, &self.llm.model_digest) {
            (_, Some(digest)) if !crate::phase1::valid_uid_hash(digest) => {
                violations.push(Violation::new(
                    "llm.model_digest",
                    "AS-CONFIG-054",
                    "model digest must be 64 lowercase hex characters",
                ));
            }
            (None, Some(_)) => violations.push(Violation::new(
                "llm.model_digest",
                "AS-CONFIG-055",
                "a model digest needs the model it belongs to",
            )),
            (Some(_), None) if self.llm.enabled => violations.push(Violation::new(
                "llm.model_digest",
                "AS-CONFIG-056",
                "chat cannot be enabled until the model's digest is pinned",
            )),
            _ => {}
        }
        check_range(
            violations,
            "llm.max_context_tokens",
            "AS-CONFIG-047",
            "max context tokens must be from 512 to 131072",
            self.llm.max_context_tokens,
            MAX_CONTEXT_TOKENS_RANGE,
        );
        check_range(
            violations,
            "governor.pause_ml_on_battery_below",
            "AS-CONFIG-048",
            "battery threshold must be from 0 to 100 percent",
            self.governor.pause_ml_on_battery_below,
            BATTERY_PERCENT_RANGE,
        );
        check_range(
            violations,
            "governor.max_ml_cores",
            "AS-CONFIG-049",
            "max ML cores must be from 1 to 64",
            self.governor.max_ml_cores,
            MAX_ML_CORES_RANGE,
        );
    }
}

impl Settings {
    fn validate_phase2(&self, violations: &mut Vec<Violation>) {
        if self.egress.offline_mode && self.egress.update_checks {
            violations.push(Violation::new(
                "egress.update_checks",
                "AS-CONFIG-057",
                "background update checks cannot be on while Offline mode is on",
            ));
        }
        if !crate::phase2::EGRESS_BYTES_PER_HOUR_RANGE.contains(&self.egress.max_bytes_per_hour) {
            violations.push(Violation::new(
                "egress.max_bytes_per_hour",
                "AS-CONFIG-069",
                "the hourly network ceiling must be between 1 MiB and 16 GiB",
            ));
        }
        if let ProxySetting::Explicit(proxy) = &self.egress.proxy {
            if !valid_proxy_url(&proxy.url) {
                violations.push(Violation::new(
                    "egress.proxy.url",
                    "AS-CONFIG-058",
                    "the proxy must be http:// or https:// with a host and port, and no user name or password",
                ));
            }
            if proxy.no_proxy.len() > 256
                || proxy.no_proxy.iter().any(|host| !valid_host_pattern(host))
            {
                violations.push(Violation::new(
                    "egress.proxy.no_proxy",
                    "AS-CONFIG-059",
                    "no_proxy holds at most 256 host names",
                ));
            }
        }
        let cloud = &self.cloud;
        if cloud.local_only_bundle_ids.len() > MAX_LOCAL_ONLY_ENTRIES
            || cloud.local_only_bundle_ids.iter().any(|id| id.trim().is_empty() || id.len() > 255)
        {
            violations.push(Violation::new(
                "cloud.local_only_bundle_ids",
                "AS-CONFIG-060",
                "local-only apps must be non-empty ids, at most 1024 of them",
            ));
        }
        if cloud.local_only_hosts.len() > MAX_LOCAL_ONLY_ENTRIES
            || cloud.local_only_hosts.iter().any(|host| !valid_host_pattern(host))
        {
            violations.push(Violation::new(
                "cloud.local_only_hosts",
                "AS-CONFIG-061",
                "local-only sites must be host names or *.domain patterns, at most 1024 of them",
            ));
        }
        if cloud.block_list.len() > crate::phase2::MAX_BLOCK_LIST_ENTRIES
            || cloud.block_list.iter().any(|term| {
                term.trim().is_empty()
                    || term.chars().count() > crate::phase2::MAX_BLOCK_LIST_TERM_CHARS
                    || term.chars().any(char::is_control)
            })
        {
            violations.push(Violation::new(
                "cloud.block_list",
                "AS-CONFIG-070",
                "block-list terms must be 1 to 200 characters, at most 1024 of them",
            ));
        }
        check_range(
            violations,
            "cloud.monthly_budget_usd",
            "AS-CONFIG-062",
            "the monthly cloud budget must be from 0 to 100000 dollars",
            cloud.monthly_budget_usd,
            MONTHLY_BUDGET_USD_RANGE,
        );
        check_range(
            violations,
            "lenses.default_memory_mb",
            "AS-CONFIG-063",
            "lens memory must be from 16 to 512 MB",
            self.lenses.default_memory_mb,
            LENS_MEMORY_MB_RANGE,
        );
        if !LENS_FUEL_RANGE.contains(&self.lenses.default_fuel) {
            violations.push(Violation::new(
                "lenses.default_fuel",
                "AS-CONFIG-064",
                "lens fuel must be from one million to 50 billion",
            ));
        }
        check_range(
            violations,
            "lenses.max_runs_per_hour",
            "AS-CONFIG-065",
            "lens runs per hour must be from 1 to 3600",
            self.lenses.max_runs_per_hour,
            LENS_RUNS_PER_HOUR_RANGE,
        );
        check_range(
            violations,
            "lenses.suggestions_per_day",
            "AS-CONFIG-076",
            "suggestions per lens per day must be from 1 to 50",
            self.lenses.suggestions_per_day,
            LENS_SUGGESTIONS_PER_DAY_RANGE,
        );
        check_range(
            violations,
            "memory.max_suggestions_per_day",
            "AS-CONFIG-066",
            "suggestions per day must be from 1 to 50",
            self.memory.max_suggestions_per_day,
            SUGGESTIONS_PER_DAY_RANGE,
        );
        let quiet = &self.memory.quiet_hours;
        if !valid_clock_time(&quiet.start) || !valid_clock_time(&quiet.end) {
            violations.push(Violation::new(
                "memory.quiet_hours",
                "AS-CONFIG-067",
                "quiet hours must be HH:MM times",
            ));
        }
        if self.mcp.share_people && !self.mcp.share_entities {
            violations.push(Violation::new(
                "mcp.share_people",
                "AS-CONFIG-068",
                "sharing people over MCP needs share_entities on",
            ));
        }
    }
}

fn check_range(
    violations: &mut Vec<Violation>,
    field: &'static str,
    code: &'static str,
    message: &'static str,
    value: u32,
    range: RangeInclusive<u32>,
) {
    if !range.contains(&value) {
        violations.push(Violation::new(field, code, message));
    }
}
