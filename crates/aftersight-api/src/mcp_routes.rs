//! `/v1/mcp/*`: the read-only routes behind `aftersight mcp`.
//!
//! The middleware lets only an exactly read-scoped token through. Each handler:
//!
//! - bounds the time window (24 hours by default, 30 days at most);
//! - drops apps listed in `mcp.excluded_bundle_ids`, and answers an excluded
//!   frame exactly as a missing one;
//! - normalizes every captured string as the chat engine does before a
//!   prompt (NFKC; zero-width, bidirectional, Unicode-tag, variation-selector
//!   and other hidden characters removed; Prompt 22), because what these
//!   routes return goes into an AI client's prompt; the stored text is not
//!   changed;
//! - scrubs every captured string again at the scrub level in force now, in
//!   case it is stricter than when the frame was stored;
//! - writes an `mcp.<tool>` audit row with a hash of the arguments and the
//!   result count before it answers. No row, no answer.
#![allow(clippy::result_large_err)]

use std::future::Future;

use aftersight_config::{ScrubLevel, Settings};
use aftersight_core::FrameId;
use aftersight_db::{DbError, SearchQuery};
use aftersight_scrub::{scrub, scrub_url};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::{bad_request, invalid, missing, payload_too_large, timed_out, unavailable};
use crate::mcp_wire::{
    McpActivity, McpActivityRequest, McpAppActivity, McpAppEntry, McpApps, McpAppsRequest,
    McpFrameText, McpFrameTextRequest, McpHit, McpSearchRequest, McpSearchResult, McpTitle,
    McpWindow, MCP_DEFAULT_LIMIT, MCP_DEFAULT_WINDOW_MS, MCP_MAX_APP, MCP_MAX_APPS, MCP_MAX_LIMIT,
    MCP_MAX_QUERY, MCP_MAX_TEXT_BYTES, MCP_MAX_TITLES, MCP_MAX_WINDOW_MS,
};
use crate::middleware::Caller;
use crate::route::{RouteId, BODY_LIMIT};
use crate::state::AppState;
use crate::wire::Untrusted;

/// Search pages read to fill `limit` after excluded apps are dropped.
const SEARCH_PAGES: usize = 4;
/// Hits per search page.
const SEARCH_PAGE: i64 = 50;
/// Hex characters of the argument hash kept in the audit row (128 bits).
const ARGS_HASH_HEX: usize = 32;

/// The audit action an MCP route writes.
#[must_use]
pub const fn audit_action(id: RouteId) -> Option<&'static str> {
    match id {
        RouteId::McpSearch => Some("mcp.search_history"),
        RouteId::McpFrameText => Some("mcp.get_frame_text"),
        RouteId::McpRecentActivity => Some("mcp.recent_activity"),
        RouteId::McpApps => Some("mcp.list_apps"),
        _ => None,
    }
}

/// Full-text search for `search_history`.
#[utoipa::path(
    post,
    path = "/v1/mcp/search",
    tag = "mcp",
    operation_id = "mcpSearch",
    request_body = McpSearchRequest,
    responses(
        (status = 200, description = "Up to `limit` hits. Excluded apps are not among them.", body = McpSearchResult),
        (status = 400, description = "The body is invalid or the window is reversed. A window over 30 days is clamped, not refused."),
    ),
)]
pub async fn search(state: AppState, request: Request<Body>) -> Response {
    audited(state, request, RouteId::McpSearch, run_search).await
}

/// One frame's scrubbed text for `get_frame_text`.
#[utoipa::path(
    post,
    path = "/v1/mcp/frame-text",
    tag = "mcp",
    operation_id = "mcpFrameText",
    request_body = McpFrameTextRequest,
    responses(
        (status = 200, description = "The frame's text, cut at 8 KiB.", body = McpFrameText),
        (status = 400, description = "The body is invalid."),
        (status = 404, description = "The frame does not exist, or its app is excluded from MCP."),
    ),
)]
pub async fn frame_text(state: AppState, request: Request<Body>) -> Response {
    audited(state, request, RouteId::McpFrameText, run_frame_text).await
}

