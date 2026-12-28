//! Cloud speech-to-text for the meeting in progress (P2-14, ADR 0049).
//!
//! Local speech to text is the default and stays on for everything else.
//! From the meeting banner the user may have *this* meeting transcribed by
//! the speech-to-text provider they set up ("Transcribe this meeting in the
//! cloud with <provider>"). Never globally, never outside a meeting.
//!
//! - `GET /v1/audio` carries the banner's view of it (`cloud_stt`).
//! - `POST /v1/meetings/current/cloud-stt` turns it on or off for the
//!   meeting named in the body, which must be the one in progress. Audited.
//!
//! Turning it on is refused (409, with a `cloud_code`) unless: a provider is
//! chosen (`cloud.stt_provider`) with a key and a model; Offline mode is off;
//! the monthly budget is above zero and a price is known; the meeting's
//! consent notice was acknowledged ("Recording OK" where everyone must
//! agree); and the user acknowledged, once per provider, that spoken
//! secrets reach the provider (`warning_acknowledged`). In a local-only
//! build the daemon supplies no backend and the route answers 503.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use aftersight_core::TokenId;

use crate::audio_routes::CurrentMeeting;
use crate::error::{json_error, json_error_cloud, ErrorCode};
use crate::middleware::Caller;
use crate::model_routes::CatalogFuture;
use crate::state::AppState;
use crate::write_routes::json_required;

/// The consent message while a meeting is transcribed in the cloud: it
/// names the provider the audio goes to.
#[must_use]
pub fn cloud_consent_message(provider: &str) -> String {
    format!(
        "I'm using a note-taker that sends this call's audio to {provider} to transcribe it. \
         Let me know if you'd prefer I turn it off."
    )
}

/// The one-time warning, per provider, before a meeting is first sent.
#[must_use]
pub fn cloud_stt_warning(provider: &str) -> String {
    format!(
        "Audio cannot be redacted. Everything said in this meeting, including passwords, codes \
         or other secrets spoken aloud, will be sent to {provider}. Only this meeting's speech \
         is sent; Aftersight removes secrets from the transcript it keeps, but not from what \
         {provider} receives."
    )
}

/// A speech-to-text provider, as the banner names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloudSttProviderInfo {
    /// `cloud_providers.id`.
    #[schema(minimum = 1)]
    pub id: i64,
    /// `stt_openai` or `stt_deepgram`.
    #[schema(pattern = "^(stt_openai|stt_deepgram)$")]
    pub kind: String,
    /// Display name, such as `Deepgram`.
    #[schema(max_length = 64)]
    pub name: String,
}

/// The banner's view of cloud speech to text for the meeting in progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MeetingCloudStt {
    /// The meeting.
    pub meeting: i64,
    /// The provider chosen in settings, if one is set up.
    #[schema(required = true)]
    pub provider: Option<CloudSttProviderInfo>,
    /// This meeting is being transcribed in the cloud.
    pub enabled: bool,
    /// It can be turned on now. When false, `unavailable` says why.
    pub available: bool,
    /// Why not: `cloud_not_configured`, `cloud_offline`, `cloud_budget`,
    /// `cloud_no_price` or `consent_required`.
    #[schema(required = true, max_length = 32)]
    pub unavailable: Option<String>,
    /// The one-time warning was acknowledged for this provider.
    pub warning_acknowledged: bool,
    /// The warning to show, naming the provider.
    #[schema(required = true, max_length = 512)]
    pub warning: Option<String>,
    /// The consent message to copy while the meeting is sent to the cloud,
    /// naming the provider.
    #[schema(required = true, max_length = 512)]
    pub consent_message: Option<String>,
}

/// `POST /v1/meetings/current/cloud-stt`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MeetingCloudSttRequest {
    /// The meeting the banner shows; refused if another one is in progress.
    #[schema(minimum = 1)]
    pub meeting: i64,
    /// On (true) or off (false).
    pub enabled: bool,
    /// The user read the warning that spoken secrets reach the provider.
    /// Needed only the first time for each provider.
    #[serde(default)]
    pub warning_acknowledged: bool,
}

/// Why turning it on was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeetingCloudSttError {
    /// 409 with this `cloud_code` and message.
    Refused(&'static str, &'static str),
    /// 503.
    Unavailable,
}

/// The daemon's side. Absent in a local-only build.
pub trait MeetingCloudSttControl: Send + Sync {
    /// The banner's view for `meeting`.
    fn state(
        &self,
        meeting: CurrentMeeting,
    ) -> CatalogFuture<'_, Result<MeetingCloudStt, MeetingCloudSttError>>;

    /// Turns it on or off for `meeting` (the one in progress).
    fn set(
        &self,
        meeting: CurrentMeeting,
        enabled: bool,
        warning_acknowledged: bool,
        actor: Option<TokenId>,
    ) -> CatalogFuture<'_, Result<MeetingCloudStt, MeetingCloudSttError>>;
}

/// Shared handle in the API state.
pub type MeetingCloudSttHandle = Arc<dyn MeetingCloudSttControl>;

/// The banner's view for the meeting in progress, if there is one and the
/// build has cloud speech to text.
pub(crate) async fn current_state(
    state: &AppState,
    meeting: Option<CurrentMeeting>,
) -> Option<MeetingCloudStt> {
    let control = state.meeting_cloud_stt.as_ref()?;
    control.state(meeting?).await.ok()
}

/// The meeting banner's "Transcribe this meeting in the cloud" switch.
/// Audited.
#[utoipa::path(
    post,
    path = "/v1/meetings/current/cloud-stt",
    tag = "audio",
    operation_id = "meetingCloudStt",
    request_body = MeetingCloudSttRequest,
    responses(
        (status = 200, description = "Applied.", body = MeetingCloudStt),
        (status = 409, description = "No meeting, another meeting, or not allowed now: see `cloud_code`."),
        (status = 503, description = "Cloud speech to text is not part of this build."),
    ),
)]
pub async fn set_cloud_stt(state: AppState, request: Request<Body>) -> Response {
    let actor = request.extensions().get::<Caller>().map(|caller| caller.id);
    let body: MeetingCloudSttRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(control) = state.meeting_cloud_stt.clone() else {
        return json_error(
            ErrorCode::Unavailable,
            "cloud speech to text is not part of this build",
        );
    };
    let meeting = match state.audio.runtime_handle() {
        Some(runtime) => {
            tokio::task::spawn_blocking(move || runtime.meeting()).await.unwrap_or(None)
        }
        None => None,
    };
    let Some(meeting) = meeting else {
        return json_error_cloud(ErrorCode::Conflict, "no meeting is in progress", "no_meeting");
    };
    if meeting.id != body.meeting {
        return json_error_cloud(
            ErrorCode::Conflict,
            "another meeting is in progress now",
            "meeting_changed",
        );
    }
    match control.set(meeting, body.enabled, body.warning_acknowledged, actor).await {
        Ok(view) => Json(view).into_response(),
        Err(MeetingCloudSttError::Refused(code, message)) => {
            json_error_cloud(ErrorCode::Conflict, message, code)
        }
        Err(MeetingCloudSttError::Unavailable) => crate::error::unavailable(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_messages_name_the_provider() {
        let message = cloud_consent_message("Deepgram");
        assert!(message.contains("Deepgram"));
        assert!(!message.contains("on my device"), "it is no longer local");
        let warning = cloud_stt_warning("OpenAI");
        assert!(warning.contains("OpenAI") && warning.contains("secrets"));
        assert!(warning.len() <= 512 && message.len() <= 512);
    }
}
