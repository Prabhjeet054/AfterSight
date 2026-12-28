//! The cloud request preview, standing grants and the monthly budget
//! (P2-12, ADR 0047).
//!
//! - `GET /v1/previews`, `GET /v1/previews/{id}`, `POST
//!   /v1/previews/{id}/trim`: what is waiting and exactly what it would
//!   send. Admin.
//! - `POST /v1/previews/{id}/approve` and `/cancel`: the user's decision.
//!   Admin, and only the desktop app's own bearer: a script with an admin
//!   token cannot approve what it asked to send. Approval names the SHA-256
//!   of the bytes shown, so it approves exactly those.
//! - `GET /v1/cloud/grants`, `POST /v1/cloud/grants` (desktop app only),
//!   `DELETE /v1/cloud/grants/{id}` (any admin: revoking only narrows).
//! - `GET /v1/cloud/budget`: this month's estimated spend and the budget.
#![allow(clippy::result_large_err)]

use axum::body::Body;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use aftersight_core::TokenId;

use crate::error::{
    bad_request, forbidden, invalid, json_error, missing, payload_too_large, unavailable, ErrorCode,
};
use crate::middleware::Caller;
use crate::model_routes::CatalogFuture;
use crate::route::BODY_LIMIT;
use crate::state::AppState;

/// Most items one trim or approval may remove.
pub const MAX_REMOVED_ITEMS: usize = 256;
/// Longest a grant may last: 30 days, in milliseconds.
pub const MAX_GRANT_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// One context item in a preview.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewItemView {
    /// Number within the request. Pass it in `removed_items`.
    pub id: u32,
    /// `screen`, `transcript`, `entity`, `user` or `assistant`.
    #[schema(max_length = 16)]
    pub kind: String,
    /// Bytes of its text as sent.
    pub bytes: u64,
    /// Items redacted in it.
    pub redactions: u32,
    /// Pseudonym tokens in it.
    pub pseudonyms: u32,
    /// Data-class bitmask.
    pub data_classes: u32,
}

/// A cloud request waiting for the user: exactly what it would send.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewView {
    /// Preview id.
    pub id: u64,
    /// `cloud_llm`, `cloud_stt` or `lens:<id>`.
    #[schema(max_length = 32)]
    pub purpose: String,
    /// What it is for.
    #[schema(max_length = 200)]
    pub description: String,
    /// Who receives it.
    #[schema(max_length = 200)]
    pub provider: String,
    /// The exact bytes that will be sent, after scrubbing and
    /// pseudonymization. Names appear as tokens such as `[PERSON_12345678]`.
    pub payload_text: String,
    /// SHA-256 of `payload_text`, lowercase hex. Approval names it.
    #[schema(min_length = 64, max_length = 64)]
    pub payload_sha256: String,
    /// Data-class bitmask: 1 screen text, 2 transcript, 4 entity names,
    /// 8 chat history.
    pub data_classes: u32,
    /// The context items in the request.
    pub items: Vec<PreviewItemView>,
    /// Items redacted.
    pub redaction_count: u32,
    /// Distinct pseudonym tokens.
    pub pseudonym_count: u32,
    /// `payload_text` length in bytes.
    pub size: u64,
    /// Estimated cost, in micro-dollars.
    pub est_cost_micro_usd: u64,
    /// Unix milliseconds when it is cancelled unanswered.
    pub expires_at: i64,
}

/// Sizes only: never the payload.
impl std::fmt::Debug for PreviewView {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreviewView")
            .field("id", &self.id)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// `GET /v1/previews`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewList {
    /// Waiting previews, oldest first.
    pub ids: Vec<u64>,
}

/// `POST /v1/previews/{id}/trim`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewTrimRequest {
    /// Items to take out.
    #[schema(max_items = 256)]
    pub removed_items: Vec<u32>,
}

/// `POST /v1/previews/{id}/approve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewApproveRequest {
    /// Items to take out before sending. Empty sends everything.
    #[serde(default)]
    #[schema(max_items = 256)]
    pub removed_items: Vec<u32>,
    /// `payload_sha256` of the preview shown for this choice (from `GET` or
    /// `trim`). Anything else is refused.
    #[schema(min_length = 64, max_length = 64)]
    pub payload_sha256: String,
}

/// The decision was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewDecided {
    /// `true` when the request was approved, `false` when cancelled.
    pub approved: bool,
}

