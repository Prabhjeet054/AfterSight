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
    checks.push(keychain_check(&report.reasons, state.keystore));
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
    checks.extend(phase1_checks(&state, &report).await);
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
    let mut target = format!("{}..{}", body.from, body.to);
    if body.include_audio {
        target.push_str(" audio");
    }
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

fn keychain_check(
    reasons: &[HealthReason],
    store: Option<aftersight_platform::KeyStoreKind>,
) -> DoctorCheck {
    use aftersight_platform::KeyStoreKind;
    let store = store.unwrap_or(KeyStoreKind::Keychain);
    if reasons.contains(&HealthReason::KeyUnavailable) {
        let fix = match store {
            KeyStoreKind::Tpm => {
                "A TPM-wrapped key works only on the PC and TPM that created it. If the TPM was \
                 cleared, the existing data cannot be read again; move the data folder aside to \
                 start over."
            }
            KeyStoreKind::Dpapi => {
                "Sign in as the Windows user who created the data, then run `aftersight restart`."
            }
            KeyStoreKind::SecretService => {
                "Unlock the login keyring (Passwords and Keys, or KWallet Manager), then run \
                 `aftersight restart`."
            }
            KeyStoreKind::Passphrase => "Run `aftersight restart`, then `aftersight unlock`.",
            _ => "Unlock the login keychain, then run `aftersight restart`.",
        };
        return check(
            DoctorCheckId::Keychain,
            CheckStatus::Fail,
            format!("The media key could not be unwrapped from {}.", store.label()),
            Some(fix),
        );
    }
    check(
        DoctorCheckId::Keychain,
        CheckStatus::Ok,
        format!("The master key is available, kept in {}.", store.label()),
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

async fn phase1_checks(
    state: &AppState,
    report: &aftersight_core::HealthReport,
) -> Vec<DoctorCheck> {
    let settings = state.settings.get();
    let audio = state.audio.clone();
    let grants = tokio::task::spawn_blocking(move || audio.grants()).await.ok().flatten();
    let mut checks = Vec::with_capacity(7);
    let no_server = report
        .audio
        .as_ref()
        .is_some_and(|audio| audio.reasons.contains(&aftersight_core::AudioReason::NoAudioServer));
    checks.push(if no_server {
        no_audio_server_check()
    } else {
        microphone_check(grants, settings.audio.enabled)
    });
    checks.push(system_audio_check(grants, settings.audio.enabled));
    checks.push(consent_check(state, &settings).await);
    checks.push(model_hash_check(state).await);
    checks.push(ollama_check(state, report, &settings).await);
    checks.push(index_check(report));
    checks.push(governor_check(report));
    checks
}

/// Linux without `PipeWire`: nothing can record, whatever the grants say.
fn no_audio_server_check() -> DoctorCheck {
    check(
        DoctorCheckId::Microphone,
        CheckStatus::Fail,
        "Audio is on but no PipeWire server answers.".to_owned(),
        Some(
            "Install pipewire-pulse (it replaces PulseAudio and keeps your apps working), log out \
             and back in, then run `aftersight restart`. In a Flatpak, grant the PipeWire socket: \
             flatpak override --user --filesystem=xdg-run/pipewire-0 com.aftersight.app",
        ),
    )
}

fn microphone_check(grants: Option<crate::AudioGrants>, audio_on: bool) -> DoctorCheck {
    let id = DoctorCheckId::Microphone;
    let Some(grants) = grants else {
        return check(id, CheckStatus::Ok, "The microphone was not sampled.".to_owned(), None);
    };
    let name = match grants.microphone {
        crate::MicGrant::Authorized => "authorized",
        crate::MicGrant::NotDetermined => "not_determined",
        crate::MicGrant::Denied => "denied",
        crate::MicGrant::Restricted => "restricted",
    };
    if audio_on && grants.microphone != crate::MicGrant::Authorized {
        return check(
            id,
            CheckStatus::Fail,
            format!("Audio is on and the microphone is {name}."),
            Some(
                "Open System Settings > Privacy & Security > Microphone, turn on Aftersight, \
                 then run `aftersight restart`.",
            ),
        );
    }
    check(id, CheckStatus::Ok, format!("The microphone is {name}."), None)
}

fn system_audio_check(grants: Option<crate::AudioGrants>, audio_on: bool) -> DoctorCheck {
    use crate::SystemAudioGrant;
    let id = DoctorCheckId::SystemAudio;
    let Some(grants) = grants else {
        return check(id, CheckStatus::Ok, "System audio was not sampled.".to_owned(), None);
    };
    let (status, summary, fix) = match grants.system_audio {
        SystemAudioGrant::Requested => (CheckStatus::Ok, "System audio was requested.", None),
        SystemAudioGrant::Unsupported => (
            CheckStatus::Warn,
            "This Mac cannot record system audio.",
            Some("The microphone still works. System audio needs macOS 14.2 or later."),
        ),
        SystemAudioGrant::NotRequested if audio_on => (
            CheckStatus::Warn,
            "System audio has not been requested.",
            Some(
                "Open Aftersight and allow system audio if you want meeting audio from other apps.",
            ),
        ),
        SystemAudioGrant::NotRequested => {
            (CheckStatus::Ok, "System audio has not been requested.", None)
        }
    };
    check(id, status, summary.to_owned(), fix)
}

async fn consent_check(state: &AppState, settings: &aftersight_config::Settings) -> DoctorCheck {
    let id = DoctorCheckId::ConsentAck;
    if !settings.audio.enabled {
        return check(
            id,
            CheckStatus::Ok,
            "Audio is off; no consent acknowledgement is required.".to_owned(),
            None,
        );
    }
    match state
        .writer
        .consent_ack(
            aftersight_db::ConsentKind::AudioEnable,
            &settings.consent.jurisdiction,
            aftersight_config::AUDIO_NOTICE_VERSION,
            0,
        )
        .await
    {
        Ok(Some(_)) => check(
            id,
            CheckStatus::Ok,
            "The desktop audio consent acknowledgement is recorded.".to_owned(),
            None,
        ),
        Ok(None) => check(
            id,
            CheckStatus::Fail,
            "Audio is on without a consent acknowledgement.".to_owned(),
            Some(
                "Turn audio off, then enable it again from the desktop app. The CLI cannot \
                 acknowledge consent.",
            ),
        ),
        Err(_err) => check(
            id,
            CheckStatus::Fail,
            "The consent acknowledgement could not be read.".to_owned(),
            Some("Run `aftersight doctor` again. If this stays, restart the daemon."),
        ),
    }
}

async fn model_hash_check(state: &AppState) -> DoctorCheck {
    let id = DoctorCheckId::ModelHashes;
    let Some(catalog) = state.models.clone() else {
        return check(id, CheckStatus::Ok, "No model store is configured.".to_owned(), None);
    };
    match catalog.verify().await {
        Ok(rows) if rows.iter().all(|row| row.ok) => check(
            id,
            CheckStatus::Ok,
            format!("{} installed model(s) match the signed manifest.", rows.len()),
            None,
        ),
        Ok(rows) => {
            let bad = rows.iter().find(|row| !row.ok);
            let (name, code) = bad.map_or(("unknown", "AS-MODEL-003"), |row| {
                (row.id.as_str(), row.code.map_or("AS-MODEL-003", |code| code.as_str()))
            });
            check(
                id,
                CheckStatus::Fail,
                format!("{name} failed {code}."),
                Some("Run `aftersight models install` for that model id."),
            )
        }
        Err(()) => check(
            id,
            CheckStatus::Fail,
            "The model store could not be verified.".to_owned(),
            Some("Run `aftersight models verify` again after the daemon is healthy."),
        ),
    }
}

async fn ollama_check(
    state: &AppState,
    report: &aftersight_core::HealthReport,
    settings: &aftersight_config::Settings,
) -> DoctorCheck {
    let id = DoctorCheckId::Ollama;
    if !aftersight_config::is_loopback_http_url(&settings.llm.ollama_url) {
        return check(
            id,
            CheckStatus::Fail,
            "Ollama is not on a loopback address.".to_owned(),
            Some("Set llm.ollama_url to http://127.0.0.1:11434 and restart the daemon."),
        );
    }
    if !settings.llm.enabled {
        return check(id, CheckStatus::Ok, "Chat is turned off.".to_owned(), None);
    }
    if let (Some(name), Some(digest), Some(catalog)) =
        (settings.llm.model.as_deref(), settings.llm.model_digest.as_deref(), state.llm.clone())
    {
        if let Ok(models) = catalog.list(settings).await {
            match models.iter().find(|model| model.name == name) {
                Some(model) if model.digest != digest => {
                    return check(
                        id,
                        CheckStatus::Fail,
                        format!("{name} no longer matches the pinned digest."),
                        Some("Choose the model again in Settings so the new digest is pinned."),
                    );
                }
                None => {
                    return check(
                        id,
                        CheckStatus::Fail,
                        format!("{name} is not installed in Ollama."),
                        Some("Install that model in Ollama, or choose another in Settings."),
                    );
                }
                Some(_) => {}
            }
        }
    }
    match report.llm.as_ref().and_then(|llm| llm.reason) {
        Some(aftersight_core::LlmReason::NotOllama) => check(
            id,
            CheckStatus::Fail,
            "The process on the Ollama port is not Ollama.".to_owned(),
            Some("Stop the other process, or point llm.ollama_url at the local Ollama port."),
        ),
        Some(aftersight_core::LlmReason::ModelChanged) => check(
            id,
            CheckStatus::Fail,
            "The pinned model digest no longer matches Ollama.".to_owned(),
            Some("Choose the model again in Settings so the new digest is pinned."),
        ),
        Some(aftersight_core::LlmReason::ModelMissing) => check(
            id,
            CheckStatus::Fail,
            "Ollama does not have the pinned model.".to_owned(),
            Some("Install that model in Ollama, or choose another in Settings."),
        ),
        Some(aftersight_core::LlmReason::ProviderDown) => check(
            id,
            CheckStatus::Warn,
            "Ollama is not answering on the loopback port.".to_owned(),
            Some("Start Ollama, then run `aftersight doctor` again."),
        ),
        Some(_) => check(
            id,
            CheckStatus::Warn,
            "The local model is not ready.".to_owned(),
            Some("See `aftersight status` for the LLM reason."),
        ),
        None => check(id, CheckStatus::Ok, "Ollama is on loopback.".to_owned(), None),
    }
}

fn index_check(report: &aftersight_core::HealthReport) -> DoctorCheck {
    let id = DoctorCheckId::IndexLag;
    let Some(index) = &report.index else {
        return check(id, CheckStatus::Ok, "The semantic index has not reported.".to_owned(), None);
    };
    if index.lagging {
        let lag = index.lag_ms.unwrap_or(0);
        return check(
            id,
            CheckStatus::Fail,
            format!("The semantic index is {lag} ms behind."),
            Some("Wait for indexing, or run `aftersight index rebuild`."),
        );
    }
    if index.paused {
        return check(
            id,
            CheckStatus::Warn,
            "The semantic index is paused.".to_owned(),
            Some("Free disk space, then run `aftersight index status`."),
        );
    }
    check(
        id,
        CheckStatus::Ok,
        format!("The semantic index is current ({} of {}).", index.indexed, index.total),
        None,
    )
}

fn governor_check(report: &aftersight_core::HealthReport) -> DoctorCheck {
    let id = DoctorCheckId::Governor;
    let Some(governor) = &report.governor else {
        return check(id, CheckStatus::Ok, "The governor has not reported.".to_owned(), None);
    };
    let reasons: Vec<&str> = governor.reasons.iter().map(|reason| reason.as_str()).collect();
    let listed =
        if reasons.is_empty() { String::new() } else { format!(" ({})", reasons.join(", ")) };
    let summary =
        format!("Governor shed {} on {}{listed}.", governor.shed_level, governor.power.as_str());
    if reasons.is_empty() {
        check(id, CheckStatus::Ok, summary, None)
    } else {
        check(
            id,
            CheckStatus::Warn,
            summary,
            Some("Background model work is held back until the machine is idle."),
        )
    }
}
