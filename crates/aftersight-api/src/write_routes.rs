//! Control and admin routes. A created bearer is returned once and is not logged.
#![allow(clippy::result_large_err)]

use aftersight_config::{
    ApiSettings, CaptureSettings, Monitors, PrivacySettings, RetentionSettings, ScrubLevel,
    Settings, UiSettings,
};
use aftersight_db::{DbError, WriteError};
use axum::body::Body;
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::client::TokenSummary;
use crate::control::MAX_PAUSE_MINUTES;
use crate::error::{bad_request, conflict, invalid, missing, unavailable};
use crate::http_util::{json_or_empty, path_token_id};
use crate::middleware::Caller;
use crate::scope::Scope;
use crate::settings_handle::SettingsStoreError;
use crate::state::AppState;
use crate::token::issue_token;

const FORGET_MINUTES: std::ops::RangeInclusive<u32> = 1..=1_440;

/// `POST /v1/capture/pause`.
pub async fn pause(state: AppState, request: Request<Body>) -> Response {
    let body: PauseBody = match json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Some(minutes) = body.minutes {
        if !(1..=MAX_PAUSE_MINUTES).contains(&minutes) {
            return invalid("the pause length is invalid");
        }
    }
    let Some(control) = state.control.as_ref() else {
        return unavailable();
    };
    let now = state.clock.now_ms();
    control.pause(body.minutes, now);
    Json(status_json(control.status(now))).into_response()
}

/// `POST /v1/capture/resume`.
pub async fn resume(state: AppState, request: Request<Body>) -> Response {
    let _body: EmptyBody = match json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(control) = state.control.as_ref() else {
        return unavailable();
    };
    control.resume();
    Json(status_json(control.status(state.clock.now_ms()))).into_response()
}

/// `POST /v1/forget`.
pub async fn forget(state: AppState, request: Request<Body>) -> Response {
    let body: ForgetBody = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let now = state.clock.now_ms();
    let outcome = match forget_form(&body) {
        Ok(ForgetForm::Last { minutes }) => state.writer.forget_last(minutes, now).await,
        Ok(ForgetForm::Range { from, to }) => state.writer.forget_range(from, to, now).await,
        Err(response) => return response,
    };
    match outcome {
        Ok(outcome) => Json(json!({ "frames_removed": outcome.frames_removed })).into_response(),
        Err(err) => map_write(err),
    }
}

/// `GET /v1/tokens`.
pub async fn list_tokens(state: AppState) -> Response {
    match state.reader.list_tokens().await {
        Ok(rows) => {
            let tokens: Vec<TokenSummary> = rows
                .into_iter()
                .map(|row| TokenSummary {
                    id: row.id,
                    name: row.name,
                    scope: row.scope,
                    created_at: row.created_at,
                    last_used_at: row.last_used_at,
                })
                .collect();
            Json(json!({ "tokens": tokens })).into_response()
        }
        Err(_err) => unavailable(),
    }
}

/// `POST /v1/tokens`. The bearer is in this response only.
pub async fn create_token(state: AppState, request: Request<Body>) -> Response {
    let body: CreateTokenBody = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !valid_name(&body.name) {
        return invalid("the token name is invalid");
    }
    let Some(scope) = Scope::parse(&body.scope) else {
        return invalid("the token scope is invalid");
    };
    match issue_token(
        &state.writer,
        state.token_key.as_ref(),
        state.clock.as_ref(),
        &body.name,
        scope,
    )
    .await
    {
        Ok(issued) => Json(json!({
            "id": issued.id.as_raw(),
            "name": body.name,
            "scope": issued.scope.as_str(),
            "token": issued.bearer(),
        }))
        .into_response(),
        Err(_err) => unavailable(),
    }
}

/// `DELETE /v1/tokens/{id}`.
pub async fn delete_token(state: AppState, request: Request<Body>) -> Response {
    let id = match path_token_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.writer.revoke_token(id, state.clock.now_ms()).await {
        Ok(()) => Json(json!({ "revoked": true })).into_response(),
        Err(WriteError::Db(DbError::Constraint)) => missing("the token was not found"),
        Err(_err) => unavailable(),
    }
}

/// `GET /v1/settings`.
pub async fn read_settings(state: AppState) -> Response {
    Json(state.settings.get()).into_response()
}

/// `PATCH /v1/settings`. A weaker privacy value requires `confirm_weaken`.
pub async fn update_settings(state: AppState, request: Request<Body>) -> Response {
    let caller = request.extensions().get::<Caller>().copied();
    let patch: SettingsPatch = match json_required(request).await {
        Ok(patch) => patch,
        Err(response) => return response,
    };
    let mut next = state.settings.get();
    apply_patch(&mut next, &patch);
    let weakened = state.settings.get().weakening_fields(&next);
    if !weakened.is_empty() && !patch.confirm_weaken {
        return conflict("confirm_weaken is required to weaken privacy");
    }
    if let Err(err) = state.settings.replace(next) {
        return match err {
            SettingsStoreError::Invalid => invalid("the settings are invalid"),
            SettingsStoreError::Store => unavailable(),
        };
    }
    if !weakened.is_empty() {
        let target = weakened.join(",");
        if state
            .writer
            .append_chained_audit(
                state.clock.now_ms(),
                caller.map(|caller| caller.id),
                "settings.weaken",
                Some(&target),
                "ok",
            )
            .await
            .is_err()
        {
            return unavailable();
        }
    }
    Json(state.settings.get()).into_response()
}

