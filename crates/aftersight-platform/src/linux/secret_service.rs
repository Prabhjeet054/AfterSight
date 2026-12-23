//! The master key in the freedesktop Secret Service (ADR 0043 decisions 1-2).
//!
//! One item in the default collection: label "Aftersight master key",
//! attributes `{app: aftersight, v: 1}`, the 32 key bytes as an
//! `application/octet-stream` secret. A rotation adds a second item,
//! `{app: aftersight.rotation-pending, v: 1}`, until it is committed. The
//! pending item has its own `app` value, not an extra attribute, because
//! services (and `oo7`'s portal keyring) search and delete by attribute
//! subset: `{app: aftersight, v: 1}` must never reach the pending key.
//!
//! The client is `oo7` (pure Rust over `zbus`, RustCrypto for the encrypted
//! session). Host installs talk to the Secret Service on the session bus
//! (gnome-keyring, KWallet, KeePassXC); sandboxed installs (Flatpak) use the
//! Secret portal, where `oo7` keeps an app-private keyring file encrypted with
//! the secret the portal hands out.
//!
//! - No Secret Service on the bus: [`Availability::Missing`], and
//!   `load_or_create_master` refuses (nowhere to put a key); the desktop app
//!   offers passphrase mode. [`SecretServiceStore::service_present`] tells
//!   this case from an empty store.
//! - Default collection locked: [`Availability::Locked`]. Loading asks the
//!   service to unlock (the service shows its own password prompt, once at a
//!   time) and fails closed with `Locked` until the user has unlocked it.
//! - Never a new key while locked, missing a service, or after an error.
//!
//! Any process of this user on the session bus can read the item once the
//! collection is unlocked (threat T54); see THREAT_MODEL.md.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use oo7::dbus::{Collection, Service};
use secrecy::{ExposeSecret, SecretBox};

use crate::keystore::{
    generate_master, keystore_call, Availability, KeyStore, KeyStoreError, KeyStoreKind,
    MasterSecret, RotationKeys,
};

/// The item label.
pub const MASTER_KEY_LABEL: &str = "Aftersight master key";
const PENDING_LABEL: &str = "Aftersight master key (rotation pending)";
/// The `app` attribute of the shipped item.
pub const MASTER_KEY_APP: &str = "aftersight";
/// The `v` attribute: the item layout version.
const LAYOUT_VERSION: &str = "1";
/// Appended to `app` for the pending rotation item.
const PENDING_SUFFIX: &str = ".rotation-pending";
/// `is_available` never waits longer than this for the bus.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The Secret Service store.
#[derive(Clone, Debug)]
pub struct SecretServiceStore {
    app: String,
    unlocking: Arc<AtomicBool>,
}

impl Default for SecretServiceStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the item lives.
enum Backend {
    /// The Secret Service on the session bus. `None`: no default
    /// collection (alias `default`) exists yet.
    Host(Service, Option<Collection>),
    /// The Secret portal's per-app keyring (sandboxed installs).
    Portal(oo7::Keyring),
}

/// The items found.
struct Found {
    current: Vec<Entry>,
    pending: Vec<Entry>,
}

enum Entry {
    Host(oo7::dbus::Item),
    Portal(oo7::Item),
}

