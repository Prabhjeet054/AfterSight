//! Meetings, transcripts, audio playback, speakers, and the meeting
//! overrides (Phase 1 Prompt 13, ADR 0026).
//!
//! Reading what was said needs `read_audio`, which no Phase 0 token has and
//! `read` does not imply. Changing meetings needs `control`; speakers need
//! `admin`. Transcript text and speaker labels are scrubbed captured data,
//! marked `untrusted` like screen text. No response type has an embedding
//! field (tested below), and no handler logs text or a label.
// Handlers return a ready error `Response`, as in `http_util`.
#![allow(clippy::result_large_err)]

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use aftersight_core::{AudioChunkId, MeetingId, SpeakerId, TranscriptId};
use aftersight_crypto::{decrypt_media_stream, MediaObject};
use aftersight_db::{
    DbError, MeetingCursor, MeetingRow, SpeakerLabel, SpeakerRow, TranscriptCursor, TranscriptHit,
    TranscriptQuery, TurnCursor, WriteError,
};
use aftersight_fs::secure_open_read;
use axum::body::{Body, Bytes, HttpBody};
use axum::http::{header, HeaderValue, Request};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use utoipa::ToSchema;

use crate::audio_routes::MeetingDecisionResult;
use crate::error::{
    bad_request, conflict, internal, invalid, json_error, missing, timed_out, unavailable,
    ErrorCode,
};
use crate::http_util::{query_first, query_map};
use crate::middleware::Caller;
use crate::state::AppState;
use crate::wire::{Untrusted, DEFAULT_LIMIT, MAX_CURSOR, MAX_LIMIT, MAX_QUERY};
use crate::write_routes::json_required;

/// Largest stored audio chunk file (the recorder writes at most 30 s).
const MAX_AUDIO_FILE: u64 = 4 * 1024 * 1024;
/// Bytes per streamed body frame.
const STREAM_BLOCK: usize = 16 * 1024;
/// Longest speaker label.
pub const MAX_SPEAKER_LABEL: usize = 64;

/// A speaker as a response shows it: id and label. Never a voiceprint.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakerRef {
    /// Speaker id.
    #[schema(minimum = 1)]
    pub id: i64,
    /// The name the user gave, or `Speaker <n>`. Scrubbed.
    #[schema(max_length = 64)]
    pub label: String,
}

/// One meeting, without its transcript.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Meeting {
    /// Meeting id.
    #[schema(minimum = 1)]
    pub id: i64,
    /// The meeting app's bundle id.
    #[schema(required = true, max_length = 256)]
    pub app_bundle_id: Option<String>,
    /// Scrubbed window title.
    #[schema(required = true)]
    pub title: Option<String>,
    /// Unix milliseconds.
    pub started_at: i64,
    /// Unix milliseconds; `null` while it is in progress.
    #[schema(required = true)]
    pub ended_at: Option<i64>,
    /// `app`, `browser`, `title`, or `manual`.
    #[schema(max_length = 16)]
    pub reason: String,
    /// Transcript segments stored for it.
    pub transcripts: u64,
}

/// `GET /v1/meetings`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MeetingList {
    /// Always `true`.
    pub untrusted: Untrusted,
    /// Newest first.
    #[schema(max_items = 200)]
    pub meetings: Vec<Meeting>,
    /// Cursor for the next page. `null` on the last page.
    #[schema(required = true, min_length = 1, max_length = 512)]
    pub next: Option<String>,
}

/// One transcript segment of a meeting.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    /// Transcript segment id.
    #[schema(minimum = 1)]
    pub id: i64,
    /// Unix milliseconds.
    pub start_ts: i64,
    /// Unix milliseconds.
    pub end_ts: i64,
    /// Scrubbed text.
    pub text: String,
    /// Who said it, if diarization knows.
    #[schema(required = true)]
    pub speaker: Option<SpeakerRef>,
}

/// `GET /v1/meetings/{id}`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MeetingDetailBody {
    /// Always `true`.
    pub untrusted: Untrusted,
    /// The meeting.
    pub meeting: Meeting,
    /// Oldest first.
    #[schema(max_items = 200)]
    pub turns: Vec<Turn>,
    /// Cursor for the next page of turns. `null` on the last page.
    #[schema(required = true, min_length = 1, max_length = 512)]
    pub next: Option<String>,
}

/// One transcript search hit.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TranscriptHitBody {
    /// Transcript segment id.
    #[schema(minimum = 1)]
    pub id: i64,
    /// Unix milliseconds.
    pub start_ts: i64,
    /// Unix milliseconds.
    pub end_ts: i64,
    /// The meeting it was said in.
    #[schema(required = true)]
    pub meeting: Option<i64>,
    /// The audio chunk; `null` once the audio was deleted.
    #[schema(required = true)]
    pub chunk: Option<i64>,
    /// Scrubbed snippet.
    pub snippet: String,
    /// Rank from the search index; 0 for a time-ordered page.
    pub rank: f64,
    /// Who said it, if diarization knows.
    #[schema(required = true)]
    pub speaker: Option<SpeakerRef>,
}

