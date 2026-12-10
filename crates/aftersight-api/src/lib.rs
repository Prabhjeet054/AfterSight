//! Authenticated local API: Unix socket, optional loopback TCP, routes, and `OpenAPI`.
//!
//! # Purpose
//!
//! Serve search and control to the CLI, the MCP server, and the desktop app. Every
//! request presents a scoped bearer token except `GET /v1/ping`. Captured content
//! is returned as data.
//!
//! # Invariants
//!
//! - The default listener is a Unix domain socket at `runtime_dir/aftersight.sock`,
//!   created mode `0600` under a mode `0700` directory. The peer uid must match
//!   this process.
//! - Optional TCP binds to `127.0.0.1` only. A `Host` other than `127.0.0.1:<port>`
//!   or `localhost:<port>` is rejected. There is no bind setting for `0.0.0.0` or `::`.
//! - Tokens are stored as HMAC-SHA256. The comparison is constant-time. Scopes are
//!   declared in one route table.
//! - Control, admin, and frame-image requests append an HMAC-chained audit row.
//! - Error JSON is `{code, message}` with a fixed message.
//!
//! # Must never
//!
//! - Accept an unauthenticated data request, or bind an address that is not local.
//! - Log tokens, window titles, URLs, or captured text.
//! - Send permissive CORS headers, or put a path, SQL, or captured text in an error.
//! - Return captured content without labeling it as untrusted data.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod client;
mod control;
mod error;
mod events;
mod handlers;
mod http_util;
mod listen;
mod middleware;
mod openapi;
mod read_routes;
mod route;
mod scope;
mod settings_handle;
mod state;
mod token;
mod wire;
mod write_routes;

pub use client::{
    create_token_local, default_socket_path, FrameMeta, SearchHit, SearchQuery, TokenSummary,
};
pub use control::{CaptureControl, PauseGate, PauseStatus, MAX_PAUSE_MINUTES};
pub use error::{ErrorBody, ErrorCode};
pub use events::LiveEvent;
pub use listen::{current_uid, peer_uid_allowed, serve, ApiConfig, RunningApi, SOCKET_NAME};
pub use middleware::{require_loopback, Caller, Transport};
pub use openapi::{
    document as openapi_document, document_bytes as openapi_document_bytes, operation_pointer,
};
pub use route::{
    RouteId, RouteSpec, BODY_LIMIT, CONCURRENCY_LIMIT, HEADER_READ_TIMEOUT, RATE_BURST,
    RATE_PER_SECOND, REQUEST_TIMEOUT, ROUTES, SEARCH_TIMEOUT,
};
pub use scope::Scope;
pub use settings_handle::{SettingsHandle, SettingsStoreError};
pub use state::{ApiDeps, AppState};
pub use token::{issue_token, mac_matches, parse_token, token_hmac, IssuedToken};
pub use wire::{
    CreateTokenRequest, ForgetRequest, PauseRequest, ResumeRequest, SettingsPatch, MAX_APP,
    MAX_CURSOR, MAX_FORGET_MINUTES, MAX_LIMIT, MAX_QUERY, MAX_TOKEN_NAME,
};
