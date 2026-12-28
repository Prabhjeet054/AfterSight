//! Route handlers. Captured text is returned as data and labeled untrusted.

use axum::extract::State;
use axum::http::{header, HeaderValue, Request};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::error::not_found;
use crate::read_routes::{apps, events, frame, frame_boxes, frame_image, search, timeline};
use crate::route::{find_route, RouteId};
use crate::state::AppState;
use crate::wire::{
    Health, HealthGovernor, HealthMetrics, HealthPermissions, HealthPipeline, HealthReasonName,
    HealthStateName, PauseState, Ping, PipelineDrops, PipelineSkips,
};
use crate::write_routes::{
    create_token, delete_token, forget, list_tokens, pause, read_settings, resume, update_settings,
};

/// Dispatches a matched route.
// A flat table, one arm per route; splitting it hides the route list.
#[allow(clippy::too_many_lines)]
pub async fn dispatch(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
) -> Response {
    let Some(spec) = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .and_then(|path| find_route(request.method(), path.as_str()))
    else {
        return not_found();
    };
    match spec.id {
        RouteId::Ping => ping(),
        RouteId::Health => health(&state),
        RouteId::Search => search(state, request).await,
        RouteId::Timeline => timeline(state, request).await,
        RouteId::Frame => frame(state, request).await,
        RouteId::FrameImage => frame_image(state, request).await,
        RouteId::FrameBoxes => frame_boxes(state, request).await,
        RouteId::Apps => apps(state).await,
        RouteId::Events => events(state, request).await,
        RouteId::Pause => pause(state, request).await,
        RouteId::Resume => resume(state, request).await,
        RouteId::Reindex => crate::write_routes::reindex(state, request).await,
        RouteId::Forget => forget(state, request).await,
        RouteId::ListTokens => list_tokens(state).await,
        RouteId::CreateToken => create_token(state, request).await,
        RouteId::DeleteToken => delete_token(state, request).await,
        RouteId::ReadSettings => read_settings(state).await,
        RouteId::UpdateSettings => update_settings(state, request).await,
        RouteId::OpenApi => openapi_document(),
        RouteId::Session => crate::ops_routes::session(state, request).await,
        RouteId::Doctor => crate::ops_routes::doctor(state).await,
        RouteId::Export => crate::ops_routes::export(state, request).await,
        RouteId::McpSearch => crate::mcp_routes::search(state, request).await,
        RouteId::McpFrameText => crate::mcp_routes::frame_text(state, request).await,
        RouteId::McpRecentActivity => crate::mcp_routes::recent_activity(state, request).await,
        RouteId::McpApps => crate::mcp_routes::apps(state, request).await,
        RouteId::McpTranscripts => crate::mcp_routes::transcripts(state, request).await,
        RouteId::McpMeetings => crate::mcp_routes::meetings(state, request).await,
        RouteId::McpMeetingTranscript => {
            crate::mcp_routes::meeting_transcript(state, request).await
        }
        RouteId::Permissions => crate::onboarding::permissions(state).await,
        RouteId::RequestPermission => crate::onboarding::request_permission(state, request).await,
        RouteId::TestCapture => crate::onboarding::test_capture(state, request).await,
        RouteId::Storage => crate::data::storage(state).await,
        RouteId::DeleteAllData => crate::data::delete_all(state, request).await,
        RouteId::AudioStatus => crate::audio_routes::status(state).await,
        RouteId::AudioJurisdictions => crate::audio_routes::list_jurisdictions(state),
        RouteId::AudioConsent => crate::audio_routes::consent(state, request).await,
        RouteId::AudioPermissions => crate::audio_routes::permissions(state).await,
        RouteId::AudioRequestPermission => {
            crate::audio_routes::request_permission(state, request).await
        }
        RouteId::AudioInstallModels => crate::audio_routes::install_models(state, request).await,
        RouteId::AudioEnable => crate::audio_routes::enable(state, request).await,
        RouteId::AudioDisable => crate::audio_routes::disable(state, request).await,
        RouteId::AudioMode => crate::audio_routes::set_mode(state, request).await,
        RouteId::AudioJurisdiction => crate::audio_routes::set_jurisdiction(state, request).await,
        RouteId::AudioMeetingNotice => {
            crate::audio_routes::set_meeting_notice(state, request).await
        }
        RouteId::AudioMute => crate::audio_routes::mute(state, request).await,
        RouteId::AudioPreview => crate::audio_routes::preview(state).await,
        RouteId::AudioConsents => crate::audio_routes::consents(state).await,
        RouteId::MeetingDecision => crate::audio_routes::meeting_decision(state, request).await,
        RouteId::MeetingCloudStt => {
            crate::meeting_cloud_routes::set_cloud_stt(state, request).await
        }
        RouteId::Meetings => crate::meeting_routes::meetings(state, request).await,
        RouteId::Meeting => crate::meeting_routes::meeting(state, request).await,
        RouteId::TranscriptSearch => {
            crate::meeting_routes::search_transcripts(state, request).await
        }
        RouteId::AudioStream => crate::meeting_routes::stream_chunk(state, request).await,
        RouteId::ForgetMeeting => crate::meeting_routes::forget_meeting(state, request).await,
        RouteId::StartMeeting => crate::meeting_routes::start_meeting(state, request).await,
        RouteId::StopMeeting => crate::meeting_routes::stop_meeting(state, request).await,
        RouteId::RenameSpeaker => crate::meeting_routes::rename_speaker(state, request).await,
        RouteId::MergeSpeakers => crate::meeting_routes::merge_speakers(state, request).await,
        RouteId::DeleteSpeaker => crate::meeting_routes::delete_speaker(state, request).await,
        RouteId::ListSpeakers => crate::meeting_routes::list_speakers(state).await,
        RouteId::CreateChatSession => crate::chat_routes::create_session(state, request).await,
        RouteId::ListChatSessions => crate::chat_routes::list_sessions(state, request).await,
        RouteId::DeleteChatHistory => crate::chat_routes::delete_all(state).await,
        RouteId::ChatSession => crate::chat_routes::get_session(state, request).await,
        RouteId::DeleteChatSession => crate::chat_routes::delete_session(state, request).await,
        RouteId::AskChat => crate::chat_routes::ask(state, request).await,
        RouteId::Models => crate::model_routes::list_models(state).await,
        RouteId::VerifyModels => crate::model_routes::verify_models(state).await,
        RouteId::InstallModel => crate::model_routes::install_model(state, request).await,
        RouteId::DeleteModel => crate::model_routes::delete_model(state, request).await,
        RouteId::LlmModels => crate::model_routes::list_llm_models(state).await,
        RouteId::SelectLlmModel => crate::model_routes::select_llm_model(state, request).await,
        RouteId::UpdateManifest => crate::update_routes::fetch_manifest(state).await,
        RouteId::UpdatePackage => crate::update_routes::fetch_package(state, request).await,
        RouteId::EgressStatus => crate::egress_routes::status(&state),
        RouteId::EgressOffline => crate::egress_routes::set_offline(state, request).await,
        RouteId::EgressPanicStop => crate::egress_routes::panic_stop(state, request).await,
        RouteId::EgressLedger => crate::egress_routes::ledger(state, request).await,
        id @ (RouteId::ListPreviews
        | RouteId::GetPreview
        | RouteId::TrimPreview
        | RouteId::ApprovePreview
        | RouteId::CancelPreview
        | RouteId::ListGrants
        | RouteId::CreateGrant
        | RouteId::RevokeGrant
        | RouteId::CloudBudget) => crate::cloud_routes::dispatch(id, state, request).await,
        id @ (RouteId::ListCloudProviders
        | RouteId::CreateCloudProvider
        | RouteId::DeleteCloudProvider
        | RouteId::SetCloudProviderKey
        | RouteId::CloudProviderModels
        | RouteId::SetCloudProviderModel) => {
            crate::cloud_provider_routes::dispatch(id, state, request).await
        }
    }
}