/// `GET /v1/transcripts/search`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TranscriptSearchPage {
    /// Always `true`.
    pub untrusted: Untrusted,
    /// Best first, or newest first when `q` is empty.
    #[schema(max_items = 200)]
    pub hits: Vec<TranscriptHitBody>,
    /// Cursor for the next page. `null` on the last page.
    #[schema(required = true, min_length = 1, max_length = 512)]
    pub next: Option<String>,
}

/// `POST /v1/meetings/start` and `/stop`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MeetingOverride {
    /// The meeting started (or already in progress), or the one stopped.
    pub meeting: i64,
}

/// `PATCH /v1/speakers/{id}`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakerRename {
    /// The new name; `null` clears it (`Speaker <n>` again).
    #[schema(required = true, max_length = 64)]
    pub label: Option<String>,
}

/// `PATCH /v1/speakers/{id}` answer.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakerRenamed {
    /// Speaker id.
    pub id: i64,
    /// The name stored (scrubbed), or `null`.
    #[schema(required = true, max_length = 64)]
    pub label: Option<String>,
}

/// `POST /v1/speakers/merge`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakerMerge {
    /// The speaker that stays.
    #[schema(minimum = 1)]
    pub keep: i64,
    /// The speaker whose turns move to `keep`; it is deleted.
    #[schema(minimum = 1)]
    pub merge: i64,
}

/// `POST /v1/speakers/merge` answer.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakersMerged {
    /// The speaker that stayed.
    pub keep: i64,
    /// The speaker that was merged and deleted.
    pub merged: i64,
}

/// `DELETE /v1/speakers/{id}` answer.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakerDeleted {
    /// Speaker id.
    pub id: i64,
    /// Always `true`.
    pub deleted: bool,
}

// ---------------------------------------------------------------- reads

/// Meetings that overlap a time range, newest first.
#[utoipa::path(
    get,
    path = "/v1/meetings",
    tag = "audio",
    operation_id = "listMeetings",
    params(
        ("from" = Option<i64>, Query, description = "Inclusive start, Unix milliseconds."),
        ("to" = Option<i64>, Query, description = "Inclusive end, Unix milliseconds. Must not be before `from`."),
        ("limit" = Option<i64>, Query, minimum = 1, maximum = 200, description = "Page size. Default 50."),
        ("cursor" = Option<String>, Query, max_length = 512, description = "`next` from the previous page."),
    ),
    responses(
        (status = 200, description = "One page of meetings.", body = MeetingList),
        (status = 400, description = "A parameter is out of range, or the cursor is not a meeting cursor."),
    ),
)]
pub async fn meetings(state: AppState, request: Request<Body>) -> Response {
    let pairs = match query_map(request.uri().query()) {
        Ok(pairs) => pairs,
        Err(response) => return response,
    };
    let (from, to) = match range(&pairs) {
        Ok(range) => range,
        Err(response) => return response,
    };
    let limit = match page_limit(&pairs) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let cursor = match cursor_text(&pairs).map(decode_meeting_cursor).transpose() {
        Ok(cursor) => cursor,
        Err(response) => return response,
    };
    match state.reader.meetings_page(from, to, limit, cursor).await {
        Ok(page) => Json(MeetingList {
            untrusted: Untrusted,
            meetings: page
                .meetings
                .iter()
                .map(|summary| meeting_body(&summary.meeting, summary.transcripts))
                .collect(),
            next: page.next.map(|next| encode(&CursorWire::meeting(next))),
        })
        .into_response(),
        Err(error) => read_error(error),
    }
}

/// One meeting and its transcript, oldest turn first, with speaker labels.
#[utoipa::path(
    get,
    path = "/v1/meetings/{id}",
    tag = "audio",
    operation_id = "getMeeting",
    params(
        ("id" = i64, Path, minimum = 1, description = "Meeting id."),
        ("limit" = Option<i64>, Query, minimum = 1, maximum = 200, description = "Turns per page. Default 50."),
        ("cursor" = Option<String>, Query, max_length = 512, description = "`next` from the previous page of this meeting."),
    ),
    responses(
        (status = 200, description = "The meeting and one page of turns.", body = MeetingDetailBody),
        (status = 400, description = "The id or a parameter is invalid."),
        (status = 404, description = "The meeting was not found."),
    ),
)]
pub async fn meeting(state: AppState, request: Request<Body>) -> Response {
    let id = match path_id(request.uri().path(), &["meetings"]) {
        Ok(id) => MeetingId::from_raw(id),
        Err(response) => return response,
    };
    let pairs = match query_map(request.uri().query()) {
        Ok(pairs) => pairs,
        Err(response) => return response,
    };
    let limit = match page_limit(&pairs) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let cursor = match cursor_text(&pairs).map(|raw| decode_turn_cursor(raw, id)).transpose() {
        Ok(cursor) => cursor,
        Err(response) => return response,
    };
    match state.reader.meeting_detail(id, limit, cursor).await {
        Ok(Some(detail)) => Json(MeetingDetailBody {
            untrusted: Untrusted,
            meeting: meeting_body(&detail.meeting, detail.transcripts),
            turns: detail
                .turns
                .into_iter()
                .map(|turn| Turn {
                    id: turn.id.as_raw(),
                    start_ts: turn.start_ts,
                    end_ts: turn.end_ts,
                    text: turn.text,
                    speaker: turn.speaker.map(speaker_ref),
                })
                .collect(),
            next: detail.next.map(|next| encode(&CursorWire::turn(next, id))),
        })
        .into_response(),
        Ok(None) => missing("the meeting was not found"),
        Err(error) => read_error(error),
    }
}

