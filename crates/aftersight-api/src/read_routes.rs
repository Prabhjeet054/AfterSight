//! Read routes. Search and frame bodies are untrusted captured data.
#![allow(clippy::result_large_err)]

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use aftersight_core::{FrameId, SpeakerId};
use aftersight_crypto::{decrypt_stream, SegmentKey};
use aftersight_db::{
    DbError, FrameDetail, HitSource, HybridCursor, HybridHit, HybridPage, HybridQuery,
    HybridSnapshot, SearchCursor, SearchHit, SearchMode, SearchPage, SearchQuery, SearchSources,
};
use aftersight_fs::secure_open_read;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::FromRequestParts;
use axum::http::{header, HeaderValue, Request};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{bad_request, image_busy, internal, invalid, missing, timed_out, unavailable};
use crate::events::LiveEvent;
use crate::handlers::{health_reason, health_state};
use crate::http_util::{path_frame_id, query_first, query_map};
use crate::middleware::Caller;
use crate::state::AppState;
use crate::wire::{
    AppCount, AppList, Frame, FrameBoxes, FrameResponse, SearchPage as PageBody, TextBox,
    Untrusted, DEFAULT_LIMIT, MAX_APP, MAX_CURSOR, MAX_LIMIT, MAX_QUERY,
};

const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// Full-text search over scrubbed frame text.
///
/// Hits are ranked by relevance. `next` pages through the same query; a cursor
/// from the timeline is rejected here.
#[utoipa::path(
    get,
    path = "/v1/search",
    tag = "read",
    operation_id = "search",
    params(
        ("q" = Option<String>, Query, max_length = 512, description = "Query text. Empty matches every frame."),
        ("from" = Option<i64>, Query, description = "Inclusive start, Unix milliseconds."),
        ("to" = Option<i64>, Query, description = "Inclusive end, Unix milliseconds. Must not be before `from`."),
        ("app" = Option<String>, Query, max_length = 256, description = "Bundle id filter."),
        ("limit" = Option<i64>, Query, minimum = 1, maximum = 200, description = "Page size, per source. Default 50."),
        ("cursor" = Option<String>, Query, max_length = 512, description = "`next` from the previous page of this query, with the same `sources`."),
        ("sources" = Option<String>, Query, max_length = 32, description = "`screen`, `audio`, or `screen,audio`. Default `screen`. A token without `read_audio` always searches `screen` only, whatever it names."),
        ("mode" = Option<String>, Query, description = "`keyword`, `semantic`, or `hybrid`. Default `hybrid` when `q` is not empty. An empty `q` with no mode lists frames, as in Phase 0."),
        ("speaker" = Option<i64>, Query, minimum = 1, description = "Transcripts by this speaker. Requires `sources` to include `audio` and a `read_audio` token. Without `read_audio` the filter is ignored."),
    ),
    responses(
        (status = 200, description = "One page of hits. `mode` and `degraded` are present on a hybrid search. `transcripts` is present only when `audio` was searched.", body = PageBody),
        (status = 400, description = "A parameter is out of range, or the cursor is not from this query."),
    ),
)]
pub async fn search(state: AppState, request: Request<Body>) -> Response {
    page(&state, request, false).await
}

/// Frames in time order, newest first.
#[utoipa::path(
    get,
    path = "/v1/timeline",
    tag = "read",
    operation_id = "timeline",
    params(
        ("from" = Option<i64>, Query, description = "Inclusive start, Unix milliseconds."),
        ("to" = Option<i64>, Query, description = "Inclusive end, Unix milliseconds. Must not be before `from`."),
        ("app" = Option<String>, Query, max_length = 256, description = "Bundle id filter."),
        ("limit" = Option<i64>, Query, minimum = 1, maximum = 200, description = "Page size. Default 50."),
        ("cursor" = Option<String>, Query, max_length = 512, description = "`next` from the previous timeline page."),
    ),
    responses(
        (status = 200, description = "One page of frames.", body = PageBody),
        (status = 400, description = "A parameter is out of range, or the cursor is not a timeline cursor."),
    ),
)]
pub async fn timeline(state: AppState, request: Request<Body>) -> Response {
    page(&state, request, true).await
}

