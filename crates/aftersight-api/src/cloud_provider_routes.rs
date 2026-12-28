//! Cloud chat providers (P2-13, ADR 0047): configured providers, their API
//! keys, their model lists, and what the settings screen shows about each.
//!
//! - `GET /v1/cloud/providers`: configured providers (never a key), plus
//!   each provider kind's suggested model and its own data-retention and
//!   training policy links, from a data file reviewed per release.
//! - `POST /v1/cloud/providers`: add one. `openai_compat` takes an `https`
//!   base URL; its host must be public unless `private_gateway` is set,
//!   which every ledger row for it then shows.
//! - `PUT /v1/cloud/providers/{id}/key`: the key, write-only. It is checked
//!   by listing the provider's models (a `GET` with no user content, ledgered
//!   as `cloud_llm` / `system`) and stored in the secrets store only if the
//!   provider accepts it. Never in settings, the environment, a log, or a
//!   response.
//! - `GET /v1/cloud/providers/{id}/models`, `PUT .../model`: the model is
//!   chosen from the provider's own list; nothing in code names one.
//! - `DELETE /v1/cloud/providers/{id}`: the provider, its key and grants.
//!
//! The same routes hold the speech-to-text providers (`stt_openai`,
//! `stt_deepgram`, P2-14): their key check is their own model list, ledgered
//! as `cloud_stt` / `system`, and a meeting uses one only after the user
//! opts that meeting in from its banner (`/v1/meetings/current/cloud-stt`).
//!
//! All admin. In a local-only build the daemon supplies no backend and
//! every route answers 503 `cloud providers are not part of this build`.
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use zeroize::Zeroizing;

use aftersight_config::Settings;
use aftersight_llm::AnswerEngine;

use crate::error::{bad_request, invalid, json_error, missing, payload_too_large, ErrorCode};
use crate::model_routes::CatalogFuture;
use crate::route::BODY_LIMIT;
use crate::state::AppState;

/// One configured provider. The key is never returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudProviderView {
    /// `cloud_providers.id`. Chat sessions name it as `cloud:<id>`.
    #[schema(minimum = 1)]
    pub id: i64,
    /// `anthropic`, `openai` or `openai_compat` (chat); `stt_openai` or
    /// `stt_deepgram` (meeting speech to text, P2-14).
    #[schema(pattern = "^(anthropic|openai|openai_compat|stt_openai|stt_deepgram)$")]
    pub kind: String,
    /// `https` base URL requests go to.
    #[schema(max_length = 2048)]
    pub base_url: String,
    /// The chosen model, from the provider's list.
    #[schema(max_length = 200)]
    pub model: Option<String>,
    /// A key is stored (the key itself is never shown).
    pub has_key: bool,
    /// Usable for chat: a key and a model are set.
    pub enabled: bool,
    /// The user marked it a gateway on their own network. Shown in the ledger.
    pub private_gateway: bool,
    /// `bearer` or `api_key` (Azure OpenAI).
    #[schema(pattern = "^(bearer|api_key)$")]
    pub auth_header: String,
    /// Unix milliseconds.
    pub created_at: i64,
}

/// What the settings screen shows about one provider kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudProviderKindInfo {
    /// `anthropic`, `openai`, `openai_compat`, `stt_openai` or
    /// `stt_deepgram`.
    #[schema(max_length = 32)]
    pub kind: String,
    /// Display name.
    #[schema(max_length = 64)]
    pub name: String,
    /// Preselected in the model picker; the user confirms a model from the
    /// provider's list.
    #[schema(max_length = 200)]
    pub suggested_model: Option<String>,
    /// The provider's own pages on API data retention and training. Shown
    /// as links; the app makes no claim of its own about either.
    pub policy_urls: Vec<String>,
}

/// `GET /v1/cloud/providers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudProviderList {
    /// Configured providers.
    pub providers: Vec<CloudProviderView>,
    /// Every provider kind this build supports.
    pub kinds: Vec<CloudProviderKindInfo>,
}

/// `POST /v1/cloud/providers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudProviderCreate {
    /// `anthropic`, `openai` or `openai_compat` (chat); `stt_openai` or
    /// `stt_deepgram` (meeting speech to text, P2-14).
    #[schema(pattern = "^(anthropic|openai|openai_compat|stt_openai|stt_deepgram)$")]
    pub kind: String,
    /// `openai_compat` only (required there): the `https` base URL, such as
    /// `https://<resource>.openai.azure.com/openai/v1`.
    #[serde(default)]
    #[schema(max_length = 2048)]
    pub base_url: Option<String>,
    /// `openai_compat` only: the host is on the user's own network and may
    /// resolve to a private address. Every request to it is marked in the
    /// ledger.
    #[serde(default)]
    pub private_gateway: bool,
    /// `openai_compat` only: `bearer` (default) or `api_key` (Azure).
    #[serde(default)]
    #[schema(pattern = "^(bearer|api_key)$")]
    pub auth_header: Option<String>,
}