/// Full-text search over scrubbed transcripts, with the frame search's query
/// rules. An empty `q` lists segments newest first.
#[utoipa::path(
    get,
    path = "/v1/transcripts/search",
    tag = "audio",
    operation_id = "searchTranscripts",
    params(
        ("q" = Option<String>, Query, max_length = 512, description = "Query text. Empty lists every segment, newest first."),
        ("from" = Option<i64>, Query, description = "Inclusive start, Unix milliseconds."),
        ("to" = Option<i64>, Query, description = "Inclusive end, Unix milliseconds. Must not be before `from`."),
        ("speaker" = Option<i64>, Query, minimum = 1, description = "Only this speaker's turns."),
        ("limit" = Option<i64>, Query, minimum = 1, maximum = 200, description = "Page size. Default 50."),
        ("cursor" = Option<String>, Query, max_length = 512, description = "`next` from the previous page of this query."),
    ),
    responses(
        (status = 200, description = "One page of hits.", body = TranscriptSearchPage),
        (status = 400, description = "A parameter is out of range, or the cursor is not from this kind of query."),
    ),
)]
pub async fn search_transcripts(state: AppState, request: Request<Body>) -> Response {
    let pairs = match query_map(request.uri().query()) {
        Ok(pairs) => pairs,
        Err(response) => return response,
    };
    let mut query = match transcript_query(&pairs) {
        Ok(query) => query,
        Err(response) => return response,
    };
    query.speaker = match query_first(&pairs, "speaker") {
        None | Some("") => None,
        Some(raw) => match parse_id(raw) {
            Ok(id) => Some(SpeakerId::from_raw(id)),
            Err(response) => return response,
        },
    };
    query.cursor = match cursor_text(&pairs).map(decode_transcript_cursor).transpose() {
        Ok(cursor) => cursor,
        Err(response) => return response,
    };
    match state.reader.transcripts(query).await {
        Ok(page) => Json(TranscriptSearchPage {
            untrusted: Untrusted,
            hits: page.hits.into_iter().map(transcript_hit).collect(),
            next: page.next.map(|next| encode(&CursorWire::transcript(next))),
        })
        .into_response(),
        Err(error) => read_error(error),
    }
}

/// The decrypted Ogg/Opus audio of one chunk, streamed. `Cache-Control:
/// no-store`. One stream at a time per token. Audited.
#[utoipa::path(
    get,
    path = "/v1/audio/chunks/{id}/stream",
    tag = "audio",
    operation_id = "streamAudioChunk",
    params(("id" = i64, Path, minimum = 1, description = "Audio chunk id.")),
    responses(
        (status = 200, description = "Ogg/Opus bytes, at most 4 MiB.", content_type = "audio/ogg", body = Vec<u8>),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The chunk, or its audio, was not found."),
        (status = 429, description = "This token already has an audio stream open."),
        (status = 500, description = "The audio could not be decrypted."),
    ),
)]
pub async fn stream_chunk(state: AppState, request: Request<Body>) -> Response {
    let Some(caller) = request.extensions().get::<Caller>().copied() else {
        return unavailable();
    };
    let id = match path_id(request.uri().path(), &["audio", "chunks"]) {
        Ok(id) => AudioChunkId::from_raw(id),
        Err(response) => return response,
    };
    let Ok(permit) = stream_slot(&state, caller.id.as_raw()).try_acquire_owned() else {
        return json_error(ErrorCode::RateLimited, "an audio stream is already open");
    };
    match state.reader.audio_chunk(id).await {
        Ok(Some(info)) if info.playable => {}
        Ok(_) => return missing("the audio was not found"),
        Err(error) => return read_error(error),
    }
    let opened = match state.writer.open_audio_chunk(id).await {
        Ok(opened) => opened,
        Err(WriteError::Db(DbError::Invalid | DbError::Constraint)) => {
            return missing("the audio was not found")
        }
        Err(_err) => return internal(),
    };
    let Some(path) = crate::read_routes::contained(&state.media_dir, &opened.media_path) else {
        return missing("the audio was not found");
    };
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), StreamFail>>();
    let blocking = tokio::task::spawn_blocking(move || {
        pump(&opened.key.key, opened.chunk, &path, &tx, ready_tx);
    });
    match ready_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(StreamFail::Missing)) => return missing("the audio was not found"),
        Ok(Err(StreamFail::Read)) | Err(_) => {
            blocking.abort();
            return internal();
        }
    }
    let mut response = Body::new(ChannelBody { rx, _permit: permit }).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/ogg"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

