//! A stand-in Ollama for tests: `/api/tags`, `/api/show` and a streaming
//! `/api/chat`, with knobs for delays, digests, redirects and errors.
#![allow(dead_code)]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use aftersight_llm::{
    ListenerCheck, LlmError, OllamaConfig, OllamaProvider, PinnedModel, Timeouts,
};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_core::Stream;
use serde_json::{json, Value};
use tokio::sync::mpsc;

pub const DIGEST: &str = "a80c4f17acd55265feec403c7aef86be0c25983ab279d83f3bcd3abbcb5b8b72";
pub const MODEL: &str = "tiny:latest";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Normal,
    /// Every endpoint answers 307 to a LAN address.
    Redirect,
    /// The chat stream sends one token then an `error` line.
    ErrorMidStream,
}

pub struct Knobs {
    pub digest: Mutex<String>,
    pub pieces: Mutex<Vec<String>>,
    pub first_delay: Mutex<Duration>,
    pub gap: Mutex<Duration>,
    pub mode: Mutex<Mode>,
    /// Where `Mode::Redirect` points.
    pub redirect_to: Mutex<String>,
    pub requests: AtomicUsize,
    pub chats: AtomicUsize,
    pub last_chat: Mutex<Option<Value>>,
    /// The client went away before the answer was complete.
    pub client_closed: AtomicBool,
    /// The answer was sent to the end.
    pub completed: AtomicBool,
}

pub struct Mock {
    pub addr: SocketAddr,
    pub knobs: Arc<Knobs>,
}

impl Mock {
    pub async fn start() -> Self {
        let knobs = Arc::new(Knobs {
            digest: Mutex::new(DIGEST.to_owned()),
            pieces: Mutex::new(vec!["Hel".to_owned(), "lo".to_owned(), "!".to_owned()]),
            first_delay: Mutex::new(Duration::ZERO),
            gap: Mutex::new(Duration::from_millis(5)),
            mode: Mutex::new(Mode::Normal),
            redirect_to: Mutex::new("http://10.0.0.5:11434/api/tags".to_owned()),
            requests: AtomicUsize::new(0),
            chats: AtomicUsize::new(0),
            last_chat: Mutex::new(None),
            client_closed: AtomicBool::new(false),
            completed: AtomicBool::new(false),
        });
        let app = Router::new()
            .route("/api/tags", get(tags))
            .route("/api/show", post(show))
            .route("/api/chat", post(chat))
            .with_state(Arc::clone(&knobs));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { addr, knobs }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn provider(&self, timeouts: Timeouts, digest_ttl: Duration) -> OllamaProvider {
        self.provider_with(timeouts, digest_ttl, Arc::new(TrustTestServer))
    }

    pub fn provider_with(
        &self,
        timeouts: Timeouts,
        digest_ttl: Duration,
        check: Arc<dyn ListenerCheck>,
    ) -> OllamaProvider {
        OllamaProvider::new(
            OllamaConfig {
                url: self.url(),
                pinned: Some(PinnedModel { name: MODEL.to_owned(), digest: DIGEST.to_owned() }),
                timeouts,
                digest_ttl,
            },
            check,
        )
        .expect("loopback url")
    }

    pub fn set<T>(&self, field: impl Fn(&Knobs) -> &Mutex<T>, value: T) {
        *field(&self.knobs).lock().expect("knob") = value;
    }
}

/// The pin matching the stand-in's model.
pub fn pinned() -> PinnedModel {
    PinnedModel { name: MODEL.to_owned(), digest: DIGEST.to_owned() }
}

/// The stand-in is not Ollama's signed binary; tests accept it explicitly.
pub struct TrustTestServer;

impl ListenerCheck for TrustTestServer {
    fn verify(&self, _addr: SocketAddr) -> Result<(), LlmError> {
        Ok(())
    }
}

fn redirect(knobs: &Knobs) -> Response {
    let to = knobs.redirect_to.lock().expect("redirect").clone();
    (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, to)]).into_response()
}

