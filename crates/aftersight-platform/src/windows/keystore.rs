//! The Windows master-key store (ADR 0042): the 32-byte master key wrapped by
//! a per-user, non-exportable TPM key (Microsoft Platform Crypto Provider),
//! or by DPAPI when there is no TPM.
//!
//! Files, in `data_dir\keys` (protected owner-only DACL):
//!
//! - `master.wrapped`: the current key.
//! - `master.pending.wrapped`: the next key during a rotation.
//!
//! The wrap is chosen once, when the key is created, and recorded in the
//! file. Unwrapping uses only that wrap: a TPM-wrapped key that no longer
//! unwraps (TPM cleared, another PC) is [`KeyStoreError::Unavailable`], never
//! a DPAPI fallback and never a new key.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use secrecy::{ExposeSecret, SecretBox};

use super::{dpapi, tpm};
use crate::keystore::{
    generate_master, keystore_call, Availability, KeyStore, KeyStoreError, KeyStoreKind,
    MasterSecret, RotationKeys,
};
use crate::perms::SecurePerms;

const CURRENT: &str = "master.wrapped";
const PENDING: &str = "master.pending.wrapped";
const MAGIC: &[u8; 4] = b"ASKW";
const VERSION: u8 = 1;
const MAX_FILE: u64 = 4096;

/// Which wrap a new key gets.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WrapBackend {
    /// The TPM when the Platform Crypto Provider works, else DPAPI.
    #[default]
    Auto,
    /// DPAPI only. For machines and tests that must not touch the TPM.
    DpapiOnly,
}

/// How one stored key is wrapped.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Wrapping {
    /// RSA-OAEP under the named per-user TPM key.
    Tpm { key_name: String },
    /// DPAPI, user scope.
    Dpapi,
}

/// One wrapped-key file.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Blob {
    wrapping: Wrapping,
    wrapped: Vec<u8>,
}

