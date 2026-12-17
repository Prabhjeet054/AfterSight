//! Phase 1 calls on [`LocalClient`]: meetings, transcripts, speakers, models, and ask.
//!
//! Install progress is a websocket on the Unix socket. Ask is server-sent events.
//! Neither path puts the bearer anywhere but the `Authorization` header.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http::Method;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::client::{percent_encode, Body, ClientError, LocalClient};

/// One piece of a streamed answer, before the saved answer is returned.
#[derive(Debug)]
pub enum AskEvent {
    /// Validated text to print as it arrives.
    Token(String),
    /// A source the answer cites.
    Citation {
        /// `F…` or `T…`.
        id: String,
        /// `frame` or `transcript`.
        kind: String,
        /// Frame or transcript id.
        source_id: i64,
        /// Unix milliseconds, when the event has one.
        ts: Option<i64>,
    },
}

const ASK_LIMIT: Duration = Duration::from_secs(180);
const INSTALL_LIMIT: Duration = Duration::from_mins(30);

impl LocalClient {
    /// `GET /v1/meetings`.
    pub async fn meetings(
        &self,
        from: Option<i64>,
        to: Option<i64>,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<crate::MeetingList, ClientError> {
        let path = query(
            "/v1/meetings",
            &[
                ("from", from.map(|value| value.to_string())),
                ("to", to.map(|value| value.to_string())),
                ("limit", Some(limit.to_string())),
                ("cursor", cursor.map(str::to_owned)),
            ],
        );
        self.json(Method::GET, path, Body::None, true).await
    }

    /// `GET /v1/meetings/{id}`, one page of turns.
    pub async fn meeting(
        &self,
        id: i64,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<crate::MeetingDetailBody, ClientError> {
        let path = query(
            &format!("/v1/meetings/{id}"),
            &[("limit", Some(limit.to_string())), ("cursor", cursor.map(str::to_owned))],
        );
        self.json(Method::GET, path, Body::None, true).await
    }

    /// `POST /v1/meetings/{id}/forget`. Audited by the daemon.
    pub async fn forget_meeting(
        &self,
        id: i64,
    ) -> Result<crate::MeetingDecisionResult, ClientError> {
        let body = Body::Json(br#"{"delete_cited_chats":true}"#.to_vec());
        self.json(Method::POST, format!("/v1/meetings/{id}/forget"), body, true).await
    }

    /// `POST /v1/meetings/start` or `/stop`.
    pub async fn meeting_override(
        &self,
        start: bool,
    ) -> Result<crate::MeetingOverride, ClientError> {
        let path = if start { "/v1/meetings/start" } else { "/v1/meetings/stop" };
        self.json(Method::POST, path.to_owned(), Body::Json(b"{}".to_vec()), true).await
    }

    /// `GET /v1/transcripts/search`.
    pub async fn transcripts(
        &self,
        query_text: &str,
        from: Option<i64>,
        to: Option<i64>,
        speaker: Option<i64>,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<crate::TranscriptSearchPage, ClientError> {
        let path = query(
            "/v1/transcripts/search",
            &[
                ("q", Some(query_text.to_owned())),
                ("from", from.map(|value| value.to_string())),
                ("to", to.map(|value| value.to_string())),
                ("speaker", speaker.map(|value| value.to_string())),
                ("limit", Some(limit.to_string())),
                ("cursor", cursor.map(str::to_owned)),
            ],
        );
        self.json(Method::GET, path, Body::None, true).await
    }

    /// `GET /v1/speakers`.
    pub async fn speakers(&self) -> Result<crate::SpeakerList, ClientError> {
        self.json(Method::GET, "/v1/speakers".to_owned(), Body::None, true).await
    }

    /// `PATCH /v1/speakers/{id}`.
    pub async fn rename_speaker(
        &self,
        id: i64,
        label: Option<&str>,
    ) -> Result<crate::SpeakerRenamed, ClientError> {
        let body = serde_json::json!({ "label": label });
        let bytes = serde_json::to_vec(&body)
            .map_err(|_| ClientError::Protocol("the request could not be encoded"))?;
        self.json(Method::PATCH, format!("/v1/speakers/{id}"), Body::Json(bytes), true).await
    }

    /// `POST /v1/speakers/merge`.
    pub async fn merge_speakers(
        &self,
        keep: i64,
        merge: i64,
    ) -> Result<crate::SpeakersMerged, ClientError> {
        let bytes = serde_json::to_vec(&serde_json::json!({ "keep": keep, "merge": merge }))
            .map_err(|_| ClientError::Protocol("the request could not be encoded"))?;
        self.json(Method::POST, "/v1/speakers/merge".to_owned(), Body::Json(bytes), true).await
    }

    /// `DELETE /v1/speakers/{id}`.
    pub async fn delete_speaker(&self, id: i64) -> Result<crate::SpeakerDeleted, ClientError> {
        self.json(Method::DELETE, format!("/v1/speakers/{id}"), Body::None, true).await
    }

    /// `GET /v1/models`.
    pub async fn models(&self) -> Result<crate::ModelList, ClientError> {
        self.json(Method::GET, "/v1/models".to_owned(), Body::None, true).await
    }

    /// `DELETE /v1/models/{id}`.
    pub async fn remove_model(&self, id: &str) -> Result<crate::ModelRemoved, ClientError> {
        self.json(Method::DELETE, model_path(id, "")?, Body::None, true).await
    }

    /// `POST /v1/models/verify`.
    pub async fn verify_models(&self) -> Result<crate::ModelVerifyReport, ClientError> {
        self.json(Method::POST, "/v1/models/verify".to_owned(), Body::Json(b"{}".to_vec()), true)
            .await
    }

    /// `POST /v1/models/{id}/install` as a websocket. `on_event` sees each progress frame.
    pub async fn install_model<F>(&self, id: &str, mut on_event: F) -> Result<(), ClientError>
    where
        F: FnMut(&crate::ModelInstallEvent),
    {
        let path = model_path(id, "/install")?;
        let mut stream = tokio::net::UnixStream::connect(&self.socket).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                ClientError::Denied
            } else {
                ClientError::Unavailable("the daemon socket is not available")
            }
        })?;
        let key = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            rand::random::<[u8; 16]>(),
        );
        let mut request = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
        );
        if let Some(token) = &self.token {
            request.push_str("Authorization: Bearer ");
            request.push_str(token.as_str());
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        tokio::time::timeout(INSTALL_LIMIT, stream.write_all(request.as_bytes()))
            .await
            .map_err(|_| ClientError::Unavailable("the daemon did not answer in time"))?
            .map_err(|_| ClientError::Unavailable("the daemon closed the connection"))?;
        drop(request);
        let mut buf = Vec::new();
        read_until(&mut stream, &mut buf, b"\r\n\r\n", 16 * 1024).await?;
        let split = buf.windows(4).position(|window| window == b"\r\n\r\n").unwrap_or(buf.len());
        let header = String::from_utf8_lossy(&buf[..split]).to_string();
        buf.drain(..split.saturating_add(4).min(buf.len()));
        let status = header.lines().next().and_then(|line| line.split_whitespace().nth(1));
        if status != Some("101") {
            let code = status.and_then(|value| value.parse().ok()).unwrap_or(500);
            let body = read_error_body(&mut stream, &header, &mut buf).await?;
            return Err(crate::client::api_error(code, &body));
        }
        loop {
            read_some(&mut stream, &mut buf).await?;
            while let Some(frame) = take_frame(&mut buf)? {
                let payload = match frame {
                    Frame::Close => {
                        return Err(ClientError::Unavailable("the daemon closed the connection"));
                    }
                    Frame::More => continue,
                    Frame::Text(payload) => payload,
                };
                let event: crate::ModelInstallEvent =
                    serde_json::from_slice(&payload).map_err(|_| {
                        ClientError::Protocol("the daemon response did not match the API")
                    })?;
                on_event(&event);
                if event.phase == "failed" {
                    return Err(ClientError::Api {
                        status: 409,
                        code: event.code.map_or_else(
                            || "AS-MODEL-011".to_owned(),
                            |code| code.as_str().to_owned(),
                        ),
                        message: event
                            .message
                            .unwrap_or_else(|| "the model could not be installed".to_owned()),
                        hint: None,
                    });
                }
                if event.phase == "installed" {
                    return Ok(());
                }
            }
        }
    }