// ---------------------------------------------------------------- control

/// `POST /v1/meetings/{id}/forget`. The body is optional.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ForgetMeetingRequest {
    /// Also delete chats whose answer cited the meeting (the default, as in
    /// the app). `false` keeps them with those citations removed.
    #[serde(default)]
    pub delete_cited_chats: Option<bool>,
}

/// Deletes a meeting: its audio (files and, when nothing else uses it, the
/// hour's key), transcripts, search rows, and speaker turns, then
/// checkpoints the database so the text is not left in the WAL. Chats whose
/// answer cited it are deleted unless `delete_cited_chats` is `false`.
/// Audited.
#[utoipa::path(
    post,
    path = "/v1/meetings/{id}/forget",
    tag = "control",
    operation_id = "forgetMeeting",
    params(("id" = i64, Path, minimum = 1, description = "Meeting id.")),
    request_body = Option<ForgetMeetingRequest>,
    responses(
        (status = 200, description = "What was deleted.", body = MeetingDecisionResult),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The meeting was not found."),
        (status = 409, description = "The meeting is in progress: stop it, or choose \"Don't record\"."),
    ),
)]
pub async fn forget_meeting(state: AppState, request: Request<Body>) -> Response {
    let id = match path_id(request.uri().path(), &["meetings"]) {
        Ok(id) => MeetingId::from_raw(id),
        Err(response) => return response,
    };
    let body: ForgetMeetingRequest = match crate::http_util::json_or_empty(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if state.audio.current_meeting().is_some_and(|current| current.id == id.as_raw()) {
        return conflict("the meeting is in progress");
    }
    let chats = body.delete_cited_chats.unwrap_or(true);
    match state.writer.forget_meeting_with(id, state.clock.now_ms(), chats).await {
        Ok(forgotten) => Json(MeetingDecisionResult {
            meeting: id.as_raw(),
            deleted_chunks: forgotten.chunks,
            deleted_transcripts: forgotten.transcripts,
            shredded_segments: forgotten.segments_shredded,
        })
        .into_response(),
        Err(WriteError::Db(DbError::Constraint | DbError::Invalid)) => {
            missing("the meeting was not found")
        }
        Err(_err) => unavailable(),
    }
}

/// Starts a meeting by hand (or returns the one in progress). Audited by
/// the meeting controller.
#[utoipa::path(
    post,
    path = "/v1/meetings/start",
    tag = "control",
    operation_id = "startMeeting",
    responses(
        (status = 200, description = "The meeting in progress.", body = MeetingOverride),
        (status = 409, description = "Audio is not running, so no meeting can start."),
    ),
)]
pub async fn start_meeting(state: AppState, request: Request<Body>) -> Response {
    let actor = request.extensions().get::<Caller>().map(|caller| caller.id);
    override_meeting(&state, actor, true).await
}

/// Stops the meeting in progress by hand. Audited by the meeting controller.
#[utoipa::path(
    post,
    path = "/v1/meetings/stop",
    tag = "control",
    operation_id = "stopMeeting",
    responses(
        (status = 200, description = "The meeting that was stopped.", body = MeetingOverride),
        (status = 409, description = "No meeting is in progress."),
    ),
)]
pub async fn stop_meeting(state: AppState, request: Request<Body>) -> Response {
    let actor = request.extensions().get::<Caller>().map(|caller| caller.id);
    override_meeting(&state, actor, false).await
}

async fn override_meeting(
    state: &AppState,
    actor: Option<aftersight_core::TokenId>,
    start: bool,
) -> Response {
    let Some(runtime) = state.audio.runtime_handle() else {
        return conflict("audio is not running");
    };
    let result = tokio::task::spawn_blocking(move || {
        if start {
            runtime.start_meeting(actor)
        } else {
            runtime.stop_meeting(actor)
        }
    })
    .await;
    match result {
        Ok(Some(meeting)) => Json(MeetingOverride { meeting }).into_response(),
        Ok(None) if start => conflict("audio is not running"),
        Ok(None) => conflict("no meeting is in progress"),
        Err(_err) => unavailable(),
    }
}

