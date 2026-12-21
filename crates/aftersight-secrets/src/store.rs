//! SQLCipher credential database.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rand::TryRngCore;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use secrecy::{ExposeSecret, SecretString};
use zeroize::{Zeroize, Zeroizing};

use aftersight_core::{Clock, CoreError};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::name::validate_name;
use crate::seal;

/// File name of the credential database inside the data directory.
pub const SECRETS_FILE_NAME: &str = "secrets.db";

const SCHEMA: &str = "
CREATE TABLE secret_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    value_key BLOB NOT NULL
);
CREATE TABLE secrets (
    name TEXT PRIMARY KEY NOT NULL,
    value BLOB NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
";

/// Encrypted credential store backed by `secrets.db`.
///
/// The SQLCipher key is [`KeyClass::Secrets`] derived from the master key.
/// Each value is sealed again with XChaCha20-Poly1305 under a random key that
/// lives in `secret_meta`, with associated data bound to the secret's name.
/// [`Debug`](std::fmt::Debug) prints the type name and nothing from a value.
pub struct SecretStore {
    conn: Mutex<Connection>,
    value_key: Zeroizing<[u8; 32]>,
    path: PathBuf,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretStore")
    }
}

impl SecretStore {
    /// Opens `path`, or creates it when the file is absent.
    ///
    /// The parent directory must already exist. A symlink is refused. When the
    /// file exists and the derived key does not open it, this returns an
    /// integrity error and does not replace the file.
    pub fn open(path: &Path, master: &MasterKey, clock: Arc<dyn Clock>) -> Result<Self, CoreError> {
        refuse_symlink(path)?;
        let create = !file_exists(path)?;
        let conn = open_connection(path, create)?;
        let db_key = derive_key(master, KeyClass::Secrets, b"")?;
        if let Err(err) = prepare_connection(&conn, &db_key) {
            drop(conn);
            return Err(err);
        }
        let value_key = load_or_create_value_key(&conn)?;
        tighten(path)?;
        Ok(Self { conn: Mutex::new(conn), value_key, path: path.to_path_buf(), clock })
    }

    /// Inserts or replaces `name`.
    ///
    /// An existing row keeps its `created_at`. The plaintext is sealed before
    /// the statement runs and is not retained in the error path.
    pub fn put(&self, name: &str, value: SecretString) -> Result<(), CoreError> {
        validate_name(name)?;
        let sealed = seal::seal(&self.value_key, name, value.expose_secret().as_bytes())?;
        let now = self.clock.now_ms();
        let conn = self.lock()?;
        let tx = conn.unchecked_transaction().map_err(db_err)?;
        tx.execute(
            "INSERT INTO secrets (name, value, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(name) DO UPDATE SET
                 value = excluded.value,
                 updated_at = excluded.updated_at",
            params![name, sealed, now],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        drop(conn);
        tighten(&self.path)?;
        tighten(&sibling(&self.path, "-wal"))?;
        tighten(&sibling(&self.path, "-shm"))?;
        Ok(())
    }

    /// Returns the secret, or `None` when `name` is not stored.
    ///
    /// A stored blob that fails authentication is an integrity error, not a miss.
    pub fn get(&self, name: &str) -> Result<Option<SecretString>, CoreError> {
        validate_name(name)?;
        let conn = self.lock()?;
        let blob = conn
            .query_row("SELECT value FROM secrets WHERE name = ?1", params![name], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .optional()
            .map_err(db_err)?;
        let Some(mut blob) = blob else {
            return Ok(None);
        };
        let opened = seal::open(&self.value_key, name, &blob);
        blob.zeroize();
        let plain = opened?;
        let mut text = match String::from_utf8(plain) {
            Ok(text) => text,
            Err(err) => {
                let mut bytes = err.into_bytes();
                bytes.zeroize();
                return Err(CoreError::integrity("secret value could not be opened"));
            }
        };
        let secret = SecretString::from(text.clone());
        text.zeroize();
        Ok(Some(secret))
    }

    /// Removes `name`. A missing name is success.
    pub fn delete(&self, name: &str) -> Result<(), CoreError> {
        validate_name(name)?;
        let conn = self.lock()?;
        conn.execute("DELETE FROM secrets WHERE name = ?1", params![name]).map_err(db_err)?;
        drop(conn);
        tighten(&sibling(&self.path, "-wal"))?;
        Ok(())
    }

    /// Names currently stored, in lexicographic order.
    ///
    /// A stored name that does not match the name pattern is an integrity error.
    pub fn list_names(&self) -> Result<Vec<String>, CoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT name FROM secrets ORDER BY name").map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        for name in &rows {
            validate_name(name)?;
        }
        Ok(rows)
    }

