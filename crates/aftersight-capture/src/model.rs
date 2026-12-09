//! Triggers, snapshots, and image buffers. `Debug` omits captured text.

use std::fmt;
use std::time::Duration;

use aftersight_config::ScrubLevel;

/// How long a burst of triggers is folded into one capture.
pub const COALESCE_WINDOW: Duration = Duration::from_millis(300);

/// Why a trigger fired.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TriggerKind {
    /// The frontmost application changed.
    AppSwitch,
    /// The focused window or its title changed.
    WindowFocus,
    /// The idle interval elapsed while the user was active.
    Idle,
    /// A person or an agent asked for a capture.
    Manual,
}

/// One capture request before coalescing.
///
/// `monitor_id` `None` means every configured monitor. Idle triggers use that.
/// `Debug` prints the kind, the time, and whether a monitor was named.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Trigger {
    /// What caused this request.
    pub kind: TriggerKind,
    /// UTC Unix milliseconds from the capture clock.
    pub ts: i64,
    /// One monitor, or every monitor when absent.
    pub monitor_id: Option<i64>,
}

impl fmt::Debug for Trigger {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Trigger")
            .field("kind", &self.kind)
            .field("ts", &self.ts)
            .field("monitor", &self.monitor_id.is_some())
            .finish()
    }
}

impl Trigger {
    /// A trigger for every configured monitor.
    #[must_use]
    pub const fn all(kind: TriggerKind, ts: i64) -> Self {
        Self { kind, ts, monitor_id: None }
    }

    /// A trigger for one monitor.
    #[must_use]
    pub const fn one(kind: TriggerKind, ts: i64, monitor_id: i64) -> Self {
        Self { kind, ts, monitor_id: Some(monitor_id) }
    }
}

/// A display the backend can capture.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Monitor {
    /// Stable id stored on the frame row.
    pub id: i64,
    /// Backend name. Not logged by the pipeline.
    pub name: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// One OCR observation. `Debug` prints the length, not the characters.
///
/// The box is normalized to the image, origin at the top left, `y` growing
/// downward. Phase 1 stores the box. The pipeline concatenates `text` in
/// reading order until then.
#[derive(Clone)]
pub struct TextBlock {
    /// Recognized characters.
    pub text: String,
    /// Left edge, 0 through 1.
    pub x: f32,
    /// Top edge, 0 through 1.
    pub y: f32,
    /// Width, 0 through 1.
    pub width: f32,
    /// Height, 0 through 1.
    pub height: f32,
}

impl TextBlock {
    /// A block with an empty box. Tests and accessibility joins use this.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into(), x: 0.0, y: 0.0, width: 0.0, height: 0.0 }
    }
}

/// Orders blocks as a reader would: top to bottom, then left to right.
///
/// Observations whose tops fall in the same 2% band are one line.
pub fn sort_reading_order(blocks: &mut [TextBlock]) {
    blocks.sort_by(|left, right| {
        line_band(left.y).cmp(&line_band(right.y)).then_with(|| left.x.total_cmp(&right.x))
    });
}

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn line_band(y: f32) -> i32 {
    let scaled = (y.clamp(0.0, 1.0) * 50.0).round();
    if !scaled.is_finite() {
        return i32::MAX;
    }
    let whole = scaled as i64;
    i32::try_from(whole).unwrap_or(i32::MAX)
}

impl fmt::Debug for TextBlock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TextBlock")
            .field("chars", &self.text.chars().count())
            .finish_non_exhaustive()
    }
}

/// Accessibility snapshot for the focused window.
///
/// `Debug` prints flags and counts. It does not print the title, URL, app
/// name, or text.
#[derive(Clone)]
pub struct AxSnapshot {
    /// Bundle id, used for the exclusion list.
    pub bundle_id: String,
    /// Display name stored with the app row.
    pub app_name: String,
    /// Window title, before scrubbing.
    pub window_title: Option<String>,
    /// Browser address, when the tree exposes one.
    pub url: Option<String>,
    /// Visible text nodes. Password values are never included.
    pub text_nodes: Vec<String>,
    /// A secure field is focused. The gate drops the frame before any pixels.
    pub contains_secure_field: bool,
    /// A private or incognito window.
    pub is_private_window: bool,
    /// The walk stopped at its depth, node, character, or time limit.
    pub truncated: bool,
}

impl fmt::Debug for AxSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AxSnapshot")
            .field("nodes", &self.text_nodes.len())
            .field("secure", &self.contains_secure_field)
            .field("private", &self.is_private_window)
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