/// One frame's metadata and scrubbed text.
#[utoipa::path(
    get,
    path = "/v1/frames/{id}",
    tag = "read",
    operation_id = "getFrame",
    params(("id" = i64, Path, minimum = 1, description = "Frame id.")),
    responses(
        (status = 200, description = "The frame.", body = FrameResponse),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The frame was not found."),
    ),
)]
pub async fn frame(state: AppState, request: Request<Body>) -> Response {
    let id = match path_frame_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.reader.frame_detail(id).await {
        Ok(Some(detail)) => {
            Json(FrameResponse { untrusted: Untrusted, frame: frame_body(&detail) }).into_response()
        }
        Ok(None) => missing("the frame was not found"),
        Err(_err) => unavailable(),
    }
}

/// The stored text boxes of one frame, scrubbed (ADR 0028). The desktop
/// app's debug view draws them over the image.
#[utoipa::path(
    get,
    path = "/v1/frames/{id}/boxes",
    tag = "read",
    operation_id = "getFrameBoxes",
    params(("id" = i64, Path, minimum = 1, description = "Frame id.")),
    responses(
        (status = 200, description = "The frame's boxes.", body = FrameBoxes),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The frame was not found."),
    ),
)]
pub async fn frame_boxes(state: AppState, request: Request<Body>) -> Response {
    let id = match path_frame_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.reader.frame_detail(id).await {
        Ok(Some(_)) => {}
        Ok(None) => return missing("the frame was not found"),
        Err(_err) => return unavailable(),
    }
    match state.reader.frame_boxes(id).await {
        Ok(rows) => Json(FrameBoxes {
            untrusted: Untrusted,
            frame_id: id.as_raw(),
            boxes: rows
                .into_iter()
                .map(|row| TextBox {
                    x: row.x,
                    y: row.y,
                    w: row.w,
                    h: row.h,
                    text: row.text,
                    redacted: row.redacted,
                })
                .collect(),
        })
        .into_response(),
        Err(_err) => unavailable(),
    }
}

/// The decrypted JPEG for one frame. Audited. One request at a time per token.
#[utoipa::path(
    get,
    path = "/v1/frames/{id}/image",
    tag = "read",
    operation_id = "getFrameImage",
    params(("id" = i64, Path, minimum = 1, description = "Frame id.")),
    responses(
        (status = 200, description = "JPEG bytes, at most 20 MiB.", content_type = "image/jpeg", body = Vec<u8>),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The frame, or its image, was not found."),
        (status = 413, description = "The stored image is larger than 20 MiB."),
        (status = 429, description = "This token already has an image request in flight."),
        (status = 500, description = "The image could not be decrypted."),
    ),
)]
pub async fn frame_image(state: AppState, request: Request<Body>) -> Response {
    let Some(caller) = request.extensions().get::<Caller>().copied() else {
        return unavailable();
    };
    let id = match path_frame_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let permit = match image_permit(&state, caller.id.as_raw()) {
        Ok(permit) => permit,
        Err(response) => return response,
    };
    let detail = match state.reader.frame_detail(id).await {
        Ok(Some(detail)) => detail,
        Ok(None) => return missing("the frame was not found"),
        Err(_err) => return unavailable(),
    };
    let Some(relative) = detail.media_path.as_deref() else {
        return missing("the frame was not found");
    };
    let Some(path) = contained(&state.media_dir, relative) else {
        return missing("the frame was not found");
    };
    let opened = match state.writer.open_segment_key(detail.ts).await {
        Ok(opened) => opened,
        Err(_err) => return internal(),
    };
    let frame_id = detail.id;
    let plaintext =
        match tokio::task::spawn_blocking(move || read_image(&opened.key, frame_id, &path)).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(ImageFail::TooLarge)) => return crate::error::payload_too_large(),
            Ok(Err(ImageFail::Missing)) => return missing("the frame was not found"),
            Ok(Err(ImageFail::Read)) | Err(_) => return internal(),
        };
    drop(permit);
    let mut response = Body::from(plaintext).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    response
}

