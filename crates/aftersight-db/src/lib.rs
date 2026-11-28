//! SQLCipher storage, migrations, the single writer, FTS5 search, and retention.
//!
//! # Purpose
//!
//! Persist frames and scrubbed text, index them for search, and delete them when
//! retention or an explicit forget request says so. One actor owns every write.
//!
//! # Invariants
//!
//! - The database is SQLCipher and opens only with the database key.
//! - Exactly one writer task exists. Readers use a separate read-only pool.
//! - A write transaction is never held across I/O other than SQLite.
//!
//! # Must never
//!
//! - Open the database in plaintext, or with a key embedded in the binary.
//! - Start a second writer, or resume after a fault without an explicit recovery.

#![forbid(unsafe_code)]