/// App and time summary for `recent_activity`.
#[utoipa::path(
    post,
    path = "/v1/mcp/recent-activity",
    tag = "mcp",
    operation_id = "mcpRecentActivity",
    request_body = McpActivityRequest,
    responses(
        (status = 200, description = "Apps used in the window, most recent first.", body = McpActivity),
        (status = 400, description = "The body is invalid, or `minutes` is outside 1 to 240."),
    ),
)]
pub async fn recent_activity(state: AppState, request: Request<Body>) -> Response {
    audited(state, request, RouteId::McpRecentActivity, run_activity).await
}

/// Apps seen since a time, for `list_apps`.
#[utoipa::path(
    post,
    path = "/v1/mcp/apps",
    tag = "mcp",
    operation_id = "mcpApps",
    request_body = McpAppsRequest,
    responses(
        (status = 200, description = "Apps seen in the window, most recent first.", body = McpApps),
        (status = 400, description = "The body is invalid or `since` is in the future. A `since` more than 30 days ago is clamped."),
    ),
)]
pub async fn apps(state: AppState, request: Request<Body>) -> Response {
    audited(state, request, RouteId::McpApps, run_apps).await
}

/// What a handler produced: the response and how many results it carries.
type Outcome = Result<(Response, usize), Response>;

/// Parses the body, runs `work`, and audits the call before answering.
async fn audited<Req, F, Fut>(
    state: AppState,
    request: Request<Body>,
    id: RouteId,
    work: F,
) -> Response
where
    Req: DeserializeOwned + Serialize,
    F: FnOnce(AppState, Req) -> Fut,
    Fut: Future<Output = Outcome>,
{
    let action = audit_action(id).unwrap_or("mcp.unknown");
    let actor = request.extensions().get::<Caller>().map(|caller| caller.id);
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), BODY_LIMIT).await else {
        return payload_too_large();
    };
    let parsed: Option<Req> =
        if bytes.is_empty() { None } else { serde_json::from_slice(&bytes).ok() };
    let Some(args) = parsed else {
        return record(&state, actor, action, &args_hash(&bytes), 0, "invalid", bad_request())
            .await;
    };
    // The parsed arguments, re-serialized, so spacing and key order do not
    // change the hash of the same call.
    let canonical = serde_json::to_vec(&args).unwrap_or_else(|_| bytes.to_vec());
    let hash = args_hash(&canonical);
    match work(state.clone(), args).await {
        Ok((response, count)) => record(&state, actor, action, &hash, count, "ok", response).await,
        Err(response) => {
            let result = match response.status() {
                StatusCode::BAD_REQUEST => "invalid",
                StatusCode::NOT_FOUND => "missing",
                _ => "error",
            };
            record(&state, actor, action, &hash, 0, result, response).await
        }
    }
}

async fn record(
    state: &AppState,
    actor: Option<aftersight_core::TokenId>,
    action: &str,
    hash: &str,
    count: usize,
    result: &str,
    response: Response,
) -> Response {
    let target = format!("args={hash} results={count}");
    match state
        .writer
        .append_chained_audit(state.clock.now_ms(), actor, action, Some(&target), result)
        .await
    {
        Ok(_) => response,
        // Captured text is never returned without its audit row.
        Err(_err) => unavailable(),
    }
}

fn args_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(ARGS_HASH_HEX);
    for byte in digest.iter().take(ARGS_HASH_HEX / 2) {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    hex
}

/// `since..=until`, with the defaults. A window longer than 30 days is
/// clamped to the 30 days that end at `until`; the response reports the
/// window actually searched.
fn window(now: i64, since: Option<i64>, until: Option<i64>) -> Result<McpWindow, Response> {
    let until = until.unwrap_or(now);
    let since = since.unwrap_or_else(|| until.saturating_sub(MCP_DEFAULT_WINDOW_MS));
    if since > until {
        return Err(invalid("since is after until"));
    }
    Ok(McpWindow { since: since.max(until.saturating_sub(MCP_MAX_WINDOW_MS)), until })
}

/// A second scrub at the level in force now.
struct Rescrub {
    level: ScrubLevel,
}

impl Rescrub {
    fn new(settings: &Settings) -> Self {
        Self { level: settings.privacy.scrub_level }
    }

    fn text(&self, value: &str) -> String {
        scrub(&aftersight_llm::ask::normalize(value), self.level).text
    }

    fn optional(&self, value: Option<&str>) -> Option<String> {
        value.map(|value| self.text(value))
    }

    fn url(&self, value: Option<&str>) -> Option<String> {
        value.map(|value| self.text(&scrub_url(value)))
    }
}

