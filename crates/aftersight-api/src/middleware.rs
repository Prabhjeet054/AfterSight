//! Auth, TCP defenses, limits, audit, and response headers.

use std::net::SocketAddr;
use std::time::Duration;

use aftersight_core::TokenId;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

use crate::error::{
    bad_request, forbidden, misdirected, origin_rejected, payload_too_large, timed_out,
    too_many_requests, unauthorized, unavailable, unsupported_media,
};
use crate::route::{find_route, RouteId, RouteSpec, BODY_LIMIT};
use crate::scope::Grant;
use crate::state::AppState;
use zeroize::Zeroize;

use crate::token::{bearer_header, mac_matches, parse_token, token_hmac};

/// How the connection arrived. TCP defenses apply only to [`Transport::Tcp`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transport {
    /// Unix domain socket. The peer uid was checked before HTTP started.
    Unix,
    /// `127.0.0.1` only. `port` is the bound port.
    Tcp {
        /// Bound port, used for the Host check.
        port: u16,
    },
}

/// Authenticated caller stored on the request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Caller {
    /// Token row.
    pub id: TokenId,
    /// The scopes of the token that passed the HMAC check.
    pub grant: Grant,
}

const TAURI_ORIGINS: &[&str] = &["tauri://localhost", "https://tauri.localhost"];
const EMPTY_MAC: [u8; 32] = [0_u8; 32];
/// Shared bucket for ping and for credentials that did not authenticate.
const ANONYMOUS_RATE_KEY: i64 = 0;

/// `Cache-Control`, `X-Content-Type-Options`, and `Content-Security-Policy`.
pub async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'"));
    response
}

/// Rewrites a framework 413 into the API error JSON.
pub async fn map_payload_errors(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return payload_too_large();
    }
    response
}

/// Host, Origin, and content type for TCP. Unix sockets skip this.
pub async fn tcp_defenses(request: Request, next: Next) -> Response {
    if let Some(Transport::Tcp { port }) = request.extensions().get::<Transport>().copied() {
        if let Some(response) = reject_tcp(&request, port) {
            return response;
        }
    }
    next.run(request).await
}

/// Per-route deadline. Search is 5 seconds. Everything else is 10.
pub async fn time_limit(request: Request, next: Next) -> Response {
    let limit = request_timeout(&request);
    match tokio::time::timeout(limit, next.run(request)).await {
        Ok(response) => response,
        Err(_elapsed) => timed_out(),
    }
}

