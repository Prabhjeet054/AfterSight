//! Range and combination checks. Every failure is returned together.

use std::fmt;
use std::ops::RangeInclusive;

use crate::migrate::CURRENT_SCHEMA_VERSION;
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
        if self.capture.enabled && !self.ui.show_menu_bar_indicator {
            violations.push(Violation::new(
                "ui.show_menu_bar_indicator",
                "AS-CONFIG-021",
                "the menu bar indicator must stay visible while recording",
            ));
        }
        violations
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