impl AxSnapshot {
    /// True when every node is empty. OCR is the fallback for that window.
    #[must_use]
    pub fn text_is_empty(&self) -> bool {
        self.text_nodes.iter().all(|node| node.trim().is_empty())
    }
}

/// Borrowed pixels for OCR. The buffer belongs to the pool.
#[derive(Clone, Copy)]
pub struct Image<'a> {
    /// Packed RGBA, 4 bytes per pixel, top to bottom.
    pub rgba: &'a [u8],
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// Deadlines and privacy knobs for one running pipeline.
///
/// Times are per stage. A slow OCR call does not spend the accessibility budget.
#[derive(Clone, Debug)]
pub struct PipelineConfig {
    /// Minimum milliseconds between grabs of the same monitor. Zero disables the limit.
    pub min_interval_ms: u64,
    /// Burst window. Triggers that arrive inside this window become one attempt.
    pub coalesce: Duration,
    /// Bundle ids that are never grabbed.
    pub excluded_bundles: Vec<String>,
    /// Glob patterns matched against the window title.
    pub excluded_title_globs: Vec<String>,
    /// Bundle ids whose text comes from OCR even when the tree has text.
    pub ocr_preferred: Vec<String>,
    /// Drop private and incognito windows.
    pub skip_private: bool,
    /// Drop frames while the screen is locked.
    pub pause_on_lock: bool,
    /// When false, every trigger is skipped.
    pub enabled: bool,
    /// Scrubber strictness.
    pub scrub_level: ScrubLevel,
    /// JPEG quality passed to the encoder, 30 through 95.
    pub jpeg_quality: u8,
    /// Accessibility walk deadline.
    pub ax_deadline: Duration,
    /// Screen grab deadline.
    pub grab_deadline: Duration,
    /// OCR deadline. The worker pool is two threads.
    pub ocr_deadline: Duration,
    /// Scrub deadline.
    pub scrub_deadline: Duration,
    /// JPEG and seal deadline.
    pub encode_deadline: Duration,
    /// Database accept deadline.
    pub persist_deadline: Duration,
}

impl PipelineConfig {
    /// Deadlines from the architecture: accessibility 300 ms, grab 2 s, OCR 3 s.
    #[must_use]
    pub fn from_settings(settings: &aftersight_config::Settings) -> Self {
        Self {
            min_interval_ms: u64::from(settings.capture.min_interval_ms),
            coalesce: COALESCE_WINDOW,
            excluded_bundles: settings.privacy.excluded_bundle_ids.clone(),
            excluded_title_globs: settings.privacy.excluded_window_title_patterns.clone(),
            ocr_preferred: settings.privacy.ocr_preferred_bundle_ids.clone(),
            skip_private: settings.privacy.skip_private_browsing,
            pause_on_lock: settings.privacy.pause_on_screen_lock,
            enabled: settings.capture.enabled,
            scrub_level: settings.privacy.scrub_level,
            jpeg_quality: u8::try_from(settings.capture.jpeg_quality).unwrap_or(80),
            ax_deadline: Duration::from_millis(300),
            grab_deadline: Duration::from_secs(2),
            ocr_deadline: Duration::from_secs(3),
            scrub_deadline: Duration::from_millis(100),
            encode_deadline: Duration::from_secs(1),
            persist_deadline: Duration::from_secs(5),
        }
    }
}

/// FNV-1a over text nodes, without allocating the joined string.
#[must_use]
pub fn hash_text(nodes: &[String]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for node in nodes {
        for byte in node.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Joins text nodes with newlines, stopping at `100_000` characters.
#[must_use]
pub fn join_text(nodes: &[String]) -> String {
    let mut out = String::new();
    let mut chars = 0_usize;
    for (index, node) in nodes.iter().enumerate() {
        if index > 0 && chars < 100_000 {
            out.push('\n');
            chars += 1;
        }
        for ch in node.chars() {
            if chars >= 100_000 {
                return out;
            }
            out.push(ch);
            chars += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{sort_reading_order, TextBlock};

    fn block(text: &str, x: f32, y: f32) -> TextBlock {
        TextBlock { text: text.to_owned(), x, y, width: 0.1, height: 0.02 }
    }

    #[test]
    fn reading_order_is_top_to_bottom_then_left_to_right() {
        let mut blocks =
            vec![block("right", 0.6, 0.10), block("lower", 0.1, 0.40), block("left", 0.1, 0.105)];
        sort_reading_order(&mut blocks);
        let text: Vec<&str> = blocks.iter().map(|block| block.text.as_str()).collect();
        assert_eq!(text, ["left", "right", "lower"]);
    }
}