    /// `POST /v1/chat/sessions`.
    pub async fn create_chat_session(&self) -> Result<crate::ChatSessionCreated, ClientError> {
        self.json(Method::POST, "/v1/chat/sessions".to_owned(), Body::Json(b"{}".to_vec()), true)
            .await
    }

    /// `GET /v1/chat/sessions`.
    pub async fn chat_sessions(&self) -> Result<crate::ChatSessionList, ClientError> {
        self.json(Method::GET, "/v1/chat/sessions".to_owned(), Body::None, true).await
    }

    /// `GET /v1/chat/sessions/{id}`.
    pub async fn chat_session(&self, id: i64) -> Result<crate::ChatSessionDetail, ClientError> {
        if id <= 0 {
            return Err(ClientError::Protocol("the session id must be positive"));
        }
        self.json(Method::GET, format!("/v1/chat/sessions/{id}"), Body::None, true).await
    }

    /// `DELETE /v1/chat/sessions/{id}`.
    pub async fn delete_chat_session(
        &self,
        id: i64,
    ) -> Result<crate::ChatSessionDeleted, ClientError> {
        if id <= 0 {
            return Err(ClientError::Protocol("the session id must be positive"));
        }
        self.json(Method::DELETE, format!("/v1/chat/sessions/{id}"), Body::None, true).await
    }

