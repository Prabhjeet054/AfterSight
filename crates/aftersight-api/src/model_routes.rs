//! Model install and the chat model the user has chosen.
#![allow(clippy::result_large_err)]
//!
//! Install progress is a websocket of ids and byte counts. File paths, URLs,
//! and file bytes are never sent. A failure uses an `AS-MODEL-*` code.

use std::future::Future;
use std::pin::Pin;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::FromRequestParts;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use utoipa::ToSchema;

use crate::error::{bad_request, invalid, json_error, payload_too_large, unavailable};
use crate::middleware::Caller;
use crate::route::BODY_LIMIT;
use crate::state::AppState;

/// A future the model and LLM catalogs return.
pub type CatalogFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One install step. Counts only: no URL, path, or file bytes.
#[derive(Clone, Copy, Debug)]
pub struct InstallTick {
    /// `started`, `downloading`, `verifying`, or `installed`.
    pub phase: &'static str,
    /// Bytes on disk so far.
    pub done_bytes: u64,
    /// Bytes the model needs.
    pub total_bytes: u64,
}

/// Why a model route refused. `message` is a fixed sentence.
#[derive(Clone, Copy, Debug)]
pub struct CatalogError {
    /// Stable `AS-MODEL-*` code.
    pub code: ModelErrorCode,
    /// Fixed sentence. Never a path or a URL.
    pub message: &'static str,
}

/// The signed manifest plus what is installed. The daemon fills this.
pub trait ModelCatalog: Send + Sync {
    /// Manifest entries and whether each one is installed.
    fn list(&self) -> CatalogFuture<'_, Result<Vec<ModelCard>, ()>>;
    /// Downloads, verifies, and records `id`. Progress is ids and byte counts.
    fn install(
        &self,
        id: String,
        progress: mpsc::UnboundedSender<InstallTick>,
    ) -> CatalogFuture<'_, Result<(), CatalogError>>;
    /// Deletes the installed files and the install record.
    fn remove(&self, id: String) -> CatalogFuture<'_, Result<(), CatalogError>>;
    /// Hashes every installed model again. The default reports nothing.
    fn verify(&self) -> CatalogFuture<'_, Result<Vec<VerifiedModel>, ()>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// One model `verify` checked.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VerifiedModel {
    /// Manifest id.
    #[schema(max_length = 64)]
    pub id: String,
    /// The files match the signed manifest.
    pub ok: bool,
    /// `AS-MODEL-*` when `ok` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<ModelErrorCode>,
    /// Fixed sentence.
    #[schema(max_length = 128)]
    pub message: String,
}

/// `POST /v1/models/verify`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelVerifyReport {
    /// Installed models, each hashed again.
    pub models: Vec<VerifiedModel>,
}

/// One model Ollama has installed. Read-only.
#[derive(Clone, Debug)]
pub struct LlmCard {
    /// Name Ollama serves it as.
    pub name: String,
    /// SHA-256 digest, 64 lowercase hex characters.
    pub digest: String,
    /// Size on disk, bytes.
    pub size: u64,
    /// Family, when Ollama reports one.
    pub family: Option<String>,
    /// Parameter size, when Ollama reports one.
    pub parameter_size: Option<String>,
    /// Quantization, when Ollama reports one.
    pub quantization: Option<String>,
}

/// Installed Ollama models. `None` on the daemon makes the routes fail closed.
pub trait LlmCatalog: Send + Sync {
    /// Models Ollama reports. No install and no pull.
    fn list(
        &self,
        settings: &aftersight_config::Settings,
    ) -> CatalogFuture<'_, Result<Vec<LlmCard>, ()>>;
}

/// `AS-MODEL-001` through `AS-MODEL-011`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
pub enum ModelErrorCode {
    /// The manifest signature did not verify.
    #[serde(rename = "AS-MODEL-001")]
    Signature,
    /// The signed manifest breaks a rule.
    #[serde(rename = "AS-MODEL-002")]
    Manifest,
    /// A file's size or hash does not match the manifest.
    #[serde(rename = "AS-MODEL-003")]
    Integrity,
    /// The licence is not on the allowlist.
    #[serde(rename = "AS-MODEL-004")]
    Licence,
    /// The download could not finish.
    #[serde(rename = "AS-MODEL-005")]
    Network,
    /// Not enough free disk space.
    #[serde(rename = "AS-MODEL-006")]
    DiskSpace,
    /// The id is not in the signed manifest.
    #[serde(rename = "AS-MODEL-007")]
    NotInManifest,
    /// The model is not installed.
    #[serde(rename = "AS-MODEL-008")]
    NotInstalled,
    /// The download was cancelled.
    #[serde(rename = "AS-MODEL-009")]
    Cancelled,
    /// This install is not allowed.
    #[serde(rename = "AS-MODEL-010")]
    NotAllowed,
    /// A folder operation failed.
    #[serde(rename = "AS-MODEL-011")]
    Io,
}