/// `PUT /v1/cloud/providers/{id}/key`. Write-only; never returned or logged.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudKeySet {
    /// The API key.
    #[schema(write_only, min_length = 8, max_length = 512)]
    pub key: String,
}

impl std::fmt::Debug for CloudKeySet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CloudKeySet(..)")
    }
}

/// `PUT /v1/cloud/providers/{id}/key`: the provider accepted the key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudKeyStored {
    /// The provider.
    pub provider: CloudProviderView,
    /// Models the key can use.
    pub models: u64,
}

/// `GET /v1/cloud/providers/{id}/models`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudModelList {
    /// Model ids, as the provider lists them.
    pub models: Vec<String>,
    /// The kind's suggested model, when the provider lists it.
    #[schema(max_length = 200)]
    pub suggested: Option<String>,
    /// Models with a known price. Others are refused by the budget check
    /// until a price is added to `prices.toml`.
    pub priced: Vec<String>,
}

/// `PUT /v1/cloud/providers/{id}/model`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudModelSet {
    /// A model id from the provider's list.
    #[schema(min_length = 1, max_length = 200)]
    pub model: String,
}

/// `DELETE /v1/cloud/providers/{id}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudProviderDeleted {
    /// It existed and is gone, with its key and grants.
    pub deleted: bool,
}

/// Why a provider action failed. Codes only; never provider text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudProviderError {
    /// No such provider.
    Missing,
    /// A field is not valid. Fixed sentence.
    Invalid(&'static str),
    /// The provider refused or could not be reached: the stable code
    /// (`cloud_auth`, `cloud_offline`, ...).
    Provider(&'static str),
    /// Not configured for chat: no key, no model, or `cloud.llm_provider`
    /// does not name its kind.
    NotConfigured,
    /// The store or the broker is not available.
    Unavailable,
}

/// The daemon's cloud provider store. `None` (a local-only build) makes the
/// routes 503.
pub trait CloudProviders: Send + Sync {
    /// Configured providers and every kind's settings-screen info.
    fn list(&self) -> CatalogFuture<'_, Result<CloudProviderList, CloudProviderError>>;
    /// Adds a provider (no key yet, so not enabled).
    fn create(
        &self,
        request: CloudProviderCreate,
    ) -> CatalogFuture<'_, Result<CloudProviderView, CloudProviderError>>;
    /// Deletes a provider, its key and its grants.
    fn delete(&self, id: i64) -> CatalogFuture<'_, Result<bool, CloudProviderError>>;
    /// Checks `key` with the provider's model list and stores it if accepted.
    fn set_key(
        &self,
        id: i64,
        key: Zeroizing<String>,
    ) -> CatalogFuture<'_, Result<CloudKeyStored, CloudProviderError>>;
    /// The provider's model list (a `GET` with no user content).
    fn models(&self, id: i64) -> CatalogFuture<'_, Result<CloudModelList, CloudProviderError>>;
    /// Chooses a model.
    fn set_model(
        &self,
        id: i64,
        model: String,
    ) -> CatalogFuture<'_, Result<CloudProviderView, CloudProviderError>>;
    /// The answer engine for chat session provider `cloud:<id>`, or why not.
    fn engine(
        &self,
        settings: Settings,
        id: i64,
    ) -> CatalogFuture<'_, Result<(Arc<AnswerEngine>, String), CloudProviderError>>;
}

pub(crate) fn failure(error: CloudProviderError) -> Response {
    match error {
        CloudProviderError::Missing => missing("no such cloud provider"),
        CloudProviderError::Invalid(message) => invalid(message),
        CloudProviderError::Provider(code) => {
            crate::error::json_error_cloud(ErrorCode::Conflict, provider_message(code), code)
        }
        CloudProviderError::NotConfigured => crate::error::json_error_cloud(
            ErrorCode::Conflict,
            "the cloud provider is not set up: set cloud.llm_provider, a key and a model",
            "cloud_not_configured",
        ),
        CloudProviderError::Unavailable => crate::error::unavailable(),
    }
}

fn not_in_build() -> Response {
    json_error(ErrorCode::Unavailable, "cloud providers are not part of this build")
}

/// The fixed sentence for a cloud error code.
#[must_use]
pub const fn provider_message(code: &str) -> &'static str {
    match code.as_bytes() {
        b"cloud_offline" => "Offline mode is on",
        b"cloud_budget" => "the monthly cloud budget would be passed",
        b"cloud_not_approved" => "the request was not approved",
        b"cloud_rate_limited" => "the provider is rate limiting requests",
        b"cloud_timeout" => "the provider did not answer in time",
        b"cloud_auth" => "the provider refused the API key",
        b"cloud_rejected" => "the provider refused the request",
        b"cloud_provider_error" => "the provider failed to answer",
        b"cloud_protocol" => "the provider sent a response that could not be read",
        b"cloud_refused" => "the request was refused before it was sent",
        b"cloud_no_price" => "no price is known for this model; add one to prices.toml",
        b"cloud_not_configured" => "cloud chat is not set up",
        b"cloud_nothing_to_send" => "nothing could be sent",
        _ => "the cloud provider failed",
    }
}

