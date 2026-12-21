//! `SQLCipher` open sequence for the capture database.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aftersight_crypto::DerivedKey;
use rusqlite::{Connection, OpenFlags};
use zeroize::Zeroizing;

use crate::error::DbError;

const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);
const HEX: &[u8; 16] = b"0123456789abcdef";

const OPERATING_PRAGMAS: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA secure_delete = ON;
PRAGMA temp_store = MEMORY;
PRAGMA trusted_schema = OFF;
";

#[derive(Clone, Copy, Eq, PartialEq)]
enum OpenMode {
    Create,
    Existing,
}

pub(crate) fn connect(path: &Path, key: &DerivedKey) -> Result<Connection, DbError> {
    let mode = inspect(path)?;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
    if mode == OpenMode::Create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let conn = Connection::open_with_flags(path, flags).map_err(|_| DbError::Operation)?;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(|_| DbError::Operation)?;
    if let Err(err) = key_and_verify(&conn, key) {
        drop(conn);
        return Err(err);
    }
    conn.execute_batch(OPERATING_PRAGMAS).map_err(|_| DbError::Operation)?;
    crate::vec_ext::register(&conn)?;
    Ok(conn)
}

const READER_PRAGMAS: &str = "
PRAGMA query_only = ON;
PRAGMA foreign_keys = ON;
PRAGMA temp_store = MEMORY;
PRAGMA trusted_schema = OFF;
";

/// Opens an existing database read-only, with the same raw key as the writer.
///
/// Does not create the file and does not change `journal_mode`. `query_only`
/// is on, so a later `UPDATE` fails.
pub(crate) fn connect_reader(path: &Path, key: &DerivedKey) -> Result<Connection, DbError> {
    if inspect(path)? == OpenMode::Create {
        return Err(DbError::Io);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| DbError::Operation)?;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(|_| DbError::Operation)?;
    if let Err(err) = key_and_verify(&conn, key) {
        drop(conn);
        return Err(err);
    }
    conn.execute_batch(READER_PRAGMAS).map_err(|_| DbError::Operation)?;
    crate::vec_ext::register(&conn)?;
    if !query_only_enabled(&conn)? {
        return Err(DbError::Operation);
    }
    Ok(conn)
}

fn query_only_enabled(conn: &Connection) -> Result<bool, DbError> {
    let on = conn
        .query_row("PRAGMA query_only", [], |row| {
            if let Ok(value) = row.get::<_, i64>(0) {
                return Ok(value == 1);
            }
            let text: String = row.get(0)?;
            let trimmed = text.trim();
            Ok(trimmed == "1" || trimmed.eq_ignore_ascii_case("on"))
        })
        .map_err(|_| DbError::Operation)?;
    Ok(on)
}

fn key_and_verify(conn: &Connection, key: &DerivedKey) -> Result<(), DbError> {
    apply_key(conn, key)?;
    conn.execute_batch("PRAGMA cipher_memory_security = ON;")
        .map_err(|_| DbError::WrongKeyOrCorrupt)?;
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get::<_, i64>(0))
        .map_err(|_| DbError::WrongKeyOrCorrupt)?;
    Ok(())
}

fn apply_key(conn: &Connection, key: &DerivedKey) -> Result<(), DbError> {
    key.with_key(|bytes| {
        let mut sql = Zeroizing::new(String::with_capacity(80));
        sql.push_str("PRAGMA key = \"x'");
        for byte in bytes {
            sql.push(char::from(HEX[usize::from(byte >> 4)]));
            sql.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        sql.push_str("'\";");
        conn.execute_batch(&sql).map_err(|_| DbError::WrongKeyOrCorrupt)
    })
}

/// An existing path that is not a readable database is refused before any pragma
/// that could write a new header.
fn inspect(path: &Path) -> Result<OpenMode, DbError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(DbError::Symlink),
        Ok(meta) if !meta.is_file() => Err(DbError::NotAFile),
        Ok(meta) if meta.len() == 0 => Err(DbError::WrongKeyOrCorrupt),
        Ok(_) => Ok(OpenMode::Existing),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(OpenMode::Create),
        Err(_) => Err(DbError::Io),
    }
}

pub(crate) fn tighten_database_files(path: &Path) -> Result<(), DbError> {
    tighten(path)?;
    tighten(&sibling(path, "-wal"))?;
    tighten(&sibling(path, "-shm"))?;
    Ok(())
}

fn tighten(path: &Path) -> Result<(), DbError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(DbError::Io),
    };
    if meta.file_type().is_symlink() {
        return Err(DbError::Symlink);
    }
    if !meta.is_file() {
        return Ok(());
    }
    // Owner-only through the platform trait (P2-04): `0600` on POSIX.
    aftersight_platform::secure_perms().secure_file(path).map_err(|err| match err {
        aftersight_platform::PermError::NotPlain(_) => DbError::Symlink,
        _ => DbError::Io,
    })
}

pub(crate) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn validate_app_version(app_version: &str) -> Result<(), DbError> {
    if app_version.is_empty()
        || app_version.len() > 128
        || app_version.chars().any(char::is_control)
    {
        return Err(DbError::Invalid);
    }
    Ok(())
}
