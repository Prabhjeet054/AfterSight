//! One writer per data directory. `File::try_lock` (`flock` on Unix,
//! `LockFileEx` on Windows) covers other processes. A process-local set covers
//! a second open in this process, because BSD `flock` is per process.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use crate::DbError;

static HELD: LazyLock<Mutex<std::collections::HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

/// Holds `writer.lock` until the writer task exits.
pub(crate) struct WriterGuard {
    data_dir: PathBuf,
    file: File,
}

impl WriterGuard {
    /// Locks `data_dir`. The directory must already exist and must not be created here.
    pub(crate) fn acquire(data_dir: &Path) -> Result<Self, DbError> {
        let canonical = fs::canonicalize(data_dir).map_err(|_| DbError::Io)?;
        if !canonical.is_dir() {
            return Err(DbError::NotAFile);
        }
        let mut held = HELD.lock().map_err(|_| DbError::Operation)?;
        if held.contains(&canonical) {
            return Err(DbError::AlreadyRunning);
        }
        let file = lock_file(&canonical)?;
        held.insert(canonical.clone());
        Ok(Self { data_dir: canonical, file })
    }
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        if let Ok(mut held) = HELD.lock() {
            held.remove(&self.data_dir);
        }
    }
}

fn lock_file(data_dir: &Path) -> Result<File, DbError> {
    let path = data_dir.join("writer.lock");
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(DbError::Symlink),
        Ok(meta) if !meta.is_file() => return Err(DbError::NotAFile),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(DbError::Io),
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|_| DbError::Io)?;
    aftersight_platform::secure_perms().secure_file(&path).map_err(|_| DbError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(DbError::AlreadyRunning),
        Err(fs::TryLockError::Error(_)) => Err(DbError::Io),
    }
}
