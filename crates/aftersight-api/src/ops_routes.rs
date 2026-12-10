//! CLI session, doctor, and export. Responses carry no captured text.
#![allow(clippy::result_large_err)]

use aftersight_core::{HealthReason, HealthState};
use axum::body::Body;
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::error::{forbidden, invalid, unavailable};
use crate::middleware::{Caller, Transport};
use crate::scope::Scope;
use crate::state::AppState;
use crate::wire::{
    CheckStatus, DoctorCheck, DoctorCheckId, DoctorReport, ExportRequest, ExportStarted,
    SessionClient, SessionRequest, SessionToken,
};
use crate::write_routes::json_required;

/// Returns the CLI session bearer for a scope. Unix socket only. Audited.
///
/// The daemon seals one bearer per scope in `secrets.db` at start. A same-uid
/// peer on the Unix socket may ask for one without a bearer; that is how the
/// CLI runs without `AFTERSIGHT_TOKEN` and without opening the keychain itself.
/// Over TCP the route is refused even with an admin bearer.
#[utoipa::path(
    post,
    path = "/v1/session",
    tag = "admin",
    operation_id = "cliSession",
    request_body = SessionRequest,
    responses(
        (status = 200, description = "The stored session bearer for that scope.", body = SessionToken),
        (status = 400, description = "The scope is not read, control, or admin, or `client` is `desktop` with a scope other than admin."),
        (status = 403, description = "The request did not arrive on the Unix socket."),
        (status = 503, description = "The daemon has no session for that scope. Restart it to issue one."),
    ),
)]
pub async fn session(state: AppState, request: Request<Body>) -> Response {
    if request.extensions().get::<Transport>().copied() != Some(Transport::Unix) {
        return forbidden();
    }
    let body: SessionRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let bearer = match body.client {
        SessionClient::Cli => state.sessions.get(body.scope),
        SessionClient::Desktop if body.scope == Scope::Admin => state.sessions.desktop(),
        SessionClient::Desktop => return invalid("the desktop session is admin scope"),
    };
    match bearer {
        Some(token) => {
            Json(SessionToken { scope: body.scope, token: token.to_owned() }).into_response()
        }
        None => unavailable(),
    }
}

/// Checks that need the daemon's view: database, audit chain, settings, key,
/// disk, permissions, and capture. Read-only. Audited.
#[utoipa::path(
    get,
    path = "/v1/doctor",
    tag = "admin",
    operation_id = "doctor",
    responses((status = 200, description = "Every check, in a fixed order.", body = DoctorReport)),
)]
pub async fn doctor(state: AppState) -> Response {
    let report = state.health.borrow().clone();
    let mut checks = Vec::with_capacity(8);
    checks.push(database_check(&state, report.db_ok).await);
    checks.push(audit_check(&state).await);
    checks.push(settings_check(&state));
    checks.push(keychain_check(&report.reasons));
    checks.push(disk_check(&report.reasons, report.disk_free_bytes));
    checks.push(permission_check(
        DoctorCheckId::ScreenRecording,
        report.permissions.screen_recording,
        CheckStatus::Fail,
        "Screen Recording",
        "Nothing is captured without it.",
    ));
    checks.push(permission_check(
        DoctorCheckId::Accessibility,
        report.permissions.accessibility,
        CheckStatus::Warn,
        "Accessibility",
        "Text falls back to OCR, which is slower and less accurate.",
    ));
    checks.push(capture_check(report.state, &report.reasons));
    Json(DoctorReport { checks }).into_response()
}

/// Records a decrypted export in the audit log before the CLI fetches frames.
///
/// The row's target is the range. Each image fetched afterwards is audited as
/// `frames.image` as usual.
#[utoipa::path(
    post,
    path = "/v1/export",
    tag = "read",
    operation_id = "startExport",
    request_body = ExportRequest,
    responses(
        (status = 200, description = "The export is recorded.", body = ExportStarted),
        (status = 400, description = "The body is invalid, or `from` is after `to`."),
    ),
)]
pub async fn export(state: AppState, request: Request<Body>) -> Response {
    let caller = request.extensions().get::<Caller>().copied();
    let body: ExportRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.from > body.to {
        return invalid("from is after to");
    }
    let target = format!("{}..{}", body.from, body.to);
    match state
        .writer
        .append_chained_audit(
            state.clock.now_ms(),
            caller.map(|caller| caller.id),
            "export",
            Some(&target),
            "ok",
        )
        .await
    {
        Ok(audit_id) => Json(ExportStarted { audit_id }).into_response(),
        Err(_err) => unavailable(),
    }
}

fn check(
    id: DoctorCheckId,
    status: CheckStatus,
    summary: String,
    fix: Option<&str>,
) -> DoctorCheck {
    DoctorCheck { id, status, summary, fix: fix.map(str::to_owned) }
}

async fn database_check(state: &AppState, db_ok: bool) -> DoctorCheck {
    let id = DoctorCheckId::Database;
    if !db_ok {
        return check(
            id,
            CheckStatus::Fail,
            "The database writer has faulted. Nothing is being stored.".to_owned(),
            Some(
                "Run `aftersight restart`. The database file is kept. If the fault returns, \
                  copy the data directory somewhere safe before changing anything.",
            ),
        );
    }
    match state.reader.quick_check().await {
        Ok(true) => check(id, CheckStatus::Ok, "PRAGMA quick_check: ok.".to_owned(), None),
        Ok(false) => check(
            id,
            CheckStatus::Fail,
            "PRAGMA quick_check reported damage.".to_owned(),
            Some(
                "Stop the daemon and copy the data directory before anything else. Do not \
                  delete it. Restore from a backup if you have one.",
            ),
        ),
        Err(_err) => check(
            id,
            CheckStatus::Fail,
            "The integrity check could not run.".to_owned(),
            Some("Run `aftersight restart`, then `aftersight doctor` again."),
        ),
    }
}

