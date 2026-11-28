//! Authenticated local API: Unix socket, optional loopback TCP, routes, and OpenAPI.
//!
//! # Purpose
//!
//! Serve search and control to the CLI, the MCP server, and the desktop app. Every
//! request presents a scoped bearer token. Captured content is returned as data.
//!
//! # Invariants
//!
//! - The default listener is a Unix domain socket created with mode `0600`.
//! - Optional TCP binds to `127.0.0.1` only and checks the Host header.
//! - Responses carry no permissive CORS headers, and bodies and rates are limited.
//!
//! # Must never
//!
//! - Accept an unauthenticated request, or bind an address that is not local.
//! - Log tokens, window titles, URLs, or captured text.
//! - Return captured content without labeling it as untrusted data.

#![forbid(unsafe_code)]