/// One standing grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrantView {
    /// Grant id.
    pub id: i64,
    /// `cloud_llm`, `cloud_stt` or `lens:<id>`.
    #[schema(max_length = 32)]
    pub purpose: String,
    /// The provider, for cloud purposes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<i64>,
    /// Data classes it covers. A transcript (2) is covered only when named.
    pub data_classes: u32,
    /// Requests allowed.
    pub max_requests: u32,
    /// Bytes allowed.
    pub max_bytes: u64,
    /// Requests used.
    pub used_requests: u32,
    /// Bytes used.
    pub used_bytes: u64,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds; at most 30 days after `created_at`.
    pub expires_at: i64,
    /// Unix milliseconds, when revoked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
}

/// `GET /v1/cloud/grants`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrantList {
    /// Every grant, oldest first.
    pub grants: Vec<GrantView>,
}

/// `POST /v1/cloud/grants`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrantCreateRequest {
    /// `cloud_llm`, `cloud_stt` or `lens:<id>`.
    #[schema(max_length = 32)]
    pub purpose: String,
    /// The provider, for cloud purposes; absent for a lens.
    #[serde(default)]
    pub provider_id: Option<i64>,
    /// Data classes it covers (1, 2, 4, 8, 32). At least one.
    pub data_classes: u32,
    /// Requests allowed, at least 1.
    #[schema(minimum = 1)]
    pub max_requests: u32,
    /// Bytes allowed, at least 1.
    #[schema(minimum = 1)]
    pub max_bytes: u64,
    /// How long it lasts, in milliseconds: at most 30 days.
    #[schema(minimum = 1, maximum = 2_592_000_000_i64)]
    pub expires_in_ms: i64,
}

/// `DELETE /v1/cloud/grants/{id}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrantRevoked {
    /// `false` when it was already revoked.
    pub revoked: bool,
}

/// `GET /v1/cloud/budget`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudBudget {
    /// `yyyymm`, UTC.
    pub month: u32,
    /// Estimated spend so far, in micro-dollars.
    pub spent_micro_usd: u64,
    /// `cloud.monthly_budget_usd` in micro-dollars. 0 refuses every cloud
    /// request.
    pub limit_micro_usd: u64,
}

/// Why a preview or grant action failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudApprovalError {
    /// No such preview or grant (or it already resolved).
    Missing,
    /// The hash is not that of the bytes for this choice.
    Mismatch,
    /// A field is not valid. Fixed sentence.
    Invalid(&'static str),
    /// The store or the broker is not available.
    Unavailable,
}

/// The daemon's preview, grant and budget state. `None` makes the routes 503.
pub trait CloudApprovals: Send + Sync {
    /// Waiting previews, oldest first.
    fn pending(&self) -> Vec<u64>;
    /// A waiting preview without `removed` items.
    ///
    /// # Errors
    ///
    /// [`CloudApprovalError::Missing`] or an invalid removal.
    fn preview(&self, id: u64, removed: &[u32]) -> Result<PreviewView, CloudApprovalError>;
    /// Approves a waiting preview as `actor`. Audited by the broker.
    fn approve(
        &self,
        id: u64,
        removed: Vec<u32>,
        payload_sha256: String,
        actor: Option<TokenId>,
    ) -> CatalogFuture<'_, Result<(), CloudApprovalError>>;
    /// Cancels a waiting preview as `actor`. Audited by the broker.
    fn cancel(
        &self,
        id: u64,
        actor: Option<TokenId>,
    ) -> CatalogFuture<'_, Result<(), CloudApprovalError>>;
    /// Every grant.
    fn grants(&self) -> CatalogFuture<'_, Result<Vec<GrantView>, CloudApprovalError>>;
    /// Creates a grant (already checked to come from the desktop app).
    fn create_grant(
        &self,
        request: GrantCreateRequest,
    ) -> CatalogFuture<'_, Result<GrantView, CloudApprovalError>>;
    /// Revokes a grant now.
    fn revoke_grant(&self, id: i64) -> CatalogFuture<'_, Result<bool, CloudApprovalError>>;
    /// This month's spend and the budget.
    fn budget(&self) -> CatalogFuture<'_, Result<CloudBudget, CloudApprovalError>>;
}