impl Blob {
    fn encode(&self) -> Vec<u8> {
        let (kind, name) = match &self.wrapping {
            Wrapping::Tpm { key_name } => (1_u8, key_name.as_bytes()),
            Wrapping::Dpapi => (2_u8, &[][..]),
        };
        let mut out = Vec::with_capacity(16 + name.len() + self.wrapped.len());
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.push(kind);
        out.extend_from_slice(&u16::try_from(name.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&u32::try_from(self.wrapped.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&self.wrapped);
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(MAGIC)?;
        let (&version, rest) = rest.split_first()?;
        let (&kind, rest) = rest.split_first()?;
        if version != VERSION {
            return None;
        }
        let (len, rest) = rest.split_at_checked(2)?;
        let name_len = usize::from(u16::from_le_bytes([len[0], len[1]]));
        let (name, rest) = rest.split_at_checked(name_len)?;
        let (len, rest) = rest.split_at_checked(4)?;
        let wrapped_len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
        if rest.len() != wrapped_len || wrapped_len == 0 {
            return None;
        }
        let wrapping = match kind {
            1 => Wrapping::Tpm { key_name: String::from_utf8(name.to_vec()).ok()? },
            2 if name.is_empty() => Wrapping::Dpapi,
            _ => return None,
        };
        Some(Self { wrapping, wrapped: rest.to_vec() })
    }
}

#[derive(Clone)]
struct Store {
    keys_dir: PathBuf,
    backend: WrapBackend,
}

/// The Windows keystore for one data directory.
pub struct WindowsKeyStore {
    store: Store,
}

impl WindowsKeyStore {
    /// The store for `data_dir` (files under `data_dir\keys`), TPM preferred.
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self::with_backend(data_dir, WrapBackend::Auto)
    }

    /// The store for `data_dir` with an explicit wrap for new keys. Existing
    /// keys always unwrap with the wrap recorded in their file.
    #[must_use]
    pub fn with_backend(data_dir: &Path, backend: WrapBackend) -> Self {
        Self { store: Store { keys_dir: data_dir.join("keys"), backend } }
    }

    /// Deletes the TPM key that wraps the current master key and keeps the
    /// wrapped file: what clearing the TPM does. Returns false when the
    /// current key is not TPM-wrapped. Test hook for the cleared-TPM check.
    ///
    /// # Errors
    ///
    /// The file could not be read or the TPM refused.
    #[cfg(feature = "testing")]
    pub fn simulate_tpm_cleared(&self) -> Result<bool, KeyStoreError> {
        match self.store.read(CURRENT)? {
            Some(Blob { wrapping: Wrapping::Tpm { key_name }, .. }) => {
                tpm::delete(&key_name).map_err(|_| KeyStoreError::Backend("the TPM refused"))?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

impl Store {
    fn path(&self, file: &str) -> PathBuf {
        self.keys_dir.join(file)
    }

    fn read(&self, file: &str) -> Result<Option<Blob>, KeyStoreError> {
        let path = self.path(file);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(KeyStoreError::Locked),
        };
        if !meta.is_file() || meta.len() > MAX_FILE {
            return Err(KeyStoreError::Corrupt);
        }
        let bytes = std::fs::read(&path).map_err(|_| KeyStoreError::Locked)?;
        Blob::decode(&bytes).map(Some).ok_or(KeyStoreError::Corrupt)
    }

    fn write(&self, file: &str, blob: &Blob) -> Result<(), KeyStoreError> {
        let perms = super::perms::WindowsPerms::new();
        perms
            .secure_dir(&self.keys_dir)
            .map_err(|_| KeyStoreError::Backend("the keys folder could not be made owner-only"))?;
        let path = self.path(file);
        let tmp = self.keys_dir.join(format!("{file}.tmp-{}", std::process::id()));
        let written = (|| {
            let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            out.write_all(&blob.encode())?;
            out.sync_all()
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
            return Err(KeyStoreError::Backend("the wrapped key could not be written"));
        }
        if perms.secure_file(&tmp).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return Err(KeyStoreError::Backend("the wrapped key could not be made owner-only"));
        }
        // std::fs::rename replaces an existing file atomically on NTFS
        // (MoveFileExW with MOVEFILE_REPLACE_EXISTING).
        std::fs::rename(&tmp, &path).map_err(|_| {
            let _ = std::fs::remove_file(&tmp);
            KeyStoreError::Backend("the wrapped key could not be saved")
        })
    }

    fn remove(&self, file: &str) -> Result<(), KeyStoreError> {
        match std::fs::remove_file(self.path(file)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(KeyStoreError::Backend("the wrapped key could not be deleted")),
        }
    }

    /// Unwraps with exactly the recorded wrap. No fallback.
    fn unwrap(blob: &Blob) -> Result<MasterSecret, KeyStoreError> {
        let plain = match &blob.wrapping {
            Wrapping::Tpm { key_name } => {
                let key = tpm::open(key_name).map_err(|err| match err {
                    tpm::TpmError::NoProvider => KeyStoreError::Unavailable(
                        "the TPM is not available (disabled, reset, or another PC)",
                    ),
                    tpm::TpmError::NoKey => KeyStoreError::Unavailable(
                        "the TPM key that wrapped it is gone (the TPM was cleared, or the data came from another PC)",
                    ),
                    tpm::TpmError::Failed(_) => KeyStoreError::Unavailable("the TPM refused to open its key"),
                })?;
                tpm::unwrap(&key, &blob.wrapped)
                    .map_err(|_| KeyStoreError::Unavailable("the TPM refused to unwrap it"))?
            }
            Wrapping::Dpapi => {
                dpapi::unprotect(&blob.wrapped).map_err(KeyStoreError::Unavailable)?
            }
        };
        let bytes: [u8; 32] = plain.as_slice().try_into().map_err(|_| KeyStoreError::Corrupt)?;
        Ok(SecretBox::new(Box::new(bytes)))
    }

    /// Wraps `secret` like `like`, or, for a first key, with this store's backend.
    fn wrap(&self, secret: &MasterSecret, like: Option<&Wrapping>) -> Result<Blob, KeyStoreError> {
        let plain = secret.expose_secret();
        match like {
            Some(Wrapping::Tpm { key_name }) => {
                let key = tpm::open(key_name).map_err(|_| {
                    KeyStoreError::Unavailable("the TPM key that wraps the current key is gone")
                })?;
                let wrapped = tpm::wrap(&key, plain)
                    .map_err(|_| KeyStoreError::Backend("the TPM refused to wrap"))?;
                Ok(Blob { wrapping: Wrapping::Tpm { key_name: key_name.clone() }, wrapped })
            }
            Some(Wrapping::Dpapi) => Self::dpapi_blob(plain),
            None if self.backend == WrapBackend::Auto => match Self::tpm_blob(plain) {
                Ok(blob) => Ok(blob),
                Err(err) => {
                    // Creation time only: an existing key never falls back.
                    tracing::warn!(reason = ?err, "no usable TPM; the master key is wrapped with DPAPI");
                    Self::dpapi_blob(plain)
                }
            },
            None => Self::dpapi_blob(plain),
        }
    }

    fn tpm_blob(plain: &[u8; 32]) -> Result<Blob, tpm::TpmError> {
        let key_name = new_key_name().ok_or(tpm::TpmError::NoProvider)?;
        let key = tpm::create(&key_name)?;
        match tpm::wrap(&key, plain) {
            Ok(wrapped) => Ok(Blob { wrapping: Wrapping::Tpm { key_name }, wrapped }),
            Err(err) => {
                drop(key);
                let _ = tpm::delete(&key_name);
                Err(err)
            }
        }
    }

    fn dpapi_blob(plain: &[u8; 32]) -> Result<Blob, KeyStoreError> {
        Ok(Blob {
            wrapping: Wrapping::Dpapi,
            wrapped: dpapi::protect(plain).map_err(KeyStoreError::Backend)?,
        })
    }

    fn load(&self, create: bool) -> Result<MasterSecret, KeyStoreError> {
        if self.read(PENDING)?.is_some() {
            return Err(KeyStoreError::RotationPending);
        }
        if let Some(blob) = self.read(CURRENT)? {
            return Self::unwrap(&blob);
        }
        if !create {
            return Err(KeyStoreError::Missing);
        }
        let created = generate_master()?;
        let blob = self.wrap(&created, None)?;
        self.write(CURRENT, &blob)?;
        Ok(created)
    }

    fn delete(&self) -> Result<(), KeyStoreError> {
        let mut tpm_keys = Vec::new();
        for file in [CURRENT, PENDING] {
            if let Ok(Some(Blob { wrapping: Wrapping::Tpm { key_name }, .. })) = self.read(file) {
                if !tpm_keys.contains(&key_name) {
                    tpm_keys.push(key_name);
                }
            }
        }
        // Crypto-shred: the TPM key first, then the files.
        for key_name in &tpm_keys {
            tpm::delete(key_name)
                .map_err(|_| KeyStoreError::Backend("the TPM key could not be deleted"))?;
        }
        self.remove(PENDING)?;
        self.remove(CURRENT)
    }

    fn begin_rotation(&self) -> Result<RotationKeys, KeyStoreError> {
        if self.read(PENDING)?.is_some() {
            return Err(KeyStoreError::RotationPending);
        }
        let current = self.read(CURRENT)?.ok_or(KeyStoreError::Missing)?;
        let previous = Self::unwrap(&current)?;
        let next = generate_master()?;
        let blob = self.wrap(&next, Some(&current.wrapping))?;
        self.write(PENDING, &blob)?;
        Ok(RotationKeys { previous, next })
    }

    fn commit_rotation(&self) -> Result<(), KeyStoreError> {
        if self.read(PENDING)?.is_none() {
            return Err(KeyStoreError::NoRotation);
        }
        std::fs::rename(self.path(PENDING), self.path(CURRENT))
            .map_err(|_| KeyStoreError::Backend("the rotated key could not be made current"))
    }

    fn abort_rotation(&self) -> Result<(), KeyStoreError> {
        if self.read(PENDING)?.is_none() {
            return Err(KeyStoreError::NoRotation);
        }
        self.remove(PENDING)
    }
}

/// A fresh, unguessable name for a per-user TPM key.
fn new_key_name() -> Option<String> {
    use rand::TryRngCore;
    let mut id = [0_u8; 8];
    rand::rngs::OsRng.try_fill_bytes(&mut id).ok()?;
    let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("Aftersight Master Wrap {hex}"))
}

impl KeyStore for WindowsKeyStore {
    fn kind(&self) -> KeyStoreKind {
        match self.store.read(CURRENT) {
            Ok(Some(Blob { wrapping: Wrapping::Tpm { .. }, .. })) => KeyStoreKind::Tpm,
            Ok(Some(Blob { wrapping: Wrapping::Dpapi, .. })) => KeyStoreKind::Dpapi,
            _ if self.store.backend == WrapBackend::Auto && tpm::available() => KeyStoreKind::Tpm,
            _ => KeyStoreKind::Dpapi,
        }
    }

    fn is_available(&self) -> Availability {
        match self.store.read(CURRENT) {
            Ok(None) => Availability::Missing,
            Ok(Some(blob)) => match Store::unwrap(&blob) {
                Ok(_) => Availability::Ready,
                Err(KeyStoreError::Unavailable(reason)) => {
                    Availability::Unavailable { reason: reason.to_owned() }
                }
                Err(_) => {
                    Availability::Unavailable { reason: "the wrapped key is damaged".to_owned() }
                }
            },
            Err(KeyStoreError::Corrupt) => {
                Availability::Unavailable { reason: "the wrapped key file is damaged".to_owned() }
            }
            Err(_) => Availability::Locked,
        }
    }

    fn load_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        let store = self.store.clone();
        keystore_call(deadline, move || store.load(false))
    }

    fn load_or_create_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        let store = self.store.clone();
        keystore_call(deadline, move || store.load(true))
    }

    fn delete_master(&self) -> Result<(), KeyStoreError> {
        self.store.delete()
    }

    fn begin_rotation(&self, deadline: Instant) -> Result<RotationKeys, KeyStoreError> {
        let store = self.store.clone();
        keystore_call(deadline, move || store.begin_rotation())
    }

    fn commit_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        let store = self.store.clone();
        keystore_call(deadline, move || store.commit_rotation())
    }

    fn abort_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        let store = self.store.clone();
        keystore_call(deadline, move || store.abort_rotation())
    }
}

#[cfg(test)]
mod tests {
    use super::{Blob, Wrapping};

    #[test]
    fn blobs_round_trip_and_damage_is_refused() {
        for wrapping in
            [Wrapping::Dpapi, Wrapping::Tpm { key_name: "Aftersight Master Wrap 00".to_owned() }]
        {
            let blob = Blob { wrapping, wrapped: vec![1, 2, 3] };
            let bytes = blob.encode();
            assert_eq!(Blob::decode(&bytes), Some(blob));
            assert_eq!(Blob::decode(&bytes[..bytes.len() - 1]), None, "truncated");
            let mut extra = bytes.clone();
            extra.push(0);
            assert_eq!(Blob::decode(&extra), None, "trailing bytes");
            let mut version = bytes;
            version[4] = 9;
            assert_eq!(Blob::decode(&version), None, "unknown version");
        }
        assert_eq!(Blob::decode(b"nope"), None);
    }
}