fn provider_id(request: &Request<Body>) -> Result<i64, Response> {
    let mut parts = request.uri().path().split('/').filter(|part| !part.is_empty());
    let prefix = [parts.next(), parts.next(), parts.next()];
    let raw = parts.next().unwrap_or_default();
    let ok = prefix == [Some("v1"), Some("cloud"), Some("providers")]
        && !raw.is_empty()
        && raw.len() <= 19
        && raw.bytes().all(|b| b.is_ascii_digit())
        && !(raw.len() > 1 && raw.starts_with('0'));
    raw.parse::<i64>().ok().filter(|id| ok && *id > 0).ok_or_else(|| invalid("the id is invalid"))
}

async fn body<T: serde::de::DeserializeOwned>(request: Request<Body>) -> Result<T, Response> {
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), BODY_LIMIT).await else {
        return Err(payload_too_large());
    };
    let mut bytes = bytes.to_vec();
    let parsed = serde_json::from_slice::<T>(&bytes).map_err(|_| bad_request());
    zeroize::Zeroize::zeroize(&mut bytes);
    parsed
}

/// `GET /v1/cloud/providers`.
#[utoipa::path(
    get,
    path = "/v1/cloud/providers",
    tag = "cloud",
    operation_id = "listCloudProviders",
    responses(
        (status = 200, description = "Configured providers (never a key) and each kind's suggested model and policy links.", body = CloudProviderList),
        (status = 503, description = "Not part of this build, or the store is unavailable."),
    ),
)]
pub async fn list(state: AppState) -> Response {
    let Some(providers) = state.cloud_providers.clone() else { return not_in_build() };
    match providers.list().await {
        Ok(list) => Json(list).into_response(),
        Err(error) => failure(error),
    }
}

/// `POST /v1/cloud/providers`.
#[utoipa::path(
    post,
    path = "/v1/cloud/providers",
    tag = "cloud",
    operation_id = "createCloudProvider",
    request_body = CloudProviderCreate,
    responses(
        (status = 200, description = "The new provider. Set its key next.", body = CloudProviderView),
        (status = 400, description = "The body or a field is invalid (an `http` URL, an IP address, an unknown kind)."),
        (status = 503, description = "Not part of this build."),
    ),
)]
pub async fn create(state: AppState, request: Request<Body>) -> Response {
    let Some(providers) = state.cloud_providers.clone() else { return not_in_build() };
    let create: CloudProviderCreate = match body(request).await {
        Ok(create) => create,
        Err(response) => return response,
    };
    match providers.create(create).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => failure(error),
    }
}

/// `DELETE /v1/cloud/providers/{id}`.
#[utoipa::path(
    delete,
    path = "/v1/cloud/providers/{id}",
    tag = "cloud",
    operation_id = "deleteCloudProvider",
    params(("id" = i64, Path, minimum = 1, description = "Provider id.")),
    responses(
        (status = 200, description = "Deleted with its key and grants.", body = CloudProviderDeleted),
        (status = 404, description = "No such provider."),
    ),
)]
pub async fn delete(state: AppState, request: Request<Body>) -> Response {
    let Some(providers) = state.cloud_providers.clone() else { return not_in_build() };
    let id = match provider_id(&request) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match providers.delete(id).await {
        Ok(true) => Json(CloudProviderDeleted { deleted: true }).into_response(),
        Ok(false) => missing("no such cloud provider"),
        Err(error) => failure(error),
    }
}

