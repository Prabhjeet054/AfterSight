//! Query and body parsing. Failures use a static error and do not echo the input.
#![allow(clippy::result_large_err)]

use aftersight_core::{FrameId, TokenId};
use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use serde::de::DeserializeOwned;

use crate::error::{bad_request, invalid, payload_too_large};
use crate::route::BODY_LIMIT;

const QUERY_LIMIT: usize = 2_048;
const VALUE_LIMIT: usize = 512;

/// Percent-decodes a query. `+` is a space. A bad escape is an error.
pub fn query_map(query: Option<&str>) -> Result<Vec<(String, String)>, Response> {
    let Some(query) = query else {
        return Ok(Vec::new());
    };
    if query.len() > QUERY_LIMIT {
        return Err(bad_request());
    }
    let mut pairs = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key).map_err(|()| bad_request())?;
        let value = percent_decode(value).map_err(|()| bad_request())?;
        if key.len() > 32 || value.len() > VALUE_LIMIT {
            return Err(bad_request());
        }
        pairs.push((key, value));
    }
    Ok(pairs)
}

/// First value for `name`.
#[must_use]
pub fn query_first<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
}

/// Positive path id for `/v1/frames/{id}` and `/v1/tokens/{id}`.
pub fn path_frame_id(path: &str) -> Result<FrameId, Response> {
    Ok(FrameId::from_raw(path_number(path, "frames")?))
}

/// Positive path id for a token.
pub fn path_token_id(path: &str) -> Result<TokenId, Response> {
    Ok(TokenId::from_raw(path_number(path, "tokens")?))
}

fn path_number(path: &str, kind: &str) -> Result<i64, Response> {
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    if parts.next() != Some("v1") || parts.next() != Some(kind) {
        return Err(invalid("the id is invalid"));
    }
    let raw = parts.next().ok_or_else(|| invalid("the id is invalid"))?;
    parse_id(raw)
}

fn parse_id(raw: &str) -> Result<i64, Response> {
    if raw.is_empty() || raw.len() > 19 || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid("the id is invalid"));
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return Err(invalid("the id is invalid"));
    }
    let id: i64 = raw.parse().map_err(|_| invalid("the id is invalid"))?;
    if id <= 0 {
        return Err(invalid("the id is invalid"));
    }
    Ok(id)
}

/// JSON body, or the default value when the body is empty.
pub async fn json_or_empty<T>(request: Request<Body>) -> Result<T, Response>
where
    T: DeserializeOwned + Default,
{
    let bytes = axum::body::to_bytes(request.into_body(), BODY_LIMIT)
        .await
        .map_err(|_| payload_too_large())?;
    if bytes.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes).map_err(|_| bad_request())
}

fn percent_decode(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(());
                }
                let high = hex(bytes[index + 1])?;
                let low = hex(bytes[index + 2])?;
                out.push((high << 4) | low);
                index += 2;
            }
            byte if byte.is_ascii() => out.push(byte),
            _ => return Err(()),
        }
        index += 1;
    }
    String::from_utf8(out).map_err(|_| ())
}

fn hex(byte: u8) -> Result<u8, ()> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(()),
    }
}
