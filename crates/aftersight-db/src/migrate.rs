//! Forward-only embedded migrations. Each applied file's SHA-256 is stored.

use std::collections::BTreeMap;

use rusqlite::OptionalExtension;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

use crate::error::DbError;

/// One embedded migration. `version` starts at 1 and increases by 1.
pub(crate) struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

pub(crate) const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_phase0",
        sql: include_str!("../migrations/0001_phase0.sql"),
    },
    Migration { version: 2, name: "0002_fts", sql: include_str!("../migrations/0002_fts.sql") },
    Migration {
        version: 3,
        name: "0003_lifecycle",
        sql: include_str!("../migrations/0003_lifecycle.sql"),
    },
    Migration {
        version: 4,
        name: "0004_phase1",
        sql: include_str!("../migrations/0004_phase1.sql"),
    },
    Migration {
        version: 5,
        name: "0005_transcription",
        sql: include_str!("../migrations/0005_transcription.sql"),
    },
    Migration {
        version: 6,
        name: "0006_speakers",
        sql: include_str!("../migrations/0006_speakers.sql"),
    },
    Migration {
        version: 7,
        name: "0007_semantic",
        sql: include_str!("../migrations/0007_semantic.sql"),
    },
    Migration {
        version: 8,
        name: "0008_image_redaction",
        sql: include_str!("../migrations/0008_image_redaction.sql"),
    },
    Migration { version: 9, name: "0009_chat", sql: include_str!("../migrations/0009_chat.sql") },
    Migration {
        version: 10,
        name: "0010_phase2",
        sql: include_str!("../migrations/0010_phase2.sql"),
    },
    Migration {
        version: 11,
        name: "0011_linux_capture",
        sql: include_str!("../migrations/0011_linux_capture.sql"),
    },
    Migration {
        version: 12,
        name: "0012_cloud_spend",
        sql: include_str!("../migrations/0012_cloud_spend.sql"),
    },
    Migration {
        version: 13,
        name: "0013_cloud_chat",
        sql: include_str!("../migrations/0013_cloud_chat.sql"),
    },
    Migration {
        version: 14,
        name: "0014_cloud_stt",
        sql: include_str!("../migrations/0014_cloud_stt.sql"),
    },
    Migration {
        version: 15,
        name: "0015_lens_packages",
        sql: include_str!("../migrations/0015_lens_packages.sql"),
    },
    Migration {
        version: 16,
        name: "0016_lens_host_api",
        sql: include_str!("../migrations/0016_lens_host_api.sql"),
    },
];

const MIGRATIONS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    checksum TEXT NOT NULL,
    applied_at INTEGER NOT NULL
);
";

const SYNC_FULL: &str = "PRAGMA synchronous = FULL;";
const SYNC_NORMAL: &str = "PRAGMA synchronous = NORMAL;";

pub(crate) fn validate_migrations(migrations: &[Migration]) -> Result<(), DbError> {
    if migrations.is_empty() {
        return Err(DbError::Operation);
    }
    for (index, migration) in migrations.iter().enumerate() {
        let Some(position) = i64::try_from(index).ok() else {
            return Err(DbError::Operation);
        };
        if migration.version != position + 1
            || migration.name.is_empty()
            || migration.sql.is_empty()
            || migration.sql.contains('\0')
        {
            return Err(DbError::Operation);
        }
    }
    Ok(())
}