    /// Re-keys the SQLCipher pages to the secrets key derived from `new_master`.
    ///
    /// Value blobs stay sealed under the inner key stored in `secret_meta`.
    /// That row is inside the pages `PRAGMA rekey` rewrites.
    pub fn rekey(&self, new_master: &MasterKey) -> Result<(), CoreError> {
        let new_key = derive_key(new_master, KeyClass::Secrets, b"")?;
        let conn = self.lock()?;
        apply_rekey(&conn, &new_key)
    }

    /// Closes the database, zeroizes the in-memory seal key, and deletes the files.
    ///
    /// `secrets.db`, `secrets.db-wal`, and `secrets.db-shm` are unlinked. The
    /// bytes are not overwritten: APFS is copy-on-write, so an overwrite would
    /// not promise to replace the old blocks. The SQLCipher key is
    /// HKDF(`KeyClass::Secrets`) from the master key and is not stored beside
    /// the file. A copy of `secrets.db` taken before this call can still be
    /// opened with that master key. Destroying the master key is what makes
    /// such a copy unreadable, and it also makes the capture database unreadable.
    pub fn wipe(self) -> Result<(), CoreError> {
        let path = self.path.clone();
        drop(self);
        remove_private_file(&path)?;
        remove_private_file(&sibling(&path, "-wal"))?;
        remove_private_file(&sibling(&path, "-shm"))?;
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, CoreError> {
        self.conn.lock().map_err(|_| CoreError::crypto("secrets store lock was poisoned"))
    }

    /// Swaps two sealed blobs without opening them. Tests use this to prove the
    /// name binding. It is not available outside the test build.
    #[cfg(test)]
    pub(crate) fn swap_values_for_test(&self, left: &str, right: &str) -> Result<(), CoreError> {
        let conn = self.lock()?;
        let tx = conn.unchecked_transaction().map_err(db_err)?;
        let left_blob = read_blob(&tx, left)?;
        let right_blob = read_blob(&tx, right)?;
        tx.execute("UPDATE secrets SET value = ?1 WHERE name = ?2", params![right_blob, left])
            .map_err(db_err)?;
        tx.execute("UPDATE secrets SET value = ?1 WHERE name = ?2", params![left_blob, right])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }
}

#[cfg(test)]
fn read_blob(conn: &Connection, name: &str) -> Result<Vec<u8>, CoreError> {
    conn.query_row("SELECT value FROM secrets WHERE name = ?1", params![name], |row| {
        row.get::<_, Vec<u8>>(0)
    })
    .map_err(|_| CoreError::integrity("secret value could not be opened"))
}

fn open_connection(path: &Path, create: bool) -> Result<Connection, CoreError> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let conn = Connection::open_with_flags(path, flags).map_err(db_err)?;
    conn.busy_timeout(Duration::from_millis(5000)).map_err(db_err)?;
    Ok(conn)
}

fn prepare_connection(
    conn: &Connection,
    db_key: &aftersight_crypto::DerivedKey,
) -> Result<(), CoreError> {
    conn.execute_batch("PRAGMA cipher_memory_security = ON;").map_err(db_err)?;
    apply_key(conn, db_key)?;
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get::<_, i64>(0))
        .map_err(|_| CoreError::integrity("secrets database could not be opened"))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA secure_delete = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA trusted_schema = OFF;",
    )
    .map_err(db_err)?;
    Ok(())
}

