//! Passphrase mode (ADR 0043 decision 3): the master key wrapped with a key
//! that Argon2id derives from a passphrase the user types at every login.
//!
//! For sessions without a Secret Service (headless machines, bare window
//! managers), and only when the user chooses it. The wrapped blob is
//! `<data_dir>/keys/master.passphrase`, mode `0600` in a `0700` directory,
//! written atomically. It never holds the key in the clear: there is no
//! plaintext key file and no "remember passphrase".
//!
//! # Blob format (version 1)
//!
//! ```text
//! "ASPW" | version 1 | m_cost u32le | t_cost u32le | p_cost u32le | salt[16]   (header, 33 bytes)
//! count u8 (1 or 2)
//! count x ( slot u8 (0 current, 1 pending) | nonce[24] | XChaCha20-Poly1305(master)[48] )
//! ```
//!
//! The AEAD's associated data is the header followed by the slot byte, so a
//! changed parameter, salt or slot fails to open instead of being trusted.
//!
//! # Lifecycle
//!
//! The store starts **locked** (no derived key). [`PassphraseKeyStore::unlock`]
//! derives the key-encryption key into an `mlock`ed page and checks it
//! against the stored blob (or, with no blob yet, keeps it with a fresh salt
//! for the first `load_or_create_master`). The passphrase itself is borrowed
//! from the caller's `secrecy` box and never copied or kept.
//! [`lock`](PassphraseKeyStore::lock) forgets the derived key.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::TryRngCore;
use secrecy::{ExposeSecret, SecretBox, SecretString};
use zeroize::Zeroize;

use super::locked::{disable_core_dumps, LockedKey, KEY_LEN};
use crate::keystore::{
    generate_master, keystore_call, Availability, KeyStore, KeyStoreError, KeyStoreKind,
    MasterSecret, RotationKeys,
};

/// Argon2id memory cost in KiB: 256 MiB (ADR 0043: at least 256 MiB).
pub const ARGON2_M_COST_KIB: u32 = 262_144;
/// Argon2id passes.
pub const ARGON2_T_COST: u32 = 3;
/// Argon2id lanes (computed on one thread).
pub const ARGON2_P_COST: u32 = 1;
/// Salt length in bytes.
pub const SALT_LEN: usize = 16;
/// The shortest passphrase accepted when the blob is first created.
pub const MIN_PASSPHRASE_CHARS: usize = 12;

/// `KeyStoreError::Backend` text: the passphrase did not open the blob.
pub const WRONG_PASSPHRASE: &str = "the passphrase did not unlock the master key";

/// `KeyStoreError::Backend` text: a new passphrase is shorter than
/// [`MIN_PASSPHRASE_CHARS`].
pub const SHORT_PASSPHRASE: &str = "the passphrase must be at least 12 characters";

/// Stored parameters are refused below the minimum (a downgrade) and above
/// 4 GiB of memory (a planted blob that would exhaust memory at login).
const MAX_M_COST_KIB: u32 = 4 * 1024 * 1024;
const MAX_T_COST: u32 = 16;
const MAX_P_COST: u32 = 8;

const MAGIC: &[u8; 4] = b"ASPW";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 4 + 1 + 12 + SALT_LEN;
const NONCE_LEN: usize = 24;
const SEALED_LEN: usize = KEY_LEN + 16;
const SLOT_LEN: usize = 1 + NONCE_LEN + SEALED_LEN;
const CURRENT: u8 = 0;
const PENDING: u8 = 1;

/// The wrapped blob's file name under `<data_dir>/keys`.
pub const PASSPHRASE_BLOB: &str = "master.passphrase";

/// The derived key and the header it belongs to.
struct Kek {
    key: LockedKey,
    params: KdfParams,
    salt: [u8; SALT_LEN],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct KdfParams {
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
}

impl KdfParams {
    const DEFAULT: Self =
        Self { m_cost: ARGON2_M_COST_KIB, t_cost: ARGON2_T_COST, p_cost: ARGON2_P_COST };

    fn acceptable(self) -> bool {
        (ARGON2_M_COST_KIB..=MAX_M_COST_KIB).contains(&self.m_cost)
            && (ARGON2_T_COST..=MAX_T_COST).contains(&self.t_cost)
            && (1..=MAX_P_COST).contains(&self.p_cost)
    }
}

struct Inner {
    blob: PathBuf,
    kek: Mutex<Option<Kek>>,
}

/// The passphrase-wrapped master key in the data directory.
#[derive(Clone)]
pub struct PassphraseKeyStore {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for PassphraseKeyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PassphraseKeyStore").field("unlocked", &self.is_unlocked()).finish()
    }
}