/// Every app with stored frames, and how many.
#[utoipa::path(
    get,
    path = "/v1/apps",
    tag = "read",
    operation_id = "listApps",
    responses((status = 200, description = "Apps and frame counts.", body = AppList)),
)]
pub async fn apps(state: AppState) -> Response {
    match state.reader.app_counts().await {
        Ok(apps) => Json(AppList {
            untrusted: Untrusted,
            apps: apps
                .into_iter()
                .map(|app| AppCount {
                    bundle_id: app.bundle_id,
                    name: app.name,
                    frames: app.frames,
                })
                .collect(),
        })
        .into_response(),
        Err(_err) => unavailable(),
    }
}

/// Live pipeline and health events over a websocket.
///
/// Offer the subprotocols `aftersight` and the bearer, in that order. The server
/// selects `aftersight`; the bearer is never echoed. An `Authorization` header
/// also works. Each text frame is one `LiveEvent`, starting with the current
/// `state`. Captured text is never sent. Audio and meeting events (ids,
/// times, counts, and static labels) are sent only to a `read_audio` token.
#[utoipa::path(
    get,
    path = "/v1/events",
    tag = "read",
    operation_id = "events",
    params(
        ("Sec-WebSocket-Protocol" = String, Header, description = "`aftersight, <bearer>`."),
    ),
    responses(
        (status = 101, description = "Switched to the `aftersight` websocket protocol. Messages are `LiveEvent` JSON."),
        (status = 400, description = "Not a websocket upgrade, or `aftersight` was not offered."),
    ),
)]
pub async fn events(state: AppState, request: Request<Body>) -> Response {
    if !offers_aftersight(&request) {
        return invalid("the websocket protocol is not supported");
    }
    let Some(caller) = request.extensions().get::<Caller>().copied() else {
        return unavailable();
    };
    let audio = caller.grant.permits(crate::scope::Scope::ReadAudio);
    let (mut parts, _body) = request.into_parts();
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(upgrade) => upgrade,
        Err(_rejection) => return bad_request(),
    };
    // Echo `aftersight` only. The bearer was a second offered protocol and is not selected.
    upgrade
        .protocols(["aftersight"])
        .on_upgrade(move |socket| async move { drive(socket, state, audio).await })
        .into_response()
}

