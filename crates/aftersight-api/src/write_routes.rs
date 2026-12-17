//! Control and admin routes. A created bearer is returned once and is not logged.
#![allow(clippy::result_large_err)]

use aftersight_config::{
    ApiSettings, CaptureSettings, PrivacySettings, RetentionSettings, Settings, UiSettings,
};
use aftersight_db::{DbError, WriteError};
use axum::body::Body;
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::client::TokenSummary;
use crate::control::MAX_PAUSE_MINUTES;
use crate::error::{bad_request, conflict, invalid, missing, unavailable};
use crate::http_util::{json_or_empty, path_token_id};
use crate::middleware::Caller;
use crate::scope::Grant;
use crate::settings_handle::SettingsStoreError;
use crate::state::AppState;
use crate::token::issue_token;
use crate::wire::{
    ApiPatch, CapturePatch, CreateTokenRequest, CreatedToken, ForgetLast, ForgetRange,
    ForgetRequest, Forgotten, PauseRequest, PauseState, PrivacyPatch, ResumeRequest,
    RetentionPatch, Revoked, SettingsPatch, TokenList, UiPatch, MAX_FORGET_MINUTES, MAX_TOKEN_NAME,
};

/// Holds capture, for `minutes` or until resume. Audited.
#[utoipa::path(
    post,
    path = "/v1/capture/pause",
    tag = "control",
    operation_id = "pauseCapture",
    request_body(content = Option<PauseRequest>, description = "Empty, `{}`, or `{\"minutes\": n}`."),
    responses(
        (status = 200, description = "The hold now in force.", body = PauseState),
        (status = 400, description = "The body is not valid JSON, has unknown fields, or `minutes` is out of range."),
    ),
)]
pub async fn pause(state: AppState, request: Request<Body>) -> Response {
    let body: PauseRequest = match json_or_empty(request).await {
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
    Json(pause_state(control.status(now))).into_response()
}

/// Clears a user hold. A locked screen stays paused. Audited.
#[utoipa::path(
    post,
    path = "/v1/capture/resume",
    tag = "control",
    operation_id = "resumeCapture",
    request_body(content = Option<ResumeRequest>, description = "Empty or `{}`."),
    responses(
        (status = 200, description = "The hold after resuming.", body = PauseState),
        (status = 400, description = "The body is not empty or `{}`."),
    ),
)]
pub async fn resume(state: AppState, request: Request<Body>) -> Response {
    let _body: ResumeRequest = match json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(control) = state.control.as_ref() else {
        return unavailable();
    };
    control.resume();
    Json(pause_state(control.status(state.clock.now_ms()))).into_response()
}

/// Drops every chunk and vector of the semantic index and starts the
/// indexer over from the first frame and transcript. Captured text is kept;
/// search falls back to keywords until vectors exist again. Audited.
#[utoipa::path(
    post,
    path = "/v1/index/rebuild",
    tag = "control",
    operation_id = "rebuildIndex",
    request_body(content = Option<ResumeRequest>, description = "Empty or `{}`."),
    responses(
        (status = 200, description = "The index was dropped; it is rebuilt in the background.", body = crate::wire::Reindexed),
        (status = 400, description = "The body is not empty or `{}`."),
    ),
)]
pub async fn reindex(state: AppState, request: Request<Body>) -> Response {
    let _body: ResumeRequest = match json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    match state.writer.index_reset().await {
        Ok(chunks_removed) => {
            if let Some(wake) = state.index_wake.as_ref() {
                wake.notify_one();
            }
            let rebuilding = state.index_wake.is_some();
            Json(crate::wire::Reindexed { chunks_removed, rebuilding }).into_response()
        }
        Err(err) => map_write(err),
    }
}

