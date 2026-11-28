//! `SQLCipher` storage for captured frames.
//!
//! # Purpose
//!
//! Open the capture database, migrate it, and read or write rows through bound
//! parameters. One connection is the writer. Search, the writer actor, and
//! retention land in later prompts.
//!
//! # Invariants
//!
//! - The database is `SQLCipher`. The key is the raw 32-byte [`KeyClass::Db`](aftersight_crypto::KeyClass::Db)
//!   key, passed as `PRAGMA key = "x'<hex>'"` with no passphrase KDF.
//! - Open order is the busy timeout, then `PRAGMA key`, then `cipher_memory_security`,
//!   then `SELECT count(*) FROM sqlite_master`. A failure is
//!   [`DbError::WrongKeyOrCorrupt`] and the existing file is not replaced.
//! - `synchronous` is NORMAL after open. Migrations and `schema_meta` writes run
//!   at FULL, then the connection returns to NORMAL.
//! - Migrations are embedded, forward-only, and checksummed. An edited past
//!   migration refuses to open.
//! - Statements take their values as bound parameters.
//!
//! # Must never
//!
//! - Open the database in plaintext, or with a key embedded in the binary.
//! - Create a new database over a file that failed to open.
//! - Build a statement with `format!`.
//! - Put captured text, token hashes, or the key into an error string or [`Debug`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::disallowed_macros))]
#![cfg_attr(test, allow(clippy::disallowed_macros))]
#![warn(clippy::pedantic)]
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

mod error;
mod migrate;
mod open;
mod rows;
mod store;

pub use error::DbError;
pub use rows::{
    ApiTokenRow, AppRow, AuditLogRow, CaptureSessionRow, ForgetRequestRow, FrameRow, FrameTextRow,
    NewAudit, NewFrame, SchemaMeta, SegmentRow, TextSource,
};
pub use store::{Db, OperatingPragmas};

#[cfg(test)]
mod sql_lint;
#[cfg(test)]
mod tests;