fn caller(request: &Request<Body>) -> Option<TokenId> {
    request.extensions().get::<Caller>().map(|caller| caller.id)
}

/// True when the request carries the desktop app's own admin bearer.
fn from_desktop(state: &AppState, request: &Request<Body>) -> bool {
    let Some(id) = caller(request) else { return false };
    state
        .sessions
        .desktop()
        .and_then(crate::token::parse_token)
        .is_some_and(|parsed| parsed.id == id)
}

fn failure(error: CloudApprovalError) -> Response {
    match error {
        CloudApprovalError::Missing => missing("no such preview or grant"),
        CloudApprovalError::Mismatch => {
            json_error(ErrorCode::Conflict, "the hash is not that of the bytes shown")
        }
        CloudApprovalError::Invalid(message) => invalid(message),
        CloudApprovalError::Unavailable => unavailable(),
    }
}

/// The id after `/v1/<a>/<b?>/`.
fn path_id(path: &str, prefix: &[&str]) -> Option<i64> {
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    if parts.next() != Some("v1") {
        return None;
    }
    for expected in prefix {
        if parts.next() != Some(*expected) {
            return None;
        }
    }
    let raw = parts.next()?;
    if raw.is_empty()
        || raw.len() > 19
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return None;
    }
    raw.parse::<i64>().ok().filter(|id| *id > 0)
}

fn preview_id(request: &Request<Body>) -> Result<u64, Response> {
    path_id(request.uri().path(), &["previews"])
        .and_then(|id| u64::try_from(id).ok())
        .ok_or_else(|| invalid("the id is invalid"))
}

async fn body<T: serde::de::DeserializeOwned>(request: Request<Body>) -> Result<T, Response> {
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), BODY_LIMIT).await else {
        return Err(payload_too_large());
    };
    serde_json::from_slice::<T>(&bytes).map_err(|_| bad_request())
}

fn removed_ok(removed: &[u32]) -> bool {
    removed.len() <= MAX_REMOVED_ITEMS
}

/// `GET /v1/previews`: previews waiting for the user.
#[utoipa::path(
    get,
    path = "/v1/previews",
    tag = "cloud",
    operation_id = "listPreviews",
    responses((status = 200, description = "Waiting previews.", body = PreviewList)),
)]
pub fn list_previews(state: &AppState) -> Response {
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    Json(PreviewList { ids: cloud.pending() }).into_response()
}

/// `GET /v1/previews/{id}`: exactly what a waiting request would send.
#[utoipa::path(
    get,
    path = "/v1/previews/{id}",
    tag = "cloud",
    operation_id = "getPreview",
    params(("id" = u64, Path, description = "Preview id.")),
    responses(
        (status = 200, description = "The preview.", body = PreviewView),
        (status = 404, description = "No such preview."),
    ),
)]
pub fn get_preview(state: &AppState, request: &Request<Body>) -> Response {
    let id = match preview_id(request) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    match cloud.preview(id, &[]) {
        Ok(view) => Json(view).into_response(),
        Err(error) => failure(error),
    }
}

/// `POST /v1/previews/{id}/trim`: the preview with items taken out.
#[utoipa::path(
    post,
    path = "/v1/previews/{id}/trim",
    tag = "cloud",
    operation_id = "trimPreview",
    params(("id" = u64, Path, description = "Preview id.")),
    request_body = PreviewTrimRequest,
    responses(
        (status = 200, description = "Exactly what would be sent without those items.", body = PreviewView),
        (status = 404, description = "No such preview."),
        (status = 400, description = "An item is unknown, or nothing would be left."),
    ),
)]
pub async fn trim_preview(state: AppState, request: Request<Body>) -> Response {
    let id = match preview_id(&request) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let trim: PreviewTrimRequest = match body(request).await {
        Ok(trim) => trim,
        Err(response) => return response,
    };
    if !removed_ok(&trim.removed_items) {
        return invalid("too many items");
    }
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    match cloud.preview(id, &trim.removed_items) {
        Ok(view) => Json(view).into_response(),
        Err(error) => failure(error),
    }
}

