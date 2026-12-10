//! First-run routes for the desktop app: permission state, the system prompts,
//! and one test capture before continuous capture is turned on.
//!
//! The daemon is the process that captures, so it is the process macOS asks
//! about Screen Recording and Accessibility. It shows those prompts only when
//! the app's onboarding asks through `POST /v1/permissions/request`, never at
//! startup. `POST /v1/capture/test` runs one frame through the same scrub,
//! encrypt, and store path as continuous capture, so what the user is shown is
//! what would be kept.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::error::unavailable;
use crate::state::AppState;
use crate::write_routes::json_required;

/// A system permission the daemon needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    /// Screen Recording. Nothing is captured without it.
    ScreenRecording,
    /// Accessibility. Without it, text comes from OCR only.
    Accessibility,
}

/// `POST /v1/permissions/request`.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PermissionRequest {
    /// Which prompt to show.
    pub kind: PermissionKind,
}

/// `GET /v1/permissions`. Sampled when asked, with no prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PermissionGrants {
    /// Screen Recording is granted to the daemon.
    pub screen_recording: bool,
    /// Accessibility is granted to the daemon.
    pub accessibility: bool,
}

/// What a test capture did.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TestCaptureOutcome {
    /// One frame was scrubbed, encrypted, and stored. `frame_id` names it.
    Stored,
    /// A privacy rule or the system declined the frame. `reason` says which.
    Skipped,
    /// The capture did not finish. `reason` says why.
    Failed,
}

/// Why a test capture stored nothing. A fixed vocabulary: no captured text.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TestCaptureReason {
    /// Screen Recording is not granted.
    NoScreenRecording,
    /// Capture is paused.
    Paused,
    /// The screen is locked or the Mac is asleep.
    Locked,
    /// The frontmost app or window title is excluded.
    Excluded,
    /// A private or incognito window was in front.
    PrivateWindow,
    /// A password field was focused.
    SecureField,
    /// The system marked the content as protected.
    Protected,
    /// A private key or seed phrase was on screen; the image was discarded.
    Secret,
    /// Free disk is below the stop threshold.
    Disk,
    /// Another test capture is running.
    Busy,
    /// The capture did not finish in time.
    Timeout,
    /// The capture backend failed.
    Error,
}

/// `POST /v1/capture/test`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TestCapture {
    /// What happened.
    pub outcome: TestCaptureOutcome,
    /// The stored frame when `outcome` is `stored`. Read it with
    /// `GET /v1/frames/{id}` and `GET /v1/frames/{id}/image`.
    #[schema(required = true, minimum = 1)]
    pub frame_id: Option<i64>,
    /// Why nothing was stored, otherwise `null`.
    #[schema(required = true)]
    pub reason: Option<TestCaptureReason>,
}

impl TestCapture {
    /// A stored frame.
    #[must_use]
    pub const fn stored(frame_id: i64) -> Self {
        Self { outcome: TestCaptureOutcome::Stored, frame_id: Some(frame_id), reason: None }
    }

    /// Nothing stored because of a privacy rule or system state.
    #[must_use]
    pub const fn skipped(reason: TestCaptureReason) -> Self {
        Self { outcome: TestCaptureOutcome::Skipped, frame_id: None, reason: Some(reason) }
    }

    /// Nothing stored because the capture did not finish.
    #[must_use]
    pub const fn failed(reason: TestCaptureReason) -> Self {
        Self { outcome: TestCaptureOutcome::Failed, frame_id: None, reason: Some(reason) }
    }
}

/// Permission prompts and the one-shot capture, provided by the daemon.
pub trait Onboarding: Send + Sync {
    /// Current grants, with no prompt. May block for up to two seconds.
    fn grants(&self) -> PermissionGrants;
    /// Shows the system prompt for `kind`, then returns the grants. Only the
    /// onboarding route calls this.
    fn request(&self, kind: PermissionKind) -> PermissionGrants;
    /// Captures one frame through the full pipeline, whether or not continuous
    /// capture is on. Bounded by the implementation.
    fn test_capture(&self) -> Pin<Box<dyn Future<Output = TestCapture> + Send + '_>>;
}

/// Screen Recording and Accessibility, sampled now. Never prompts.
#[utoipa::path(
    get,
    path = "/v1/permissions",
    tag = "read",
    operation_id = "permissions",
    responses(
        (status = 200, description = "The grants as the daemon sees them now.", body = PermissionGrants),
        (status = 503, description = "This daemon cannot check permissions."),
    ),
)]
pub async fn permissions(state: AppState) -> Response {
    let Some(onboarding) = state.onboarding.clone() else {
        return unavailable();
    };
    match tokio::task::spawn_blocking(move || onboarding.grants()).await {
        Ok(grants) => Json(grants).into_response(),
        Err(_) => unavailable(),
    }
}

/// Shows the macOS prompt for one permission. Onboarding only. Audited.
#[utoipa::path(
    post,
    path = "/v1/permissions/request",
    tag = "admin",
    operation_id = "requestPermission",
    request_body = PermissionRequest,
    responses(
        (status = 200, description = "The prompt was shown. The grants as they are now; the user may still be deciding.", body = PermissionGrants),
        (status = 400, description = "The body is not `{\"kind\": \"screen_recording\" | \"accessibility\"}`."),
        (status = 503, description = "This daemon cannot show permission prompts."),
    ),
)]
pub async fn request_permission(state: AppState, request: Request<Body>) -> Response {
    let body: PermissionRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(onboarding) = state.onboarding.clone() else {
        return unavailable();
    };
    match tokio::task::spawn_blocking(move || onboarding.request(body.kind)).await {
        Ok(grants) => Json(grants).into_response(),
        Err(_) => unavailable(),
    }
}

/// Captures one frame now, through scrub, encryption, and storage, even while
/// continuous capture is off. Audited.
#[utoipa::path(
    post,
    path = "/v1/capture/test",
    tag = "admin",
    operation_id = "testCapture",
    request_body(content = Option<crate::wire::ResumeRequest>, description = "Empty or `{}`."),
    responses(
        (status = 200, description = "What the capture did. A skip is not an error.", body = TestCapture),
        (status = 400, description = "The body is not empty or `{}`."),
        (status = 503, description = "This daemon cannot capture."),
    ),
)]
pub async fn test_capture(state: AppState, request: Request<Body>) -> Response {
    let _body: crate::wire::ResumeRequest = match crate::http_util::json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(onboarding) = state.onboarding.clone() else {
        return unavailable();
    };
    Json(run_test_capture(onboarding).await).into_response()
}

async fn run_test_capture(onboarding: Arc<dyn Onboarding>) -> TestCapture {
    onboarding.test_capture().await
}

#[cfg(test)]
mod tests {
    use super::{PermissionKind, TestCapture, TestCaptureReason};

    #[test]
    fn wire_spellings_are_snake_case_and_reasons_carry_no_text() {
        assert_eq!(
            serde_json::to_string(&PermissionKind::ScreenRecording).expect("json"),
            "\"screen_recording\""
        );
        let skipped =
            serde_json::to_value(TestCapture::skipped(TestCaptureReason::Excluded)).expect("json");
        assert_eq!(
            skipped,
            serde_json::json!({ "outcome": "skipped", "frame_id": null, "reason": "excluded" })
        );
        let stored = serde_json::to_value(TestCapture::stored(7)).expect("json");
        assert_eq!(
            stored,
            serde_json::json!({ "outcome": "stored", "frame_id": 7, "reason": null })
        );
    }
}