/// Bearer check, scope check, and the per-token rate limit.
pub async fn authorize(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    if query_has_token(request.uri().query()) {
        return bad_request();
    }
    let spec = matched(&request);
    if local_bootstrap(&request, spec) {
        if state.limiter.check_key(&ANONYMOUS_RATE_KEY).is_err() {
            return too_many_requests();
        }
        return next.run(request).await;
    }
    let header_token =
        authorization(&request).and_then(|value| bearer_header(&value).map(ToOwned::to_owned));
    let ws_token = if spec.is_some_and(|route| route.id == RouteId::Events) {
        websocket_bearer(&request)
    } else {
        None
    };
    let owned = header_token.or(ws_token);
    let credential = owned.as_deref();
    let parsed = credential.and_then(parse_token);
    if spec.is_some_and(|route| route.scope.is_none()) {
        if state.limiter.check_key(&ANONYMOUS_RATE_KEY).is_err() {
            return too_many_requests();
        }
        return next.run(request).await;
    }
    let lookup = parsed.as_ref().map_or(TokenId::from_raw(i64::MAX), |token| token.id);
    let row = match state.reader.api_token(lookup).await {
        Ok(row) => row,
        Err(_err) => return unavailable(),
    };
    let message = credential.unwrap_or("");
    let mut expected = match token_hmac(&state.token_key, message.as_bytes()) {
        Ok(mac) => mac,
        Err(_err) => return unavailable(),
    };
    let stored = row.as_ref().map_or(EMPTY_MAC.as_slice(), |token| token.hmac_hash.as_slice());
    let matches = mac_matches(&expected, stored);
    expected.zeroize();
    let authenticated = parsed.as_ref().is_some_and(|token| {
        row.as_ref().is_some_and(|stored| {
            matches
                && stored.revoked_at.is_none()
                && Grant::parse(&stored.scope).map(Grant::primary) == Some(token.scope)
                && stored.id == token.id
        })
    });
    if !authenticated {
        if state.limiter.check_key(&ANONYMOUS_RATE_KEY).is_err() {
            return too_many_requests();
        }
        return unauthorized();
    }
    // `authenticated` is true only when `parsed` and the stored grant are `Some`.
    let parsed = parsed.expect("a passing check has a parsed token");
    let grant = row
        .as_ref()
        .and_then(|stored| Grant::parse(&stored.scope))
        .expect("a passing check has a stored grant");
    let caller = Caller { id: parsed.id, grant };
    if state.limiter.check_key(&caller.id.as_raw()).is_err() {
        return stamp(too_many_requests(), caller);
    }
    let _ = state.writer.touch_token(caller.id, state.clock.now_ms()).await;
    if let Some(route) = spec {
        if let Some(needed) = route.scope {
            if !caller.grant.permits(needed) {
                return stamp(forbidden(), caller);
            }
            // MCP clients get read-only tokens: `read`, optionally with
            // `read_audio` (ADR 0026), never control or admin.
            if route.id.is_mcp() && !caller.grant.is_read_only() {
                return stamp(forbidden(), caller);
            }
        }
    }
    request.extensions_mut().insert(caller);
    stamp(next.run(request).await, caller)
}

fn stamp(mut response: Response, caller: Caller) -> Response {
    response.extensions_mut().insert(caller);
    response
}

/// Writes an audit row for control, admin, and frame-image requests.
///
/// This runs outside authorization so a scope refusal is recorded. The actor is
/// the caller authorization stamped onto the response.
pub async fn audit(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let spec = matched(&request).filter(|route| route.audit.is_some());
    let target = audit_target(request.uri().path());
    let response = next.run(request).await;
    let Some(route) = spec else {
        return response;
    };
    let Some(action) = route.audit else {
        return response;
    };
    let caller = response.extensions().get::<Caller>().copied();
    let result = audit_result(response.status());
    if state
        .writer
        .append_chained_audit(
            state.clock.now_ms(),
            caller.map(|caller| caller.id),
            action,
            target.as_deref(),
            result,
        )
        .await
        .is_err()
    {
        return unavailable();
    }
    response
}

fn matched(request: &Request) -> Option<&'static RouteSpec> {
    request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|path| find_route(request.method(), path.as_str()))
}

/// Token create and CLI session: a same-uid peer on the Unix socket needs no bearer.
fn local_bootstrap(request: &Request, spec: Option<&RouteSpec>) -> bool {
    spec.is_some_and(|route| matches!(route.id, RouteId::CreateToken | RouteId::Session))
        && matches!(request.extensions().get::<Transport>(), Some(Transport::Unix))
        && authorization(request).is_none()
}

fn query_has_token(query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    query.split('&').any(|pair| {
        let key = pair.split('=').next().unwrap_or("").trim();
        key.eq_ignore_ascii_case("token")
    })
}

/// A bearer offered as a websocket subprotocol. `aftersight` is the selected protocol.
fn websocket_bearer(request: &Request) -> Option<String> {
    let mut found = None;
    for value in request.headers().get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for part in text.split(',') {
            let part = part.trim().trim_matches('"');
            if part.is_empty() || part == "aftersight" {
                continue;
            }
            if parse_token(part).is_some() {
                found = Some(part.to_owned());
            }
        }
    }
    found
}