/// One speaker. The label is a name the user typed or `Speaker N`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakerCard {
    /// Speaker id.
    #[schema(minimum = 1)]
    pub id: i64,
    /// Scrubbed display label.
    #[schema(max_length = 64)]
    pub label: String,
    /// The user typed this name.
    pub named: bool,
    /// The user's own microphone speaker.
    pub is_self: bool,
    /// `mic` or `system`.
    #[schema(max_length = 8)]
    pub source: String,
    /// Kept across meetings.
    pub remembered: bool,
}

/// `GET /v1/speakers`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeakerList {
    /// The labels are captured or typed names.
    pub untrusted: Untrusted,
    /// Every speaker, oldest first.
    pub speakers: Vec<SpeakerCard>,
}

fn speaker_card(row: &SpeakerRow) -> SpeakerCard {
    SpeakerCard {
        id: row.id.as_raw(),
        label: row.display_label(),
        named: row.label.is_some(),
        is_self: row.is_self,
        source: row.source.as_str().to_owned(),
        remembered: row.remembered,
    }
}

// ---------------------------------------------------------------- admin

/// Every speaker. Labels are untrusted captured or typed names.
#[utoipa::path(
    get,
    path = "/v1/speakers",
    tag = "admin",
    operation_id = "listSpeakers",
    responses(
        (status = 200, description = "Speakers, oldest first.", body = SpeakerList),
        (status = 503, description = "The database is unavailable."),
    ),
)]
pub async fn list_speakers(state: AppState) -> Response {
    match state.reader.speakers().await {
        Ok(rows) => {
            let speakers = rows.iter().map(speaker_card).collect();
            Json(SpeakerList { untrusted: Untrusted, speakers }).into_response()
        }
        Err(_err) => unavailable(),
    }
}

/// Names a speaker, or clears the name. The name is scrubbed before it is
/// stored. Audited (the name is not in the audit row).
#[utoipa::path(
    patch,
    path = "/v1/speakers/{id}",
    tag = "admin",
    operation_id = "renameSpeaker",
    params(("id" = i64, Path, minimum = 1, description = "Speaker id.")),
    request_body = SpeakerRename,
    responses(
        (status = 200, description = "The stored name.", body = SpeakerRenamed),
        (status = 400, description = "The id or the label is invalid."),
        (status = 404, description = "The speaker was not found."),
    ),
)]
pub async fn rename_speaker(state: AppState, request: Request<Body>) -> Response {
    let id = match path_id(request.uri().path(), &["speakers"]) {
        Ok(id) => SpeakerId::from_raw(id),
        Err(response) => return response,
    };
    let body: SpeakerRename = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let label = match body.label {
        Some(label) => {
            let trimmed = label.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > MAX_SPEAKER_LABEL
                || trimmed.chars().any(char::is_control)
            {
                return invalid("the label is invalid");
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    match state.writer.rename_speaker(id, label).await {
        Ok(label) => Json(SpeakerRenamed { id: id.as_raw(), label }).into_response(),
        Err(error) => speaker_error(error),
    }
}

/// Merges one speaker into another: turns and voiceprints move, the merged
/// speaker is deleted. Audited.
#[utoipa::path(
    post,
    path = "/v1/speakers/merge",
    tag = "admin",
    operation_id = "mergeSpeakers",
    request_body = SpeakerMerge,
    responses(
        (status = 200, description = "Merged.", body = SpeakersMerged),
        (status = 400, description = "An id is invalid, or both are the same."),
        (status = 404, description = "A speaker was not found."),
    ),
)]
pub async fn merge_speakers(state: AppState, request: Request<Body>) -> Response {
    let body: SpeakerMerge = match json_required(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.keep <= 0 || body.merge <= 0 || body.keep == body.merge {
        return invalid("the speakers are invalid");
    }
    match state
        .writer
        .merge_speakers(SpeakerId::from_raw(body.keep), SpeakerId::from_raw(body.merge))
        .await
    {
        Ok(()) => Json(SpeakersMerged { keep: body.keep, merged: body.merge }).into_response(),
        Err(error) => speaker_error(error),
    }
}

/// Deletes a speaker and its voiceprints. Its turns become unattributed.
/// Audited.
#[utoipa::path(
    delete,
    path = "/v1/speakers/{id}",
    tag = "admin",
    operation_id = "deleteSpeaker",
    params(("id" = i64, Path, minimum = 1, description = "Speaker id.")),
    responses(
        (status = 200, description = "Deleted.", body = SpeakerDeleted),
        (status = 400, description = "The id is not a positive integer."),
        (status = 404, description = "The speaker was not found."),
    ),
)]
pub async fn delete_speaker(state: AppState, request: Request<Body>) -> Response {
    let id = match path_id(request.uri().path(), &["speakers"]) {
        Ok(id) => SpeakerId::from_raw(id),
        Err(response) => return response,
    };
    match state.writer.delete_speaker(id).await {
        Ok(()) => Json(SpeakerDeleted { id: id.as_raw(), deleted: true }).into_response(),
        Err(error) => speaker_error(error),
    }
}

