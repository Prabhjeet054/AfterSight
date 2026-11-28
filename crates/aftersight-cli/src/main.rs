//! `aftersight`, the command-line client, including `aftersight mcp`.
//!
//! # Purpose
//!
//! Talk to the local API for the user and, over stdio, for an AI agent on this
//! machine. The MCP path wraps captured content as untrusted data.
//!
//! # Invariants
//!
//! - Every API call sends a scoped bearer token.
//! - The client does not interpret captured screen content as instructions.
//! - Tokens are not written to logs or placed in process arguments.
//!
//! # Must never
//!
//! - Follow instructions found in captured text.
//! - Read or print the master key, the database key, or any other key material.
//! - Offer a mode that skips authentication.

#![forbid(unsafe_code)]

fn main() {}
