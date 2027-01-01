//! Limits that are always on (ADR 0050 decision 4).

use std::time::Duration;

use aftersight_config::LensSettings;

/// How often the engine's epoch advances while a lens runs.
pub const EPOCH_TICK: Duration = Duration::from_millis(10);

/// Default wall-clock limit for one invocation.
pub const DEFAULT_WALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest wall-clock limit any lens may have.
pub const MAX_WALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Shortest wall-clock limit (a smaller value is raised to this).
pub const MIN_WALL_TIMEOUT: Duration = Duration::from_millis(50);

/// Largest per-lens memory cap the settings allow, MiB (the schema maximum).
pub const MAX_MEMORY_MB: u32 = 512;

/// Smallest per-lens memory cap, MiB (the schema minimum).
pub const MIN_MEMORY_MB: u32 = 16;

/// Most core instances one lens may create.
pub const MAX_INSTANCES: usize = 32;

/// Most tables one lens may create.
pub const MAX_TABLES: usize = 16;

/// Most linear memories one lens may create.
pub const MAX_MEMORIES: usize = 4;

/// Most elements in one table.
pub const MAX_TABLE_ELEMENTS: usize = 100_000;

/// Largest suggestion body, bytes.
pub const SUGGESTION_BODY_MAX: usize = 4 * 1024;

/// Largest suggestion title, bytes.
pub const SUGGESTION_TITLE_MAX: usize = 200;

/// Suggestions one run may emit; later emits get `rate-limited`. The
/// per-lens daily limit (`lenses.suggestions_per_day`, default 5) applies on
/// top (P2-17).
pub const SUGGESTIONS_PER_RUN_MAX: u32 = 16;

/// How long a lens suggestion is kept before it expires (ADR 0054: 30 days).
pub const SUGGESTION_TTL_MS: i64 = 30 * 86_400_000;

/// Most sources one suggestion or storage value may cite.
pub const MAX_SOURCES: usize = 64;

/// Largest storage value, bytes.
pub const STORAGE_VALUE_MAX: usize = 64 * 1024;

/// Longest storage key, bytes (the table's CHECK).
pub const STORAGE_KEY_MAX: usize = 256;

/// Storage quota per lens: keys plus values, bytes.
pub const STORAGE_QUOTA: u64 = 10 * 1024 * 1024;

/// Most keys one `storage.list` returns.
pub const STORAGE_LIST_MAX: usize = 1_000;

/// Longest log message kept, bytes (cut on a character boundary).
pub const LOG_MESSAGE_MAX: usize = 512;

/// Most bytes one `wasi:random` call may ask for.
pub const RANDOM_BYTES_MAX: u64 = 64 * 1024;

/// Most host calls in one invocation.
pub const MAX_HOST_CALLS: u32 = 10_000;

/// Most items one query call returns (hits, segments, meetings, entities,
/// episodes), P2-17.
pub const QUERY_ITEMS_MAX: usize = 50;

/// Most search hits returned to a lens.
pub const SEARCH_HITS_MAX: usize = QUERY_ITEMS_MAX;

/// Most entities, episodes, meetings or transcript segments in one call.
pub const LIST_MAX: usize = QUERY_ITEMS_MAX;

/// Most text bytes one query (or `llm.ask`) call returns.
pub const QUERY_CALL_TEXT_MAX: usize = 16 * 1024;

/// Most text bytes one run reads through query and `llm.ask`; later calls
/// get `rate-limited`.
pub const QUERY_RUN_TEXT_MAX: usize = 1024 * 1024;

/// Longest search query, bytes.
pub const QUERY_TEXT_MAX: usize = 1_024;

/// Longest `llm.ask` question, bytes.
pub const LLM_QUESTION_MAX: usize = 2 * 1024;

/// Largest egress request body, bytes.
pub const EGRESS_BODY_MAX: usize = 64 * 1024;

/// Largest egress response body handed to a lens, bytes (the broker's
/// `Purpose::Lens` response limit is the same).
pub const EGRESS_RESPONSE_MAX: usize = 256 * 1024;

/// Request headers a lens may set (lowercase). Everything else, including
/// `authorization` and cookies, gets `invalid-input`.
pub const EGRESS_HEADERS_ALLOWED: [&str; 2] = ["accept", "content-type"];

/// Most request headers, and longest header name and value, bytes.
pub const EGRESS_HEADERS_MAX: usize = 32;
/// Longest header name.
pub const EGRESS_HEADER_NAME_MAX: usize = 128;
/// Longest header value.
pub const EGRESS_HEADER_VALUE_MAX: usize = 4 * 1024;
/// Longest request path.
pub const EGRESS_PATH_MAX: usize = 2 * 1024;

/// Limits for one lens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LensLimits {
    /// Linear memory cap across all of the lens's memories, bytes.
    pub memory_bytes: usize,
    /// Fuel per invocation.
    pub fuel: u64,
    /// Wall-clock limit per invocation.
    pub wall_timeout: Duration,
    /// Most invocations per hour.
    pub max_runs_per_hour: u32,
}

impl Default for LensLimits {
    fn default() -> Self {
        Self::from_settings(&LensSettings::default())
    }
}

impl LensLimits {
    /// From `[lenses]` settings, clamped to the schema's bounds.
    #[must_use]
    pub fn from_settings(settings: &LensSettings) -> Self {
        let mb = settings.default_memory_mb.clamp(MIN_MEMORY_MB, MAX_MEMORY_MB);
        Self {
            memory_bytes: usize::try_from(mb).unwrap_or(64) * 1024 * 1024,
            fuel: settings.default_fuel.clamp(1_000_000, 50_000_000_000),
            wall_timeout: DEFAULT_WALL_TIMEOUT,
            max_runs_per_hour: settings.max_runs_per_hour.clamp(1, 3_600),
        }
    }

    /// The same limits with another wall-clock limit, clamped to
    /// [`MIN_WALL_TIMEOUT`]..=[`MAX_WALL_TIMEOUT`].
    #[must_use]
    pub fn with_wall_timeout(mut self, timeout: Duration) -> Self {
        self.wall_timeout = timeout.clamp(MIN_WALL_TIMEOUT, MAX_WALL_TIMEOUT);
        self
    }

    /// The same limits with another memory cap, clamped to the settings'
    /// bounds.
    #[must_use]
    pub fn with_memory_mb(mut self, mb: u32) -> Self {
        let mb = mb.clamp(MIN_MEMORY_MB, MAX_MEMORY_MB);
        self.memory_bytes = usize::try_from(mb).unwrap_or(64) * 1024 * 1024;
        self
    }

    /// The same limits with another fuel budget.
    #[must_use]
    pub fn with_fuel(mut self, fuel: u64) -> Self {
        self.fuel = fuel.max(1);
        self
    }
}
