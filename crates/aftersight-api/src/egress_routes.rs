//! Offline mode, the kill switch, and the egress ledger (P2-11, ADR 0046).
//!
//! All admin. The ledger lists what left: purpose, host, sizes, data
//! classes, counts, the SHA-256 of the bytes sent, approval and outcome.
//! It never holds a payload, a URL path or a header value, so none can be
//! returned here.
#![allow(clippy::result_large_err)]

use axum::body::Body;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use aftersight_core::TokenId;
use aftersight_db::DbError;

use crate::error::{bad_request, invalid, json_error, payload_too_large, timed_out, unavailable};
use crate::http_util::{query_first, query_map};
use crate::middleware::Caller;
use crate::model_routes::CatalogFuture;
use crate::route::BODY_LIMIT;
use crate::state::AppState;

/// Ledger rows one call returns by default.
pub const DEFAULT_LEDGER_LIMIT: u32 = 100;
/// Most ledger rows one call returns.
pub const MAX_LEDGER_LIMIT: u32 = 1000;

/// `GET /v1/egress/status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EgressState {
    /// Offline mode: only model downloads and update checks the user
    /// started may leave.
    pub offline: bool,
    /// "Stop all network activity" is set: nothing leaves until an admin
    /// turns Offline mode off.
    pub stopped: bool,
}

/// `POST /v1/egress/offline`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EgressOfflineRequest {
    /// `true` turns Offline mode on. `false` turns it off and, when the kill
    /// switch is set, clears that too.
    pub on: bool,
}

/// Why a change was refused. `message` is a fixed sentence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgressControlError {
    /// Fixed sentence.
    pub message: &'static str,
}

/// The broker's controls. The daemon fills this; `None` makes the routes 503.
pub trait EgressControl: Send + Sync {
    /// Offline mode and the kill switch, now.
    fn status(&self) -> EgressState;
    /// Turns Offline mode on or off as the admin `actor`. Off also clears
    /// the kill switch. Audited by the broker.
    fn set_offline(
        &self,
        on: bool,
        actor: Option<TokenId>,
    ) -> CatalogFuture<'_, Result<EgressState, EgressControlError>>;
    /// Cancels every request in flight, sets the kill switch and Offline
    /// mode. Audited by the broker.
    fn panic_stop(&self, actor: Option<TokenId>) -> CatalogFuture<'_, EgressState>;
}

/// One ledger row. Never a payload, URL path or header value.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EgressLedgerEntry {
    /// Row id.
    pub id: i64,
    /// Unix milliseconds.
    pub ts: i64,
    /// `model_download`, `update_check`, `cloud_llm`, `cloud_stt` or `lens:<id>`.
    #[schema(max_length = 32)]
    pub purpose: String,
    /// Host name only.
    #[schema(max_length = 253)]
    pub host: String,
    /// Request body bytes sent.
    pub bytes_out: u64,
    /// Response bytes received.
    pub bytes_in: u64,
    /// Data-class bitmask: 1 screen text, 2 transcript, 4 entity names,
    /// 8 chat history, 16 audio, 32 lens data.
    pub data_classes: u32,
    /// Items the outbound pipeline redacted.
    pub redaction_count: u32,
    /// Names the outbound pipeline replaced with pseudonyms.
    pub pseudonym_count: u32,
    /// SHA-256 of the exact bytes sent, lowercase hex. Absent when refused
    /// before a body existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(min_length = 64, max_length = 64)]
    pub payload_sha256: Option<String>,
    /// `system`, `preview` or `grant:<id>`. Absent when refused first.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(max_length = 32)]
    pub approval: Option<String>,
    /// `ok`, `http_<code>`, `redirect`, `refused_*`, `too_large`, `timeout`,
    /// `cancelled` or `network_error`.
    #[schema(max_length = 32)]
    pub outcome: String,
    /// Sent to a cloud provider the user marked as a private gateway (a
    /// host on their own network).
    pub private_gateway: bool,
}

/// `GET /v1/egress/ledger`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EgressLedgerList {
    /// Rows in the range, oldest first. Page by passing the last `ts` as `from`.
    pub entries: Vec<EgressLedgerEntry>,
}

fn actor(request: &Request<Body>) -> Option<TokenId> {
    request.extensions().get::<Caller>().map(|caller| caller.id)
}

/// `GET /v1/egress/status`: Offline mode and the kill switch.
#[utoipa::path(
    get,
    path = "/v1/egress/status",
    tag = "egress",
    operation_id = "egressStatus",
    responses(
        (status = 200, description = "Offline mode and the kill switch.", body = EgressState),
    ),
)]
pub fn status(state: &AppState) -> Response {
    let Some(control) = state.egress.clone() else {
        return unavailable();
    };
    Json(control.status()).into_response()
}