/// The parsed blob.
#[derive(Clone)]
struct Blob {
    params: KdfParams,
    salt: [u8; SALT_LEN],
    current: Option<Sealed>,
    pending: Option<Sealed>,
}

#[derive(Clone)]
struct Sealed {
    nonce: [u8; NONCE_LEN],
    data: [u8; SEALED_LEN],
}

impl PassphraseKeyStore {
    /// The store for `data_dir`, locked.
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self { inner: Arc::new(Inner { blob: blob_path(data_dir), kek: Mutex::new(None) }) }
    }

    /// Whether `data_dir` holds a passphrase-wrapped key (the user chose
    /// passphrase mode).
    #[must_use]
    pub fn exists(data_dir: &Path) -> bool {
        std::fs::symlink_metadata(blob_path(data_dir)).is_ok()
    }

    /// Whether a derived key is held.
    #[must_use]
    pub fn is_unlocked(&self) -> bool {
        self.inner.kek().is_some()
    }

    /// Derives the key from `passphrase` (Argon2id, about a second) and keeps
    /// it in locked memory. With a stored blob the passphrase must open it;
    /// without one this sets the passphrase for the key
    /// `load_or_create_master` creates next, and it must be at least
    /// [`MIN_PASSPHRASE_CHARS`] characters.
    ///
    /// Disables core dumps first.
    ///
    /// # Errors
    ///
    /// A wrong or too short passphrase, an unreadable blob, locked memory
    /// unavailable, or the deadline passed. The store stays locked.
    pub fn unlock(
        &self,
        passphrase: &SecretString,
        deadline: Instant,
    ) -> Result<(), KeyStoreError> {
        disable_core_dumps()
            .map_err(|_| KeyStoreError::Backend("core dumps could not be disabled"))?;
        let inner = Arc::clone(&self.inner);
        // The passphrase crosses to the worker thread in its own secrecy box,
        // dropped (zeroized) there.
        let passphrase = SecretString::from(passphrase.expose_secret().to_owned());
        keystore_call(deadline, move || inner.unlock(&passphrase))
    }

    /// Forgets the derived key. Loading then reports `Locked` until the next
    /// [`unlock`](Self::unlock).
    pub fn lock(&self) {
        *self.inner.kek() = None;
    }

    /// Re-wraps the current (and any pending) key under a new passphrase and
    /// a new salt, atomically. The master key does not change.
    ///
    /// # Errors
    ///
    /// Locked, no stored key, a too short passphrase, or the blob could not
    /// be written.
    pub fn change_passphrase(
        &self,
        new_passphrase: &SecretString,
        deadline: Instant,
    ) -> Result<(), KeyStoreError> {
        let inner = Arc::clone(&self.inner);
        let passphrase = SecretString::from(new_passphrase.expose_secret().to_owned());
        keystore_call(deadline, move || inner.rewrap(&passphrase))
    }
}

/// `<data_dir>/keys/master.passphrase`.
#[must_use]
pub fn blob_path(data_dir: &Path) -> PathBuf {
    data_dir.join("keys").join(PASSPHRASE_BLOB)
}

impl Inner {
    fn kek(&self) -> MutexGuard<'_, Option<Kek>> {
        self.kek.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn unlock(&self, passphrase: &SecretString) -> Result<(), KeyStoreError> {
        let mut held = self.kek();
        match self.read()? {
            Some(blob) => {
                let kek = derive(passphrase, blob.params, blob.salt)?;
                let check = blob
                    .current
                    .as_ref()
                    .or(blob.pending.as_ref())
                    .ok_or(KeyStoreError::Corrupt)?;
                let slot = if blob.current.is_some() { CURRENT } else { PENDING };
                // Only to check the passphrase; the copy is zeroized on drop.
                drop(open(&kek, &blob, slot, check).map_err(|err| match err {
                    KeyStoreError::Corrupt => KeyStoreError::Backend(WRONG_PASSPHRASE),
                    other => other,
                })?);
                *held = Some(kek);
            }
            None => {
                if passphrase.expose_secret().chars().count() < MIN_PASSPHRASE_CHARS {
                    return Err(KeyStoreError::Backend(SHORT_PASSPHRASE));
                }
                *held = Some(derive(passphrase, KdfParams::DEFAULT, random_salt()?)?);
            }
        }
        Ok(())
    }