/// Unmatched paths. Authentication already ran.
pub async fn unknown() -> Response {
    not_found()
}

/// Liveness. The only route that takes no token. It returns nothing else.
#[utoipa::path(
    get,
    path = "/v1/ping",
    tag = "system",
    operation_id = "ping",
    responses((status = 200, description = "The daemon is listening.", body = Ping)),
)]
pub fn ping() -> Response {
    Json(Ping { ok: true }).into_response()
}

/// Supervisor health and process counters.
#[utoipa::path(
    get,
    path = "/v1/health",
    tag = "system",
    operation_id = "health",
    responses((status = 200, description = "The latest supervisor report.", body = Health)),
)]
pub fn health(state: &AppState) -> Response {
    let report = state.health.borrow().clone();
    let metrics = &report.metrics;
    let pipeline = &report.pipeline;
    Json(Health {
        version: aftersight_core::HEALTH_VERSION,
        state: report.state.into(),
        reasons: report.reasons.iter().copied().map(HealthReasonName::from).collect(),
        last_frame_persisted_at: report.last_frame_persisted_at,
        last_trigger_at: report.last_trigger_at,
        disk_free_bytes: report.disk_free_bytes,
        db_ok: report.db_ok,
        permissions: HealthPermissions {
            screen_recording: report.permissions.screen_recording,
            accessibility: report.permissions.accessibility,
        },
        recovery: report.recovery.map(str::to_owned),
        healthy: report.healthy(),
        pause: state
            .control
            .as_ref()
            .map_or(PauseState { paused: false, until: None }, |control| {
                crate::write_routes::pause_state(control.status(state.clock.now_ms()))
            }),
        metrics: HealthMetrics {
            frames_captured: metrics.frames_captured,
            frames_skipped_same: metrics.frames_skipped_same,
            frames_dropped_backpressure: metrics.frames_dropped_backpressure,
            ocr_runs: metrics.ocr_runs,
            scrub_hits: metrics.scrub_hits,
            db_write_errors: metrics.db_write_errors,
            frames_image_redacted: metrics.frames_image_redacted,
            frames_image_dropped_unmapped: metrics.frames_image_dropped_unmapped,
            gate_skips: metrics.gate_skips.to_vec(),
        },
        pipeline: HealthPipeline {
            triggers: pipeline.triggers,
            coalesced_away: pipeline.coalesced_away,
            fanout: pipeline.fanout,
            persisted: pipeline.persisted,
            skipped: PipelineSkips {
                unchanged: pipeline.skipped[0],
                paused: pipeline.skipped[1],
                locked: pipeline.skipped[2],
                sleeping: pipeline.skipped[3],
                excluded: pipeline.skipped[4],
                private_window: pipeline.skipped[5],
                secure_field: pipeline.skipped[6],
                rate_limited: pipeline.skipped[7],
                disk: pipeline.skipped[8],
                faulted: pipeline.skipped[9],
                disabled: pipeline.skipped[10],
                secret: pipeline.skipped[11],
                protected: pipeline.skipped[12],
                excluded_visible: pipeline.skipped[13],
            },
            dropped: PipelineDrops {
                stage_timeout: pipeline.dropped[0],
                backpressure: pipeline.dropped[1],
                channel_full: pipeline.dropped[2],
                fault: pipeline.dropped[3],
                rejected: pipeline.dropped[4],
            },
            unresolved: pipeline.unresolved(),
            restarts: pipeline.restarts,
        },
        governor: report.governor.as_ref().map(HealthGovernor::from),
        index: report.index.as_ref().map(crate::wire::HealthIndex::from),
        audio: report.audio.as_ref().map(crate::wire::HealthAudio::from),
        llm: report.llm.as_ref().map(crate::wire::HealthLlm::from),
        platform: report.platform.as_ref().map(crate::wire::HealthPlatform::from),
        components_healthy: report.components_healthy(),
    })
    .into_response()
}

/// This document. It is built once from the route handlers and cached.
#[utoipa::path(
    get,
    path = "/v1/openapi.json",
    tag = "system",
    operation_id = "openApi",
    responses((
        status = 200,
        description = "The OpenAPI 3.1 document for this daemon.",
        content_type = "application/json",
        body = Object,
    )),
)]
pub fn openapi_document() -> Response {
    let mut response = crate::openapi::document_bytes().into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

pub(crate) fn health_state(state: aftersight_core::HealthState) -> &'static str {
    HealthStateName::from(state).as_str()
}

pub(crate) fn health_reason(reason: aftersight_core::HealthReason) -> &'static str {
    HealthReasonName::from(reason).as_str()
}
