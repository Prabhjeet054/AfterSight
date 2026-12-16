//! Wires the macOS capture stack and runs it under the supervisor.
//!
//! Unit tests do not call [`run`]. A crash-loop start does not call it either.

use std::path::Path;
#[cfg(any(target_os = "macos", feature = "test-keystore"))]
use std::sync::Arc;

#[cfg(not(target_os = "macos"))]
use aftersight_capture::{CaptureState, StopReason};
use aftersight_config::{Env, Overrides, Settings};
#[cfg(any(target_os = "macos", feature = "test-keystore"))]
use aftersight_core::Metrics;
use aftersight_core::{Clock, CoreError, SystemClock};
use aftersight_fs::AppPaths;

use crate::crash::note_clean_shutdown;
#[cfg(not(target_os = "macos"))]
use crate::report::publish_health;
#[cfg(not(target_os = "macos"))]
use crate::shutdown::wait_for_stop;
#[cfg(not(target_os = "macos"))]
use crate::supervisor::Supervisor;

#[cfg(target_os = "macos")]
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Starts capture when settings allow it, and returns after a stop signal.
///
/// The crash marker is removed on the way out. A panic uses `process::exit` and
/// leaves the marker so the next start can count it.
///
/// # Errors
///
/// [`CoreError`] when settings, the keychain, or the database cannot be opened.
/// Capture is not started in that case.
pub async fn run(paths: &AppPaths) -> Result<(), CoreError> {
    let _clean = Clean(paths.runtime_dir());
    write_first_run_settings(paths)?;
    let settings = load_settings(paths)?;
    #[cfg(target_os = "macos")]
    {
        crate::boot_mac::run(paths, &settings).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let quality = u8::try_from(settings.capture.jpeg_quality).unwrap_or(70);
        if !settings.capture.enabled {
            let supervisor = Supervisor::new(CaptureState::Stopped(StopReason::Disabled), quality);
            publish_health(supervisor.health(SystemClock.now_ms()));
            return wait_for_stop().await;
        }
        Err(CoreError::config("capture runs on macOS"))
    }
}

/// On a first run (no `settings.toml`), writes the defaults with capture off.
///
/// Capture starts only after the user has seen what is captured, granted the
/// permissions, and confirmed a test capture in the app, which then turns
/// `capture.enabled` on with `confirm_weaken`. A daemon that finds a settings
/// file, including one the user wrote by hand, uses it unchanged.
fn write_first_run_settings(paths: &AppPaths) -> Result<(), CoreError> {
    let dir = paths.config_dir();
    match std::fs::symlink_metadata(dir.join(SETTINGS_FILE)) {
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(CoreError::config("settings could not be read")),
    }
    let mut settings = Settings::default();
    settings.capture.enabled = false;
    settings.save(dir).map_err(|_| {
        record_start_failure(
            paths.runtime_dir(),
            aftersight_api::StartFailureKind::Settings,
            Some("the first-run settings could not be written"),
        );
        CoreError::config("settings could not be written")
    })
}

/// Name of the settings file under the config directory.
const SETTINGS_FILE: &str = "settings.toml";

struct Clean<'a>(&'a Path);

impl Drop for Clean<'_> {
    fn drop(&mut self) {
        let _ = note_clean_shutdown(self.0);
    }
}

#[cfg(any(target_os = "macos", feature = "test-keystore"))]
pub(crate) struct OpenedDb {
    pub(crate) db: aftersight_db::CaptureDb,
    pub(crate) writer: aftersight_db::DbWriter,
    pub(crate) session: aftersight_core::SessionId,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) token_key: aftersight_crypto::DerivedKey,
    pub(crate) secrets: aftersight_secrets::SecretStore,
}

/// Writes `<runtime>/start-failure.json` for `aftersight doctor`. Best effort.
pub(crate) fn record_start_failure(
    runtime_dir: &Path,
    kind: aftersight_api::StartFailureKind,
    detail: Option<&str>,
) {
    let record = aftersight_api::StartFailure::new(kind, SystemClock.now_ms(), detail);
    if let Ok(bytes) = serde_json::to_vec(&record) {
        let path = runtime_dir.join(aftersight_api::START_FAILURE_FILE);
        if aftersight_fs::atomic_write(&path, &bytes).is_err() {
            tracing::error!("the start failure could not be recorded");
        }
    }
}