/// The longest prefix of `text` that fits in `max` bytes and ends on a char boundary.
fn truncate(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn db_failure(err: DbError) -> Response {
    match err {
        DbError::Invalid => bad_request(),
        DbError::Timeout => timed_out(),
        _ => unavailable(),
    }
}

async fn run_search(state: AppState, args: McpSearchRequest) -> Outcome {
    let query = args.query.trim();
    if query.is_empty() || args.query.len() > MCP_MAX_QUERY {
        return Err(invalid("query must be 1 to 512 bytes"));
    }
    let app = match args.app.as_deref() {
        Some(app) if app.is_empty() || app.len() > MCP_MAX_APP => {
            return Err(invalid("app must be 1 to 256 bytes"));
        }
        other => other.map(str::to_owned),
    };
    // Above 20 is clamped to 20; 0 is refused.
    let limit = args.limit.unwrap_or(MCP_DEFAULT_LIMIT).min(MCP_MAX_LIMIT);
    if limit == 0 {
        return Err(invalid("limit must be at least 1"));
    }
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let window = window(state.clock.now_ms(), args.since, args.until)?;
    let settings = state.settings.get();
    let rescrub = Rescrub::new(&settings);
    let mut hits = Vec::with_capacity(limit);
    let mut cursor = None;
    for _ in 0..SEARCH_PAGES {
        let page = state
            .reader
            .search(SearchQuery {
                q: query.to_owned(),
                from: Some(window.since),
                to: Some(window.until),
                app: app.clone(),
                limit: SEARCH_PAGE,
                cursor,
                timeout: Some(aftersight_db::SEARCH_TIMEOUT),
            })
            .await
            .map_err(db_failure)?;
        for hit in page.hits.iter().filter(|hit| !settings.mcp.excludes(&hit.bundle_id)) {
            if hits.len() == limit {
                break;
            }
            hits.push(McpHit {
                frame_id: hit.frame_id.as_raw(),
                ts: hit.ts,
                app: rescrub.text(&hit.app),
                bundle_id: hit.bundle_id.clone(),
                window_title: rescrub.optional(hit.window_title.as_deref()),
                snippet: rescrub.text(&hit.snippet),
            });
        }
        cursor = page.next;
        if hits.len() == limit || cursor.is_none() {
            break;
        }
    }
    let count = hits.len();
    Ok((Json(McpSearchResult { untrusted: Untrusted, window, hits }).into_response(), count))
}

async fn run_frame_text(state: AppState, args: McpFrameTextRequest) -> Outcome {
    if args.frame_id < 1 {
        return Err(invalid("frame_id must be positive"));
    }
    let detail = match state.reader.frame_detail(FrameId::from_raw(args.frame_id)).await {
        Ok(Some(detail)) => detail,
        Ok(None) => return Err(missing("the frame was not found")),
        Err(err) => return Err(db_failure(err)),
    };
    let settings = state.settings.get();
    // The same answer as a frame that does not exist.
    if settings.mcp.excludes(&detail.bundle_id) {
        return Err(missing("the frame was not found"));
    }
    let rescrub = Rescrub::new(&settings);
    let scrubbed = rescrub.text(&detail.text);
    let (text, truncated) = truncate(&scrubbed, MCP_MAX_TEXT_BYTES);
    let body = McpFrameText {
        untrusted: Untrusted,
        frame_id: detail.id.as_raw(),
        ts: detail.ts,
        app: rescrub.text(&detail.app),
        bundle_id: detail.bundle_id.clone(),
        window_title: rescrub.optional(detail.window_title.as_deref()),
        url: rescrub.url(detail.url.as_deref()),
        text: text.to_owned(),
        truncated,
    };
    Ok((Json(body).into_response(), 1))
}

async fn run_activity(state: AppState, args: McpActivityRequest) -> Outcome {
    if !(1..=crate::mcp_wire::MCP_MAX_MINUTES).contains(&args.minutes) {
        return Err(invalid("minutes must be 1 to 240"));
    }
    let now = state.clock.now_ms();
    let window = McpWindow { since: now - i64::from(args.minutes) * 60_000, until: now };
    let settings = state.settings.get();
    let rescrub = Rescrub::new(&settings);
    let rows = activity_rows(&state, window).await?;
    let mut apps = Vec::new();
    for row in rows.into_iter().filter(|row| !settings.mcp.excludes(&row.bundle_id)) {
        if apps.len() == MCP_MAX_APPS {
            break;
        }
        let titles = if args.include_titles {
            state
                .reader
                .recent_titles(row.bundle_id.clone(), window.since, window.until, titles_limit())
                .await
                .map_err(db_failure)?
                .into_iter()
                .map(|title| McpTitle {
                    frame_id: title.frame_id.as_raw(),
                    ts: title.ts,
                    title: rescrub.text(&title.title),
                })
                .collect()
        } else {
            Vec::new()
        };
        apps.push(McpAppActivity {
            app: rescrub.text(&row.name),
            bundle_id: row.bundle_id,
            frames: row.frames,
            active_minutes: row.active_minutes,
            first_ts: row.first_ts,
            last_ts: row.last_ts,
            titles,
        });
    }
    let count = apps.len();
    Ok((Json(McpActivity { untrusted: Untrusted, window, apps }).into_response(), count))
}

async fn run_apps(state: AppState, args: McpAppsRequest) -> Outcome {
    let now = state.clock.now_ms();
    if args.since.is_some_and(|since| since > now) {
        return Err(invalid("since is in the future"));
    }
    let window = window(now, args.since, None)?;
    let settings = state.settings.get();
    let rescrub = Rescrub::new(&settings);
    let rows = activity_rows(&state, window).await?;
    let apps: Vec<McpAppEntry> = rows
        .into_iter()
        .filter(|row| !settings.mcp.excludes(&row.bundle_id))
        .take(MCP_MAX_APPS)
        .map(|row| McpAppEntry {
            app: rescrub.text(&row.name),
            bundle_id: row.bundle_id,
            frames: row.frames,
            last_ts: row.last_ts,
        })
        .collect();
    let count = apps.len();
    Ok((Json(McpApps { untrusted: Untrusted, window, apps }).into_response(), count))
}

/// Every app in the window. Exclusions are applied by the caller, so the
/// excluded ones are read too; the list is bounded by the number of apps.
async fn activity_rows(
    state: &AppState,
    window: McpWindow,
) -> Result<Vec<aftersight_db::AppActivity>, Response> {
    let excluded = state.settings.get().mcp.excluded_bundle_ids.len();
    let limit = i64::try_from(MCP_MAX_APPS + excluded).unwrap_or(i64::MAX);
    state.reader.app_activity(window.since, window.until, limit).await.map_err(db_failure)
}

fn titles_limit() -> i64 {
    i64::try_from(MCP_MAX_TITLES).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{args_hash, truncate, window, MCP_DEFAULT_WINDOW_MS, MCP_MAX_WINDOW_MS};

    #[test]
    fn the_window_defaults_to_a_day_and_caps_at_thirty() {
        let now = 1_000_000_000_000;
        let day = window(now, None, None).expect("default");
        assert_eq!((day.since, day.until), (now - MCP_DEFAULT_WINDOW_MS, now));
        let until = now - 5_000;
        let ended = window(now, None, Some(until)).expect("until only");
        assert_eq!((ended.since, ended.until), (until - MCP_DEFAULT_WINDOW_MS, until));
        let month = window(now, Some(now - MCP_MAX_WINDOW_MS), None).expect("30 days");
        assert_eq!(month.since, now - MCP_MAX_WINDOW_MS);
        let year = window(now, Some(now - 365 * 86_400_000), None).expect("a year");
        assert_eq!((year.since, year.until), (now - MCP_MAX_WINDOW_MS, now), "clamped");
        let old = window(now, Some(0), Some(now - 1_000)).expect("explicit");
        assert_eq!(old.since, now - 1_000 - MCP_MAX_WINDOW_MS);
        assert!(window(now, Some(now), Some(now - 1)).is_err());
    }

    #[test]
    fn truncation_keeps_whole_characters() {
        let text = "aé".repeat(10);
        let (cut, truncated) = truncate(&text, 4);
        assert_eq!(cut, "aéa");
        assert!(truncated);
        assert_eq!(truncate("short", 8), ("short", false));
    }

    #[test]
    fn the_args_hash_is_128_bits_of_hex() {
        let hash = args_hash(b"{\"query\":\"x\"}");
        assert_eq!(hash.len(), 32);
        assert!(hash.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(hash, args_hash(b"{\"query\":\"y\"}"));
    }
}