async fn audit_check(state: &AppState) -> DoctorCheck {
    let id = DoctorCheckId::AuditChain;
    match state.writer.verify_audit_chain().await {
        Ok(None) => {
            check(id, CheckStatus::Ok, "Every audit row matches the chain.".to_owned(), None)
        }
        Ok(Some(row)) => check(
            id,
            CheckStatus::Fail,
            format!("Audit row {row} does not match the chain. The log may have been altered."),
            Some("Keep the database as evidence. Doctor never rewrites the audit log."),
        ),
        Err(_err) => check(
            id,
            CheckStatus::Fail,
            "The audit chain could not be read.".to_owned(),
            Some("Run `aftersight restart`, then `aftersight doctor` again."),
        ),
    }
}

/// The settings in force, then `settings.toml` as the next start would load it.
fn settings_check(state: &AppState) -> DoctorCheck {
    let id = DoctorCheckId::Settings;
    let violations = state.settings.get().validate();
    if !violations.is_empty() {
        let listed: Vec<String> = violations.iter().map(ToString::to_string).collect();
        return check(
            id,
            CheckStatus::Fail,
            bounded(&format!("Invalid settings in force: {}.", listed.join("; "))),
            Some("Correct those values in settings.toml, or with PATCH /v1/settings."),
        );
    }
    let Some(dir) = state.settings.config_dir() else {
        return check(id, CheckStatus::Ok, "The settings in force are valid.".to_owned(), None);
    };
    match aftersight_config::Settings::load(
        dir,
        &aftersight_config::Env::empty(),
        &aftersight_config::Overrides::default(),
    ) {
        Ok(_) => check(
            id,
            CheckStatus::Ok,
            "The settings in force are valid, and settings.toml loads.".to_owned(),
            None,
        ),
        Err(err) => check(
            id,
            CheckStatus::Fail,
            bounded(&format!(
                "settings.toml does not load ({}). The daemon keeps the settings it started with, \
                 but the next start will fail.",
                single_line(&err.to_string())
            )),
            Some(
                "Correct the key or value named above in settings.toml in the Aftersight config \
                  directory (unknown keys are refused, not ignored), then run `aftersight doctor` \
                  again before restarting.",
            ),
        ),
    }
}

fn single_line(text: &str) -> String {
    text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect()
}

/// Summaries are at most 512 bytes, as the schema says.
fn bounded(text: &str) -> String {
    let mut end = text.len().min(512);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn keychain_check(reasons: &[HealthReason]) -> DoctorCheck {
    if reasons.contains(&HealthReason::KeyUnavailable) {
        return check(
            DoctorCheckId::Keychain,
            CheckStatus::Fail,
            "The media key could not be unwrapped from the login keychain.".to_owned(),
            Some("Unlock the login keychain, then run `aftersight restart`."),
        );
    }
    check(
        DoctorCheckId::Keychain,
        CheckStatus::Ok,
        "The master key is available; no keychain fault was reported.".to_owned(),
        None,
    )
}

fn disk_check(reasons: &[HealthReason], free: Option<u64>) -> DoctorCheck {
    let free_text = free.map_or_else(|| "unknown".to_owned(), free_space);
    if reasons.contains(&HealthReason::DiskFull) {
        return check(
            DoctorCheckId::Disk,
            CheckStatus::Fail,
            format!("The data volume is full ({free_text} free). Capture has stopped."),
            Some("Free disk space, or lower retention.keep_days or retention.max_storage_gb."),
        );
    }
    if reasons.contains(&HealthReason::DiskLow) {
        return check(
            DoctorCheckId::Disk,
            CheckStatus::Warn,
            format!("Disk space is low ({free_text} free). Quality is reduced."),
            Some("Free disk space, or lower retention.keep_days."),
        );
    }
    check(DoctorCheckId::Disk, CheckStatus::Ok, format!("{free_text} free."), None)
}

fn free_space(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        format!("{}.{} GiB", bytes / GIB, bytes % GIB * 10 / GIB)
    } else {
        format!("{} MiB", bytes / (1024 * 1024))
    }
}

fn permission_check(
    id: DoctorCheckId,
    granted: bool,
    missing: CheckStatus,
    name: &str,
    effect: &str,
) -> DoctorCheck {
    if granted {
        return check(id, CheckStatus::Ok, format!("{name} is granted."), None);
    }
    DoctorCheck {
        id,
        status: missing,
        summary: format!("{name} is not granted. {effect}"),
        fix: Some(format!(
            "Open System Settings > Privacy & Security > {name}, turn on Aftersight, then run \
             `aftersight restart`."
        )),
    }
}

fn capture_check(state: HealthState, reasons: &[HealthReason]) -> DoctorCheck {
    let names: Vec<&str> = reasons
        .iter()
        .map(|reason| crate::wire::HealthReasonName::from(*reason).as_str())
        .collect();
    let listed = if names.is_empty() { String::new() } else { format!(" ({})", names.join(", ")) };
    let name = crate::wire::HealthStateName::from(state).as_str();
    let (status, fix) = match state {
        HealthState::Running | HealthState::Paused | HealthState::Starting => {
            (CheckStatus::Ok, None)
        }
        HealthState::Stopped => {
            (CheckStatus::Warn, Some("Run `aftersight start`, or check capture.enabled."))
        }
        HealthState::Degraded => (CheckStatus::Warn, Some("See the other checks for the cause.")),
        HealthState::Faulted => {
            (CheckStatus::Fail, Some("Fix the cause above, then run `aftersight restart`."))
        }
    };
    check(DoctorCheckId::Capture, status, format!("Capture is {name}{listed}."), fix)
}