/// Removes the record once the API serves.
#[cfg(any(target_os = "macos", feature = "test-keystore"))]
pub(crate) fn clear_start_failure(runtime_dir: &Path) {
    let path = runtime_dir.join(aftersight_api::START_FAILURE_FILE);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Settings from the config directory. A failure is recorded with the loader's message.
pub(crate) fn load_settings(paths: &AppPaths) -> Result<Settings, CoreError> {
    Settings::load(paths.config_dir(), &Env::from_process(), &Overrides::default()).map_err(|err| {
        record_start_failure(
            paths.runtime_dir(),
            aftersight_api::StartFailureKind::Settings,
            Some(&err.to_string()),
        );
        CoreError::config("settings could not be loaded")
    })
}

/// Opens the capture database, then `secrets.db`, with keys derived from `master`.
///
/// A failure is recorded with its kind. When the capture database refuses the
/// key, `secrets.db` is probed (never created) to tell a replaced keychain item
/// from a database encrypted with another key or damaged. Nothing is deleted.
#[cfg(any(target_os = "macos", feature = "test-keystore"))]
pub(crate) async fn open_stack(
    paths: &AppPaths,
    master: aftersight_crypto::MasterKey,
    clock: &SystemClock,
) -> Result<OpenedDb, CoreError> {
    use aftersight_api::StartFailureKind;
    use aftersight_crypto::{derive_key, KeyClass};
    use aftersight_db::{
        CaptureDb, DbError, DirectoryMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT,
    };
    use aftersight_secrets::{SecretStore, SECRETS_FILE_NAME};

    let runtime = paths.runtime_dir();
    let secrets_path = paths.data_dir().join(SECRETS_FILE_NAME);
    let db_key = derive_key(&master, KeyClass::Db, b"")?;
    let token_key = derive_key(&master, KeyClass::TokenHmac, b"")?;
    let writer_secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b"")?,
        audio_root: derive_key(&master, KeyClass::AudioRoot, b"")?,
        audit_key: derive_key(&master, KeyClass::Audit, b"")?,
    };
    let metrics = Arc::new(Metrics::new());
    let opened = CaptureDb::open(
        paths.data_dir(),
        &db_key,
        writer_secrets,
        Arc::new(DirectoryMediaCleanup::new(paths.media_dir())),
        APP_VERSION,
        clock,
        Arc::clone(&metrics),
        DEFAULT_READER_COUNT,
    );
    let db = match opened {
        Ok(db) => db,
        Err(DbError::WrongKeyOrCorrupt) => {
            let secrets_open = secrets_path.is_file()
                && SecretStore::open(&secrets_path, &master, Arc::new(SystemClock)).is_ok();
            let kind = if secrets_path.is_file() && !secrets_open {
                StartFailureKind::KeyMismatch
            } else {
                StartFailureKind::DatabaseKey
            };
            record_start_failure(runtime, kind, None);
            return Err(CoreError::db("the capture database could not be opened"));
        }
        Err(_) => {
            record_start_failure(runtime, StartFailureKind::Database, None);
            return Err(CoreError::db("the capture database could not be opened"));
        }
    };
    let secrets =
        SecretStore::open(&secrets_path, &master, Arc::new(SystemClock)).inspect_err(|_| {
            record_start_failure(runtime, StartFailureKind::Secrets, None);
        })?;
    drop(master);
    if db.reconcile_media(paths.media_dir()).await.is_err() {
        tracing::error!("media orphan sweep failed");
    }
    let writer = db.writer().clone();
    let session = writer.start_session(clock.now_ms()).await.map_err(|_| {
        record_start_failure(runtime, StartFailureKind::Database, None);
        CoreError::db("the capture session could not start")
    })?;
    Ok(OpenedDb { db, writer, session, metrics, token_key, secrets })
}

#[cfg(test)]
mod tests {
    use aftersight_config::{Env, Overrides, Settings};
    use aftersight_fs::AppPaths;

    use super::{write_first_run_settings, SETTINGS_FILE};

    #[test]
    fn a_first_run_writes_settings_with_capture_off_and_never_overwrites() {
        let temp = tempfile::tempdir().expect("temp");
        let paths = AppPaths::from_root(temp.path()).expect("paths");
        paths.prepare().expect("prepare");
        write_first_run_settings(&paths).expect("first run");
        let loaded = Settings::load(paths.config_dir(), &Env::empty(), &Overrides::default())
            .expect("valid settings");
        assert!(!loaded.capture.enabled, "capture waits for onboarding");
        let mut defaults = Settings::default();
        defaults.capture.enabled = false;
        assert_eq!(loaded, defaults, "everything else is the default");

        let file = paths.config_dir().join(SETTINGS_FILE);
        let edited = std::fs::read_to_string(&file)
            .expect("read")
            .replace("enabled = false", "enabled = true");
        std::fs::write(&file, &edited).expect("write");
        write_first_run_settings(&paths).expect("second run");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), edited, "left unchanged");
    }
}