#[allow(clippy::too_many_lines)]
async fn page(state: &AppState, request: Request<Body>, timeline: bool) -> Response {
    let audio_allowed = request
        .extensions()
        .get::<Caller>()
        .is_some_and(|caller| caller.grant.permits(crate::scope::Scope::ReadAudio));
    let pairs = match query_map(request.uri().query()) {
        Ok(pairs) => pairs,
        Err(response) => return response,
    };
    let sources = if timeline {
        Sources { screen: true, audio: false }
    } else {
        match Sources::parse(query_first(&pairs, "sources")) {
            // ADR 0026: without `read_audio` the search has no audio source.
            // Naming one changes nothing, so the answer is the same as a
            // plain search and says nothing about whether audio exists.
            Ok(_) if !audio_allowed => Sources { screen: true, audio: false },
            Ok(sources) => sources,
            Err(response) => return response,
        }
    };
    let q =
        if timeline { String::new() } else { query_first(&pairs, "q").unwrap_or("").to_owned() };
    if q.len() > MAX_QUERY {
        return bad_request();
    }
    let from = match optional_i64(&pairs, "from") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let to = match optional_i64(&pairs, "to") {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let (Some(from), Some(to)) = (from, to) {
        if from > to {
            return invalid("from is after to");
        }
    }
    let app = match query_first(&pairs, "app") {
        Some(value) if !value.is_empty() => {
            if value.len() > MAX_APP {
                return bad_request();
            }
            Some(value.to_owned())
        }
        _ => None,
    };
    let limit = match page_limit(&pairs) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let mode = if timeline {
        None
    } else {
        match query_first(&pairs, "mode") {
            None | Some("") => None,
            Some(value) => match SearchMode::parse(value) {
                Some(mode) => Some(mode),
                None => return invalid("mode must be keyword, semantic, or hybrid"),
            },
        }
    };
    let speaker = if timeline {
        None
    } else {
        match optional_i64(&pairs, "speaker") {
            Ok(None) => None,
            Ok(Some(id)) if id > 0 => Some(SpeakerId::from_raw(id)),
            Ok(Some(_)) | Err(_) => return bad_request(),
        }
    };
    // Empty `q` with no mode and no speaker stays the Phase 0 frame list, so
    // a client that never sends `mode` still pages every frame. Any query, or
    // an explicit mode, runs hybrid. The default mode is hybrid.
    let hybrid = !timeline && (!q.is_empty() || mode.is_some() || speaker.is_some());
    if hybrid {
        if audio_allowed && speaker.is_some() && !sources.audio {
            return invalid("speaker requires an audio source");
        }
        return hybrid_page(
            state,
            audio_allowed,
            q,
            from,
            to,
            app,
            sources,
            speaker,
            limit,
            mode,
            query_first(&pairs, "cursor"),
        )
        .await;
    }
    if sources.audio {
        return unified(state, sources, q, from, to, app, limit, query_first(&pairs, "cursor"))
            .await;
    }
    let cursor = match query_first(&pairs, "cursor") {
        Some(value) if !value.is_empty() => match decode_cursor(value, timeline) {
            Ok(cursor) => Some(cursor),
            Err(response) => return response,
        },
        _ => None,
    };
    let query = SearchQuery {
        q,
        from,
        to,
        app,
        limit,
        cursor,
        timeout: Some(aftersight_db::SEARCH_TIMEOUT),
    };
    match state.reader.search(query).await {
        Ok(page) => Json(page_body(&page)).into_response(),
        Err(DbError::Invalid) => bad_request(),
        Err(DbError::Timeout) => timed_out(),
        Err(_err) => unavailable(),
    }
}

fn page_body(page: &SearchPage) -> PageBody {
    PageBody {
        untrusted: Untrusted,
        hits: page.hits.iter().map(hit_body).collect(),
        transcripts: None,
        next: page.next.as_ref().map(encode_cursor),
        mode: None,
        degraded: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn hybrid_page(
    state: &AppState,
    audio_allowed: bool,
    q: String,
    from: Option<i64>,
    to: Option<i64>,
    app: Option<String>,
    sources: Sources,
    speaker: Option<SpeakerId>,
    limit: i64,
    mode: Option<SearchMode>,
    cursor: Option<&str>,
) -> Response {
    let cursor = match cursor {
        Some(value) if !value.is_empty() => match decode_hybrid_cursor(value) {
            Ok(cursor) => Some(cursor),
            Err(response) => return response,
        },
        _ => None,
    };
    let alpha = state.settings.get().search.hybrid_alpha;
    let alpha = if (0.0..=1.0).contains(&alpha) { alpha } else { 0.5 };
    let query = HybridQuery {
        q,
        from,
        to,
        app,
        sources: SearchSources { screen: sources.screen, audio: sources.audio },
        speaker,
        limit,
        cursor,
        mode,
        alpha,
        timeout: Some(aftersight_db::SEARCH_TIMEOUT),
    }
    .for_caller(audio_allowed);
    let asked = query.mode.unwrap_or(SearchMode::Hybrid);
    // No embedder on the request path. Hybrid without a vector is keyword-only
    // and says so; it is not an error.
    match state.reader.hybrid_search(query, None).await {
        Ok(page) => Json(hybrid_body(page, asked)).into_response(),
        Err(DbError::Invalid) => bad_request(),
        Err(DbError::Timeout) => timed_out(),
        Err(_err) => unavailable(),
    }
}

fn hybrid_body(page: HybridPage, asked: SearchMode) -> PageBody {
    let mut hits = Vec::new();
    let mut transcripts = Vec::new();
    for hit in page.hits {
        match hit.source {
            HitSource::Frame => hits.push(frame_hit(&hit)),
            HitSource::Transcript => transcripts.push(transcript_hit(&hit)),
        }
    }
    PageBody {
        untrusted: Untrusted,
        hits,
        transcripts: if transcripts.is_empty() { None } else { Some(transcripts) },
        next: page.next.as_ref().and_then(encode_hybrid_cursor),
        mode: Some(asked.as_str().to_owned()),
        degraded: page.degraded.map(|reason| reason.as_str().to_owned()),
    }
}

fn frame_hit(hit: &HybridHit) -> crate::client::SearchHit {
    crate::client::SearchHit {
        frame_id: hit.id,
        ts: hit.ts,
        app: hit.app.clone().unwrap_or_default(),
        window_title: hit.window_title.clone(),
        snippet: hit.snippet.clone(),
        rank: hit.score,
        source: Some(hit.source.as_str().to_owned()),
        matched_by: hit.matched_by.iter().map(|matched| matched.as_str().to_owned()).collect(),
    }
}

fn transcript_hit(hit: &HybridHit) -> crate::meeting_routes::TranscriptHitBody {
    crate::meeting_routes::TranscriptHitBody {
        id: hit.id,
        start_ts: hit.ts,
        end_ts: hit.end_ts.unwrap_or(hit.ts),
        meeting: hit.meeting.map(aftersight_core::MeetingId::as_raw),
        chunk: hit.audio_chunk.map(aftersight_core::AudioChunkId::as_raw),
        snippet: hit.snippet.clone(),
        rank: hit.score,
        speaker: hit.speaker.as_ref().map(|speaker| crate::meeting_routes::SpeakerRef {
            id: speaker.id.as_raw(),
            label: speaker.label.clone(),
        }),
    }
}

/// Hybrid page cursor. The score is the hex of its bits: JSON numbers drop a
/// bit of some ranks and the next page then matches nothing.
#[derive(Serialize, Deserialize)]
struct HybridCursorWire {
    k: String,
    score: String,
    ts: i64,
    src: String,
    id: i64,
    frames: i64,
    transcripts: i64,
    chunks: i64,
}

fn encode_hybrid_cursor(cursor: &HybridCursor) -> Option<String> {
    let wire = HybridCursorWire {
        k: "h".to_owned(),
        score: format!("{:x}", cursor.score.to_bits()),
        ts: cursor.ts,
        src: cursor.source.as_str().to_owned(),
        id: cursor.id,
        frames: cursor.snapshot.frames,
        transcripts: cursor.snapshot.transcripts,
        chunks: cursor.snapshot.chunks,
    };
    let bytes = serde_json::to_vec(&wire).ok()?;
    Some(URL_SAFE_NO_PAD.encode(bytes))
}

fn decode_hybrid_cursor(raw: &str) -> Result<HybridCursor, Response> {
    if raw.len() > MAX_CURSOR {
        return Err(bad_request());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| bad_request())?;
    let wire: HybridCursorWire = serde_json::from_slice(&bytes).map_err(|_| bad_request())?;
    if wire.k != "h" {
        return Err(bad_request());
    }
    let bits = u64::from_str_radix(&wire.score, 16).map_err(|_| bad_request())?;
    let score = f64::from_bits(bits);
    if !score.is_finite() {
        return Err(bad_request());
    }
    let source = match wire.src.as_str() {
        "frame" => HitSource::Frame,
        "transcript" => HitSource::Transcript,
        _ => return Err(bad_request()),
    };
    Ok(HybridCursor {
        score,
        ts: wire.ts,
        source,
        id: wire.id,
        snapshot: HybridSnapshot {
            frames: wire.frames,
            transcripts: wire.transcripts,
            chunks: wire.chunks,
        },
    })
}

/// Which stores `GET /v1/search` reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Sources {
    screen: bool,
    audio: bool,
}

impl Sources {
    /// `screen`, `audio`, or both, comma separated, each at most once. Empty
    /// or absent is screen only, for every caller.
    fn parse(raw: Option<&str>) -> Result<Self, Response> {
        let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
            return Ok(Self { screen: true, audio: false });
        };
        if raw.len() > 32 {
            return Err(bad_request());
        }
        let mut sources = Self { screen: false, audio: false };
        for part in raw.split(',') {
            let slot = match part {
                "screen" => &mut sources.screen,
                "audio" => &mut sources.audio,
                _ => return Err(invalid("sources must be screen, audio, or both")),
            };
            if *slot {
                return Err(invalid("sources must be screen, audio, or both"));
            }
            *slot = true;
        }
        Ok(sources)
    }
}

/// The cursor of a search that includes audio: each source's own cursor,
/// `null` once that source has no more pages.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UnifiedCursor {
    k: String,
    s: Option<String>,
    a: Option<String>,
}

