//! Read routes. Search and frame bodies are untrusted captured data.
#![allow(clippy::result_large_err)]

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use aftersight_core::FrameId;
use aftersight_crypto::{decrypt_stream, SegmentKey};
use aftersight_db::{DbError, FrameDetail, SearchCursor, SearchHit, SearchPage, SearchQuery};
use aftersight_fs::secure_open_read;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::FromRequestParts;
use axum::http::{header, HeaderValue, Request};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{bad_request, image_busy, internal, invalid, missing, timed_out, unavailable};
use crate::events::LiveEvent;
use crate::handlers::{health_reason, health_state};
use crate::http_util::{path_frame_id, query_first, query_map};
use crate::middleware::Caller;
use crate::state::AppState;

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 200;
const MAX_QUERY: usize = 512;
const MAX_APP: usize = 256;
const MAX_CURSOR: usize = 512;
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// `GET /v1/search`.
pub async fn search(state: AppState, request: Request<Body>) -> Response {
    page(&state, request, false).await
}

/// `GET /v1/timeline`.
pub async fn timeline(state: AppState, request: Request<Body>) -> Response {
    page(&state, request, true).await
}

/// `GET /v1/frames/{id}`.
pub async fn frame(state: AppState, request: Request<Body>) -> Response {
    let id = match path_frame_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.reader.frame_detail(id).await {
        Ok(Some(detail)) => Json(json!({
            "untrusted": true,
            "frame": frame_json(&detail),
        }))
        .into_response(),
        Ok(None) => missing("the frame was not found"),
        Err(_err) => unavailable(),
    }
}

/// `GET /v1/frames/{id}/image`. One decrypt at a time per token.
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

/// `GET /v1/apps`.
pub async fn apps(state: AppState) -> Response {
    match state.reader.app_counts().await {
        Ok(apps) => Json(json!({
            "untrusted": true,
            "apps": apps.into_iter().map(|app| json!({
                "bundle_id": app.bundle_id,
                "name": app.name,
                "frames": app.frames,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(_err) => unavailable(),
    }
}

/// `GET /v1/events`. The token was taken from `Sec-WebSocket-Protocol`.
pub async fn events(state: AppState, request: Request<Body>) -> Response {
    if !offers_aftersight(&request) {
        return invalid("the websocket protocol is not supported");
    }
    let (mut parts, _body) = request.into_parts();
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(upgrade) => upgrade,
        Err(_rejection) => return bad_request(),
    };
    // Echo `aftersight` only. The bearer was a second offered protocol and is not selected.
    upgrade
        .protocols(["aftersight"])
        .on_upgrade(move |socket| async move { drive(socket, state).await })
        .into_response()
}

async fn page(state: &AppState, request: Request<Body>, timeline: bool) -> Response {
    let pairs = match query_map(request.uri().query()) {
        Ok(pairs) => pairs,
        Err(response) => return response,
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
        Ok(page) => Json(page_json(&page)).into_response(),
        Err(DbError::Invalid) => bad_request(),
        Err(DbError::Timeout) => timed_out(),
        Err(_err) => unavailable(),
    }
}

fn page_json(page: &SearchPage) -> serde_json::Value {
    json!({
        "untrusted": true,
        "hits": page.hits.iter().map(hit_json).collect::<Vec<_>>(),
        "next": page.next.as_ref().map(encode_cursor),
    })
}

fn hit_json(hit: &SearchHit) -> serde_json::Value {
    json!({
        "frame_id": hit.frame_id.as_raw(),
        "ts": hit.ts,
        "app": hit.app,
        "window_title": hit.window_title,
        "snippet": hit.snippet,
        "rank": hit.rank,
    })
}

fn frame_json(detail: &FrameDetail) -> serde_json::Value {
    json!({
        "id": detail.id.as_raw(),
        "ts": detail.ts,
        "app": detail.app,
        "bundle_id": detail.bundle_id,
        "window_title": detail.window_title,
        "url": detail.url,
        "text": detail.text,
        "text_source": detail.text_source,
        "redaction_count": detail.redaction_count,
        "monitor_id": detail.monitor_id,
    })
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
            json!({"k": "t", "ts": ts, "id": frame_id.as_raw()})
        }
        SearchCursor::Rank { rank, frame_id } => {
            json!({"k": "r", "rank": format!("{:x}", rank.to_bits()), "id": frame_id.as_raw()})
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

fn contained(media_dir: &Path, relative: &str) -> Option<PathBuf> {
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

async fn drive(mut socket: WebSocket, state: AppState) {
    let mut events = state.events.subscribe();
    let mut health = state.health.clone();
    let initial = health.borrow().clone();
    if !send_state(&mut socket, &initial).await {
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
            }
            event = events.recv() => {
                match event {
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