impl ModelErrorCode {
    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signature => "AS-MODEL-001",
            Self::Manifest => "AS-MODEL-002",
            Self::Integrity => "AS-MODEL-003",
            Self::Licence => "AS-MODEL-004",
            Self::Network => "AS-MODEL-005",
            Self::DiskSpace => "AS-MODEL-006",
            Self::NotInManifest => "AS-MODEL-007",
            Self::NotInstalled => "AS-MODEL-008",
            Self::Cancelled => "AS-MODEL-009",
            Self::NotAllowed => "AS-MODEL-010",
            Self::Io => "AS-MODEL-011",
        }
    }

    /// The HTTP status that carries this code.
    #[must_use]
    pub const fn status(self) -> StatusCode {
        match self {
            Self::NotInManifest | Self::NotInstalled => StatusCode::NOT_FOUND,
            Self::Network | Self::DiskSpace | Self::Io => StatusCode::SERVICE_UNAVAILABLE,
            Self::Signature
            | Self::Manifest
            | Self::Integrity
            | Self::Licence
            | Self::Cancelled
            | Self::NotAllowed => StatusCode::CONFLICT,
        }
    }
}

/// Body of an `AS-MODEL-*` error.
#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelErrorBody {
    /// Stable code such as `AS-MODEL-003`.
    pub code: ModelErrorCode,
    /// Fixed sentence. It does not include a path, a URL, or file bytes.
    #[schema(min_length = 1, max_length = 128)]
    pub message: &'static str,
}

/// One manifest entry, and whether it is installed.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelCard {
    /// Manifest id.
    #[schema(min_length = 1, max_length = 64)]
    pub id: String,
    /// `vad`, `stt`, `diarization`, or `embed`.
    #[schema(max_length = 32)]
    pub kind: String,
    /// Manifest version.
    #[schema(max_length = 64)]
    pub version: String,
    /// SPDX-style licence name.
    #[schema(max_length = 64)]
    pub licence: String,
    /// The licence is on the allowlist.
    pub licence_allowed: bool,
    /// RAM the model needs, megabytes.
    pub min_ram_mb: u32,
    /// Primary file size, bytes.
    pub size_bytes: u64,
    /// A verified copy is installed.
    pub installed: bool,
}

/// `GET /v1/models`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelList {
    /// The signed manifest.
    pub models: Vec<ModelCard>,
}

/// One websocket text frame during `POST /v1/models/{id}/install`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelInstallEvent {
    /// `started`, `downloading`, `verifying`, `installed`, or `failed`.
    #[schema(max_length = 16)]
    pub phase: String,
    /// Bytes on disk so far.
    pub done_bytes: u64,
    /// Bytes the model needs.
    pub total_bytes: u64,
    /// Set only when `phase` is `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<ModelErrorCode>,
    /// Fixed sentence. Set only when `phase` is `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(max_length = 128)]
    pub message: Option<String>,
}

/// `DELETE /v1/models/{id}`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelRemoved {
    /// Always true on 200.
    pub removed: bool,
}

/// One model Ollama has installed.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LlmModel {
    /// Name to pass to `PUT /v1/llm/model`.
    #[schema(min_length = 1, max_length = 128)]
    pub name: String,
    /// SHA-256 digest, 64 lowercase hex characters.
    #[schema(min_length = 64, max_length = 64)]
    pub digest: String,
    /// Size on disk, bytes.
    pub size: u64,
    /// Family, when Ollama reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(max_length = 64)]
    pub family: Option<String>,
    /// Parameter size, when Ollama reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(max_length = 32)]
    pub parameter_size: Option<String>,
    /// Quantization, when Ollama reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(max_length = 32)]
    pub quantization: Option<String>,
}

/// `GET /v1/llm/models`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LlmModelList {
    /// What Ollama has installed. Nothing is downloaded.
    pub models: Vec<LlmModel>,
}

/// `PUT /v1/llm/model`.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LlmChoice {
    /// An installed model's name.
    #[schema(min_length = 1, max_length = 128)]
    pub name: String,
    /// The digest Ollama reported for `name`.
    #[schema(min_length = 64, max_length = 64)]
    pub digest: String,
}

fn model_error(err: CatalogError) -> Response {
    (err.code.status(), Json(ModelErrorBody { code: err.code, message: err.message }))
        .into_response()
}