/// A search over screen text and transcripts: each source pages by its own
/// cursor, carried together in one `next`. Each source returns up to
/// `limit`; their ranks are not comparable, so they are not interleaved.
#[allow(clippy::too_many_arguments)]
async fn unified(
    state: &AppState,
    sources: Sources,
    q: String,
    from: Option<i64>,
    to: Option<i64>,
    app: Option<String>,
    limit: i64,
    cursor: Option<&str>,
) -> Response {
    let (screen_cursor, audio_cursor, first) = match cursor.filter(|raw| !raw.is_empty()) {
        None => (None, None, true),
        Some(raw) => match decode_unified(raw, sources) {
            Ok((screen, audio)) => (screen, audio, false),
            Err(response) => return response,
        },
    };
    let mut body = PageBody {
        untrusted: Untrusted,
        hits: Vec::new(),
        transcripts: Some(Vec::new()),
        next: None,
        mode: None,
        degraded: None,
    };
    let mut screen_next = None;
    if sources.screen && (first || screen_cursor.is_some()) {
        let query = SearchQuery {
            q: q.clone(),
            from,
            to,
            app,
            limit,
            cursor: screen_cursor,
            timeout: Some(aftersight_db::SEARCH_TIMEOUT),
        };
        match state.reader.search(query).await {
            Ok(page) => {
                body.hits = page.hits.iter().map(hit_body).collect();
                screen_next = page.next.as_ref().map(encode_cursor);
            }
            Err(DbError::Invalid) => return bad_request(),
            Err(DbError::Timeout) => return timed_out(),
            Err(_err) => return unavailable(),
        }
    }
    let mut audio_next = None;
    if first || audio_cursor.is_some() {
        match crate::meeting_routes::search_audio_part(state, &q, from, to, limit, audio_cursor)
            .await
        {
            Ok((hits, next)) => {
                body.transcripts = Some(hits);
                audio_next = next.map(crate::meeting_routes::encode_transcript_cursor);
            }
            Err(response) => return response,
        }
    }
    if screen_next.is_some() || audio_next.is_some() {
        let wire = UnifiedCursor { k: "u".to_owned(), s: screen_next, a: audio_next };
        body.next = Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&wire).unwrap_or_default()));
    }
    Json(body).into_response()
}