/// `PUT /v1/cloud/providers/{id}/key`.
#[utoipa::path(
    put,
    path = "/v1/cloud/providers/{id}/key",
    tag = "cloud",
    operation_id = "setCloudProviderKey",
    params(("id" = i64, Path, minimum = 1, description = "Provider id.")),
    request_body = CloudKeySet,
    responses(
        (status = 200, description = "The provider accepted the key; it is stored in the secrets store.", body = CloudKeyStored),
        (status = 404, description = "No such provider."),
        (status = 409, description = "The provider refused the key, or could not be reached (Offline mode)."),
        (status = 400, description = "The key is not 8 to 512 printable characters."),
    ),
)]
pub async fn set_key(state: AppState, request: Request<Body>) -> Response {
    let Some(providers) = state.cloud_providers.clone() else { return not_in_build() };
    let id = match provider_id(&request) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let set: CloudKeySet = match body(request).await {
        Ok(set) => set,
        Err(response) => return response,
    };
    let key = Zeroizing::new(set.key);
    match providers.set_key(id, key).await {
        Ok(stored) => Json(stored).into_response(),
        Err(error) => failure(error),
    }
}

/// `GET /v1/cloud/providers/{id}/models`.
#[utoipa::path(
    get,
    path = "/v1/cloud/providers/{id}/models",
    tag = "cloud",
    operation_id = "listCloudProviderModels",
    params(("id" = i64, Path, minimum = 1, description = "Provider id.")),
    responses(
        (status = 200, description = "The provider's models. A `GET` with no user content, ledgered as `cloud_llm`.", body = CloudModelList),
        (status = 404, description = "No such provider."),
        (status = 409, description = "No key yet, or the provider refused or could not be reached."),
    ),
)]
pub async fn models(state: AppState, request: Request<Body>) -> Response {
    let Some(providers) = state.cloud_providers.clone() else { return not_in_build() };
    let id = match provider_id(&request) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match providers.models(id).await {
        Ok(list) => Json(list).into_response(),
        Err(error) => failure(error),
    }
}

/// `PUT /v1/cloud/providers/{id}/model`.
#[utoipa::path(
    put,
    path = "/v1/cloud/providers/{id}/model",
    tag = "cloud",
    operation_id = "setCloudProviderModel",
    params(("id" = i64, Path, minimum = 1, description = "Provider id.")),
    request_body = CloudModelSet,
    responses(
        (status = 200, description = "The model is chosen.", body = CloudProviderView),
        (status = 404, description = "No such provider."),
        (status = 400, description = "The provider does not list that model."),
    ),
)]
pub async fn set_model(state: AppState, request: Request<Body>) -> Response {
    let Some(providers) = state.cloud_providers.clone() else { return not_in_build() };
    let id = match provider_id(&request) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let set: CloudModelSet = match body(request).await {
        Ok(set) => set,
        Err(response) => return response,
    };
    match providers.set_model(id, set.model).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => failure(error),
    }
}

/// The provider routes, from the router's dispatch.
pub async fn dispatch(
    id: crate::route::RouteId,
    state: AppState,
    request: Request<Body>,
) -> Response {
    use crate::route::RouteId;
    match id {
        RouteId::ListCloudProviders => list(state).await,
        RouteId::CreateCloudProvider => create(state, request).await,
        RouteId::DeleteCloudProvider => delete(state, request).await,
        RouteId::SetCloudProviderKey => set_key(state, request).await,
        RouteId::CloudProviderModels => models(state, request).await,
        RouteId::SetCloudProviderModel => set_model(state, request).await,
        _ => crate::error::not_found(),
    }
}

#[cfg(test)]
mod tests {
    use super::provider_message;

    #[test]
    fn every_cloud_code_has_its_own_sentence() {
        let codes = [
            "cloud_offline",
            "cloud_budget",
            "cloud_not_approved",
            "cloud_rate_limited",
            "cloud_timeout",
            "cloud_auth",
            "cloud_rejected",
            "cloud_provider_error",
            "cloud_protocol",
            "cloud_refused",
            "cloud_no_price",
            "cloud_not_configured",
            "cloud_nothing_to_send",
        ];
        let sentences: std::collections::HashSet<&str> =
            codes.iter().map(|code| provider_message(code)).collect();
        assert_eq!(sentences.len(), codes.len());
        assert_eq!(provider_message("other"), "the cloud provider failed");
    }
}
