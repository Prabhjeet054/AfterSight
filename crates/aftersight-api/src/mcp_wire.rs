//! Request and response bodies of the `/v1/mcp/*` routes that `aftersight mcp` calls.
//!
//! Every response carries `untrusted: true`: titles, snippets, and text were
//! captured from the screen and were scrubbed twice (at capture, and again at
//! the scrub level in force when the route answered). Apps in
//! `mcp.excluded_bundle_ids` never appear.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::wire::Untrusted;

/// Most hits `POST /v1/mcp/search` returns.
pub const MCP_MAX_LIMIT: u32 = 20;
/// Hits returned when `limit` is absent.
pub const MCP_DEFAULT_LIMIT: u32 = 10;
/// Window used when a call names neither end: the last 24 hours.
pub const MCP_DEFAULT_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Longest window one call may cover: 30 days.
pub const MCP_MAX_WINDOW_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Longest frame text `POST /v1/mcp/frame-text` returns, in UTF-8 bytes.
pub const MCP_MAX_TEXT_BYTES: usize = 8 * 1024;
/// Longest window `POST /v1/mcp/recent-activity` covers, in minutes.
pub const MCP_MAX_MINUTES: u32 = 240;
/// Most apps an activity or app list returns.
pub const MCP_MAX_APPS: usize = 100;
/// Most window titles per app when `include_titles` is set.
pub const MCP_MAX_TITLES: usize = 5;
/// Longest query, in bytes.
pub const MCP_MAX_QUERY: usize = 512;
/// Longest app filter, in bytes.
pub const MCP_MAX_APP: usize = 256;

/// `POST /v1/mcp/search`.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpSearchRequest {
    /// Full-text query.
    #[schema(min_length = 1, max_length = 512)]
    pub query: String,
    /// Inclusive start, Unix milliseconds. Default: 24 hours before `until`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    /// Inclusive end, Unix milliseconds. Default: now. A window over 30 days is
    /// clamped to the 30 days that end at `until`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    /// Bundle id or display name filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(min_length = 1, max_length = 256)]
    pub app: Option<String>,
    /// Most hits. Default 10. Values above 20 are clamped to 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(minimum = 1)]
    pub limit: Option<u32>,
}

/// The time window a response covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpWindow {
    /// Inclusive start, Unix milliseconds.
    pub since: i64,
    /// Inclusive end, Unix milliseconds.
    pub until: i64,
}

/// One search hit.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpHit {
    /// Frame id. Pass it to `POST /v1/mcp/frame-text`.
    #[schema(minimum = 1)]
    pub frame_id: i64,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// App display name.
    pub app: String,
    /// App bundle id.
    pub bundle_id: String,
    /// Window title, scrubbed.
    #[schema(required = true)]
    pub window_title: Option<String>,
    /// Text around the match, scrubbed.
    pub snippet: String,
}

/// `POST /v1/mcp/search`.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpSearchResult {
    /// Always true.
    pub untrusted: Untrusted,
    /// The window searched.
    pub window: McpWindow,
    /// Best matches first.
    #[schema(max_items = 20)]
    pub hits: Vec<McpHit>,
}

/// `POST /v1/mcp/frame-text`.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpFrameTextRequest {
    /// Frame id from a search hit.
    #[schema(minimum = 1)]
    pub frame_id: i64,
}

/// `POST /v1/mcp/frame-text`.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpFrameText {
    /// Always true.
    pub untrusted: Untrusted,
    /// Frame id.
    #[schema(minimum = 1)]
    pub frame_id: i64,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// App display name.
    pub app: String,
    /// App bundle id.
    pub bundle_id: String,
    /// Window title, scrubbed.
    #[schema(required = true)]
    pub window_title: Option<String>,
    /// Page URL with query and fragment removed, scrubbed.
    #[schema(required = true)]
    pub url: Option<String>,
    /// Frame text, scrubbed, at most 8 KiB.
    #[schema(max_length = 8192)]
    pub text: String,
    /// True when `text` was cut at 8 KiB.
    pub truncated: bool,
}

/// `POST /v1/mcp/recent-activity`.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpActivityRequest {
    /// How far back from now, in minutes.
    #[schema(minimum = 1, maximum = 240)]
    pub minutes: u32,
    /// Add each app's most recent window titles. Off by default: the summary
    /// carries no captured text unless asked.
    #[serde(default)]
    pub include_titles: bool,
}

/// A window title and the latest frame that carried it.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpTitle {
    /// The latest frame with this title.
    #[schema(minimum = 1)]
    pub frame_id: i64,
    /// That frame's capture time.
    pub ts: i64,
    /// Window title, scrubbed.
    pub title: String,
}

/// One app's activity in the window.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpAppActivity {
    /// App display name.
    pub app: String,
    /// App bundle id.
    pub bundle_id: String,
    /// Frames captured.
    pub frames: i64,
    /// Distinct minutes with at least one frame.
    pub active_minutes: i64,
    /// First frame in the window, Unix milliseconds.
    pub first_ts: i64,
    /// Last frame in the window, Unix milliseconds.
    pub last_ts: i64,
    /// Most recent titles, newest first. Empty unless `include_titles`.
    #[schema(max_items = 5)]
    pub titles: Vec<McpTitle>,
}

/// `POST /v1/mcp/recent-activity`.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpActivity {
    /// Always true.
    pub untrusted: Untrusted,
    /// The window summarized.
    pub window: McpWindow,
    /// Most recently used first.
    #[schema(max_items = 100)]
    pub apps: Vec<McpAppActivity>,
}

/// `POST /v1/mcp/apps`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpAppsRequest {
    /// Inclusive start, Unix milliseconds. Default: 24 hours ago. More than 30
    /// days ago is clamped to 30 days ago.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
}

/// One app seen in the window.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpAppEntry {
    /// App display name.
    pub app: String,
    /// App bundle id.
    pub bundle_id: String,
    /// Frames captured in the window.
    pub frames: i64,
    /// Last frame, Unix milliseconds.
    pub last_ts: i64,
}

/// `POST /v1/mcp/apps`.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpApps {
    /// Always true.
    pub untrusted: Untrusted,
    /// The window listed.
    pub window: McpWindow,
    /// Most recently used first.
    #[schema(max_items = 100)]
    pub apps: Vec<McpAppEntry>,
}