    fn rewrap(&self, passphrase: &SecretString) -> Result<(), KeyStoreError> {
        if passphrase.expose_secret().chars().count() < MIN_PASSPHRASE_CHARS {
            return Err(KeyStoreError::Backend(SHORT_PASSPHRASE));
        }
        let mut held = self.kek();
        let kek = held.as_ref().ok_or(KeyStoreError::Locked)?;
        let blob = self.read()?.ok_or(KeyStoreError::Missing)?;
        let current = blob.current.as_ref().map(|s| open(kek, &blob, CURRENT, s)).transpose()?;
        let pending = blob.pending.as_ref().map(|s| open(kek, &blob, PENDING, s)).transpose()?;
        let next = derive(passphrase, KdfParams::DEFAULT, random_salt()?)?;
        self.write(&next, current.as_ref(), pending.as_ref())?;
        *held = Some(next);
        Ok(())
    }

    /// The parsed blob, `None` when there is none.
    fn read(&self) -> Result<Option<Blob>, KeyStoreError> {
        match std::fs::symlink_metadata(&self.blob) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(KeyStoreError::Backend("the wrapped key could not be read")),
            Ok(_) => {}
        }
        let mut file = aftersight_fs::secure_open_read(&self.blob)
            .map_err(|_| KeyStoreError::Backend("the wrapped key could not be opened safely"))?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)
            .map_err(|_| KeyStoreError::Backend("the wrapped key could not be read"))?;
        parse(&bytes).map(Some)
    }

    /// Seals `current` and `pending` under `kek` and replaces the blob.
    fn write(
        &self,
        kek: &Kek,
        current: Option<&MasterSecret>,
        pending: Option<&MasterSecret>,
    ) -> Result<(), KeyStoreError> {
        let header = header(kek.params, kek.salt);
        let mut out = header.to_vec();
        let slots: Vec<(u8, &MasterSecret)> = [(CURRENT, current), (PENDING, pending)]
            .into_iter()
            .filter_map(|(slot, key)| key.map(|key| (slot, key)))
            .collect();
        out.push(u8::try_from(slots.len()).unwrap_or(0));
        for (slot, key) in slots {
            let mut nonce = [0_u8; NONCE_LEN];
            rand::rngs::OsRng
                .try_fill_bytes(&mut nonce)
                .map_err(|_| KeyStoreError::Backend("the operating system random source failed"))?;
            let cipher = XChaCha20Poly1305::new(kek.key.as_bytes().into());
            let aad = aad(&header, slot);
            let sealed = cipher
                .encrypt(
                    XNonce::from_slice(&nonce),
                    Payload { msg: key.expose_secret(), aad: &aad },
                )
                .map_err(|_| KeyStoreError::Backend("the master key could not be wrapped"))?;
            out.push(slot);
            out.extend_from_slice(&nonce);
            out.extend_from_slice(&sealed);
        }
        let dir = self.blob.parent().ok_or(KeyStoreError::Backend("no key directory"))?;
        aftersight_fs::ensure_private_dir(dir)
            .map_err(|_| KeyStoreError::Backend("the key directory could not be made private"))?;
        aftersight_fs::atomic_write(&self.blob, &out)
            .map_err(|_| KeyStoreError::Backend("the wrapped key could not be written"))
    }

    fn remove(&self) -> Result<(), KeyStoreError> {
        match std::fs::remove_file(&self.blob) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(KeyStoreError::Backend("the wrapped key could not be removed")),
        }
    }

    /// Opens the stored slots with the held key. `Locked` without one.
    fn slots(&self) -> Result<Slots<'_>, KeyStoreError> {
        let held = self.kek();
        if held.is_none() {
            return Err(KeyStoreError::Locked);
        }
        let blob = self.read()?;
        Ok(Slots { held, blob })
    }
}

/// The held key and the blob, read under the lock.
struct Slots<'a> {
    held: MutexGuard<'a, Option<Kek>>,
    blob: Option<Blob>,
}

