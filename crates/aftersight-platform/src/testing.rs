//! Test doubles (the `testing` feature). Never in a release daemon: a
//! plaintext key file or a process-local key is exactly the weaker store the
//! crate must never fall back to.
//!
//! - [`MemoryKeyStore`]: process-local; can be scripted locked.
//! - [`FileKeyStore`]: plaintext files in a test directory, so the
//!   conformance suite can prove "survives a process restart" in CI.
//! - [`ScriptedProbe`]: a session probe the test flips.
//! - [`FixedPower`]: fixed power and thermal readings.
//! - [`make_symlink`]: a file symlink, for tests that must not follow one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use secrecy::{ExposeSecret, SecretBox};

use crate::keystore::{
    generate_master, Availability, KeyStore, KeyStoreError, KeyStoreKind, MasterSecret,
    RotationKeys,
};
use crate::power::{PowerSnapshot, PowerSource, ThermalState};
use crate::session::SessionProbe;

/// Creates a symlink at `link` pointing to the file `target`.
///
/// # Errors
///
/// The OS refused: on Windows creating a symlink needs Developer Mode or
/// the `SeCreateSymbolicLinkPrivilege`, so callers skip on an error there.
pub fn make_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    crate::sys::make_file_symlink(target, link)
}

#[derive(Clone, Copy)]
enum Slot {
    Current,
    Pending,
}

/// Raw slot storage for the two test stores.
trait Slots: Send + Sync {
    fn get(&self, slot: Slot) -> Result<Option<[u8; 32]>, KeyStoreError>;
    fn put(&self, slot: Slot, key: &[u8; 32]) -> Result<(), KeyStoreError>;
    fn clear(&self, slot: Slot) -> Result<(), KeyStoreError>;
    fn locked(&self) -> bool;
    fn note_created(&self);
}

fn secret(bytes: [u8; 32]) -> MasterSecret {
    SecretBox::new(Box::new(bytes))
}

fn guard(slots: &impl Slots) -> Result<(), KeyStoreError> {
    if slots.locked() {
        Err(KeyStoreError::Locked)
    } else {
        Ok(())
    }
}

fn load(slots: &impl Slots, create: bool) -> Result<MasterSecret, KeyStoreError> {
    guard(slots)?;
    if slots.get(Slot::Pending)?.is_some() {
        return Err(KeyStoreError::RotationPending);
    }
    if let Some(current) = slots.get(Slot::Current)? {
        return Ok(secret(current));
    }
    if !create {
        return Err(KeyStoreError::Missing);
    }
    let created = generate_master()?;
    slots.put(Slot::Current, created.expose_secret())?;
    slots.note_created();
    Ok(created)
}

macro_rules! slot_keystore {
    ($store:ty) => {
        impl KeyStore for $store {
            fn kind(&self) -> KeyStoreKind {
                KeyStoreKind::Test
            }

            fn is_available(&self) -> Availability {
                if self.locked() {
                    return Availability::Locked;
                }
                match self.get(Slot::Current) {
                    Ok(Some(_)) => Availability::Ready,
                    Ok(None) => Availability::Missing,
                    Err(_) => Availability::Locked,
                }
            }

            fn load_master(&self, _deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
                load(self, false)
            }

            fn load_or_create_master(
                &self,
                _deadline: Instant,
            ) -> Result<MasterSecret, KeyStoreError> {
                load(self, true)
            }

            fn delete_master(&self) -> Result<(), KeyStoreError> {
                guard(self)?;
                self.clear(Slot::Current)?;
                self.clear(Slot::Pending)
            }

            fn begin_rotation(&self, _deadline: Instant) -> Result<RotationKeys, KeyStoreError> {
                guard(self)?;
                if self.get(Slot::Pending)?.is_some() {
                    return Err(KeyStoreError::RotationPending);
                }
                let previous = self.get(Slot::Current)?.ok_or(KeyStoreError::Missing)?;
                let next = generate_master()?;
                self.put(Slot::Pending, next.expose_secret())?;
                Ok(RotationKeys { previous: secret(previous), next })
            }

            fn commit_rotation(&self, _deadline: Instant) -> Result<(), KeyStoreError> {
                guard(self)?;
                let pending = self.get(Slot::Pending)?.ok_or(KeyStoreError::NoRotation)?;
                self.put(Slot::Current, &pending)?;
                self.clear(Slot::Pending)
            }

            fn abort_rotation(&self, _deadline: Instant) -> Result<(), KeyStoreError> {
                guard(self)?;
                if self.get(Slot::Pending)?.is_none() {
                    return Err(KeyStoreError::NoRotation);
                }
                self.clear(Slot::Pending)
            }
        }
    };
}

/// A process-local keystore. Scripted with [`set_locked`](Self::set_locked).
#[derive(Default)]
pub struct MemoryKeyStore {
    current: Mutex<Option<[u8; 32]>>,
    pending: Mutex<Option<[u8; 32]>>,
    locked: AtomicBool,
    created: AtomicU32,
}

