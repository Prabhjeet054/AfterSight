//! Types the CLI may construct. This module does not open a socket or a database.

use serde::{Deserialize, Serialize};

/// A search the CLI sends. Captured text in the response is untrusted data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchQuery {
    /// Query string. Empty lists the timeline.
    pub q: String,
    /// Inclusive start, Unix milliseconds.
    pub from: Option<i64>,
    /// Inclusive end, Unix milliseconds.
    pub to: Option<i64>,
    /// Bundle id filter.
    pub app: Option<String>,
    /// Page size.
    pub limit: u32,
    /// Opaque cursor from the previous page.
    pub cursor: Option<String>,
}

/// One search hit. `window_title` and `snippet` are scrubbed captured text.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    /// Frame id.
    pub frame_id: i64,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// App display name.
    pub app: String,
    /// Scrubbed window title.
    pub window_title: Option<String>,
    /// Scrubbed snippet.
    pub snippet: String,
    /// Rank from the search index.
    pub rank: f64,
}

/// Frame metadata. Text fields are scrubbed captured data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FrameMeta {
    /// Frame id.
    pub id: i64,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// Scrubbed window title.
    pub window_title: Option<String>,
    /// Scrubbed URL.
    pub url: Option<String>,
    /// Scrubbed text.
    pub text: String,
}

/// A token as listed. The bearer secret is not included.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenSummary {
    /// Row id.
    pub id: i64,
    /// Label.
    pub name: String,
    /// `read`, `control`, or `admin`.
    pub scope: String,
    /// When the token was created, Unix milliseconds.
    pub created_at: i64,
    /// Last successful use, Unix milliseconds.
    pub last_used_at: Option<i64>,
}