    /// `DELETE /v1/chat/sessions`.
    pub async fn delete_chat_history(&self) -> Result<crate::ChatHistoryDeleted, ClientError> {
        self.json(Method::DELETE, "/v1/chat/sessions".to_owned(), Body::None, true).await
    }

    /// `GET /v1/llm/models`. Lists what Ollama already has; nothing is pulled.
    pub async fn llm_models(&self) -> Result<crate::LlmModelList, ClientError> {
        self.json(Method::GET, "/v1/llm/models".to_owned(), Body::None, true).await
    }

    /// `PUT /v1/llm/model`. Pins the chat model to a name and digest.
    pub async fn select_llm(
        &self,
        choice: &crate::LlmChoice,
    ) -> Result<crate::LlmChoice, ClientError> {
        let bytes = serde_json::to_vec(choice)
            .map_err(|_| ClientError::Protocol("the request could not be encoded"))?;
        self.json(Method::PUT, "/v1/llm/model".to_owned(), Body::Json(bytes), true).await
    }

    /// Opens a chat session and streams `POST /v1/chat/sessions/{id}/messages`.
    ///
    /// `on_event` runs for each token and citation. The returned value is the `done` event.
    pub async fn ask<F>(
        &self,
        question: &str,
        utc_offset_minutes: i32,
        mut on_event: F,
    ) -> Result<crate::ChatDoneEvent, ClientError>
    where
        F: FnMut(AskEvent),
    {
        let created = self.create_chat_session().await?;
        self.ask_existing(created.id, question, utc_offset_minutes, |event| {
            on_event(event);
            Ok(())
        })
        .await
    }

    /// Streams `POST /v1/chat/sessions/{id}/messages` on a session that already exists.
    ///
    /// `on_event` returns `Err` to stop the stream. The returned value is the `done` event.
    pub async fn ask_existing<F>(
        &self,
        id: i64,
        question: &str,
        utc_offset_minutes: i32,
        mut on_event: F,
    ) -> Result<crate::ChatDoneEvent, ClientError>
    where
        F: FnMut(AskEvent) -> Result<(), ()>,
    {
        if id <= 0 {
            return Err(ClientError::Protocol("the session id must be positive"));
        }
        let bytes = serde_json::to_vec(&serde_json::json!({
            "question": question,
            "utc_offset_minutes": utc_offset_minutes,
        }))
        .map_err(|_| ClientError::Protocol("the request could not be encoded"))?;
        let mut parser = SseParser::default();
        let stop = AtomicBool::new(false);
        self.each_chunk(
            ASK_LIMIT,
            Method::POST,
            format!("/v1/chat/sessions/{id}/messages"),
            Body::Json(bytes),
            |chunk| {
                parser.push(chunk, &mut |event| {
                    if on_event(event).is_err() {
                        stop.store(true, Ordering::Relaxed);
                    }
                });
                if stop.load(Ordering::Relaxed) {
                    Err(ClientError::Protocol("stopped"))
                } else {
                    Ok(())
                }
            },
        )
        .await?;
        parser.finish()
    }
}

fn query(base: &str, pairs: &[(&str, Option<String>)]) -> String {
    let encoded: Vec<String> = pairs
        .iter()
        .filter_map(|(key, value)| {
            value.as_ref().map(|value| format!("{key}={}", percent_encode(value)))
        })
        .collect();
    if encoded.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", encoded.join("&"))
    }
}

fn model_id_ok(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    bytes.len() <= 64
        && !id.contains("..")
        && first.is_ascii_alphanumeric()
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
}

fn model_path(id: &str, suffix: &str) -> Result<String, ClientError> {
    let ok = model_id_ok(id);
    if ok {
        Ok(format!("/v1/models/{id}{suffix}"))
    } else {
        Err(ClientError::Protocol("the model id is invalid"))
    }
}

enum Frame {
    Text(Vec<u8>),
    More,
    Close,
}