fn decode_unified(
    raw: &str,
    sources: Sources,
) -> Result<(Option<SearchCursor>, Option<aftersight_db::TranscriptCursor>), Response> {
    if raw.len() > MAX_CURSOR {
        return Err(bad_request());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| bad_request())?;
    let wire: UnifiedCursor = serde_json::from_slice(&bytes).map_err(|_| bad_request())?;
    if wire.k != "u"
        || (wire.s.is_none() && wire.a.is_none())
        || (!sources.screen && wire.s.is_some())
    {
        return Err(bad_request());
    }
    let screen = wire.s.as_deref().map(|inner| decode_cursor(inner, false)).transpose()?;
    let audio =
        wire.a.as_deref().map(crate::meeting_routes::decode_transcript_cursor).transpose()?;
    Ok((screen, audio))
}

fn hit_body(hit: &SearchHit) -> crate::client::SearchHit {
    crate::client::SearchHit {
        frame_id: hit.frame_id.as_raw(),
        ts: hit.ts,
        app: hit.app.clone(),
        window_title: hit.window_title.clone(),
        snippet: hit.snippet.clone(),
        rank: hit.rank,
        source: None,
        matched_by: Vec::new(),
    }
}

fn frame_body(detail: &FrameDetail) -> Frame {
    Frame {
        id: detail.id.as_raw(),
        ts: detail.ts,
        app: detail.app.clone(),
        bundle_id: detail.bundle_id.clone(),
        window_title: detail.window_title.clone(),
        url: detail.url.clone(),
        text: detail.text.clone(),
        text_source: detail.text_source.clone(),
        redaction_count: detail.redaction_count,
        monitor_id: detail.monitor_id,
    }
}