/// `POST /v1/egress/offline`: turn Offline mode on or off.
#[utoipa::path(
    post,
    path = "/v1/egress/offline",
    tag = "egress",
    operation_id = "setEgressOffline",
    request_body = EgressOfflineRequest,
    responses(
        (status = 200, description = "The new state. Audited as `egress.offline` and by the broker as `egress.offline_on`, `egress.offline_off` or `egress.stop_cleared`.", body = EgressState),
        (status = 409, description = "The broker refused the change."),
    ),
)]
pub async fn set_offline(state: AppState, request: Request<Body>) -> Response {
    let actor = actor(&request);
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), BODY_LIMIT).await else {
        return payload_too_large();
    };
    let Ok(body) = serde_json::from_slice::<EgressOfflineRequest>(&bytes) else {
        return bad_request();
    };
    let Some(control) = state.egress.clone() else {
        return unavailable();
    };
    match control.set_offline(body.on, actor).await {
        Ok(next) => Json(next).into_response(),
        Err(error) => json_error(crate::error::ErrorCode::Conflict, error.message),
    }
}

/// `POST /v1/egress/panic-stop`: stop all network activity.
#[utoipa::path(
    post,
    path = "/v1/egress/panic-stop",
    tag = "egress",
    operation_id = "egressPanicStop",
    responses(
        (status = 200, description = "Every request in flight was cancelled; Offline mode and the kill switch are on. Turning Offline mode off reverses it. Audited as `egress.panic_stop`.", body = EgressState),
    ),
)]
pub async fn panic_stop(state: AppState, request: Request<Body>) -> Response {
    let actor = actor(&request);
    let Some(control) = state.egress.clone() else {
        return unavailable();
    };
    Json(control.panic_stop(actor).await).into_response()
}

/// `GET /v1/egress/ledger`: what left, oldest first.
#[utoipa::path(
    get,
    path = "/v1/egress/ledger",
    tag = "egress",
    operation_id = "egressLedger",
    params(
        ("from" = Option<i64>, Query, description = "Unix milliseconds, inclusive."),
        ("to" = Option<i64>, Query, description = "Unix milliseconds, inclusive."),
        ("purpose" = Option<String>, Query, description = "`model_download`, `update_check`, `cloud_llm`, `cloud_stt` or `lens:<id>`."),
        ("limit" = Option<i64>, Query, minimum = 1, maximum = 1000, description = "Rows. Default 100."),
    ),
    responses(
        (status = 200, description = "Ledger rows. Never a payload.", body = EgressLedgerList),
        (status = 400, description = "A parameter is not valid."),
    ),
)]
pub async fn ledger(state: AppState, request: Request<Body>) -> Response {
    let pairs = match query_map(request.uri().query()) {
        Ok(pairs) => pairs,
        Err(response) => return response,
    };
    let number = |name: &str| match query_first(&pairs, name) {
        None | Some("") => Ok(None),
        Some(value) => value.parse::<i64>().map(Some).map_err(|_| bad_request()),
    };
    let (from, to) = match (number("from"), number("to")) {
        (Ok(from), Ok(to)) => (from.unwrap_or(i64::MIN), to.unwrap_or(i64::MAX)),
        _ => return bad_request(),
    };
    if from > to {
        return invalid("from is after to");
    }
    let limit = match query_first(&pairs, "limit") {
        None | Some("") => DEFAULT_LEDGER_LIMIT,
        Some(value) => match value.parse::<u32>() {
            Ok(limit) if (1..=MAX_LEDGER_LIMIT).contains(&limit) => limit,
            _ => return invalid("limit is out of range"),
        },
    };
    let purpose = match query_first(&pairs, "purpose") {
        None | Some("") => None,
        Some(value) if purpose_ok(value) => Some(value.to_owned()),
        Some(_) => return invalid("purpose is not valid"),
    };
    match state.reader.egress_ledger(from, to, purpose, limit).await {
        Ok(rows) => Json(EgressLedgerList {
            entries: rows
                .into_iter()
                .map(|row| EgressLedgerEntry {
                    id: row.id,
                    ts: row.row.ts,
                    purpose: row.row.purpose,
                    host: row.row.host,
                    bytes_out: row.row.bytes_out,
                    bytes_in: row.row.bytes_in,
                    data_classes: row.row.data_classes,
                    redaction_count: row.row.redaction_count,
                    pseudonym_count: row.row.pseudonym_count,
                    payload_sha256: row.row.payload_sha256,
                    approval: row.row.approval,
                    outcome: row.row.outcome,
                    private_gateway: row.row.private_gateway,
                })
                .collect(),
        })
        .into_response(),
        Err(DbError::Invalid) => bad_request(),
        Err(DbError::Timeout) => timed_out(),
        Err(_) => unavailable(),
    }
}

fn purpose_ok(value: &str) -> bool {
    match value {
        "model_download" | "update_check" | "cloud_llm" | "cloud_stt" => true,
        _ => value.strip_prefix("lens:").is_some_and(|id| {
            !id.is_empty() && id.len() <= 19 && id.bytes().all(|b| b.is_ascii_digit())
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::purpose_ok;

    #[test]
    fn only_ledger_purposes_filter() {
        for ok in
            ["model_download", "update_check", "cloud_llm", "cloud_stt", "lens:4", "lens:1234"]
        {
            assert!(purpose_ok(ok), "{ok}");
        }
        for bad in ["", "lens:", "lens:my-lens", "lens:-5", "cloud", "x' OR 1=1", "lens:a/b"] {
            assert!(!purpose_ok(bad), "{bad}");
        }
    }
}