impl Slots<'_> {
    fn kek(&self) -> &Kek {
        self.held.as_ref().expect("checked in Inner::slots")
    }

    fn open_slot(&self, slot: u8) -> Result<Option<MasterSecret>, KeyStoreError> {
        let Some(blob) = &self.blob else { return Ok(None) };
        let sealed = if slot == CURRENT { &blob.current } else { &blob.pending };
        sealed.as_ref().map(|sealed| open(self.kek(), blob, slot, sealed)).transpose()
    }
}

fn header(params: KdfParams, salt: [u8; SALT_LEN]) -> [u8; HEADER_LEN] {
    let mut out = [0_u8; HEADER_LEN];
    out[..4].copy_from_slice(MAGIC);
    out[4] = VERSION;
    out[5..9].copy_from_slice(&params.m_cost.to_le_bytes());
    out[9..13].copy_from_slice(&params.t_cost.to_le_bytes());
    out[13..17].copy_from_slice(&params.p_cost.to_le_bytes());
    out[17..].copy_from_slice(&salt);
    out
}

fn aad(header: &[u8; HEADER_LEN], slot: u8) -> [u8; HEADER_LEN + 1] {
    let mut out = [0_u8; HEADER_LEN + 1];
    out[..HEADER_LEN].copy_from_slice(header);
    out[HEADER_LEN] = slot;
    out
}

fn parse(bytes: &[u8]) -> Result<Blob, KeyStoreError> {
    if bytes.len() < HEADER_LEN + 1 || &bytes[..4] != MAGIC || bytes[4] != VERSION {
        return Err(KeyStoreError::Corrupt);
    }
    let word =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let params = KdfParams { m_cost: word(5), t_cost: word(9), p_cost: word(13) };
    if !params.acceptable() {
        return Err(KeyStoreError::Corrupt);
    }
    let mut salt = [0_u8; SALT_LEN];
    salt.copy_from_slice(&bytes[17..HEADER_LEN]);
    let count = usize::from(bytes[HEADER_LEN]);
    let rest = &bytes[HEADER_LEN + 1..];
    if !(1..=2).contains(&count) || rest.len() != count * SLOT_LEN {
        return Err(KeyStoreError::Corrupt);
    }
    let mut blob = Blob { params, salt, current: None, pending: None };
    for chunk in rest.as_chunks::<SLOT_LEN>().0 {
        let mut nonce = [0_u8; NONCE_LEN];
        nonce.copy_from_slice(&chunk[1..=NONCE_LEN]);
        let mut data = [0_u8; SEALED_LEN];
        data.copy_from_slice(&chunk[1 + NONCE_LEN..]);
        let target = match chunk[0] {
            CURRENT => &mut blob.current,
            PENDING => &mut blob.pending,
            _ => return Err(KeyStoreError::Corrupt),
        };
        if target.replace(Sealed { nonce, data }).is_some() {
            return Err(KeyStoreError::Corrupt);
        }
    }
    Ok(blob)
}

fn open(kek: &Kek, blob: &Blob, slot: u8, sealed: &Sealed) -> Result<MasterSecret, KeyStoreError> {
    if kek.params != blob.params || kek.salt != blob.salt {
        // The blob was replaced (another passphrase) since the unlock.
        return Err(KeyStoreError::Locked);
    }
    let cipher = XChaCha20Poly1305::new(kek.key.as_bytes().into());
    let aad = aad(&header(blob.params, blob.salt), slot);
    let mut plain = cipher
        .decrypt(XNonce::from_slice(&sealed.nonce), Payload { msg: &sealed.data, aad: &aad })
        .map_err(|_| KeyStoreError::Corrupt)?;
    let key = <[u8; KEY_LEN]>::try_from(plain.as_slice()).map_err(|_| KeyStoreError::Corrupt);
    plain.zeroize();
    Ok(SecretBox::new(Box::new(key?)))
}

/// Argon2id(passphrase, salt) into a locked page.
fn derive(
    passphrase: &SecretString,
    params: KdfParams,
    salt: [u8; SALT_LEN],
) -> Result<Kek, KeyStoreError> {
    let argon_params = Params::new(params.m_cost, params.t_cost, params.p_cost, Some(KEY_LEN))
        .map_err(|_| KeyStoreError::Corrupt)?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, argon_params);
    let mut key = LockedKey::new().map_err(KeyStoreError::Backend)?;
    argon
        .hash_password_into(passphrase.expose_secret().as_bytes(), &salt, key.as_mut_bytes())
        .map_err(|_| KeyStoreError::Backend("the passphrase key could not be derived"))?;
    Ok(Kek { key, params, salt })
}

