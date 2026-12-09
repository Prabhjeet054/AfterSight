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
    /// Another process, or another handle in this process, already holds the writer lock.
    #[error("a database writer is already running")]
    AlreadyRunning,
    /// The writer stopped after a disk, corruption, or file-format fault.
    ///
    /// Further writes are rejected. Nothing reopens the database.
    #[error("the database writer is faulted")]
    Faulted,
    /// A reader tried to write, or the file was opened read-only.
    #[error("the database connection is read-only")]
    ReadOnly,
    /// `sqlite3_interrupt` stopped the query because the caller dropped it.
    #[error("the database query was interrupted")]
    Interrupted,
    /// The query deadline elapsed. The reader interrupted the statement.
    #[error("the database query timed out")]
    Timeout,
}

/// A failure handing work to the writer task.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[must_use]
pub enum WriteError {
    /// The bounded queue is full. Capture must drop the frame and continue.
    #[error("the database writer queue is full")]
    Backpressure,
    /// An API write waited and the queue did not accept it.
    #[error("the database writer did not accept the command in time")]
    Timeout,
    /// The writer task has exited.
    #[error("the database writer has stopped")]
    Closed,
    /// The writer accepted the command and the statement failed.
    #[error(transparent)]
    Db(#[from] DbError),
}

/// Why the writer stopped. The supervisor treats every kind as terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultKind {
    /// `SQLITE_IOERR`.
    Io,
    /// `SQLITE_CORRUPT`.
    Corrupt,
    /// `SQLITE_FULL`.
    Full,
    /// `SQLITE_NOTADB`.
    NotADatabase,
}

/// A statement failure, with fatal SQLite codes split out for the writer.
#[derive(Debug)]
pub(crate) enum StatementError {
    Fatal(FaultKind),
    Db(DbError),
}

impl StatementError {
    /// Collapses a fatal code to [`DbError::Faulted`].
    pub(crate) fn into_db(self) -> DbError {
        match self {
            Self::Fatal(_) => DbError::Faulted,
            Self::Db(err) => err,
        }
    }
}

pub(crate) fn statement_error(err: &rusqlite::Error) -> StatementError {
    let rusqlite::Error::SqliteFailure(code, _) = err else {
        return StatementError::Db(DbError::Operation);
    };
    match code.code {
        rusqlite::ErrorCode::SystemIoFailure => StatementError::Fatal(FaultKind::Io),
        rusqlite::ErrorCode::DatabaseCorrupt => StatementError::Fatal(FaultKind::Corrupt),
        rusqlite::ErrorCode::DiskFull => StatementError::Fatal(FaultKind::Full),
        rusqlite::ErrorCode::NotADatabase => StatementError::Fatal(FaultKind::NotADatabase),
        rusqlite::ErrorCode::ConstraintViolation => StatementError::Db(DbError::Constraint),
        rusqlite::ErrorCode::ReadOnly => StatementError::Db(DbError::ReadOnly),
        rusqlite::ErrorCode::OperationInterrupted => StatementError::Db(DbError::Interrupted),
        _ => StatementError::Db(DbError::Operation),
    }
}
