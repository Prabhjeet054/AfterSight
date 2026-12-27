//! The update shim (P2-11, ADR 0046): the desktop app's update check and
//! package download go through the daemon's egress broker, purpose
//! `UpdateCheck`, so they are ledgered and obey Offline mode and the kill
//! switch like every other request.
//!
//! The daemon only fetches. Every check on what was fetched stays in the
//! app: the Ed25519 signature and signed version (`tauri-plugin-updater`),
//! the package URL rule, the strictly-newer rule and the bundle version.
#![allow(clippy::result_large_err)]

use axum::body::Body;
use axum::http::{header, Request};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::error::{bad_request, json_error, payload_too_large, unavailable, ErrorCode};
use crate::model_routes::CatalogFuture;
use crate::route::BODY_LIMIT;
use crate::state::AppState;

/// The release manifest the release workflow publishes with every release.
pub const UPDATE_MANIFEST_URL: &str =
    "https://github.com/Prabhjeet054/AfterSight/releases/latest/download/latest.json";

/// Largest update manifest accepted.
pub const MAX_UPDATE_MANIFEST_BYTES: usize = 1024 * 1024;

/// Longest package URL accepted.
pub const MAX_PACKAGE_URL: usize = 2048;

/// Why a fetch failed. `message` is a fixed sentence, never a URL; it is
/// what the 503 body says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateFetchError {
    /// Stable `AS-EGRESS-*` code from the broker.
    pub code: &'static str,
    /// Fixed sentence.
    pub message: &'static str,
}

/// Fetches update files through the egress broker. The daemon fills this.
pub trait UpdateSource: Send + Sync {
    /// GETs [`UPDATE_MANIFEST_URL`], at most [`MAX_UPDATE_MANIFEST_BYTES`].
    fn manifest(&self) -> CatalogFuture<'_, Result<Vec<u8>, UpdateFetchError>>;
    /// GETs a package from the updater host (`github.com` and its release CDN).
    fn package(&self, url: String) -> CatalogFuture<'_, Result<Vec<u8>, UpdateFetchError>>;
}

/// `POST /v1/update/manifest`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateManifest {
    /// The release manifest exactly as served: untrusted until the app
    /// verifies the package signature against it.
    #[schema(value_type = Object)]
    pub manifest: serde_json::Value,
}

/// `POST /v1/update/package` request.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdatePackageRequest {
    /// The package URL from the manifest. `https` on the updater host.
    #[schema(max_length = 2048)]
    pub url: String,
}

fn fetch_failed(error: UpdateFetchError) -> Response {
    json_error(ErrorCode::Unavailable, error.message)
}

/// `POST /v1/update/manifest`: fetch the release manifest.
#[utoipa::path(
    post,
    path = "/v1/update/manifest",
    tag = "update",
    operation_id = "fetchUpdateManifest",
    responses(
        (status = 200, description = "The release manifest, through the egress broker (purpose `update_check`, ledgered). Audited as `update.check`.", body = UpdateManifest),
        (status = 503, description = "The broker refused, the server could not be reached (the kill switch, a refused redirect, a timeout), or it sent something that is not a JSON object."),
    ),
)]
pub async fn fetch_manifest(state: AppState) -> Response {
    let Some(source) = state.updates.clone() else {
        return unavailable();
    };
    let bytes = match source.manifest().await {
        Ok(bytes) => bytes,
        Err(error) => return fetch_failed(error),
    };
    match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(manifest) if manifest.is_object() && bytes.len() <= MAX_UPDATE_MANIFEST_BYTES => {
            Json(UpdateManifest { manifest }).into_response()
        }
        _ => json_error(ErrorCode::Unavailable, "the release server sent a bad manifest"),
    }
}

/// `POST /v1/update/package`: download an update package.
#[utoipa::path(
    post,
    path = "/v1/update/package",
    tag = "update",
    operation_id = "fetchUpdatePackage",
    request_body = UpdatePackageRequest,
    responses(
        (status = 200, description = "The package bytes, through the egress broker (purpose `update_check`, ledgered). Not verified here: the app checks the signature before installing. Audited as `update.download`.", content_type = "application/octet-stream", body = Vec<u8>),
        (status = 400, description = "The URL is not an https URL."),
        (status = 503, description = "The broker refused (host not allowed, kill switch) or the download failed."),
    ),
)]
pub async fn fetch_package(state: AppState, request: Request<Body>) -> Response {
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), BODY_LIMIT).await else {
        return payload_too_large();
    };
    let Ok(body) = serde_json::from_slice::<UpdatePackageRequest>(&bytes) else {
        return bad_request();
    };
    if body.url.len() > MAX_PACKAGE_URL || !body.url.starts_with("https://") {
        return bad_request();
    }
    let Some(source) = state.updates.clone() else {
        return unavailable();
    };
    match source.package(body.url).await {
        Ok(package) => {
            ([(header::CONTENT_TYPE, "application/octet-stream")], package).into_response()
        }
        Err(error) => fetch_failed(error),
    }
}