fn model_id_ok(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    bytes.len() <= 64
        && !id.contains("..")
        && first.is_ascii_alphanumeric()
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
}

fn path_model_id(path: &str) -> Result<String, Response> {
    let id = path.split('/').nth(3).ok_or_else(bad_request)?;
    if model_id_ok(id) {
        Ok(id.to_owned())
    } else {
        Err(bad_request())
    }
}

/// `GET /v1/models`: the signed manifest, what is installed, and the licence.
#[utoipa::path(
    get,
    path = "/v1/models",
    tag = "models",
    operation_id = "listModels",
    responses(
        (status = 200, description = "Manifest entries. Paths are not included.", body = ModelList),
        (status = 503, description = "The model store is not available."),
    ),
)]
pub async fn list_models(state: AppState) -> Response {
    let Some(catalog) = state.models.clone() else {
        return unavailable();
    };
    match catalog.list().await {
        Ok(models) => Json(ModelList { models }).into_response(),
        Err(()) => unavailable(),
    }
}

/// `POST /v1/models/verify`. Hashes every installed model again.
#[utoipa::path(
    post,
    path = "/v1/models/verify",
    tag = "models",
    operation_id = "verifyModels",
    responses(
        (status = 200, description = "Each installed model, hashed again.", body = ModelVerifyReport),
        (status = 503, description = "The model store is not available."),
    ),
)]
pub async fn verify_models(state: AppState) -> Response {
    let Some(catalog) = state.models.clone() else {
        return unavailable();
    };
    match catalog.verify().await {
        Ok(models) => Json(ModelVerifyReport { models }).into_response(),
        Err(()) => unavailable(),
    }
}

/// `POST /v1/models/{id}/install`. Progress is a websocket of [`ModelInstallEvent`].
///
/// A failure frame carries the `AS-MODEL-*` code. The bearer is an
/// `Authorization` header; it is not a query parameter and it is not echoed.
#[utoipa::path(
    post,
    path = "/v1/models/{id}/install",
    tag = "models",
    operation_id = "installModel",
    params(("id" = String, Path, description = "Manifest model id.")),
    responses(
        (status = 101, description = "Switched to a websocket. Each text frame is a ModelInstallEvent."),
        (status = 400, description = "The id is not a model id, or the request is not a websocket upgrade."),
        (status = 404, description = "AS-MODEL-007: the id is not in the signed manifest.", body = ModelErrorBody),
        (status = 409, description = "AS-MODEL: the install was refused before it started.", body = ModelErrorBody),
    ),
)]
pub async fn install_model(state: AppState, request: Request<Body>) -> Response {
    let id = match path_model_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Some(catalog) = state.models.clone() else {
        return unavailable();
    };
    let known = match catalog.list().await {
        Ok(models) => models.into_iter().any(|model| model.id == id),
        Err(()) => return unavailable(),
    };
    if !known {
        return model_error(CatalogError {
            code: ModelErrorCode::NotInManifest,
            message: "the model is not in the signed manifest",
        });
    }
    let caller = request.extensions().get::<Caller>().copied();
    let (mut parts, _body) = request.into_parts();
    // Axum's upgrade extractor accepts GET only. The route is POST; the
    // handshake headers are what matter, and the method is already authorized.
    parts.method = axum::http::Method::GET;
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(upgrade) => upgrade,
        Err(_rejection) => return invalid("install progress is a websocket"),
    };
    upgrade
        .on_upgrade(move |socket| async move {
            drive_install(socket, state, catalog, id, caller).await;
        })
        .into_response()
}

async fn drive_install(
    mut socket: WebSocket,
    state: AppState,
    catalog: std::sync::Arc<dyn ModelCatalog>,
    id: String,
    caller: Option<Caller>,
) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let install = catalog.install(id.clone(), tx);
    tokio::pin!(install);
    let mut closed = false;
    let failed = loop {
        tokio::select! {
            tick = rx.recv(), if !closed => {
                match tick {
                    Some(tick) => {
                        if !send_tick(&mut socket, &tick, None).await {
                            return;
                        }
                    }
                    None => closed = true,
                }
            }
            result = &mut install => break result.err(),
        }
    };
    while let Ok(tick) = rx.try_recv() {
        if !send_tick(&mut socket, &tick, None).await {
            return;
        }
    }
    if let Some(err) = failed {
        let tick = InstallTick { phase: "failed", done_bytes: 0, total_bytes: 0 };
        if !send_tick(&mut socket, &tick, Some(err)).await {
            return;
        }
        let _ = state
            .writer
            .append_chained_audit(
                state.clock.now_ms(),
                caller.map(|caller| caller.id),
                "models.install",
                Some(&id),
                err.code.as_str(),
            )
            .await;
    }
}