fn optional_i64(pairs: &[(String, String)], name: &str) -> Result<Option<i64>, Response> {
    match query_first(pairs, name) {
        None | Some("") => Ok(None),
        Some(value) => value.parse::<i64>().map(Some).map_err(|_| bad_request()),
    }
}

fn page_limit(pairs: &[(String, String)]) -> Result<i64, Response> {
    match query_first(pairs, "limit") {
        None | Some("") => Ok(DEFAULT_LIMIT),
        Some(value) => {
            let parsed: i64 = value.parse().map_err(|_| invalid("limit is out of range"))?;
            if (1..=MAX_LIMIT).contains(&parsed) {
                Ok(parsed)
            } else {
                Err(invalid("limit is out of range"))
            }
        }
    }
}

#[derive(Deserialize)]
struct CursorWire {
    k: String,
    ts: Option<i64>,
    id: Option<i64>,
    rank: Option<RankWire>,
}

/// `bm25` is an f64. JSON numbers do not keep every bit, and a cursor that
/// drifts by one ulp makes the next page empty. Hex bits round-trip. A JSON
/// number is still accepted.
#[derive(Deserialize)]
#[serde(untagged)]
enum RankWire {
    Bits(String),
    Number(f64),
}

fn decode_cursor(raw: &str, timeline: bool) -> Result<SearchCursor, Response> {
    if raw.len() > MAX_CURSOR {
        return Err(bad_request());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| bad_request())?;
    if bytes.len() > 256 {
        return Err(bad_request());
    }
    let wire: CursorWire = serde_json::from_slice(&bytes).map_err(|_| bad_request())?;
    let id = wire.id.filter(|id| *id > 0).ok_or_else(bad_request)?;
    let frame_id = FrameId::from_raw(id);
    if timeline {
        if wire.k != "t" {
            return Err(bad_request());
        }
        let ts = wire.ts.ok_or_else(bad_request)?;
        Ok(SearchCursor::Time { ts, frame_id })
    } else {
        if wire.k != "r" {
            return Err(bad_request());
        }
        let rank = wire.rank.as_ref().ok_or_else(bad_request).and_then(rank_bits)?;
        Ok(SearchCursor::Rank { rank, frame_id })
    }
}

fn encode_cursor(cursor: &SearchCursor) -> String {
    let value = match cursor {
        SearchCursor::Time { ts, frame_id } => {
            serde_json::json!({"k": "t", "ts": ts, "id": frame_id.as_raw()})
        }
        SearchCursor::Rank { rank, frame_id } => {
            serde_json::json!({"k": "r", "rank": format!("{:x}", rank.to_bits()), "id": frame_id.as_raw()})
        }
    };
    URL_SAFE_NO_PAD.encode(value.to_string().into_bytes())
}

fn rank_bits(wire: &RankWire) -> Result<f64, Response> {
    let rank = match wire {
        RankWire::Bits(hex) => {
            let bits = u64::from_str_radix(hex, 16).map_err(|_| bad_request())?;
            f64::from_bits(bits)
        }
        RankWire::Number(rank) => *rank,
    };
    if rank.is_finite() {
        Ok(rank)
    } else {
        Err(bad_request())
    }
}

fn image_permit(state: &AppState, token: i64) -> Result<OwnedSemaphorePermit, Response> {
    let slot = {
        let mut slots = state.image_slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.entry(token).or_insert_with(|| Arc::new(Semaphore::new(1))).clone()
    };
    slot.try_acquire_owned().map_err(|_| image_busy())
}

pub(crate) fn contained(media_dir: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.contains('\\')
        || relative.contains('\0')
    {
        return None;
    }
    let relative_path = Path::new(relative);
    if relative_path.components().any(|component| !matches!(component, Component::Normal(_))) {
        return None;
    }
    Some(media_dir.join(relative_path))
}

enum ImageFail {
    Missing,
    TooLarge,
    Read,
}