fn status_json(status: crate::control::PauseStatus) -> serde_json::Value {
    json!({ "paused": status.paused, "until": status.until_ms })
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PauseBody {
    #[serde(default)]
    minutes: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyBody {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForgetBody {
    #[serde(default)]
    from: Option<i64>,
    #[serde(default)]
    to: Option<i64>,
    #[serde(default)]
    last_minutes: Option<u32>,
}

enum ForgetForm {
    Last { minutes: u32 },
    Range { from: i64, to: i64 },
}

fn forget_form(body: &ForgetBody) -> Result<ForgetForm, Response> {
    match (body.last_minutes, body.from, body.to) {
        (Some(minutes), None, None) => {
            if FORGET_MINUTES.contains(&minutes) {
                Ok(ForgetForm::Last { minutes })
            } else {
                Err(invalid("the forget window is invalid"))
            }
        }
        (None, Some(from), Some(to)) if from <= to => Ok(ForgetForm::Range { from, to }),
        (None, Some(_), Some(_)) => Err(invalid("from is after to")),
        _ => Err(bad_request()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTokenBody {
    name: String,
    scope: String,
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.chars().all(|ch| !ch.is_control() && ch != '\u{7f}')
}

fn map_write(err: WriteError) -> Response {
    match err {
        WriteError::Db(DbError::Invalid) => bad_request(),
        WriteError::Db(DbError::Constraint) => missing("the frame was not found"),
        _ => unavailable(),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsPatch {
    #[serde(default)]
    confirm_weaken: bool,
    capture: Option<CapturePatch>,
    privacy: Option<PrivacyPatch>,
    retention: Option<RetentionPatch>,
    api: Option<ApiPatch>,
    ui: Option<UiPatch>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturePatch {
    enabled: Option<bool>,
    idle_capture_interval_secs: Option<u32>,
    min_interval_ms: Option<u32>,
    monitors: Option<Monitors>,
    jpeg_quality: Option<u32>,
    max_frame_dimension: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivacyPatch {
    excluded_bundle_ids: Option<Vec<String>>,
    excluded_window_title_patterns: Option<Vec<String>>,
    skip_private_browsing: Option<bool>,
    scrub_level: Option<ScrubLevel>,
    pause_on_screen_lock: Option<bool>,
    ocr_preferred_bundle_ids: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetentionPatch {
    keep_days: Option<u32>,
    max_storage_gb: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiPatch {
    uds_enabled: Option<bool>,
    tcp_enabled: Option<bool>,
    tcp_port: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UiPatch {
    launch_at_login: Option<bool>,
    show_menu_bar_indicator: Option<bool>,
}

fn apply_patch(settings: &mut Settings, patch: &SettingsPatch) {
    if let Some(capture) = &patch.capture {
        apply_capture(&mut settings.capture, capture);
    }
    if let Some(privacy) = &patch.privacy {
        apply_privacy(&mut settings.privacy, privacy);
    }
    if let Some(retention) = &patch.retention {
        apply_retention(&mut settings.retention, retention);
    }
    if let Some(api) = &patch.api {
        apply_api(&mut settings.api, api);
    }
    if let Some(ui) = &patch.ui {
        apply_ui(&mut settings.ui, ui);
    }
}

fn apply_capture(current: &mut CaptureSettings, patch: &CapturePatch) {
    set(&mut current.enabled, patch.enabled);
    set(&mut current.idle_capture_interval_secs, patch.idle_capture_interval_secs);
    set(&mut current.min_interval_ms, patch.min_interval_ms);
    set(&mut current.monitors, patch.monitors.clone());
    set(&mut current.jpeg_quality, patch.jpeg_quality);
    set(&mut current.max_frame_dimension, patch.max_frame_dimension);
}

fn apply_privacy(current: &mut PrivacySettings, patch: &PrivacyPatch) {
    set(&mut current.excluded_bundle_ids, patch.excluded_bundle_ids.clone());
    set(&mut current.excluded_window_title_patterns, patch.excluded_window_title_patterns.clone());
    set(&mut current.skip_private_browsing, patch.skip_private_browsing);
    set(&mut current.scrub_level, patch.scrub_level);
    set(&mut current.pause_on_screen_lock, patch.pause_on_screen_lock);
    set(&mut current.ocr_preferred_bundle_ids, patch.ocr_preferred_bundle_ids.clone());
}

fn apply_retention(current: &mut RetentionSettings, patch: &RetentionPatch) {
    set(&mut current.keep_days, patch.keep_days);
    set(&mut current.max_storage_gb, patch.max_storage_gb);
}

fn apply_api(current: &mut ApiSettings, patch: &ApiPatch) {
    set(&mut current.uds_enabled, patch.uds_enabled);
    set(&mut current.tcp_enabled, patch.tcp_enabled);
    set(&mut current.tcp_port, patch.tcp_port);
}

fn apply_ui(current: &mut UiSettings, patch: &UiPatch) {
    set(&mut current.launch_at_login, patch.launch_at_login);
    set(&mut current.show_menu_bar_indicator, patch.show_menu_bar_indicator);
}

fn set<T>(slot: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *slot = value;
    }
}

async fn json_required<T: serde::de::DeserializeOwned>(
    request: Request<Body>,
) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(request.into_body(), crate::route::BODY_LIMIT)
        .await
        .map_err(|_| crate::error::payload_too_large())?;
    if bytes.is_empty() {
        return Err(bad_request());
    }
    serde_json::from_slice(&bytes).map_err(|_| bad_request())
}