fn authorization(request: &Request) -> Option<String> {
    let mut values = request.headers().get_all(header::AUTHORIZATION).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    first.to_str().ok().map(str::to_owned)
}

fn request_timeout(request: &Request) -> Duration {
    matched(request).map_or(crate::route::REQUEST_TIMEOUT, |route| route.timeout)
}

fn reject_tcp(request: &Request, port: u16) -> Option<Response> {
    let host = request.headers().get(header::HOST).and_then(|value| value.to_str().ok());
    let Some(host) = host else {
        return Some(misdirected());
    };
    if !host_allowed(host.trim(), port) {
        return Some(misdirected());
    }
    if let Some(origin) =
        request.headers().get(header::ORIGIN).and_then(|value| value.to_str().ok())
    {
        if !TAURI_ORIGINS.contains(&origin) {
            return Some(origin_rejected());
        }
    }
    if content_type_rejected(request) {
        return Some(unsupported_media());
    }
    if content_length_rejected(request) {
        return Some(payload_too_large());
    }
    None
}

/// True when `host` is exactly `127.0.0.1:<port>` or `localhost:<port>`.
#[must_use]
pub fn host_allowed(host: &str, port: u16) -> bool {
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

fn content_type_rejected(request: &Request) -> bool {
    let method = request.method();
    let header = request.headers().get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok());
    let needs_json = matches!(*method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE);
    match header {
        Some(value) => !json_content_type(value),
        None => needs_json,
    }
}

fn json_content_type(value: &str) -> bool {
    value.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json")
}

fn content_length_rejected(request: &Request) -> bool {
    let Some(value) = request.headers().get(header::CONTENT_LENGTH) else {
        return false;
    };
    let Ok(text) = value.to_str() else {
        return true;
    };
    let Ok(length) = text.trim().parse::<usize>() else {
        return true;
    };
    length > BODY_LIMIT
}

fn audit_result(status: StatusCode) -> &'static str {
    if status.is_success() {
        "ok"
    } else if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        "denied"
    } else {
        "error"
    }
}

fn audit_target(path: &str) -> Option<String> {
    path.split('/').find_map(|part| {
        if part.is_empty() || part.len() > 19 || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            None
        } else {
            Some(part.to_owned())
        }
    })
}

/// Refuses any address other than `127.0.0.1:<port>`.
///
/// `0.0.0.0`, IPv6, and `::` fail. Settings have no bind-host field, so those
/// addresses cannot be selected from the config file either.
///
/// # Errors
///
/// [`aftersight_core::CoreError`] when `addr` is not IPv4 loopback `127.0.0.1`.
pub fn require_loopback(addr: SocketAddr) -> Result<(), aftersight_core::CoreError> {
    match addr {
        SocketAddr::V4(v4) if *v4.ip() == std::net::Ipv4Addr::LOCALHOST => Ok(()),
        _ => Err(aftersight_core::CoreError::config("the api tcp listener must be 127.0.0.1")),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use super::{host_allowed, require_loopback};

    #[test]
    fn only_the_two_local_hosts_pass_and_unspecified_addresses_do_not_bind() {
        assert!(host_allowed("127.0.0.1:47821", 47_821));
        assert!(host_allowed("localhost:47821", 47_821));
        assert!(!host_allowed("evil.com:47821", 47_821));
        assert!(!host_allowed("127.0.0.1:1", 47_821));
        assert!(!host_allowed("[::1]:47821", 47_821));
        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 47_821));
        assert!(require_loopback(loopback).is_ok());
        assert!(require_loopback(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 1))).is_err());
        assert!(require_loopback(SocketAddr::from((Ipv4Addr::new(8, 8, 8, 8), 1))).is_err());
        let v6: SocketAddr = "[::]:47821".parse().expect("v6");
        assert!(require_loopback(v6).is_err());
        let v6_loop: SocketAddr = "[::1]:47821".parse().expect("v6");
        assert!(require_loopback(v6_loop).is_err());
    }
}
