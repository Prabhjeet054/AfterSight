//! Crash counting from an unclean shutdown marker. The database is not involved.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;

use aftersight_core::CoreError;
use aftersight_fs::atomic_write;

/// Crashes inside this window that stop the next start.
pub const CRASH_WINDOW_MS: i64 = 10 * 60 * 1000;
/// Unclean exits inside [`CRASH_WINDOW_MS`] that hold the next process in `Stopped`.
pub const CRASH_LIMIT: usize = 3;
/// Command the health report offers after a database fault. This process does not run it.
pub const DOCTOR_COMMAND: &str = "aftersight doctor";

const MARKER: &str = "supervisor.running";
const CRASHES: &str = "supervisor.crashes";

/// Whether capture may start.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartGate {
    /// Fewer than [`CRASH_LIMIT`] unclean exits in the window.
    Run,
    /// [`CRASH_LIMIT`] unclean exits in the window. Stay stopped.
    CrashLoop,
}

/// Records this process and reports whether the last exits were a crash loop.
///
/// A marker left by the previous process is one crash. A graceful shutdown
/// removes the marker and is not counted. Three crashes in ten minutes return
/// [`StartGate::CrashLoop`]. This function does not delete a database.
///
/// # Errors
///
/// [`CoreError::io`] when the runtime directory cannot be read or written, or
/// when the marker is a symlink.
pub fn note_start(runtime_dir: &Path, now_ms: i64) -> Result<StartGate, CoreError> {
    let marker = runtime_dir.join(MARKER);
    let crashes = runtime_dir.join(CRASHES);
    let mut stamps = read_stamps(&crashes)?;
    if marker_exists(&marker)? {
        stamps.push(now_ms);
    }
    stamps.retain(|ts| now_ms.saturating_sub(*ts) <= CRASH_WINDOW_MS);
    write_stamps(&crashes, &stamps)?;
    atomic_write(&marker, b"1")?;
    if stamps.len() >= CRASH_LIMIT {
        Ok(StartGate::CrashLoop)
    } else {
        Ok(StartGate::Run)
    }
}

/// Removes the running marker. The crash history stays, so a later loop is still visible.
///
/// # Errors
///
/// [`CoreError::io`] when the marker cannot be removed, or when it is a symlink.
pub fn note_clean_shutdown(runtime_dir: &Path) -> Result<(), CoreError> {
    let marker = runtime_dir.join(MARKER);
    match std::fs::symlink_metadata(&marker) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(CoreError::io("runtime marker is a symlink"))
        }
        Ok(_) => std::fs::remove_file(&marker).map_err(|err| CoreError::from_io(&err)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::from_io(&err)),
    }
}

fn marker_exists(path: &Path) -> Result<bool, CoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(CoreError::io("runtime marker is a symlink"))
        }
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::from_io(&err)),
    }
}

fn read_stamps(path: &Path) -> Result<Vec<i64>, CoreError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CoreError::io("runtime crash log is a symlink"));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(CoreError::from_io(&err)),
    }
    let mut file = File::open(path).map_err(|err| CoreError::from_io(&err))?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|err| CoreError::from_io(&err))?;
    let mut stamps = Vec::new();
    for line in text.lines() {
        if let Ok(stamp) = line.trim().parse::<i64>() {
            stamps.push(stamp);
        }
    }
    Ok(stamps)
}

fn write_stamps(path: &Path, stamps: &[i64]) -> Result<(), CoreError> {
    let mut body = String::new();
    for stamp in stamps {
        body.push_str(&stamp.to_string());
        body.push('\n');
    }
    atomic_write(path, body.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use aftersight_core::{Clock, TestClock};
    use aftersight_fs::atomic_write;

    use super::{note_clean_shutdown, note_start, StartGate, CRASH_WINDOW_MS};

    #[test]
    fn three_unclean_exits_stop_the_fourth_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = TestClock::new(1_000_000);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("start"), StartGate::Run);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("second"), StartGate::Run);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("third"), StartGate::Run);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("fourth"), StartGate::CrashLoop);
    }

    #[test]
    fn a_clean_shutdown_is_not_a_crash_and_old_stamps_expire() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = TestClock::new(5_000_000);
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("start"), StartGate::Run);
        note_clean_shutdown(dir.path()).expect("clean");
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("again"), StartGate::Run);

        let old = clock.now_ms() - CRASH_WINDOW_MS - 1;
        atomic_write(&dir.path().join("supervisor.crashes"), format!("{old}\n").as_bytes())
            .expect("stamps");
        fs::write(dir.path().join("supervisor.running"), b"1").expect("marker");
        assert_eq!(note_start(dir.path(), clock.now_ms()).expect("aged"), StartGate::Run);
    }
}
