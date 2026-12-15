//! sqlite-vec, registered on a connection. The only `unsafe` in this crate.
//!
//! The extension's C source is compiled into the binary by the `sqlite-vec`
//! crate with `SQLITE_CORE`, so it calls the bundled `SQLCipher` directly. It
//! is registered here, connection by connection, by calling its init
//! function: there is no `load_extension` (that stays disabled) and no path
//! to load from. Its `vec0` tables are ordinary pages of the encrypted
//! database (ADR 0024).
//!
//! sqlite-vec also has `vec_npy_file(path)`, which reads a `NumPy` file from
//! any path into a query. Nothing here uses it, and SQL that reads files is
//! not a capability the capture database should have, so it is replaced
//! right after registration by a function that always fails.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_int};

use rusqlite::{ffi, Connection};

use crate::DbError;

// Linked from the `sqlite-vec` crate's static library. The crate declares
// the symbol without parameters; this is its C signature
// (`sqlite-vec.h`): `int sqlite3_vec_init(sqlite3 *db, char **pzErrMsg,
// const sqlite3_api_routines *pApi)`.
use sqlite_vec as _;
extern "C" {
    fn sqlite3_vec_init(
        db: *mut ffi::sqlite3,
        error: *mut *mut c_char,
        api: *const ffi::sqlite3_api_routines,
    ) -> c_int;
}

/// Registers the `vec0` module and the `vec_*` functions on `conn`.
pub(crate) fn register(conn: &Connection) -> Result<(), DbError> {
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: `conn.handle()` is the open connection's live `sqlite3*`; it
    // stays valid for this call because `conn` is borrowed for its whole
    // duration, and no other thread uses this connection meanwhile
    // (`Connection` is not `Sync`). With SQLITE_CORE the init function
    // ignores `api`, so null is what a statically linked extension gets.
    // `error` is a valid out pointer; on failure SQLite sets it to a message
    // from `sqlite3_malloc`, freed below with `sqlite3_free`.
    let rc = unsafe { sqlite3_vec_init(conn.handle(), &raw mut error, std::ptr::null()) };
    if !error.is_null() {
        // SAFETY: `error` was allocated by SQLite (see above) and is freed
        // exactly once; its text is not read, so nothing can reach a log.
        unsafe { ffi::sqlite3_free(error.cast()) };
    }
    if rc != ffi::SQLITE_OK {
        return Err(DbError::Operation);
    }
    conn.create_scalar_function(
        "vec_npy_file",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        |_| -> rusqlite::Result<i64> {
            Err(rusqlite::Error::UserFunctionError("reading files from SQL is disabled".into()))
        },
    )
    .map_err(|_| DbError::Operation)
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    #[test]
    fn registers_on_a_connection_and_only_that_one() {
        let conn = Connection::open_in_memory().expect("open");
        super::register(&conn).expect("register");
        super::register(&conn).expect("registering again is harmless");
        let version: String =
            conn.query_row("SELECT vec_version()", [], |row| row.get(0)).expect("vec_version");
        assert!(version.starts_with("v0.1.9"), "{version}");
        conn.execute_batch(
            "CREATE VIRTUAL TABLE v USING vec0(id INTEGER PRIMARY KEY, e float[2]);
             INSERT INTO v (id, e) VALUES (1, '[1.0, 0.0]'), (2, '[0.0, 1.0]');",
        )
        .expect("vec0");
        let nearest: i64 = conn
            .query_row(
                "SELECT id FROM v WHERE e MATCH '[0.9, 0.1]' AND k = 1 ORDER BY distance",
                [],
                |row| row.get(0),
            )
            .expect("knn");
        assert_eq!(nearest, 1);
        // The file reader is gone.
        let path = std::env::current_exe().expect("exe");
        let path = path.to_str().expect("utf-8 path");
        let disabled = |sql: &str| {
            let error = conn
                .query_row(sql, [path], |row| row.get::<_, rusqlite::types::Value>(0))
                .expect_err(sql);
            assert!(error.to_string().contains("reading files from SQL is disabled"), "{error}");
        };
        disabled("SELECT vec_npy_file(?1)");
        // The table function that reads its result is not in this build.
        let each = conn
            .query_row("SELECT count(*) FROM vec_npy_each(?1)", [path], |row| row.get::<_, i64>(0));
        assert!(each.expect_err("vec_npy_each").to_string().contains("no such table"));
        // Not process-wide: a connection that was not registered has no vec0.
        let other = Connection::open_in_memory().expect("open");
        assert!(other
            .query_row("SELECT vec_version()", [], |row| row.get::<_, String>(0))
            .is_err());
    }
}