/// Applies any migration whose version is not yet stored.
///
/// A stored checksum that does not match the embedded file returns
/// [`DbError::MigrationTampered`] before this function writes. Pending
/// migrations run at `synchronous=FULL` because they write `schema_meta`.
pub(crate) fn migrate(
    conn: &mut Connection,
    migrations: &[Migration],
    app_version: &str,
    now_ms: i64,
) -> Result<(), DbError> {
    let applied = load_applied(conn)?;
    let pending = pending(migrations, &applied)?;
    if pending.is_empty() {
        return Ok(());
    }
    conn.execute_batch(SYNC_FULL).map_err(|_| DbError::Operation)?;
    // The SQLite table-rebuild procedure: foreign keys off (it cannot change
    // inside a transaction), rebuild, check every key before commit, then
    // back on. With them on, dropping a parent table deletes its children.
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .map_err(|_| DbError::Operation)?;
    conn.execute_batch("PRAGMA foreign_keys = OFF").map_err(|_| DbError::Operation)?;
    let applied = apply(conn, &pending, app_version, now_ms);
    if foreign_keys != 0 {
        conn.execute_batch("PRAGMA foreign_keys = ON").map_err(|_| DbError::Operation)?;
    }
    applied?;
    conn.execute_batch(SYNC_NORMAL).map_err(|_| DbError::Operation)?;
    Ok(())
}

fn apply(
    conn: &mut Connection,
    pending: &[&Migration],
    app_version: &str,
    now_ms: i64,
) -> Result<(), DbError> {
    let tx = conn.transaction().map_err(|_| DbError::Operation)?;
    tx.execute_batch(MIGRATIONS_TABLE).map_err(|_| DbError::Operation)?;
    for migration in pending.iter().copied() {
        tx.execute_batch(migration.sql).map_err(|_| DbError::Operation)?;
        if table_exists(&tx, "schema_meta")? {
            tx.execute(
                "INSERT INTO schema_meta (id, schema_version, created_at, app_version)
                 VALUES (1, ?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET schema_version = excluded.schema_version",
                params![migration.version, now_ms, app_version],
            )
            .map_err(|_| DbError::Operation)?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, checksum, applied_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![migration.version, migration.name, checksum(migration.sql), now_ms],
        )
        .map_err(|_| DbError::Operation)?;
    }
    // A rebuild must leave every foreign key whole.
    let broken: Option<String> = tx
        .query_row("PRAGMA foreign_key_check", [], |row| row.get(0))
        .optional()
        .map_err(|_| DbError::Operation)?;
    if broken.is_some() {
        return Err(DbError::Operation);
    }
    tx.commit().map_err(|_| DbError::Operation)
}

fn pending<'a>(
    migrations: &'a [Migration],
    applied: &BTreeMap<i64, String>,
) -> Result<Vec<&'a Migration>, DbError> {
    for version in applied.keys() {
        if !migrations.iter().any(|migration| migration.version == *version) {
            return Err(DbError::UnsupportedSchema);
        }
    }
    let mut waiting = Vec::new();
    for migration in migrations {
        match applied.get(&migration.version) {
            Some(stored) if stored == &checksum(migration.sql) => {}
            Some(_) => return Err(DbError::MigrationTampered),
            None if applied.keys().any(|version| *version > migration.version) => {
                return Err(DbError::MigrationTampered);
            }
            None => waiting.push(migration),
        }
    }
    Ok(waiting)
}

fn load_applied(conn: &Connection) -> Result<BTreeMap<i64, String>, DbError> {
    if !table_exists(conn, "schema_migrations")? {
        return Ok(BTreeMap::new());
    }
    let mut stmt = conn
        .prepare("SELECT version, checksum FROM schema_migrations ORDER BY version")
        .map_err(|_| DbError::Operation)?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
        .map_err(|_| DbError::Operation)?;
    let mut applied = BTreeMap::new();
    for row in rows {
        let (version, stored) = row.map_err(|_| DbError::Operation)?;
        applied.insert(version, stored);
    }
    Ok(applied)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool, DbError> {
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![name],
            |row| row.get(0),
        )
        .map_err(|_| DbError::Operation)?;
    Ok(count == 1)
}

fn checksum(sql: &str) -> String {
    hex_encode(Sha256::digest(sql.as_bytes()).as_slice())
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

/// When migration `version` was applied, if it was.
#[cfg(test)]
pub(crate) fn applied_at(conn: &Connection, version: i64) -> Result<Option<i64>, DbError> {
    conn.query_row(
        "SELECT applied_at FROM schema_migrations WHERE version = ?1",
        params![version],
        |row| row.get(0),
    )
    .optional()
    .map_err(|_| DbError::Operation)
}
