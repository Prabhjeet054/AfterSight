//! Wires the capture stack (macOS, Windows or Linux) and runs it under the supervisor.
//!
//! Unit tests do not call [`run`]. A crash-loop start does not call it either.

use std::path::Path;
#[cfg(any(target_os = "macos", windows, target_os = "linux", feature = "test-keystore"))]
use std::sync::Arc;

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
use aftersight_capture::{CaptureState, StopReason};
use aftersight_config::{Env, Overrides, Settings};
#[cfg(any(target_os = "macos", windows, target_os = "linux", feature = "test-keystore"))]
use aftersight_core::Metrics;
use aftersight_core::{Clock, CoreError, SystemClock};
use aftersight_fs::AppPaths;

use crate::crash::note_clean_shutdown;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
use crate::report::publish_health;
#[cfg(not(any(target_os = "macos", windows)))]
use crate::shutdown::wait_for_stop;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
use crate::supervisor::Supervisor;

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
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
    #[cfg(any(target_os = "macos", windows))]
    {
        crate::desktop::run(paths, &settings, None).await
    }
    #[cfg(target_os = "linux")]
    {
        // The store is held until the daemon stops: in passphrase mode the
        // unlocked store keeps its key-encryption key in an `mlock`ed,
        // `MADV_DONTDUMP` page (ADR 0043).
        match open_linux_key(paths, &settings).await? {
            KeyOutcome::Opened(store, master) => {
                crate::desktop::run(paths, &settings, Some((store, master))).await
            }
            KeyOutcome::Stopped => Ok(()),
        }
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let quality = u8::try_from(settings.capture.jpeg_quality).unwrap_or(70);
        if !settings.capture.enabled {
            let supervisor = Supervisor::new(CaptureState::Stopped(StopReason::Disabled), quality);
            publish_health(supervisor.health(SystemClock.now_ms()));
            return wait_for_stop().await;
        }
        Err(CoreError::config("capture runs on macOS, Windows and Linux"))
    }
}

/// Whether the Linux key opened (with the unlocked store and the master
/// key) or a stop signal came first.
#[cfg(target_os = "linux")]
enum KeyOutcome {
    Opened(std::sync::Arc<dyn aftersight_platform::KeyStore>, aftersight_crypto::MasterKey),
    Stopped,
}