/// `POST /v1/previews/{id}/approve`: send it. Desktop app only.
#[utoipa::path(
    post,
    path = "/v1/previews/{id}/approve",
    tag = "cloud",
    operation_id = "approvePreview",
    params(("id" = u64, Path, description = "Preview id.")),
    request_body = PreviewApproveRequest,
    responses(
        (status = 200, description = "Approved: the exact bytes with that hash are sent once. Audited as `preview.approve`.", body = PreviewDecided),
        (status = 403, description = "Not the desktop app."),
        (status = 404, description = "No such preview."),
        (status = 409, description = "The hash is not that of the bytes for this choice."),
    ),
)]
pub async fn approve_preview(state: AppState, request: Request<Body>) -> Response {
    if !from_desktop(&state, &request) {
        return forbidden();
    }
    let actor = caller(&request);
    let id = match preview_id(&request) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let approve: PreviewApproveRequest = match body(request).await {
        Ok(approve) => approve,
        Err(response) => return response,
    };
    if !removed_ok(&approve.removed_items) || approve.payload_sha256.len() != 64 {
        return invalid("the approval is not valid");
    }
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    match cloud.approve(id, approve.removed_items, approve.payload_sha256, actor).await {
        Ok(()) => Json(PreviewDecided { approved: true }).into_response(),
        Err(error) => failure(error),
    }
}

/// `POST /v1/previews/{id}/cancel`: do not send it. Desktop app only.
#[utoipa::path(
    post,
    path = "/v1/previews/{id}/cancel",
    tag = "cloud",
    operation_id = "cancelPreview",
    params(("id" = u64, Path, description = "Preview id.")),
    responses(
        (status = 200, description = "Cancelled; nothing is sent. Audited as `preview.cancel`.", body = PreviewDecided),
        (status = 403, description = "Not the desktop app."),
        (status = 404, description = "No such preview."),
    ),
)]
pub async fn cancel_preview(state: AppState, request: Request<Body>) -> Response {
    if !from_desktop(&state, &request) {
        return forbidden();
    }
    let actor = caller(&request);
    let id = match preview_id(&request) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    match cloud.cancel(id, actor).await {
        Ok(()) => Json(PreviewDecided { approved: false }).into_response(),
        Err(error) => failure(error),
    }
}

/// `GET /v1/cloud/grants`: every standing grant.
#[utoipa::path(
    get,
    path = "/v1/cloud/grants",
    tag = "cloud",
    operation_id = "listGrants",
    responses((status = 200, description = "Grants, oldest first.", body = GrantList)),
)]
pub async fn list_grants(state: AppState) -> Response {
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    match cloud.grants().await {
        Ok(grants) => Json(GrantList { grants }).into_response(),
        Err(error) => failure(error),
    }
}

fn grant_purpose_ok(purpose: &str) -> bool {
    matches!(purpose, "cloud_llm" | "cloud_stt")
        || purpose.strip_prefix("lens:").is_some_and(|id| {
            !id.is_empty() && id.len() <= 19 && id.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Checks a grant request; `Err` carries the fixed sentence.
fn check_grant(grant: &GrantCreateRequest) -> Result<(), &'static str> {
    if !grant_purpose_ok(&grant.purpose) {
        return Err("purpose is not valid");
    }
    let cloud = grant.purpose.starts_with("cloud_");
    if cloud != grant.provider_id.is_some_and(|id| id > 0)
        || (!cloud && grant.provider_id.is_some())
    {
        return Err("a cloud grant names its provider; a lens grant names none");
    }
    if grant.data_classes == 0 || grant.data_classes & !0b10_1111 != 0 {
        return Err("data classes are not valid");
    }
    if grant.max_requests == 0 || grant.max_bytes == 0 || i64::try_from(grant.max_bytes).is_err() {
        return Err("limits must be at least 1");
    }
    if !(1..=MAX_GRANT_MS).contains(&grant.expires_in_ms) {
        return Err("a grant lasts at most 30 days");
    }
    Ok(())
}

/// `POST /v1/cloud/grants`: create a standing grant. Desktop app only.
#[utoipa::path(
    post,
    path = "/v1/cloud/grants",
    tag = "cloud",
    operation_id = "createGrant",
    request_body = GrantCreateRequest,
    responses(
        (status = 200, description = "The grant. Audited as `grant.create`.", body = GrantView),
        (status = 403, description = "Not the desktop app."),
        (status = 400, description = "A bound is not valid."),
    ),
)]
pub async fn create_grant(state: AppState, request: Request<Body>) -> Response {
    if !from_desktop(&state, &request) {
        return forbidden();
    }
    let grant: GrantCreateRequest = match body(request).await {
        Ok(grant) => grant,
        Err(response) => return response,
    };
    if let Err(message) = check_grant(&grant) {
        return invalid(message);
    }
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    match cloud.create_grant(grant).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => failure(error),
    }
}