impl SecretServiceStore {
    /// The shipped item: `{app: aftersight, v: 1}`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_app(MASTER_KEY_APP)
    }

    /// Items with another `app` attribute (conformance tests use a
    /// per-process name, never the shipped one).
    #[must_use]
    pub fn with_app(app: &str) -> Self {
        Self { app: app.to_owned(), unlocking: Arc::new(AtomicBool::new(false)) }
    }

    /// Whether a Secret Service (or the Secret portal) answers on this
    /// session. `false` is the "no Secret Service" case behind `Missing`.
    #[must_use]
    pub fn service_present(&self) -> bool {
        let deadline = Instant::now() + PROBE_TIMEOUT;
        keystore_call(deadline, || run(async { Ok(connect(false).await.is_ok()) })).unwrap_or(false)
    }

    /// Asks the service to unlock the default collection: the service shows
    /// its own password prompt. Returns at once; one request at a time.
    /// Loading keeps failing with `Locked` until the user has unlocked.
    pub fn request_unlock(&self) {
        if self.unlocking.swap(true, Ordering::SeqCst) {
            return;
        }
        let flag = Arc::clone(&self.unlocking);
        let spawned = std::thread::Builder::new()
            .name("aftersight-secret-unlock".to_owned())
            .spawn(move || {
                let outcome = run(async {
                    match connect(true).await {
                        Ok(Backend::Host(_, Some(collection))) => {
                            collection.unlock(None).await.map_err(|_| KeyStoreError::Locked)
                        }
                        Ok(Backend::Portal(keyring)) => {
                            keyring.unlock().await.map_err(|_| KeyStoreError::Locked)
                        }
                        Ok(Backend::Host(_, None)) | Err(_) => Err(KeyStoreError::Locked),
                    }
                });
                if outcome.is_err() {
                    tracing::info!("the Secret Service collection is still locked");
                }
                flag.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.unlocking.store(false, Ordering::SeqCst);
        }
    }

    /// Locks the default collection, as the session does at screen lock on
    /// some desktops. For the conformance suite's locked test only.
    ///
    /// # Errors
    ///
    /// No service, no default collection, or the service refused.
    #[cfg(feature = "testing")]
    pub fn lock_collection(&self) -> Result<(), KeyStoreError> {
        let deadline = Instant::now() + Duration::from_secs(10);
        keystore_call(deadline, || {
            run(async {
                match connect(false).await {
                    Ok(Backend::Host(_, Some(collection))) => {
                        collection.lock(None).await.map_err(dbus_err)
                    }
                    Ok(Backend::Portal(keyring)) => keyring.lock().await.map_err(oo7_err),
                    Ok(Backend::Host(_, None)) | Err(_) => Err(KeyStoreError::Missing),
                }
            })
        })
    }

    fn attributes(&self, pending: bool) -> Vec<(String, String)> {
        let app = if pending { format!("{}{PENDING_SUFFIX}", self.app) } else { self.app.clone() };
        vec![("app".to_owned(), app), ("v".to_owned(), LAYOUT_VERSION.to_owned())]
    }

    /// Runs `op` with the backend on a worker thread under `deadline`.
    fn call<T: Send + 'static>(
        &self,
        deadline: Instant,
        create: bool,
        op: impl FnOnce(Session) -> std::pin::Pin<Box<dyn Future<Output = Result<T, KeyStoreError>>>>
            + Send
            + 'static,
    ) -> Result<T, KeyStoreError> {
        let store = self.clone();
        let result = keystore_call(deadline, move || {
            run(async move {
                let backend = connect(create).await.map_err(|err| match err {
                    Connect::NoService => KeyStoreError::Unsupported(
                        "no Secret Service on this session; choose passphrase mode".to_owned(),
                    ),
                    Connect::Other(err) => err,
                })?;
                op(Session { store, backend }).await
            })
        });
        if matches!(result, Err(KeyStoreError::Locked)) {
            self.request_unlock();
        }
        result
    }
}

/// One connected call.
struct Session {
    store: SecretServiceStore,
    backend: Backend,
}

impl Session {
    async fn locked(&self) -> Result<bool, KeyStoreError> {
        match &self.backend {
            Backend::Host(_, None) => Ok(false),
            Backend::Host(_, Some(collection)) => collection.is_locked().await.map_err(dbus_err),
            Backend::Portal(keyring) => keyring.is_locked().await.map_err(oo7_err),
        }
    }

    /// Fails with `Locked` when the collection is locked.
    async fn unlocked(&self) -> Result<(), KeyStoreError> {
        if self.locked().await? {
            Err(KeyStoreError::Locked)
        } else {
            Ok(())
        }
    }

    async fn find(&self) -> Result<Found, KeyStoreError> {
        Ok(Found { current: self.search(false).await?, pending: self.search(true).await? })
    }

    async fn search(&self, pending: bool) -> Result<Vec<Entry>, KeyStoreError> {
        let attributes = self.store.attributes(pending);
        let wanted_app = &attributes[0].1;
        let mut out = Vec::new();
        match &self.backend {
            Backend::Host(_, None) => {}
            Backend::Host(_, Some(collection)) => {
                for item in collection.search_items(&attributes).await.map_err(dbus_err)? {
                    let found = item.attributes().await.map_err(dbus_err)?;
                    if found.get("app") == Some(wanted_app) {
                        out.push(Entry::Host(item));
                    }
                }
            }
            Backend::Portal(keyring) => {
                for item in keyring.search_items(&attributes).await.map_err(oo7_err)? {
                    let found = item.attributes().await.map_err(oo7_err)?;
                    if found.get("app") == Some(wanted_app) {
                        out.push(Entry::Portal(item));
                    }
                }
            }
        }
        Ok(out)
    }