fn take_frame(buf: &mut Vec<u8>) -> Result<Option<Frame>, ClientError> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let opcode = buf[0] & 0x0f;
    let masked = buf[1] & 0x80 != 0;
    let mut len = u64::from(buf[1] & 0x7f);
    let mut header = 2_usize;
    if len == 126 {
        if buf.len() < 4 {
            return Ok(None);
        }
        len = u64::from(u16::from_be_bytes([buf[2], buf[3]]));
        header = 4;
    } else if len == 127 {
        if buf.len() < 10 {
            return Ok(None);
        }
        let mut bytes = [0_u8; 8];
        bytes.copy_from_slice(&buf[2..10]);
        len = u64::from_be_bytes(bytes);
        header = 10;
    }
    if masked {
        header = header.saturating_add(4);
    }
    let Some(size) = usize::try_from(len).ok() else {
        return Err(ClientError::Protocol("the daemon response was too large or cut short"));
    };
    if size > 1024 * 1024 {
        return Err(ClientError::Protocol("the daemon response was too large or cut short"));
    }
    let Some(total) = header.checked_add(size) else {
        return Err(ClientError::Protocol("the daemon response was too large or cut short"));
    };
    if buf.len() < total {
        return Ok(None);
    }
    let mut payload = buf[header..total].to_vec();
    if masked {
        let mask = &buf[header - 4..header];
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    buf.drain(..total);
    let frame = match opcode {
        8 => Frame::Close,
        1 => Frame::Text(payload),
        _ => Frame::More,
    };
    Ok(Some(frame))
}

async fn read_some(
    stream: &mut tokio::net::UnixStream,
    buf: &mut Vec<u8>,
) -> Result<(), ClientError> {
    let mut tmp = [0_u8; 4096];
    let read = tokio::time::timeout(INSTALL_LIMIT, stream.read(&mut tmp))
        .await
        .map_err(|_| ClientError::Unavailable("the daemon did not answer in time"))?
        .map_err(|_| ClientError::Unavailable("the daemon closed the connection"))?;
    if read == 0 {
        return Err(ClientError::Unavailable("the daemon closed the connection"));
    }
    buf.extend_from_slice(&tmp[..read]);
    Ok(())
}

async fn read_until(
    stream: &mut tokio::net::UnixStream,
    buf: &mut Vec<u8>,
    needle: &[u8],
    cap: usize,
) -> Result<(), ClientError> {
    while buf.windows(needle.len()).all(|window| window != needle) {
        if buf.len() > cap {
            return Err(ClientError::Protocol("the daemon response was too large or cut short"));
        }
        read_some(stream, buf).await?;
    }
    Ok(())
}

async fn read_error_body(
    stream: &mut tokio::net::UnixStream,
    header: &str,
    buf: &mut Vec<u8>,
) -> Result<Vec<u8>, ClientError> {
    let length = header.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
    });
    if let Some(length) = length {
        while buf.len() < length {
            read_some(stream, buf).await?;
        }
        return Ok(buf[..length].to_vec());
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while buf.len() < 4096 {
            if read_some(stream, buf).await.is_err() {
                break;
            }
        }
    })
    .await;
    Ok(std::mem::take(buf))
}

#[derive(Default)]
struct SseParser {
    buf: Vec<u8>,
    done: Option<crate::ChatDoneEvent>,
    error: Option<ClientError>,
}

impl SseParser {
    fn push<F>(&mut self, chunk: &[u8], on_event: &mut F)
    where
        F: FnMut(AskEvent),
    {
        self.buf.extend_from_slice(chunk);
        while let Some(end) = self.buf.windows(2).position(|window| window == b"\n\n") {
            let raw: Vec<u8> = self.buf.drain(..=end + 1).collect();
            let text = String::from_utf8_lossy(&raw);
            let mut event = String::new();
            let mut data = String::new();
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("event:") {
                    event.clear();
                    event.push_str(rest.trim());
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data.clear();
                    data.push_str(rest.trim());
                }
            }
            self.one(&event, &data, on_event);
        }
    }

    fn one<F>(&mut self, event: &str, data: &str, on_event: &mut F)
    where
        F: FnMut(AskEvent),
    {
        match event {
            "token" => {
                if let Ok(token) = serde_json::from_str::<crate::ChatTokenEvent>(data) {
                    on_event(AskEvent::Token(token.text));
                }
            }
            "citation" => {
                if let Ok(citation) = serde_json::from_str::<Citation>(data) {
                    on_event(AskEvent::Citation {
                        id: citation.id,
                        kind: citation.kind,
                        source_id: citation.source_id,
                        ts: citation.ts,
                    });
                }
            }
            "done" => {
                self.done = serde_json::from_str(data).ok();
            }
            "error" => {
                #[derive(Deserialize)]
                struct Wire {
                    message: String,
                }
                let message = serde_json::from_str::<Wire>(data).map_or_else(
                    |_| "the local model could not answer".to_owned(),
                    |wire| wire.message,
                );
                self.error = Some(ClientError::Api {
                    status: 503,
                    code: "AS-API-503".to_owned(),
                    message,
                    hint: None,
                });
            }
            _ => {}
        }
    }

    fn finish(self) -> Result<crate::ChatDoneEvent, ClientError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        self.done.ok_or(ClientError::Protocol("the daemon response did not match the API"))
    }
}

#[derive(Deserialize)]
struct Citation {
    id: String,
    kind: String,
    source_id: i64,
    #[serde(default)]
    ts: Option<i64>,
}