async fn tags(State(knobs): State<Arc<Knobs>>) -> Response {
    knobs.requests.fetch_add(1, Ordering::SeqCst);
    if *knobs.mode.lock().expect("mode") == Mode::Redirect {
        return redirect(&knobs);
    }
    let digest = knobs.digest.lock().expect("digest").clone();
    Json(json!({ "models": [{
        "name": MODEL, "model": MODEL, "modified_at": "2026-12-01T00:00:00Z",
        "size": 1_234_567, "digest": digest,
        "details": { "format": "gguf", "family": "llama", "families": ["llama"],
                     "parameter_size": "1.2B", "quantization_level": "Q4_K_M" }
    }]}))
    .into_response()
}

async fn show(State(knobs): State<Arc<Knobs>>, Json(body): Json<Value>) -> Response {
    knobs.requests.fetch_add(1, Ordering::SeqCst);
    if body["model"] != MODEL {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "model not found" })))
            .into_response();
    }
    Json(json!({
        "details": { "family": "llama" },
        "model_info": { "general.architecture": "llama", "llama.context_length": 131_072 },
        "capabilities": ["completion"]
    }))
    .into_response()
}

async fn chat(State(knobs): State<Arc<Knobs>>, Json(body): Json<Value>) -> Response {
    knobs.requests.fetch_add(1, Ordering::SeqCst);
    knobs.chats.fetch_add(1, Ordering::SeqCst);
    let mode = *knobs.mode.lock().expect("mode");
    if mode == Mode::Redirect {
        return redirect(&knobs);
    }
    if body["model"] != MODEL {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "model not found" })))
            .into_response();
    }
    *knobs.last_chat.lock().expect("last") = Some(body);
    let pieces = knobs.pieces.lock().expect("pieces").clone();
    let first = *knobs.first_delay.lock().expect("first");
    let gap = *knobs.gap.lock().expect("gap");
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(1);
    let producer = Arc::clone(&knobs);
    tokio::spawn(async move {
        tokio::time::sleep(first).await;
        let mut lines: Vec<String> = Vec::new();
        for (index, piece) in pieces.iter().enumerate() {
            lines.push(
                json!({ "model": MODEL, "created_at": "2026-12-16T00:00:00Z",
                        "message": { "role": "assistant", "content": piece }, "done": false })
                .to_string(),
            );
            if mode == Mode::ErrorMidStream && index == 0 {
                lines.push(json!({ "error": "the runner crashed" }).to_string());
                break;
            }
        }
        if mode == Mode::Normal {
            lines.push(
                json!({ "model": MODEL, "created_at": "2026-12-16T00:00:01Z",
                        "message": { "role": "assistant", "content": "" }, "done": true,
                        "done_reason": "stop", "eval_count": pieces.len() })
                .to_string(),
            );
        }
        for (index, line) in lines.into_iter().enumerate() {
            if index > 0 {
                tokio::time::sleep(gap).await;
            }
            if tx.send(Ok(Bytes::from(line + "\n"))).await.is_err() {
                producer.client_closed.store(true, Ordering::SeqCst);
                return;
            }
        }
        producer.completed.store(true, Ordering::SeqCst);
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from_stream(Chunks { rx, knobs }))
        .expect("response")
}

/// The chat body. When the server drops it early (the client closed the
/// connection), that is recorded.
struct Chunks {
    rx: mpsc::Receiver<Result<Bytes, Infallible>>,
    knobs: Arc<Knobs>,
}

impl Stream for Chunks {
    type Item = Result<Bytes, Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(context)
    }
}

impl Drop for Chunks {
    fn drop(&mut self) {
        if !self.knobs.completed.load(Ordering::SeqCst) {
            self.knobs.client_closed.store(true, Ordering::SeqCst);
        }
    }
}

/// Polls `flag` for up to two seconds.
pub async fn eventually(flag: &AtomicBool) -> bool {
    for _ in 0..200 {
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}