/// Deletes frames, their text, and their media, and the audio, transcripts,
/// and search data of that time. Chats whose answer cited any of it are
/// deleted too unless `delete_cited_chats` is `false`, which keeps them with
/// those citations removed. Audited. This cannot be undone.
#[utoipa::path(
    post,
    path = "/v1/forget",
    tag = "control",
    operation_id = "forget",
    request_body = ForgetRequest,
    responses(
        (status = 200, description = "How many frames were deleted.", body = Forgotten),
        (status = 400, description = "The body is missing, mixes both forms, or is out of range."),
        (status = 404, description = "A frame changed while it was being deleted."),
    ),
)]
pub async fn forget(state: AppState, request: Request<Body>) -> Response {
    let body: ForgetRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let now = state.clock.now_ms();
    let chats = match &body {
        ForgetRequest::Last(last) => last.delete_cited_chats,
        ForgetRequest::Range(range) => range.delete_cited_chats,
    }
    .unwrap_or(true);
    let outcome = match forget_form(&body) {
        Ok(ForgetForm::Last { minutes }) => {
            state.writer.forget_last_with(minutes, now, chats).await
        }
        Ok(ForgetForm::Range { from, to }) => {
            state.writer.forget_range_with(from, to, now, chats).await
        }
        Err(response) => return response,
    };
    match outcome {
        Ok(outcome) => Json(Forgotten {
            frames_removed: outcome.frames_removed,
            chat_messages_deleted: outcome.chats.messages_deleted,
            chat_messages_marked: outcome.chats.messages_marked,
        })
        .into_response(),
        Err(err) => map_write(err),
    }
}

/// Tokens that have not been revoked. Secrets are never returned. Audited.
#[utoipa::path(
    get,
    path = "/v1/tokens",
    tag = "admin",
    operation_id = "listTokens",
    responses((status = 200, description = "Token summaries.", body = TokenList)),
)]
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
            Json(TokenList { tokens }).into_response()
        }
        Err(_err) => unavailable(),
    }
}

/// Issues a token. The bearer is in this response only. Audited.
///
/// On the Unix socket, a peer with the daemon's uid may call this without a
/// bearer: that is how the first admin token is made. Over TCP it always
/// requires an admin bearer.
#[utoipa::path(
    post,
    path = "/v1/tokens",
    tag = "admin",
    operation_id = "createToken",
    request_body = CreateTokenRequest,
    responses(
        (status = 200, description = "The new token, including its bearer.", body = CreatedToken),
        (status = 400, description = "The name or scope is invalid."),
    ),
)]
pub async fn create_token(state: AppState, request: Request<Body>) -> Response {
    let body: CreateTokenRequest = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !valid_name(&body.name) {
        return invalid("the token name is invalid");
    }
    let Some(scope) = Grant::parse(&body.scope) else {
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
        Ok(issued) => Json(CreatedToken {
            id: issued.id.as_raw(),
            name: body.name,
            scope: issued.scope,
            token: issued.bearer().to_owned(),
        })
        .into_response(),
        Err(_err) => unavailable(),
    }
}

/// Revokes a token. Its next request fails with `AS-API-401`. Audited.
#[utoipa::path(
    delete,
    path = "/v1/tokens/{id}",
    tag = "admin",
    operation_id = "revokeToken",
    params(("id" = i64, Path, minimum = 1, description = "Token id.")),
    responses(
        (status = 200, description = "The token is revoked.", body = Revoked),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The token was not found."),
    ),
)]
pub async fn delete_token(state: AppState, request: Request<Body>) -> Response {
    let id = match path_token_id(request.uri().path()) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match state.writer.revoke_token(id, state.clock.now_ms()).await {
        Ok(()) => Json(Revoked { revoked: true }).into_response(),
        Err(WriteError::Db(DbError::Constraint)) => missing("the token was not found"),
        Err(_err) => unavailable(),
    }
}

/// Current settings. Audited.
#[utoipa::path(
    get,
    path = "/v1/settings",
    tag = "admin",
    operation_id = "getSettings",
    responses((status = 200, description = "The settings in force.", body = Settings)),
)]
pub async fn read_settings(state: AppState) -> Response {
    Json(state.settings.get()).into_response()
}