fn random_salt() -> Result<[u8; SALT_LEN], KeyStoreError> {
    let mut salt = [0_u8; SALT_LEN];
    rand::rngs::OsRng
        .try_fill_bytes(&mut salt)
        .map_err(|_| KeyStoreError::Backend("the operating system random source failed"))?;
    Ok(salt)
}

impl KeyStore for PassphraseKeyStore {
    fn kind(&self) -> KeyStoreKind {
        KeyStoreKind::Passphrase
    }

    fn is_available(&self) -> Availability {
        let Ok(slots) = self.inner.slots() else {
            return Availability::Locked;
        };
        match slots.open_slot(CURRENT) {
            Ok(Some(_)) => Availability::Ready,
            Ok(None) => Availability::Missing,
            Err(KeyStoreError::Locked) => Availability::Locked,
            Err(_) => Availability::Unavailable {
                reason: "the passphrase-wrapped master key is damaged; no new key was created"
                    .to_owned(),
            },
        }
    }

    fn load_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        let inner = Arc::clone(&self.inner);
        keystore_call(deadline, move || {
            let slots = inner.slots()?;
            if slots.blob.as_ref().is_some_and(|blob| blob.pending.is_some()) {
                return Err(KeyStoreError::RotationPending);
            }
            slots.open_slot(CURRENT)?.ok_or(KeyStoreError::Missing)
        })
    }

    fn load_or_create_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        let inner = Arc::clone(&self.inner);
        keystore_call(deadline, move || {
            let slots = inner.slots()?;
            if slots.blob.as_ref().is_some_and(|blob| blob.pending.is_some()) {
                return Err(KeyStoreError::RotationPending);
            }
            if let Some(blob) = &slots.blob {
                if blob.current.is_none() {
                    return Err(KeyStoreError::Corrupt);
                }
                return slots.open_slot(CURRENT)?.ok_or(KeyStoreError::Corrupt);
            }
            let key = generate_master()?;
            inner.write(slots.kek(), Some(&key), None)?;
            Ok(key)
        })
    }

    fn delete_master(&self) -> Result<(), KeyStoreError> {
        let slots = self.inner.slots()?;
        drop(slots);
        self.inner.remove()
    }

    fn begin_rotation(&self, deadline: Instant) -> Result<RotationKeys, KeyStoreError> {
        let inner = Arc::clone(&self.inner);
        keystore_call(deadline, move || {
            let slots = inner.slots()?;
            if slots.blob.as_ref().is_some_and(|blob| blob.pending.is_some()) {
                return Err(KeyStoreError::RotationPending);
            }
            let previous = slots.open_slot(CURRENT)?.ok_or(KeyStoreError::Missing)?;
            let next = generate_master()?;
            inner.write(slots.kek(), Some(&previous), Some(&next))?;
            Ok(RotationKeys { previous, next })
        })
    }

    fn commit_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        let inner = Arc::clone(&self.inner);
        keystore_call(deadline, move || {
            let slots = inner.slots()?;
            let next = slots.open_slot(PENDING)?.ok_or(KeyStoreError::NoRotation)?;
            inner.write(slots.kek(), Some(&next), None)
        })
    }

    fn abort_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        let inner = Arc::clone(&self.inner);
        keystore_call(deadline, move || {
            let slots = inner.slots()?;
            if slots.open_slot(PENDING)?.is_none() {
                return Err(KeyStoreError::NoRotation);
            }
            let current = slots.open_slot(CURRENT)?.ok_or(KeyStoreError::Corrupt)?;
            inner.write(slots.kek(), Some(&current), None)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn pass(text: &str) -> SecretString {
        SecretString::from(text.to_owned())
    }

    #[test]
    fn the_blob_is_0600_wrapped_and_a_wrong_passphrase_stays_locked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp");
        let store = PassphraseKeyStore::new(dir.path());
        assert_eq!(store.is_available(), Availability::Locked);
        assert!(matches!(store.unlock(&pass("short"), soon()), Err(KeyStoreError::Backend(_))));
        store.unlock(&pass("correct horse battery"), soon()).expect("unlock");
        assert!(core_dumps_off());
        let key = store.load_or_create_master(soon()).expect("create");
        let path = blob_path(dir.path());
        let bytes = std::fs::read(&path).expect("blob");
        assert_eq!(bytes.len(), HEADER_LEN + 1 + SLOT_LEN);
        assert!(!bytes.windows(KEY_LEN).any(|window| window == key.expose_secret()), "wrapped");
        assert_eq!(std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777, 0o600);
        let keys = std::fs::metadata(path.parent().expect("dir")).expect("meta");
        assert_eq!(keys.permissions().mode() & 0o777, 0o700);
        assert_eq!(&bytes[5..9], &ARGON2_M_COST_KIB.to_le_bytes(), "256 MiB recorded");

        let other = PassphraseKeyStore::new(dir.path());
        assert!(matches!(
            other.unlock(&pass("wrong horse battery"), soon()),
            Err(KeyStoreError::Backend(WRONG_PASSPHRASE))
        ));
        assert_eq!(other.load_master(soon()).err(), Some(KeyStoreError::Locked));
        assert_eq!(other.load_or_create_master(soon()).err(), Some(KeyStoreError::Locked));
        assert_eq!(std::fs::read(&path).expect("blob"), bytes, "a locked store wrote nothing");
        other.unlock(&pass("correct horse battery"), soon()).expect("unlock");
        assert_eq!(other.load_master(soon()).expect("load").expose_secret(), key.expose_secret());

        other.change_passphrase(&pass("a different long passphrase"), soon()).expect("rewrap");
        let third = PassphraseKeyStore::new(dir.path());
        assert!(third.unlock(&pass("correct horse battery"), soon()).is_err());
        third.unlock(&pass("a different long passphrase"), soon()).expect("new passphrase");
        assert_eq!(
            third.load_master(soon()).expect("same key").expose_secret(),
            key.expose_secret()
        );
    }

    fn core_dumps_off() -> bool {
        super::super::locked::core_dumps_disabled()
    }

    #[test]
    fn a_tampered_or_downgraded_blob_is_refused() {
        let dir = tempfile::tempdir().expect("temp");
        let store = PassphraseKeyStore::new(dir.path());
        store.unlock(&pass("correct horse battery"), soon()).expect("unlock");
        store.load_or_create_master(soon()).expect("create");
        let path = blob_path(dir.path());
        let good = std::fs::read(&path).expect("blob");

        let mut flipped = good.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 1;
        std::fs::write(&path, &flipped).expect("write");
        assert_eq!(store.load_master(soon()).err(), Some(KeyStoreError::Corrupt));
        assert!(matches!(store.is_available(), Availability::Unavailable { .. }));
        assert_eq!(store.load_or_create_master(soon()).err(), Some(KeyStoreError::Corrupt));
        assert_eq!(std::fs::read(&path).expect("blob"), flipped, "never replaced");

        let mut weak = good.clone();
        weak[5..9].copy_from_slice(&65_536_u32.to_le_bytes());
        std::fs::write(&path, &weak).expect("write");
        assert_eq!(store.load_master(soon()).err(), Some(KeyStoreError::Corrupt), "64 MiB refused");

        let mut huge = good;
        huge[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&path, &huge).expect("write");
        assert_eq!(store.load_master(soon()).err(), Some(KeyStoreError::Corrupt), "no memory bomb");
    }

    #[test]
    fn a_symlinked_blob_is_not_followed() {
        let dir = tempfile::tempdir().expect("temp");
        let store = PassphraseKeyStore::new(dir.path());
        store.unlock(&pass("correct horse battery"), soon()).expect("unlock");
        let path = blob_path(dir.path());
        aftersight_fs::ensure_private_dir(path.parent().expect("dir")).expect("dir");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, b"not a blob").expect("write");
        std::os::unix::fs::symlink(&elsewhere, &path).expect("symlink");
        assert!(store.load_master(soon()).is_err());
        assert!(store.load_or_create_master(soon()).is_err(), "never written through the link");
        assert_eq!(std::fs::read(&elsewhere).expect("read"), b"not a blob");
    }

    #[test]
    fn a_wrapped_key_in_memory_is_never_a_plaintext_file() {
        let dir = tempfile::tempdir().expect("temp");
        let store = PassphraseKeyStore::new(dir.path());
        store.unlock(&pass("correct horse battery"), soon()).expect("unlock");
        let key = store.load_or_create_master(soon()).expect("create");
        for entry in walk(dir.path()) {
            let bytes = std::fs::read(&entry).expect("read");
            assert!(!bytes.windows(KEY_LEN).any(|window| window == key.expose_secret()));
        }
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).expect("dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }
}