/// Linux: opens the master key from the store `platform.linux.keystore`
/// names (an existing passphrase-wrapped key always wins), with the same
/// fail-closed rules as macOS and Windows: never a new key for a keyed data
/// directory, nothing created while the store is locked. In passphrase mode
/// it first waits on `unlock.sock` for the passphrase (`aftersight unlock`
/// or the desktop app), or for a stop signal. The desktop daemon (capture,
/// ADR 0045) starts with the key it returns.
#[cfg(target_os = "linux")]
async fn open_linux_key(paths: &AppPaths, settings: &Settings) -> Result<KeyOutcome, CoreError> {
    use aftersight_config::LinuxKeystore;
    use aftersight_platform::{LinuxKeyStoreMode, PassphraseKeyStore};

    let preferred = match settings.platform.linux.keystore {
        LinuxKeystore::SecretService => LinuxKeyStoreMode::SecretService,
        LinuxKeystore::Passphrase => LinuxKeyStoreMode::Passphrase,
    };
    let data_dir = paths.data_dir();
    let mode = LinuxKeyStoreMode::for_data_dir(data_dir, preferred);
    let store: std::sync::Arc<dyn aftersight_platform::KeyStore> = match mode {
        LinuxKeyStoreMode::Passphrase => {
            if !PassphraseKeyStore::exists(data_dir) && has_keyed_data(data_dir) {
                // A new passphrase would make a new key for keyed data.
                record_start_failure(
                    paths.runtime_dir(),
                    aftersight_api::StartFailureKind::KeyMissing,
                    None,
                );
                return Err(CoreError::crypto(
                    "the master key is missing and the data directory holds encrypted data; \
                     no new key was created",
                ));
            }
            let store = PassphraseKeyStore::new(data_dir);
            tokio::select! {
                waited = crate::unlock::wait_for_passphrase(paths.runtime_dir(), &store) => waited?,
                stopped = wait_for_stop() => {
                    stopped?;
                    return Ok(KeyOutcome::Stopped);
                }
            }
            std::sync::Arc::new(store)
        }
        LinuxKeyStoreMode::SecretService => {
            // No Secret Service at all is not a missing key: the item may
            // be fine in a keyring that is not running. Say so, create nothing.
            let present = tokio::task::spawn_blocking(|| {
                aftersight_platform::SecretServiceStore::new().service_present()
            })
            .await
            .unwrap_or(false);
            if !present {
                record_start_failure(
                    paths.runtime_dir(),
                    aftersight_api::StartFailureKind::NoKeyStore,
                    None,
                );
                return Err(CoreError::crypto(
                    "there is no Secret Service in this session; no key was created",
                ));
            }
            mode.store(data_dir)
        }
    };
    loop {
        let deadline = std::time::Instant::now() + KEYSTORE_DEADLINE;
        // The stores block (D-Bus round trips, Argon2id): off the async workers.
        let owned_dir = data_dir.to_path_buf();
        let attempt = std::sync::Arc::clone(&store);
        let loaded =
            tokio::task::spawn_blocking(move || master_key(&owned_dir, &*attempt, deadline))
                .await
                .map_err(|_| CoreError::crypto("the key store did not answer"))?;
        let (kind, err) = match loaded {
            Ok(master) => {
                clear_start_failure(paths.runtime_dir());
                return Ok(KeyOutcome::Opened(store, master));
            }
            Err(failed) => failed,
        };
        record_start_failure(paths.runtime_dir(), kind, None);
        // A locked keyring: the store has asked the service for its unlock
        // prompt, which needs this process alive to appear. Wait for the
        // unlock (by that prompt or any other way) instead of exiting into
        // a restart loop; nothing is created meanwhile.
        if kind != aftersight_api::StartFailureKind::Keychain
            || mode != LinuxKeyStoreMode::SecretService
            || !is_locked(&store).await
        {
            return Err(err);
        }
        tracing::warn!(
            "the Secret Service keyring is locked; waiting for it to be unlocked \
             (no key is created meanwhile)"
        );
        tokio::select! {
            () = wait_until_unlocked(&store) => {
                tracing::info!("the keyring was unlocked; opening the master key");
            }
            stopped = wait_for_stop() => {
                stopped?;
                return Ok(KeyOutcome::Stopped);
            }
        }
    }
}

/// How often a locked keyring is checked again.
#[cfg(target_os = "linux")]
const UNLOCK_POLL: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(target_os = "linux")]
async fn is_locked(store: &std::sync::Arc<dyn aftersight_platform::KeyStore>) -> bool {
    let store = std::sync::Arc::clone(store);
    tokio::task::spawn_blocking(move || {
        store.is_available() == aftersight_platform::Availability::Locked
    })
    .await
    .unwrap_or(false)
}