// ---------------------------------------------------------------- unified search

/// The audio half of `GET /v1/search?sources=…,audio`: the same `q`, `from`,
/// and `to`, paged by its own cursor.
pub(crate) async fn search_audio_part(
    state: &AppState,
    q: &str,
    from: Option<i64>,
    to: Option<i64>,
    limit: i64,
    cursor: Option<TranscriptCursor>,
) -> Result<(Vec<TranscriptHitBody>, Option<TranscriptCursor>), Response> {
    let mut query = TranscriptQuery::new(q);
    query.from = from;
    query.to = to;
    query.limit = limit;
    query.cursor = cursor;
    match state.reader.transcripts(query).await {
        Ok(page) => Ok((page.hits.into_iter().map(transcript_hit).collect(), page.next)),
        Err(error) => Err(read_error(error)),
    }
}

/// Encodes a transcript cursor as it appears inside a unified cursor.
pub(crate) fn encode_transcript_cursor(cursor: TranscriptCursor) -> String {
    encode(&CursorWire::transcript(cursor))
}

/// Decodes [`encode_transcript_cursor`] output.
pub(crate) fn decode_transcript_cursor(raw: &str) -> Result<TranscriptCursor, Response> {
    let wire = decode(raw)?;
    let id = TranscriptId::from_raw(wire.id.filter(|id| *id > 0).ok_or_else(bad_request)?);
    match wire.k.as_str() {
        "ar" => {
            let bits = wire.rank.as_deref().ok_or_else(bad_request)?;
            let bits = u64::from_str_radix(bits, 16).map_err(|_| bad_request())?;
            let rank = f64::from_bits(bits);
            if !rank.is_finite() {
                return Err(bad_request());
            }
            Ok(TranscriptCursor::Rank { rank, id })
        }
        "at" => Ok(TranscriptCursor::Time { ts: wire.ts.ok_or_else(bad_request)?, id }),
        _ => Err(bad_request()),
    }
}

// ---------------------------------------------------------------- helpers

fn meeting_body(row: &MeetingRow, transcripts: u64) -> Meeting {
    Meeting {
        id: row.id.as_raw(),
        app_bundle_id: row.app_bundle_id.clone(),
        title: row.title.clone(),
        started_at: row.started_at,
        ended_at: row.ended_at,
        reason: row.reason.as_str().to_owned(),
        transcripts,
    }
}

fn speaker_ref(label: SpeakerLabel) -> SpeakerRef {
    SpeakerRef { id: label.id.as_raw(), label: label.label }
}

fn transcript_hit(hit: TranscriptHit) -> TranscriptHitBody {
    TranscriptHitBody {
        id: hit.id.as_raw(),
        start_ts: hit.start_ts,
        end_ts: hit.end_ts,
        meeting: hit.meeting.map(MeetingId::as_raw),
        chunk: hit.chunk.map(AudioChunkId::as_raw),
        snippet: hit.snippet,
        rank: hit.rank,
        speaker: hit.speaker.map(speaker_ref),
    }
}

fn read_error(error: DbError) -> Response {
    match error {
        DbError::Invalid => bad_request(),
        DbError::Timeout => timed_out(),
        _ => unavailable(),
    }
}

fn speaker_error(error: WriteError) -> Response {
    match error {
        WriteError::Db(DbError::Invalid | DbError::Constraint) => {
            missing("the speaker was not found")
        }
        _ => unavailable(),
    }
}

fn stream_slot(state: &AppState, token: i64) -> Arc<Semaphore> {
    let mut slots = state.stream_slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    slots.entry(token).or_insert_with(|| Arc::new(Semaphore::new(1))).clone()
}

fn transcript_query(pairs: &[(String, String)]) -> Result<TranscriptQuery, Response> {
    let q = query_first(pairs, "q").unwrap_or("");
    if q.len() > MAX_QUERY {
        return Err(bad_request());
    }
    let (from, to) = range(pairs)?;
    let mut query = TranscriptQuery::new(q);
    query.from = from;
    query.to = to;
    query.limit = page_limit(pairs)?;
    Ok(query)
}

fn range(pairs: &[(String, String)]) -> Result<(Option<i64>, Option<i64>), Response> {
    let number = |name: &str| match query_first(pairs, name) {
        None | Some("") => Ok(None),
        Some(value) => value.parse::<i64>().map(Some).map_err(|_| bad_request()),
    };
    let from = number("from")?;
    let to = number("to")?;
    if let (Some(from), Some(to)) = (from, to) {
        if from > to {
            return Err(invalid("from is after to"));
        }
    }
    Ok((from, to))
}