async fn send_tick(
    socket: &mut WebSocket,
    tick: &InstallTick,
    failed: Option<CatalogError>,
) -> bool {
    let event = ModelInstallEvent {
        phase: if failed.is_some() { "failed".to_owned() } else { tick.phase.to_owned() },
        done_bytes: tick.done_bytes,
        total_bytes: tick.total_bytes,
        code: failed.map(|err| err.code),
        message: failed.map(|err| err.message.to_owned()),
    };
    let Ok(text) = serde_json::to_string(&event) else {
        return false;
    };
    socket.send(Message::text(text)).await.is_ok()
}

/// `DELETE /v1/models/{id}`.
#[utoipa::path(
    delete,
    path = "/v1/models/{id}",
    tag = "models",
    operation_id = "deleteModel",
    params(("id" = String, Path, description = "Manifest model id.")),
    responses(
        (status = 200, description = "The install was removed.", body = ModelRemoved),
        (status = 400, description = "The id is not a model id."),
        (status = 404, description = "AS-MODEL-008: the model is not installed.", body = ModelErrorBody),
        (status = 503, description = "The model store is not available."),
    ),
)]
pub async fn delete_model(state: AppState, request: Request<Body>) -> Response {
    let id = match path_model_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let Some(catalog) = state.models.clone() else {
        return unavailable();
    };
    match catalog.remove(id).await {
        Ok(()) => Json(ModelRemoved { removed: true }).into_response(),
        Err(err) => model_error(err),
    }
}

/// `GET /v1/llm/models`: what Ollama has installed. Nothing is pulled.
#[utoipa::path(
    get,
    path = "/v1/llm/models",
    tag = "models",
    operation_id = "listLlmModels",
    responses(
        (status = 200, description = "Installed Ollama models.", body = LlmModelList),
        (status = 503, description = "Ollama could not be asked."),
    ),
)]
pub async fn list_llm_models(state: AppState) -> Response {
    let Some(catalog) = state.llm.clone() else {
        return unavailable();
    };
    let settings = state.settings.get();
    match catalog.list(&settings).await {
        Ok(models) => Json(LlmModelList { models: models.into_iter().map(llm_model).collect() })
            .into_response(),
        Err(()) => unavailable(),
    }
}

fn llm_model(card: LlmCard) -> LlmModel {
    LlmModel {
        name: card.name,
        digest: card.digest,
        size: card.size,
        family: card.family,
        parameter_size: card.parameter_size,
        quantization: card.quantization,
    }
}

/// `PUT /v1/llm/model`: pin the chat model to an installed name and digest.
#[utoipa::path(
    put,
    path = "/v1/llm/model",
    tag = "models",
    operation_id = "selectLlmModel",
    request_body = LlmChoice,
    responses(
        (status = 200, description = "The chat model is pinned. Audited as `llm.model`.", body = LlmChoice),
        (status = 400, description = "The name or digest is not valid."),
        (status = 404, description = "Ollama has no model with that name."),
        (status = 409, description = "The digest does not match the installed model."),
        (status = 503, description = "Ollama could not be asked."),
    ),
)]
pub async fn select_llm_model(state: AppState, request: Request<Body>) -> Response {
    let choice = match llm_choice(request).await {
        Ok(choice) => choice,
        Err(response) => return response,
    };
    if !aftersight_config::valid_model_id(&choice.name) || !digest_ok(&choice.digest) {
        return bad_request();
    }
    let Some(catalog) = state.llm.clone() else {
        return unavailable();
    };
    let settings = state.settings.get();
    let Ok(listed) = catalog.list(&settings).await else {
        return unavailable();
    };
    let Some(installed) = listed.into_iter().find(|model| model.name == choice.name) else {
        return json_error(crate::error::ErrorCode::NotFound, "that model is not installed");
    };
    if installed.digest != choice.digest {
        return json_error(
            crate::error::ErrorCode::Conflict,
            "the digest does not match the installed model",
        );
    }
    let mut next = settings;
    next.llm.model = Some(choice.name.clone());
    next.llm.model_digest = Some(choice.digest.clone());
    if state.settings.replace(next).is_err() {
        return bad_request();
    }
    Json(choice).into_response()
}

async fn llm_choice(request: Request<Body>) -> Result<LlmChoice, Response> {
    let bytes = axum::body::to_bytes(request.into_body(), BODY_LIMIT)
        .await
        .map_err(|_| payload_too_large())?;
    serde_json::from_slice(&bytes).map_err(|_| bad_request())
}

fn digest_ok(digest: &str) -> bool {
    digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
