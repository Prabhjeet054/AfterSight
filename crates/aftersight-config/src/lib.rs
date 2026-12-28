//! Typed settings, validation, and secure defaults for Aftersight.
//!
//! # Purpose
//!
//! Load, validate, and save the daemon's settings. Defaults are the private choice,
//! and unknown keys are rejected so a typo cannot silently weaken a control.
//!
//! # Invariants
//!
//! - Defaults exclude password managers and skip private browser windows.
//! - Environment and CLI overrides can only make privacy settings stricter.
//!   They cannot turn audio, chat, or semantic indexing on, and cannot set
//!   `llm.ollama_url` or the consent jurisdiction at all.
//! - Audio is off by default and cannot be on while `consent.jurisdiction` is unset,
//!   while the menu bar indicator is hidden, or in `always` mode without its
//!   confirmation. The meeting notice can be made stricter, never looser.
//! - `llm.ollama_url` is loopback only.
//! - Phase 2: Offline mode is on, no cloud provider is set, the cloud budget
//!   is zero, unsigned lenses are refused, suggestions are off, and MCP does
//!   not share people. Environment and CLI can turn Offline mode on but never
//!   off, can never set a cloud provider, and cannot turn on unsigned lenses,
//!   suggestions, or `mcp.share_people`. The proxy and per-OS key storage are
//!   file-only. Proxy environment variables (`HTTPS_PROXY`) are never read.
//! - There is no setting that turns off API authentication.
//! - `settings.toml` is written by a temporary file and rename, mode `0600`.
//!
//! # Must never
//!
//! - Offer a switch that disables encryption at rest or API authentication.
//! - Accept an environment variable that removes a default exclusion.
//! - Depend on `aftersight-fs`. The daemon passes the config directory in.

#![forbid(unsafe_code)]

mod cloud_catalog;
mod error;
mod jurisdiction;
mod load;
mod migrate;
mod phase1;
mod phase2;
mod prices;
mod save;
mod settings;
mod validate;

pub use cloud_catalog::{CloudCatalog, CloudProviderInfo, BUNDLED_CLOUD_PROVIDERS};
pub use error::{ConfigError, Rejection};
pub use jurisdiction::{
    consent_rule, jurisdiction, jurisdictions, meeting_notice, ConsentRule, Jurisdiction,
    MeetingNotice,
};
pub use load::{Env, LoadReport, Overrides};
pub use migrate::{Migration, Migrator, CURRENT_SCHEMA_VERSION};
pub use phase1::{
    is_loopback_http_url, valid_jurisdiction, valid_model_id, AudioDevices, AudioMode,
    AudioSettings, ConsentSettings, GovernorSettings, LlmProvider, LlmSettings, MeetingNoticeLevel,
    SearchSettings, SttEngine, ALWAYS_MODE_NOTICE_VERSION, AUDIO_NOTICE_VERSION,
    BIOMETRIC_NOTICE_VERSION, DEFAULT_MAX_VECTORS, DEFAULT_OLLAMA_URL, DEFAULT_STT_MODEL,
    JURISDICTION_UNSET, MAX_AUDIO_EXCLUDED_BUNDLE_IDS, MAX_VECTORS_RANGE, MEETING_NOTICE_VERSION,
};
pub use phase2::{
    valid_clock_time, valid_host_pattern, valid_proxy_url, CloudApproval, CloudLlmProvider,
    CloudSettings, CloudSttProvider, EgressSettings, EpisodeSummaries, ExplicitProxy, LensSettings,
    LinuxCaptureBackend, LinuxCaptureMode, LinuxKeystore, LinuxPlatformSettings, MemorySettings,
    OsNotifications, PlatformSettings, ProxyOff, ProxySetting, QuietHours, VisionSettings,
    WindowsAutostart, WindowsCaptureMode, WindowsPlatformSettings, DEFAULT_EGRESS_BYTES_PER_HOUR,
    DEFAULT_LENS_FUEL, DEFAULT_LENS_MEMORY_MB, DEFAULT_LOCAL_ONLY_BUNDLE_IDS,
    DEFAULT_LOCAL_ONLY_HOSTS, EGRESS_BYTES_PER_HOUR_RANGE, MAX_BLOCK_LIST_ENTRIES,
    MAX_BLOCK_LIST_TERM_CHARS, MAX_LOCAL_ONLY_ENTRIES,
};
pub use prices::{
    Price, PriceError, PriceTable, SttPrice, BUNDLED_PRICES, MAX_PRICES_BYTES, MAX_USD_PER_MINUTE,
    MAX_USD_PER_MTOK, PRICES_FILE,
};
pub use settings::{
    valid_shortcut, ApiSettings, CaptureSettings, McpSettings, Monitors, PrivacySettings,
    RetentionSettings, ScrubLevel, Settings, UiSettings, DEFAULT_EXCLUDED_BUNDLE_IDS,
    DEFAULT_MCP_EXCLUDED_BUNDLE_IDS, DEFAULT_MUTE_AUDIO_SHORTCUT, DEFAULT_OCR_PREFERRED_BUNDLE_IDS,
    DEFAULT_PAUSE_SHORTCUT, LINUX_DEFAULT_EXCLUDED_APPS, MAX_MCP_EXCLUDED_BUNDLE_IDS,
    WINDOWS_DEFAULT_EXCLUDED_IMAGES,
};
pub use validate::{
    Violation, JPEG_QUALITY_RANGE, KEEP_AUDIO_DAYS_RANGE, KEEP_DAYS_RANGE, MAX_STORAGE_GB_RANGE,
};

#[cfg(test)]
mod tests;