fn apply_key(conn: &Connection, key: &aftersight_crypto::DerivedKey) -> Result<(), CoreError> {
    key.with_key(|bytes| exec_key_pragma(conn, bytes, "key"))
}

fn apply_rekey(conn: &Connection, key: &aftersight_crypto::DerivedKey) -> Result<(), CoreError> {
    key.with_key(|bytes| exec_key_pragma(conn, bytes, "rekey"))
}

fn exec_key_pragma(conn: &Connection, key: &[u8; 32], pragma: &str) -> Result<(), CoreError> {
    let mut sql = Zeroizing::new(String::with_capacity(16 + 64));
    sql.push_str("PRAGMA ");
    sql.push_str(pragma);
    sql.push_str(" = \"x'");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in key {
        sql.push(HEX[(byte >> 4) as usize] as char);
        sql.push(HEX[(byte & 0x0f) as usize] as char);
    }
    sql.push_str("'\";");
    conn.execute_batch(&sql)
        .map_err(|_| CoreError::integrity("secrets database could not be opened"))
}

fn load_or_create_value_key(conn: &Connection) -> Result<Zeroizing<[u8; 32]>, CoreError> {
    let ready: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'secret_meta'",
            [],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if ready == 0 {
        let key = random_key()?;
        let tx = conn.unchecked_transaction().map_err(db_err)?;
        tx.execute_batch(SCHEMA).map_err(db_err)?;
        tx.execute("INSERT INTO secret_meta (id, value_key) VALUES (1, ?1)", params![&key[..]])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        return Ok(key);
    }
    let mut stored: Vec<u8> = conn
        .query_row("SELECT value_key FROM secret_meta WHERE id = 1", [], |row| row.get(0))
        .map_err(|_| CoreError::integrity("secrets database could not be opened"))?;
    let key = match <[u8; 32]>::try_from(stored.as_slice()) {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(_) => {
            stored.zeroize();
            return Err(CoreError::integrity("secrets database could not be opened"));
        }
    };
    stored.zeroize();
    Ok(key)
}

fn random_key() -> Result<Zeroizing<[u8; 32]>, CoreError> {
    let mut key = Zeroizing::new([0u8; 32]);
    if rand::rngs::OsRng.try_fill_bytes(key.as_mut()).is_err() {
        return Err(CoreError::crypto("the operating system random source failed"));
    }
    Ok(key)
}

fn file_exists(path: &Path) -> Result<bool, CoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(CoreError::io("refusing to open a symlink"))
        }
        Ok(meta) if !meta.is_file() => Err(CoreError::io("path is not a regular file")),
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::from_io(&err)),
    }
}

fn refuse_symlink(path: &Path) -> Result<(), CoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(CoreError::io("refusing to open a symlink"))
        }
        Ok(_) | Err(_) => Ok(()),
    }
}

fn tighten(path: &Path) -> Result<(), CoreError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(CoreError::from_io(&err)),
    };
    if meta.file_type().is_symlink() {
        return Err(CoreError::io("refusing to open a symlink"));
    }
    if !meta.is_file() {
        return Ok(());
    }
    // Owner-only through the platform trait (P2-04): `0600` on POSIX.
    aftersight_platform::secure_perms().secure_file(path).map_err(|err| match err {
        aftersight_platform::PermError::NotPlain(_) => CoreError::io("refusing to open a symlink"),
        aftersight_platform::PermError::NotOwner => {
            CoreError::io("secrets.db is owned by another user")
        }
        _ => CoreError::io("secrets.db permissions could not be set"),
    })
}

fn remove_private_file(path: &Path) -> Result<(), CoreError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(CoreError::io("refusing to delete a symlink"))
        }
        Ok(meta) if !meta.is_file() => Err(CoreError::io("path is not a regular file")),
        Ok(_) => fs::remove_file(path).map_err(|err| CoreError::from_io(&err)),
        Err(err) => Err(CoreError::from_io(&err)),
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn db_err(_: rusqlite::Error) -> CoreError {
    CoreError::integrity("secrets database operation failed")
}