fn read_image(key: &SegmentKey, frame_id: FrameId, path: &Path) -> Result<Vec<u8>, ImageFail> {
    let file = secure_open_read(path).map_err(|_| ImageFail::Missing)?;
    let len = file.metadata().map_err(|_| ImageFail::Missing)?.len();
    if len > MAX_IMAGE_BYTES {
        return Err(ImageFail::TooLarge);
    }
    let mut reader = decrypt_stream(key, frame_id, file).map_err(|_| ImageFail::Read)?;
    let mut out = Vec::new();
    let mut buf = [0_u8; 8_192];
    loop {
        let read = reader.read(&mut buf).map_err(|_| ImageFail::Read)?;
        if read == 0 {
            break;
        }
        if out.len() + read > usize::try_from(MAX_IMAGE_BYTES).unwrap_or(usize::MAX) {
            return Err(ImageFail::TooLarge);
        }
        out.extend_from_slice(&buf[..read]);
    }
    Ok(out)
}

fn offers_aftersight(request: &Request<Body>) -> bool {
    request.headers().get_all(header::SEC_WEBSOCKET_PROTOCOL).iter().any(|value| {
        value.to_str().is_ok_and(|text| {
            text.split(',').any(|part| part.trim().trim_matches('"') == "aftersight")
        })
    })
}

/// `audio`: the caller holds `read_audio`; otherwise audio and meeting
/// events are not sent, so a screen-only token cannot tell audio is on.
async fn drive(mut socket: WebSocket, state: AppState, audio: bool) {
    let mut events = state.events.subscribe();
    let mut health = state.health.clone();
    let initial = health.borrow().clone();
    if !send_state(&mut socket, &initial).await {
        return;
    }
    let mut governor = initial.governor.clone();
    if !send_governor(&mut socket, governor.as_ref()).await {
        return;
    }
    loop {
        tokio::select! {
            changed = health.changed() => {
                if changed.is_err() {
                    break;
                }
                let report = health.borrow().clone();
                if !send_state(&mut socket, &report).await {
                    break;
                }
                let changed = match (&governor, &report.governor) {
                    (Some(old), Some(new)) => !old.same_decision(new),
                    (None, None) => false,
                    _ => true,
                };
                if changed {
                    governor = report.governor.clone();
                    if !send_governor(&mut socket, governor.as_ref()).await {
                        break;
                    }
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) if event.is_audio() && !audio => {}
                    Ok(event) => {
                        if !send_json(&mut socket, &event).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn send_state(socket: &mut WebSocket, report: &aftersight_core::HealthReport) -> bool {
    let event = LiveEvent::State {
        state: health_state(report.state),
        healthy: report.healthy(),
        reasons: report.reasons.iter().copied().map(health_reason).collect(),
    };
    send_json(socket, &event).await
}

/// Sends the governor's state when there is one.
async fn send_governor(
    socket: &mut WebSocket,
    governor: Option<&aftersight_core::GovernorHealth>,
) -> bool {
    let Some(governor) = governor else {
        return true;
    };
    let event = LiveEvent::Governor { governor: crate::wire::HealthGovernor::from(governor) };
    send_json(socket, &event).await
}

async fn send_json(socket: &mut WebSocket, event: &LiveEvent) -> bool {
    let Ok(text) = serde_json::to_string(event) else {
        return false;
    };
    socket.send(Message::text(text)).await.is_ok()
}

#[cfg(test)]
mod cursor_tests {
    use aftersight_core::FrameId;
    use aftersight_db::SearchCursor;

    use super::{decode_cursor, encode_cursor};

    #[test]
    fn rank_cursors_keep_every_float_bit() {
        let rank = f64::from_bits(0xbeb0_c63a_63ec_8305);
        let cursor = SearchCursor::Rank { rank, frame_id: FrameId::from_raw(9200) };
        let decoded = decode_cursor(&encode_cursor(&cursor), false).unwrap_or_else(|_| {
            panic!("cursor");
        });
        let SearchCursor::Rank { rank: back, frame_id } = decoded else {
            panic!("time cursor");
        };
        assert_eq!(back.to_bits(), rank.to_bits());
        assert_eq!(frame_id.as_raw(), 9200);
    }
}