    async fn create(&self, pending: bool, key: &MasterSecret) -> Result<(), KeyStoreError> {
        let attributes = self.store.attributes(pending);
        let label = if pending { PENDING_LABEL } else { MASTER_KEY_LABEL };
        let secret = oo7::Secret::blob(key.expose_secret());
        match &self.backend {
            Backend::Host(service, existing) => {
                let created;
                let collection = match existing {
                    Some(collection) => collection,
                    // Creating the default collection shows the service's
                    // "new keyring password" prompt.
                    None => {
                        created = service.default_collection().await.map_err(dbus_err)?;
                        &created
                    }
                };
                // Never `replace`: an existing item is found and returned
                // first; replacing could hide a second copy's mismatch.
                collection
                    .create_item(label, &attributes, secret, false, None)
                    .await
                    .map(drop)
                    .map_err(dbus_err)
            }
            Backend::Portal(keyring) => {
                keyring.create_item(label, &attributes, secret, false).await.map_err(oo7_err)
            }
        }
    }

    async fn delete(&self, entries: Vec<Entry>) -> Result<(), KeyStoreError> {
        for entry in entries {
            match entry {
                Entry::Host(item) => item.delete(None).await.map_err(dbus_err)?,
                Entry::Portal(item) => item.delete().await.map_err(oo7_err)?,
            }
        }
        Ok(())
    }
}

impl Entry {
    async fn read(&self) -> Result<MasterSecret, KeyStoreError> {
        let secret = match self {
            Self::Host(item) => item.secret().await.map_err(dbus_err)?,
            Self::Portal(item) => item.secret().await.map_err(oo7_err)?,
        };
        let key = <[u8; 32]>::try_from(secret.as_bytes()).map_err(|_| KeyStoreError::Corrupt)?;
        Ok(SecretBox::new(Box::new(key)))
    }
}

/// One key from several items: they must all agree.
async fn single(entries: &[Entry]) -> Result<Option<MasterSecret>, KeyStoreError> {
    let mut found: Option<MasterSecret> = None;
    for entry in entries {
        let key = entry.read().await?;
        match &found {
            Some(first) if first.expose_secret() != key.expose_secret() => {
                return Err(KeyStoreError::Corrupt);
            }
            Some(_) => {}
            None => found = Some(key),
        }
    }
    Ok(found)
}

enum Connect {
    NoService,
    Other(KeyStoreError),
}

/// The backend for this process: the portal when sandboxed and the portal
/// answers, else the Secret Service. `create` creates the default collection
/// when it is missing (with the service's prompt); probes never do.
async fn connect(create: bool) -> Result<Backend, Connect> {
    if oo7::ashpd::is_sandboxed() {
        match oo7::Keyring::sandboxed().await {
            Ok(keyring) => return Ok(Backend::Portal(keyring)),
            Err(oo7::Error::File(err))
                if matches!(
                    *err,
                    oo7::file::Error::Portal(oo7::ashpd::Error::PortalNotFound(_))
                ) => {}
            Err(_) => {
                return Err(Connect::Other(KeyStoreError::Backend("the Secret portal failed")))
            }
        }
    }
    let service = Service::new().await.map_err(|_| Connect::NoService)?;
    let collection = if create {
        Some(service.default_collection().await.map_err(|err| Connect::Other(dbus_err(err)))?)
    } else {
        service
            .with_alias(Service::DEFAULT_COLLECTION)
            .await
            .map_err(|err| Connect::Other(dbus_err(err)))?
    };
    Ok(Backend::Host(service, collection))
}

/// Runs `future` on a current-thread Tokio runtime (zbus's executor) on this
/// worker thread.
fn run<T>(future: impl Future<Output = Result<T, KeyStoreError>>) -> Result<T, KeyStoreError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| KeyStoreError::Backend("the D-Bus runtime could not start"))?
        .block_on(future)
}

fn dbus_err(err: oo7::dbus::Error) -> KeyStoreError {
    use oo7::dbus::{Error, ServiceError};
    match err {
        Error::Service(ServiceError::IsLocked(_)) | Error::Dismissed => KeyStoreError::Locked,
        Error::Crypto(_) => {
            KeyStoreError::Backend("the Secret Service session could not be encrypted")
        }
        _ => KeyStoreError::Backend("the Secret Service refused the request"),
    }
}

fn oo7_err(err: oo7::Error) -> KeyStoreError {
    match err {
        oo7::Error::DBus(err) => dbus_err(err),
        oo7::Error::File(err) if matches!(*err, oo7::file::Error::Locked) => KeyStoreError::Locked,
        oo7::Error::File(_) => KeyStoreError::Backend("the Secret portal keyring failed"),
    }
}