/// Returns once `store` is no longer locked. Availability probes never prompt.
#[cfg(target_os = "linux")]
async fn wait_until_unlocked(store: &std::sync::Arc<dyn aftersight_platform::KeyStore>) {
    loop {
        tokio::time::sleep(UNLOCK_POLL).await;
        if !is_locked(store).await {
            return;
        }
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

#[cfg(any(target_os = "macos", windows, target_os = "linux", feature = "test-keystore"))]
pub(crate) struct OpenedDb {
    pub(crate) db: aftersight_db::CaptureDb,
    pub(crate) writer: aftersight_db::DbWriter,
    pub(crate) session: aftersight_core::SessionId,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) token_key: aftersight_crypto::DerivedKey,
    pub(crate) secrets: aftersight_secrets::SecretStore,
    /// `KeyClass::Pseudonym`: the root key cloud requests derive their
    /// per-request pseudonym keys from (P2-13). Never stored or logged.
    pub(crate) pseudonym_key: aftersight_crypto::DerivedKey,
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

/// Removes the record once the API serves (Linux: once the key opens).
#[cfg(any(target_os = "macos", windows, target_os = "linux", feature = "test-keystore"))]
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

/// How long the keystore may take to answer at start. A locked login
/// keychain can show an unlock prompt; the user needs time to answer it.
#[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
pub(crate) const KEYSTORE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// Files whose presence means the data directory already holds data that
/// only the existing master key can read.
const KEYED_FILES: [&str; 2] = ["capture.db", aftersight_secrets::SECRETS_FILE_NAME];

/// True when `data_dir` holds encrypted data (the capture database or
/// `secrets.db`), so a new master key would orphan it.
#[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn has_keyed_data(data_dir: &Path) -> bool {
    KEYED_FILES.iter().any(|name| std::fs::symlink_metadata(data_dir.join(name)).is_ok())
}

/// The master key for this data directory (Phase 0 fail-closed, P2-04).
///
/// A fresh data directory gets a new key when the store has none. A data
/// directory that already holds encrypted data never does: a missing key is
/// [`StartFailureKind::KeyMissing`](aftersight_api::StartFailureKind::KeyMissing)
/// with recovery steps, because a new key would make every byte unreadable.
/// A locked, refused, slow or broken store is
/// [`StartFailureKind::Keychain`](aftersight_api::StartFailureKind::Keychain);
/// no store at all (an unsupported one) is
/// [`StartFailureKind::NoKeyStore`](aftersight_api::StartFailureKind::NoKeyStore).
/// No case creates a key.
#[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn master_key(
    data_dir: &Path,
    store: &dyn aftersight_platform::KeyStore,
    deadline: std::time::Instant,
) -> Result<aftersight_crypto::MasterKey, (aftersight_api::StartFailureKind, CoreError)> {
    use aftersight_api::StartFailureKind;
    use aftersight_platform::{Availability, KeyStoreError};

    let missing = || {
        (
            StartFailureKind::KeyMissing,
            CoreError::crypto(
                "the master key is missing and the data directory holds encrypted data; \
                 no new key was created",
            ),
        )
    };
    let unavailable = |err: &KeyStoreError| {
        (StartFailureKind::KeyUnavailable, aftersight_crypto::keystore_error(err))
    };
    let keyed = has_keyed_data(data_dir);
    match store.is_available() {
        Availability::Missing if keyed => return Err(missing()),
        // A stored key this machine cannot unwrap (Windows: TPM cleared).
        // Never a new key, never a weaker store.
        Availability::Unavailable { .. } => {
            return Err(unavailable(&KeyStoreError::Unavailable(
                "the key that wrapped it is no longer on this machine",
            )));
        }
        _ => {}
    }
    let loaded =
        if keyed { store.load_master(deadline) } else { store.load_or_create_master(deadline) };
    match loaded {
        Ok(secret) => Ok(aftersight_crypto::MasterKey::from_secret(&secret)),
        Err(KeyStoreError::Missing) => Err(missing()),
        Err(err @ KeyStoreError::Unavailable(_)) => Err(unavailable(&err)),
        // No store to keep a key in (Linux: no Secret Service). Nothing created.
        Err(err @ KeyStoreError::Unsupported(_)) => {
            Err((StartFailureKind::NoKeyStore, aftersight_crypto::keystore_error(&err)))
        }
        Err(err) => Err((StartFailureKind::Keychain, aftersight_crypto::keystore_error(&err))),
    }
}