/// `DELETE /v1/cloud/grants/{id}`: revoke a grant now.
#[utoipa::path(
    delete,
    path = "/v1/cloud/grants/{id}",
    tag = "cloud",
    operation_id = "revokeGrant",
    params(("id" = i64, Path, description = "Grant id.")),
    responses(
        (status = 200, description = "Revoked; the next request it would have covered asks first. Audited as `grant.revoke`.", body = GrantRevoked),
        (status = 404, description = "No such grant."),
    ),
)]
pub async fn revoke_grant(state: AppState, request: Request<Body>) -> Response {
    let Some(id) = path_id(request.uri().path(), &["cloud", "grants"]) else {
        return invalid("the id is invalid");
    };
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    match cloud.revoke_grant(id).await {
        Ok(revoked) => Json(GrantRevoked { revoked }).into_response(),
        Err(error) => failure(error),
    }
}

/// `GET /v1/cloud/budget`: this month's estimated spend and the budget.
#[utoipa::path(
    get,
    path = "/v1/cloud/budget",
    tag = "cloud",
    operation_id = "cloudBudget",
    responses((status = 200, description = "Spend and budget, in micro-dollars.", body = CloudBudget)),
)]
pub async fn budget(state: AppState) -> Response {
    let Some(cloud) = state.cloud.clone() else {
        return unavailable();
    };
    match cloud.budget().await {
        Ok(budget) => Json(budget).into_response(),
        Err(error) => failure(error),
    }
}

/// The cloud routes, from the router's dispatch.
pub async fn dispatch(
    id: crate::route::RouteId,
    state: AppState,
    request: Request<Body>,
) -> Response {
    use crate::route::RouteId;
    match id {
        RouteId::ListPreviews => list_previews(&state),
        RouteId::GetPreview => get_preview(&state, &request),
        RouteId::TrimPreview => trim_preview(state, request).await,
        RouteId::ApprovePreview => approve_preview(state, request).await,
        RouteId::CancelPreview => cancel_preview(state, request).await,
        RouteId::ListGrants => list_grants(state).await,
        RouteId::CreateGrant => create_grant(state, request).await,
        RouteId::RevokeGrant => revoke_grant(state, request).await,
        RouteId::CloudBudget => budget(state).await,
        _ => crate::error::not_found(),
    }
}

#[cfg(test)]
mod tests {
    use super::{check_grant, path_id, GrantCreateRequest, MAX_GRANT_MS};

    fn grant() -> GrantCreateRequest {
        GrantCreateRequest {
            purpose: "cloud_llm".to_owned(),
            provider_id: Some(3),
            data_classes: 1,
            max_requests: 3,
            max_bytes: 1000,
            expires_in_ms: 60_000,
        }
    }

    #[test]
    fn grants_are_bounded() {
        assert_eq!(check_grant(&grant()), Ok(()));
        let cases: [fn(&mut GrantCreateRequest); 7] = [
            |g| g.expires_in_ms = MAX_GRANT_MS + 1,
            |g| g.expires_in_ms = 0,
            |g| g.max_requests = 0,
            |g| g.data_classes = 0,
            |g| g.data_classes = 64,
            |g| g.provider_id = None,
            |g| g.purpose = "model_download".to_owned(),
        ];
        for change in cases {
            let mut bad = grant();
            change(&mut bad);
            assert!(check_grant(&bad).is_err(), "{bad:?}");
        }
        let mut lens = grant();
        lens.purpose = "lens:4".to_owned();
        assert!(check_grant(&lens).is_err(), "a lens grant names no provider");
        lens.provider_id = None;
        assert_eq!(check_grant(&lens), Ok(()));
    }

    #[test]
    fn ids_are_read_from_the_path() {
        assert_eq!(path_id("/v1/previews/12/approve", &["previews"]), Some(12));
        assert_eq!(path_id("/v1/cloud/grants/7", &["cloud", "grants"]), Some(7));
        assert_eq!(path_id("/v1/cloud/grants/07", &["cloud", "grants"]), None);
        assert_eq!(path_id("/v1/previews/x", &["previews"]), None);
    }
}