/// Changes settings. A weaker privacy value requires `confirm_weaken`. Audited.
#[utoipa::path(
    patch,
    path = "/v1/settings",
    tag = "admin",
    operation_id = "updateSettings",
    request_body = SettingsPatch,
    responses(
        (status = 200, description = "The settings after the change.", body = Settings),
        (status = 400, description = "The patch is malformed or the result fails validation."),
        (status = 409, description = "The change weakens privacy and `confirm_weaken` is not true."),
    ),
)]
pub async fn update_settings(state: AppState, request: Request<Body>) -> Response {
    let caller = request.extensions().get::<Caller>().copied();
    let patch: SettingsPatch = match json_required(request).await {
        Ok(patch) => patch,
        Err(response) => return response,
    };
    if patch
        .audio
        .as_ref()
        .is_some_and(|audio| audio.devices.as_ref().is_some_and(|devices| devices != "default"))
    {
        return invalid("devices must be \"default\"");
    }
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

pub(crate) fn pause_state(status: crate::control::PauseStatus) -> PauseState {
    PauseState { paused: status.paused, until: status.until_ms }
}

enum ForgetForm {
    Last { minutes: u32 },
    Range { from: i64, to: i64 },
}

fn forget_form(body: &ForgetRequest) -> Result<ForgetForm, Response> {
    match *body {
        ForgetRequest::Last(ForgetLast { last_minutes, .. }) => {
            if (1..=MAX_FORGET_MINUTES).contains(&last_minutes) {
                Ok(ForgetForm::Last { minutes: last_minutes })
            } else {
                Err(invalid("the forget window is invalid"))
            }
        }
        ForgetRequest::Range(ForgetRange { from, to, .. }) if from <= to => {
            Ok(ForgetForm::Range { from, to })
        }
        ForgetRequest::Range(_) => Err(invalid("from is after to")),
    }
}

fn valid_name(name: &str) -> bool {
    (1..=MAX_TOKEN_NAME).contains(&name.len())
        && name.chars().all(|ch| !ch.is_control() && ch != '\u{7f}')
}

fn map_write(err: WriteError) -> Response {
    match err {
        WriteError::Db(DbError::Invalid) => bad_request(),
        WriteError::Db(DbError::Constraint) => missing("the frame was not found"),
        _ => unavailable(),
    }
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
    if let Some(mcp) = &patch.mcp {
        set(&mut settings.mcp.excluded_bundle_ids, mcp.excluded_bundle_ids.clone());
        set(&mut settings.mcp.share_speaker_names, mcp.share_speaker_names);
    }
    if let Some(audio) = &patch.audio {
        set(&mut settings.audio.excluded_bundle_ids_audio, audio.excluded_bundle_ids_audio.clone());
        set(&mut settings.audio.keep_audio_days, audio.keep_audio_days);
        set(&mut settings.audio.system_audio, audio.system_audio);
        set(&mut settings.audio.remember_speakers, audio.remember_speakers);
        if audio.devices.as_deref() == Some("default") {
            settings.audio.devices = aftersight_config::AudioDevices::Default;
        }
        if audio.acknowledge_biometric == Some(true) {
            settings.consent.biometric_notice_version = aftersight_config::BIOMETRIC_NOTICE_VERSION;
        }
    }
    if let Some(search) = &patch.search {
        set(&mut settings.search.semantic_enabled, search.semantic_enabled);
        set(&mut settings.search.embed_model, search.embed_model.clone());
        set(&mut settings.search.max_vectors, search.max_vectors);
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
    set(&mut current.shred_text_over_cap, patch.shred_text_over_cap);
}

fn apply_api(current: &mut ApiSettings, patch: &ApiPatch) {
    set(&mut current.uds_enabled, patch.uds_enabled);
    set(&mut current.tcp_enabled, patch.tcp_enabled);
    set(&mut current.tcp_port, patch.tcp_port);
}

fn apply_ui(current: &mut UiSettings, patch: &UiPatch) {
    set(&mut current.launch_at_login, patch.launch_at_login);
    set(&mut current.show_menu_bar_indicator, patch.show_menu_bar_indicator);
    set(&mut current.pause_shortcut, patch.pause_shortcut.clone());
    set(&mut current.mute_audio_shortcut, patch.mute_audio_shortcut.clone());
}

fn set<T>(slot: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *slot = value;
    }
}

pub(crate) async fn json_required<T: serde::de::DeserializeOwned>(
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