impl MemoryKeyStore {
    /// An empty, unlocked store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Locks or unlocks the store, as a locked login keychain would.
    pub fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::SeqCst);
    }

    /// How many keys this store has created.
    #[must_use]
    pub fn created(&self) -> u32 {
        self.created.load(Ordering::SeqCst)
    }

    fn slot(&self, slot: Slot) -> std::sync::MutexGuard<'_, Option<[u8; 32]>> {
        let mutex = match slot {
            Slot::Current => &self.current,
            Slot::Pending => &self.pending,
        };
        mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Slots for MemoryKeyStore {
    fn get(&self, slot: Slot) -> Result<Option<[u8; 32]>, KeyStoreError> {
        Ok(*self.slot(slot))
    }

    fn put(&self, slot: Slot, key: &[u8; 32]) -> Result<(), KeyStoreError> {
        *self.slot(slot) = Some(*key);
        Ok(())
    }

    fn clear(&self, slot: Slot) -> Result<(), KeyStoreError> {
        *self.slot(slot) = None;
        Ok(())
    }

    fn locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    fn note_created(&self) {
        self.created.fetch_add(1, Ordering::SeqCst);
    }
}

slot_keystore!(MemoryKeyStore);

/// A keystore of plaintext files in `dir`: `current`, `pending`, and a
/// `locked` marker. Persists across processes.
pub struct FileKeyStore {
    dir: PathBuf,
}

impl FileKeyStore {
    /// A store in `dir`, which must exist.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf() }
    }

    /// Locks or unlocks the store (creates or removes the marker file).
    ///
    /// # Panics
    ///
    /// The marker could not be written or removed.
    pub fn set_locked(&self, locked: bool) {
        let marker = self.dir.join("locked");
        if locked {
            std::fs::write(marker, b"").expect("lock marker");
        } else if marker.exists() {
            std::fs::remove_file(marker).expect("lock marker");
        }
    }

    /// How many keys this store has created, across processes.
    #[must_use]
    pub fn created(&self) -> u32 {
        std::fs::read_to_string(self.dir.join("created"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    fn path(&self, slot: Slot) -> PathBuf {
        self.dir.join(match slot {
            Slot::Current => "current",
            Slot::Pending => "pending",
        })
    }
}

impl Slots for FileKeyStore {
    fn get(&self, slot: Slot) -> Result<Option<[u8; 32]>, KeyStoreError> {
        match std::fs::read(self.path(slot)) {
            Ok(bytes) => {
                <[u8; 32]>::try_from(bytes.as_slice()).map(Some).map_err(|_| KeyStoreError::Corrupt)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(KeyStoreError::Backend("the test key file could not be read")),
        }
    }

    fn put(&self, slot: Slot, key: &[u8; 32]) -> Result<(), KeyStoreError> {
        std::fs::write(self.path(slot), key)
            .map_err(|_| KeyStoreError::Backend("the test key file could not be written"))
    }

    fn clear(&self, slot: Slot) -> Result<(), KeyStoreError> {
        match std::fs::remove_file(self.path(slot)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(KeyStoreError::Backend("the test key file could not be removed")),
        }
    }

    fn locked(&self) -> bool {
        self.dir.join("locked").exists()
    }

    fn note_created(&self) {
        let _ = std::fs::write(self.dir.join("created"), (self.created() + 1).to_string());
    }
}

slot_keystore!(FileKeyStore);

/// A session probe the test flips.
#[derive(Debug, Default)]
pub struct ScriptedProbe {
    locked: AtomicBool,
    remote: AtomicBool,
    away: AtomicBool,
}

impl ScriptedProbe {
    /// Unlocked, local, on the console.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Locks or unlocks.
    pub fn set_locked(&self, value: bool) {
        self.locked.store(value, Ordering::SeqCst);
    }

    /// Connects or disconnects a remote session.
    pub fn set_remote(&self, value: bool) {
        self.remote.store(value, Ordering::SeqCst);
    }

    /// Switches away or back.
    pub fn set_switched_away(&self, value: bool) {
        self.away.store(value, Ordering::SeqCst);
    }
}

impl SessionProbe for ScriptedProbe {
    fn locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    fn remote(&self) -> bool {
        self.remote.load(Ordering::SeqCst)
    }

    fn switched_away(&self) -> bool {
        self.away.load(Ordering::SeqCst)
    }
}

/// Fixed power and thermal readings.
#[derive(Debug, Default)]
pub struct FixedPower {
    power: Mutex<PowerSnapshot>,
    thermal: Mutex<ThermalState>,
}

impl FixedPower {
    /// Mains power, nominal temperature.
    #[must_use]
    pub fn new() -> Self {
        Self { power: Mutex::new(PowerSnapshot::ac()), thermal: Mutex::new(ThermalState::Nominal) }
    }

    /// Sets the power reading.
    pub fn set_power(&self, power: PowerSnapshot) {
        *self.power.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = power;
    }

    /// Sets the thermal reading.
    pub fn set_thermal(&self, thermal: ThermalState) {
        *self.thermal.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = thermal;
    }
}

impl PowerSource for FixedPower {
    fn on_battery(&self) -> Option<bool> {
        self.snapshot().on_battery
    }

    fn battery_pct(&self) -> Option<u8> {
        self.snapshot().battery_percent
    }

    fn low_power_mode(&self) -> bool {
        self.snapshot().low_power_mode
    }

    fn thermal(&self) -> ThermalState {
        *self.thermal.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn snapshot(&self) -> PowerSnapshot {
        *self.power.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
