//! Route handlers. Search, frames, and settings arrive in a later pass.

use axum::extract::State;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::error::{not_found, not_implemented};
use crate::route::{find_route, RouteId};
use crate::state::AppState;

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
        RouteId::Search
        | RouteId::Timeline
        | RouteId::Frame
        | RouteId::FrameImage
        | RouteId::Apps
        | RouteId::Events
        | RouteId::Pause
        | RouteId::Resume
        | RouteId::Forget
        | RouteId::ListTokens
        | RouteId::CreateToken
        | RouteId::DeleteToken
        | RouteId::ReadSettings
        | RouteId::UpdateSettings => not_implemented(),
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

fn health_state(state: aftersight_core::HealthState) -> &'static str {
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

fn health_reason(reason: aftersight_core::HealthReason) -> &'static str {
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
