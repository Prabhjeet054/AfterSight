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
//! - There is no setting that turns off API authentication.
//! - `settings.toml` is written by a temporary file and rename, mode `0600`.
//!
//! # Must never
//!
//! - Offer a switch that disables encryption at rest or API authentication.
//! - Accept an environment variable that removes a default exclusion.
//! - Depend on `aftersight-fs`. The daemon passes the config directory in.

#![forbid(unsafe_code)]

mod error;
mod load;
mod migrate;
mod save;
mod settings;
mod validate;

pub use error::{ConfigError, Rejection};
pub use load::{Env, LoadReport, Overrides};
pub use migrate::{Migration, Migrator, CURRENT_SCHEMA_VERSION};
pub use settings::{
    valid_shortcut, ApiSettings, CaptureSettings, McpSettings, Monitors, PrivacySettings,
    RetentionSettings, ScrubLevel, Settings, UiSettings, DEFAULT_EXCLUDED_BUNDLE_IDS,
    DEFAULT_MCP_EXCLUDED_BUNDLE_IDS, DEFAULT_OCR_PREFERRED_BUNDLE_IDS, DEFAULT_PAUSE_SHORTCUT,
    MAX_MCP_EXCLUDED_BUNDLE_IDS,
};
pub use validate::{Violation, JPEG_QUALITY_RANGE, KEEP_DAYS_RANGE, MAX_STORAGE_GB_RANGE};

#[cfg(test)]
mod tests;