/// Opens the capture database, then `secrets.db`, with keys derived from `master`.
///
/// A failure is recorded with its kind. When the capture database refuses the
/// key, `secrets.db` is probed (never created) to tell a replaced keychain item
/// from a database encrypted with another key or damaged. Nothing is deleted.
#[cfg(any(target_os = "macos", windows, target_os = "linux", feature = "test-keystore"))]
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
    let pseudonym_key = derive_key(&master, KeyClass::Pseudonym, b"")?;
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
    Ok(OpenedDb { db, writer, session, metrics, token_key, secrets, pseudonym_key })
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

    mod master_key {
        use std::time::{Duration, Instant};

        use aftersight_api::{StartFailure, StartFailureKind};
        use aftersight_platform::testing::MemoryKeyStore;
        use aftersight_platform::{Availability, KeyStore};

        use super::super::{has_keyed_data, master_key};

        fn soon() -> Instant {
            Instant::now() + Duration::from_secs(30)
        }

        fn bytes(key: &aftersight_crypto::MasterKey) -> [u8; 32] {
            key.with_key(|bytes| *bytes)
        }

        #[test]
        fn a_fresh_data_dir_gets_a_new_key_and_keeps_it() {
            let dir = tempfile::tempdir().expect("temp");
            let store = MemoryKeyStore::new();
            let first = master_key(dir.path(), &store, soon()).expect("created");
            assert_eq!(store.created(), 1);
            let again = master_key(dir.path(), &store, soon()).expect("loaded");
            assert_eq!(bytes(&first), bytes(&again));
            assert_eq!(store.created(), 1, "the second start loads, never creates");
        }

        #[test]
        fn a_missing_key_on_existing_data_refuses_to_start_and_creates_nothing() {
            for name in ["capture.db", aftersight_secrets::SECRETS_FILE_NAME] {
                let dir = tempfile::tempdir().expect("temp");
                std::fs::write(dir.path().join(name), b"encrypted").expect("data");
                assert!(has_keyed_data(dir.path()));
                let store = MemoryKeyStore::new();
                let Err((kind, err)) = master_key(dir.path(), &store, soon()) else {
                    panic!("started without the key next to {name}");
                };
                assert_eq!(kind, StartFailureKind::KeyMissing);
                assert!(err.message().contains("no new key was created"), "{}", err.message());
                assert_eq!(store.created(), 0, "no new key next to {name}");
                assert_eq!(store.is_available(), Availability::Missing, "still missing");
                let fix = StartFailure::new(kind, 0, None).fix();
                assert!(fix.contains("Restore") && fix.contains("aside"), "{fix}");
                assert!(
                    !fix.to_lowercase().contains("rm ") && !fix.contains("delete the"),
                    "{fix}"
                );
            }
        }

        #[test]
        fn a_locked_store_is_a_keychain_failure_and_creates_nothing() {
            for keyed in [false, true] {
                let dir = tempfile::tempdir().expect("temp");
                if keyed {
                    std::fs::write(dir.path().join("capture.db"), b"encrypted").expect("data");
                }
                let store = MemoryKeyStore::new();
                store.set_locked(true);
                let Err((kind, _)) = master_key(dir.path(), &store, soon()) else {
                    panic!("a locked store started the daemon");
                };
                assert_eq!(kind, StartFailureKind::Keychain);
                assert_eq!(store.created(), 0, "locked never means create");
            }
        }

        #[test]
        fn no_key_store_is_its_own_failure_and_creates_nothing() {
            let dir = tempfile::tempdir().expect("temp");
            let store = aftersight_platform::Unsupported::new("no Secret Service");
            let Err((kind, _)) = master_key(dir.path(), &store, soon()) else {
                panic!("no key store started the daemon");
            };
            assert_eq!(kind, StartFailureKind::NoKeyStore);
            let fix = StartFailure::new(kind, 0, None).fix();
            assert!(fix.contains("passphrase") && fix.contains("aftersight unlock"), "{fix}");
        }

        #[test]
        fn existing_data_with_its_key_starts() {
            let dir = tempfile::tempdir().expect("temp");
            let store = MemoryKeyStore::new();
            let first = master_key(dir.path(), &store, soon()).expect("created");
            std::fs::write(dir.path().join("capture.db"), b"encrypted").expect("data");
            let again = master_key(dir.path(), &store, soon()).expect("loaded");
            assert_eq!(bytes(&first), bytes(&again));
            assert_eq!(store.created(), 1);
        }
    }
}
