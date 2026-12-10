//! Route handlers. Captured text is returned as data and labeled untrusted.

use axum::extract::State;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::error::not_found;
use crate::read_routes::{apps, events, frame, frame_image, search, timeline};
use crate::route::{find_route, RouteId};
use crate::state::AppState;
use crate::write_routes::{
    create_token, delete_token, forget, list_tokens, pause, read_settings, resume, update_settings,
};

/// `{"ok":true}` and nothing else.
#[derive(Debug, Serialize)]
struct Ping {
    ok: bool,
}

/// Dispatches a matched route.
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
        RouteId::Ping => Json(Ping { ok: true }).into_response(),
        RouteId::Health => health(&state),
        RouteId::Search => search(state, request).await,
        RouteId::Timeline => timeline(state, request).await,
        RouteId::Frame => frame(state, request).await,
        RouteId::FrameImage => frame_image(state, request).await,
        RouteId::Apps => apps(state).await,
        RouteId::Events => events(state, request).await,
        RouteId::Pause => pause(state, request).await,
        RouteId::Resume => resume(state, request).await,
        RouteId::Forget => forget(state, request).await,
        RouteId::ListTokens => list_tokens(state).await,
        RouteId::CreateToken => create_token(state, request).await,
        RouteId::DeleteToken => delete_token(state, request).await,
        RouteId::ReadSettings => read_settings(state).await,
        RouteId::UpdateSettings => update_settings(state, request).await,
    }
}

/// Unmatched paths. Authentication already ran.
pub async fn unknown() -> Response {
    not_found()
}

fn health(state: &AppState) -> Response {
    let report = state.health.borrow().clone();
    Json(serde_json::json!({
        "state": health_state(report.state),
        "reasons": report.reasons.iter().copied().map(health_reason).collect::<Vec<_>>(),
        "last_frame_persisted_at": report.last_frame_persisted_at,
        "last_trigger_at": report.last_trigger_at,
        "disk_free_bytes": report.disk_free_bytes,
        "db_ok": report.db_ok,
        "permissions": {
            "screen_recording": report.permissions.screen_recording,
            "accessibility": report.permissions.accessibility,
        },
        "recovery": report.recovery,
        "healthy": report.healthy(),
        "metrics": {
            "frames_captured": report.metrics.frames_captured,
            "frames_skipped_same": report.metrics.frames_skipped_same,
            "frames_dropped_backpressure": report.metrics.frames_dropped_backpressure,
            "ocr_runs": report.metrics.ocr_runs,
            "scrub_hits": report.metrics.scrub_hits,
            "db_write_errors": report.metrics.db_write_errors,
            "gate_skips": report.metrics.gate_skips,
        },
    }))
    .into_response()
}

pub(crate) fn health_state(state: aftersight_core::HealthState) -> &'static str {
    use aftersight_core::HealthState;
    match state {
        HealthState::Stopped => "stopped",
        HealthState::Starting => "starting",
        HealthState::Running => "running",
        HealthState::Paused => "paused",
        HealthState::Degraded => "degraded",
        HealthState::Faulted => "faulted",
    }
}

pub(crate) fn health_reason(reason: aftersight_core::HealthReason) -> &'static str {
    use aftersight_core::HealthReason;
    match reason {
        HealthReason::Stalled => "stalled",
        HealthReason::DiskLow => "disk_low",
        HealthReason::DiskFull => "disk_full",
        HealthReason::DbFault => "db_fault",
        HealthReason::CrashLoop => "crash_loop",
        HealthReason::PermissionRevoked => "permission_revoked",
        HealthReason::NoAx => "no_ax",
        HealthReason::CaptureWedge => "capture_wedge",
        HealthReason::KeyUnavailable => "key_unavailable",
    }
}