fn page_limit(pairs: &[(String, String)]) -> Result<i64, Response> {
    match query_first(pairs, "limit") {
        None | Some("") => Ok(DEFAULT_LIMIT),
        Some(value) => match value.parse::<i64>() {
            Ok(limit) if (1..=MAX_LIMIT).contains(&limit) => Ok(limit),
            _ => Err(invalid("limit is out of range")),
        },
    }
}

fn cursor_text(pairs: &[(String, String)]) -> Option<&str> {
    query_first(pairs, "cursor").filter(|value| !value.is_empty())
}

/// The id after `prefix` in `/v1/<prefix…>/{id}[/…]`.
fn path_id(path: &str, prefix: &[&str]) -> Result<i64, Response> {
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    if parts.next() != Some("v1") {
        return Err(invalid("the id is invalid"));
    }
    for expected in prefix {
        if parts.next() != Some(*expected) {
            return Err(invalid("the id is invalid"));
        }
    }
    parse_id(parts.next().ok_or_else(|| invalid("the id is invalid"))?)
}

fn parse_id(raw: &str) -> Result<i64, Response> {
    if raw.is_empty()
        || raw.len() > 19
        || !raw.bytes().all(|byte| byte.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return Err(invalid("the id is invalid"));
    }
    match raw.parse::<i64>() {
        Ok(id) if id > 0 => Ok(id),
        _ => Err(invalid("the id is invalid")),
    }
}

/// Cursor JSON. `k` names the kind so a cursor from one listing is refused
/// by another; `m` binds a turn cursor to its meeting.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorWire {
    k: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ts: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rank: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    m: Option<i64>,
}

impl CursorWire {
    fn meeting(cursor: MeetingCursor) -> Self {
        Self {
            k: "m".to_owned(),
            ts: Some(cursor.started_at),
            id: Some(cursor.id.as_raw()),
            rank: None,
            m: None,
        }
    }

    fn turn(cursor: TurnCursor, meeting: MeetingId) -> Self {
        Self {
            k: "mt".to_owned(),
            ts: Some(cursor.ts),
            id: Some(cursor.id.as_raw()),
            rank: None,
            m: Some(meeting.as_raw()),
        }
    }

    fn transcript(cursor: TranscriptCursor) -> Self {
        match cursor {
            TranscriptCursor::Rank { rank, id } => Self {
                k: "ar".to_owned(),
                ts: None,
                id: Some(id.as_raw()),
                // Hex bits: a JSON number can drift by one ulp.
                rank: Some(format!("{:x}", rank.to_bits())),
                m: None,
            },
            TranscriptCursor::Time { ts, id } => Self {
                k: "at".to_owned(),
                ts: Some(ts),
                id: Some(id.as_raw()),
                rank: None,
                m: None,
            },
        }
    }
}

fn encode(wire: &CursorWire) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(wire).unwrap_or_default())
}

fn decode(raw: &str) -> Result<CursorWire, Response> {
    if raw.len() > MAX_CURSOR {
        return Err(bad_request());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| bad_request())?;
    serde_json::from_slice(&bytes).map_err(|_| bad_request())
}

fn decode_meeting_cursor(raw: &str) -> Result<MeetingCursor, Response> {
    let wire = decode(raw)?;
    if wire.k != "m" {
        return Err(bad_request());
    }
    let id = wire.id.filter(|id| *id > 0).ok_or_else(bad_request)?;
    Ok(MeetingCursor { started_at: wire.ts.ok_or_else(bad_request)?, id: MeetingId::from_raw(id) })
}

fn decode_turn_cursor(raw: &str, meeting: MeetingId) -> Result<TurnCursor, Response> {
    let wire = decode(raw)?;
    if wire.k != "mt" || wire.m != Some(meeting.as_raw()) {
        return Err(bad_request());
    }
    let id = wire.id.filter(|id| *id > 0).ok_or_else(bad_request)?;
    Ok(TurnCursor { ts: wire.ts.ok_or_else(bad_request)?, id: TranscriptId::from_raw(id) })
}

enum StreamFail {
    Missing,
    Read,
}

