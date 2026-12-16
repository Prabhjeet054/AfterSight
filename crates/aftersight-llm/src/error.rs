//! Errors. No variant carries prompt, context or answer text.

use std::fmt;
use std::net::SocketAddr;

/// Which wait ran out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutKind {
    /// Opening the TCP connection.
    Connect,
    /// The first chunk of an answer.
    FirstToken,
    /// The gap between two chunks of an answer.
    Idle,
    /// A metadata request (models, model details).
    Response,
}

impl fmt::Display for TimeoutKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Connect => "connect",
            Self::FirstToken => "first token",
            Self::Idle => "idle between tokens",
            Self::Response => "response",
        })
    }
}

/// What went wrong talking to the local model.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LlmError {
    /// `llm.ollama_url` is not `http://` on `127.0.0.1`, `[::1]`, or
    /// `localhost`, or it is not a plain base URL.
    #[error("the Ollama address must be http:// on 127.0.0.1, [::1] or localhost, with no path")]
    NotLoopback,
    /// Ollama could not be reached.
    #[error("could not connect to Ollama at {0}")]
    Connect(SocketAddr),
    /// A wait ran out.
    #[error("Ollama did not answer in time ({0})")]
    Timeout(TimeoutKind),
    /// Ollama answered with a redirect. Redirects are never followed.
    #[error("Ollama answered with a redirect; redirects are refused")]
    Redirect,
    /// Any other unexpected HTTP status.
    #[error("Ollama answered HTTP {0}")]
    Status(u16),
    /// No model is pinned in settings.
    #[error("no model is chosen; choose one in settings")]
    NoModel,
    /// The pinned model is not installed.
    #[error("the chosen model is no longer installed in Ollama; choose one in settings")]
    ModelMissing,
    /// The installed model's digest is not the pinned one.
    #[error("model changed, re-confirm in settings")]
    ModelChanged,
    /// The program listening on the Ollama port is not Ollama, or could not
    /// be checked. The text explains which.
    #[error("refusing to use the program on the Ollama port: {0}")]
    NotOllama(String),
    /// A response that does not parse, is too large, or ends early.
    #[error("Ollama sent a response that could not be read")]
    Protocol,
    /// Ollama reported an error in the answer stream. Its text is not kept:
    /// it can quote the request.
    #[error("Ollama reported an error while answering")]
    Server,
    /// A request outside the documented bounds.
    #[error("invalid request: {0}")]
    Invalid(&'static str),
    /// Cancelled before an answer started.
    #[error("the request was cancelled")]
    Cancelled,
}
