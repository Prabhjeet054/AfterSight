//! Failures from the capture database. Messages are static.

/// A capture-database failure.
///
/// `Display` is a fixed sentence. It does not include SQL, paths, keys, or
/// captured text. SQLite's own message is discarded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[must_use]
pub enum DbError {
    /// The key did not open the file, or the file is not a database we can use.
    ///
    /// The file on disk is left as it was. Open does not create a replacement.
    #[error("the database key is wrong or the file is corrupt")]
    WrongKeyOrCorrupt,
    /// An applied migration's bytes no longer match the checksum we stored.
    #[error("a past migration was edited")]
    MigrationTampered,
    /// The file's migration history is not one this build knows how to open.
    #[error("the database schema is not supported")]
    UnsupportedSchema,
    /// The path is a symlink.
    #[error("refusing to open a symlink")]
    Symlink,
    /// The path exists and is not a regular file.
    #[error("the path is not a regular file")]
    NotAFile,
    /// A bound value failed a check in this crate, before the statement ran.
    #[error("the database input is invalid")]
    Invalid,
    /// SQLite rejected a row. Foreign keys are included.
    #[error("a database constraint failed")]
    Constraint,
    /// `PRAGMA integrity_check` or `PRAGMA quick_check` reported a problem.
    #[error("the integrity check failed")]
    Integrity,
    /// A filesystem call failed. The operating-system text is discarded.
    #[error("input/output failed")]
    Io,
    /// SQLite returned an error this crate does not classify further.
    #[error("the database operation failed")]
    Operation,
}