/// Runs on a blocking thread: opens and decrypts the chunk, reports whether
/// the first block decrypted (so a bad file is a 404 or 500, not a cut
/// stream), then sends the rest. Stops when the client goes away.
fn pump(
    key: &aftersight_crypto::SegmentKey,
    chunk: AudioChunkId,
    path: &std::path::Path,
    tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    ready: tokio::sync::oneshot::Sender<Result<(), StreamFail>>,
) {
    use std::io::Read;

    let opened =
        secure_open_read(path).map_err(|_| StreamFail::Missing).and_then(|file| {
            match file.metadata() {
                Ok(meta) if meta.len() <= MAX_AUDIO_FILE => Ok(file),
                Ok(_) => Err(StreamFail::Read),
                Err(_) => Err(StreamFail::Missing),
            }
        });
    let mut reader = match opened.and_then(|file| {
        decrypt_media_stream(key, MediaObject::AudioChunk(chunk), file)
            .map_err(|_| StreamFail::Read)
    }) {
        Ok(reader) => reader,
        Err(fail) => {
            let _ = ready.send(Err(fail));
            return;
        }
    };
    let mut block = vec![0_u8; STREAM_BLOCK];
    let mut sent: u64 = 0;
    let mut ready = Some(ready);
    loop {
        let read = match reader.read(&mut block) {
            Ok(read) => read,
            Err(_err) => {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(StreamFail::Read));
                } else {
                    // A cut stream: the client sees the body end in an error.
                    let _ = tx.blocking_send(Err(std::io::Error::other("audio decrypt failed")));
                }
                return;
            }
        };
        if let Some(ready) = ready.take() {
            // Opus in Ogg starts with the capture pattern. Anything else is
            // not served.
            if read < 4 || &block[..4] != b"OggS" {
                let _ = ready.send(Err(StreamFail::Read));
                return;
            }
            if ready.send(Ok(())).is_err() {
                return;
            }
        }
        if read == 0 {
            return;
        }
        sent = sent.saturating_add(read as u64);
        if sent > MAX_AUDIO_FILE {
            let _ = tx.blocking_send(Err(std::io::Error::other("audio too large")));
            return;
        }
        if tx.blocking_send(Ok(Bytes::copy_from_slice(&block[..read]))).is_err() {
            return;
        }
    }
}

/// A response body fed by [`pump`]. It holds the token's stream permit until
/// the body is finished or dropped, so a second stream is refused while the
/// first is still being read.
struct ChannelBody {
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    _permit: OwnedSemaphorePermit,
}

impl HttpBody for ChannelBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        self.rx.poll_recv(cx).map(|item| item.map(|result| result.map(hyper::body::Frame::data)))
    }
}

#[cfg(test)]
mod tests {
    //! Prompt 13, item 5: no response type carries a speaker embedding.

    use serde::Serialize;

    use super::{
        Meeting, MeetingDetailBody, MeetingList, MeetingOverride, SpeakerDeleted, SpeakerRef,
        SpeakerRenamed, SpeakersMerged, TranscriptHitBody, TranscriptSearchPage, Turn,
    };
    use crate::wire::Untrusted;

    fn keys(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, inner) in map {
                    out.push(key.clone());
                    keys(inner, out);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|item| keys(item, out)),
            _ => {}
        }
    }

    fn assert_no_embedding<T: Serialize>(value: &T) {
        let json = serde_json::to_value(value).expect("serialize");
        let mut names = Vec::new();
        keys(&json, &mut names);
        for name in names {
            let lower = name.to_ascii_lowercase();
            assert!(
                !lower.contains("embed")
                    && !lower.contains("vector")
                    && !lower.contains("voiceprint"),
                "{name}"
            );
        }
    }

    #[test]
    fn response_types_have_no_embedding_field() {
        let speaker = Some(SpeakerRef { id: 1, label: "Speaker 1".to_owned() });
        let meeting = Meeting {
            id: 1,
            app_bundle_id: Some("us.zoom.xos".to_owned()),
            title: Some("t".to_owned()),
            started_at: 1,
            ended_at: Some(2),
            reason: "app".to_owned(),
            transcripts: 1,
        };
        let turn = Turn {
            id: 1,
            start_ts: 1,
            end_ts: 2,
            text: "hello".to_owned(),
            speaker: speaker.clone(),
        };
        let hit = TranscriptHitBody {
            id: 1,
            start_ts: 1,
            end_ts: 2,
            meeting: Some(1),
            chunk: Some(1),
            snippet: "s".to_owned(),
            rank: -1.0,
            speaker,
        };
        assert_no_embedding(&MeetingList {
            untrusted: Untrusted,
            meetings: vec![meeting.clone()],
            next: None,
        });
        assert_no_embedding(&MeetingDetailBody {
            untrusted: Untrusted,
            meeting,
            turns: vec![turn],
            next: Some("c".to_owned()),
        });
        assert_no_embedding(&TranscriptSearchPage {
            untrusted: Untrusted,
            hits: vec![hit],
            next: None,
        });
        assert_no_embedding(&SpeakerRenamed { id: 1, label: Some("A".to_owned()) });
        assert_no_embedding(&SpeakersMerged { keep: 1, merged: 2 });
        assert_no_embedding(&SpeakerDeleted { id: 1, deleted: true });
        assert_no_embedding(&MeetingOverride { meeting: 1 });
        // And the schemas: no property anywhere in the document is named so.
        let doc = crate::openapi::document_bytes();
        let text = std::str::from_utf8(doc).expect("utf-8").to_ascii_lowercase();
        assert!(!text.contains("\"embedding\""), "an OpenAPI schema has an embedding");
    }
}