impl KeyStore for SecretServiceStore {
    fn kind(&self) -> KeyStoreKind {
        KeyStoreKind::SecretService
    }

    fn is_available(&self) -> Availability {
        let store = self.clone();
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let probed = keystore_call(deadline, move || {
            run(async move {
                let backend = match connect(false).await {
                    Ok(backend) => backend,
                    Err(Connect::NoService) => return Ok(Availability::Missing),
                    Err(Connect::Other(err)) => return Err(err),
                };
                let session = Session { store, backend };
                if session.locked().await? {
                    return Ok(Availability::Locked);
                }
                let found = session.find().await?;
                Ok(if found.current.is_empty() {
                    Availability::Missing
                } else {
                    Availability::Ready
                })
            })
        });
        match probed {
            Ok(availability) => availability,
            Err(KeyStoreError::Locked) => Availability::Locked,
            Err(KeyStoreError::TimedOut) => Availability::Unavailable {
                reason: "the Secret Service did not answer in time".to_owned(),
            },
            Err(_) => Availability::Unavailable {
                reason: "the Secret Service refused the request".to_owned(),
            },
        }
    }

    fn load_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        self.call(deadline, false, |session| {
            Box::pin(async move {
                session.unlocked().await?;
                let found = session.find().await?;
                if !found.pending.is_empty() {
                    return Err(KeyStoreError::RotationPending);
                }
                single(&found.current).await?.ok_or(KeyStoreError::Missing)
            })
        })
        .map_err(|err| match err {
            // `load_master` reports an absent service as a missing key.
            KeyStoreError::Unsupported(_) => KeyStoreError::Missing,
            other => other,
        })
    }

    fn load_or_create_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        self.call(deadline, true, |session| {
            Box::pin(async move {
                session.unlocked().await?;
                let found = session.find().await?;
                if !found.pending.is_empty() {
                    return Err(KeyStoreError::RotationPending);
                }
                if let Some(key) = single(&found.current).await? {
                    return Ok(key);
                }
                let key = generate_master()?;
                session.create(false, &key).await?;
                // Read back: the key returned is the key stored.
                let stored = single(&session.find().await?.current).await?;
                match stored {
                    Some(stored) if stored.expose_secret() == key.expose_secret() => Ok(key),
                    Some(_) => Err(KeyStoreError::Corrupt),
                    None => Err(KeyStoreError::Backend("the Secret Service did not keep the key")),
                }
            })
        })
    }

    fn delete_master(&self) -> Result<(), KeyStoreError> {
        let deadline = Instant::now() + Duration::from_secs(30);
        self.call(deadline, false, |session| {
            Box::pin(async move {
                session.unlocked().await?;
                let found = session.find().await?;
                session.delete(found.pending).await?;
                session.delete(found.current).await
            })
        })
        .or_else(|err| match err {
            KeyStoreError::Unsupported(_) => Ok(()),
            other => Err(other),
        })
    }

    fn begin_rotation(&self, deadline: Instant) -> Result<RotationKeys, KeyStoreError> {
        self.call(deadline, false, |session| {
            Box::pin(async move {
                session.unlocked().await?;
                let found = session.find().await?;
                if !found.pending.is_empty() {
                    return Err(KeyStoreError::RotationPending);
                }
                let previous = single(&found.current).await?.ok_or(KeyStoreError::Missing)?;
                let next = generate_master()?;
                session.create(true, &next).await?;
                Ok(RotationKeys { previous, next })
            })
        })
    }

    fn commit_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        self.call(deadline, false, |session| {
            Box::pin(async move {
                session.unlocked().await?;
                let found = session.find().await?;
                let next = single(&found.pending).await?.ok_or(KeyStoreError::NoRotation)?;
                // Drop the old current item, store `next` as current, then drop
                // the pending item. A crash anywhere in between leaves the
                // pending item: still RotationPending, and committing again
                // finishes it (the old current key is never needed again:
                // commit runs after the database was re-keyed).
                session.delete(found.current).await?;
                session.create(false, &next).await?;
                session.delete(found.pending).await
            })
        })
    }

    fn abort_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        self.call(deadline, false, |session| {
            Box::pin(async move {
                session.unlocked().await?;
                let found = session.find().await?;
                if found.pending.is_empty() {
                    return Err(KeyStoreError::NoRotation);
                }
                session.delete(found.pending).await
            })
        })
    }
}
