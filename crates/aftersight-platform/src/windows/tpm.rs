//! A per-user, non-exportable RSA-2048 key in the Microsoft Platform Crypto
//! Provider (the TPM), used only to wrap and unwrap the 32-byte master key
//! with RSA-OAEP (SHA-256). Every call passes `NCRYPT_SILENT_FLAG`: no UI.

use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::NTE_BAD_KEYSET;
use windows::Win32::Security::Cryptography::{
    NCryptCreatePersistedKey, NCryptDecrypt, NCryptDeleteKey, NCryptEncrypt, NCryptFinalizeKey,
    NCryptFreeObject, NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty,
    BCRYPT_OAEP_PADDING_INFO, BCRYPT_RSA_ALGORITHM, BCRYPT_SHA256_ALGORITHM, CERT_KEY_SPEC,
    MS_PLATFORM_CRYPTO_PROVIDER, NCRYPT_EXPORT_POLICY_PROPERTY, NCRYPT_FLAGS, NCRYPT_HANDLE,
    NCRYPT_KEY_HANDLE, NCRYPT_LENGTH_PROPERTY, NCRYPT_PAD_OAEP_FLAG, NCRYPT_PROV_HANDLE,
    NCRYPT_SILENT_FLAG,
};
use zeroize::Zeroizing;

use super::util::Wide;

/// RSA modulus size. TPM 2.0 guarantees RSA-2048.
const KEY_BITS: u32 = 2048;
/// The wrapped master key is one RSA block.
const WRAPPED_LEN: usize = (KEY_BITS / 8) as usize;

/// Why a TPM call failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TpmError {
    /// No Platform Crypto Provider (no TPM 2.0, disabled, or a VM without one).
    NoProvider,
    /// The named key does not exist (deleted, or the TPM was cleared).
    NoKey,
    /// Another provider failure.
    Failed(HRESULT),
}

struct Provider(NCRYPT_PROV_HANDLE);

impl Drop for Provider {
    fn drop(&mut self) {
        // SAFETY: this value owns the provider handle from
        // NCryptOpenStorageProvider; it is freed exactly once.
        unsafe {
            let _ = NCryptFreeObject(NCRYPT_HANDLE(self.0 .0));
        }
    }
}

pub(crate) struct Key(NCRYPT_KEY_HANDLE);

impl Drop for Key {
    fn drop(&mut self) {
        if self.0 .0 != 0 {
            // SAFETY: this value owns the key handle from NCryptOpenKey or
            // NCryptCreatePersistedKey; `delete` zeroes it after
            // NCryptDeleteKey (which frees it), so it is freed exactly once.
            unsafe {
                let _ = NCryptFreeObject(NCRYPT_HANDLE(self.0 .0));
            }
        }
    }
}

fn provider() -> Result<Provider, TpmError> {
    let mut handle = NCRYPT_PROV_HANDLE::default();
    // SAFETY: `handle` is a valid out pointer; the provider name is a static
    // NUL-terminated constant.
    unsafe { NCryptOpenStorageProvider(&raw mut handle, MS_PLATFORM_CRYPTO_PROVIDER, 0) }
        .map_err(|_| TpmError::NoProvider)?;
    Ok(Provider(handle))
}

/// True when the Platform Crypto Provider opens (a TPM 2.0 is usable).
pub(crate) fn available() -> bool {
    provider().is_ok()
}

fn name(key_name: &str) -> Result<Wide, TpmError> {
    Wide::new(key_name).ok_or(TpmError::Failed(HRESULT(0)))
}

/// Creates a persisted, non-exportable RSA key for the current user.
pub(crate) fn create(key_name: &str) -> Result<Key, TpmError> {
    let provider = provider()?;
    let wide = name(key_name)?;
    let mut handle = NCRYPT_KEY_HANDLE::default();
    // SAFETY: valid provider handle and out pointer; `wide` and the algorithm
    // name are NUL-terminated and outlive the call. No machine-key flag: the
    // key is stored for the current user only.
    unsafe {
        NCryptCreatePersistedKey(
            provider.0,
            &raw mut handle,
            BCRYPT_RSA_ALGORITHM,
            wide.pcwstr(),
            CERT_KEY_SPEC(0),
            NCRYPT_FLAGS(0),
        )
    }
    .map_err(|err| TpmError::Failed(err.code()))?;
    let key = Key(handle);
    let set = |property: PCWSTR, value: &[u8]| {
        // SAFETY: `key` is an unfinalized key handle; `value` is a readable
        // slice that outlives the call.
        unsafe { NCryptSetProperty(NCRYPT_HANDLE(key.0 .0), property, value, NCRYPT_SILENT_FLAG) }
            .map_err(|err| TpmError::Failed(err.code()))
    };
    set(NCRYPT_LENGTH_PROPERTY, &KEY_BITS.to_le_bytes())?;
    // Export policy 0: the private key never leaves the TPM.
    set(NCRYPT_EXPORT_POLICY_PROPERTY, &0_u32.to_le_bytes())?;
    // SAFETY: `key` is a valid, configured, unfinalized key handle.
    unsafe { NCryptFinalizeKey(key.0, NCRYPT_SILENT_FLAG) }
        .map_err(|err| TpmError::Failed(err.code()))?;
    Ok(key)
}

/// Opens an existing key. `NoKey` when it is gone.
pub(crate) fn open(key_name: &str) -> Result<Key, TpmError> {
    let provider = provider()?;
    let wide = name(key_name)?;
    let mut handle = NCRYPT_KEY_HANDLE::default();
    // SAFETY: valid provider handle and out pointer; `wide` outlives the call.
    unsafe {
        NCryptOpenKey(
            provider.0,
            &raw mut handle,
            wide.pcwstr(),
            CERT_KEY_SPEC(0),
            NCRYPT_SILENT_FLAG,
        )
    }
    .map_err(|err| {
        if err.code() == NTE_BAD_KEYSET {
            TpmError::NoKey
        } else {
            TpmError::Failed(err.code())
        }
    })?;
    Ok(Key(handle))
}

/// Deletes a key from the TPM. Deleting a missing key is success.
pub(crate) fn delete(key_name: &str) -> Result<(), TpmError> {
    let mut key = match open(key_name) {
        Ok(key) => key,
        Err(TpmError::NoKey) => return Ok(()),
        Err(err) => return Err(err),
    };
    // SAFETY: `key` holds a valid key handle. NCryptDeleteKey frees the handle
    // on success, so it is zeroed to stop `Drop` freeing it again.
    let deleted = unsafe { NCryptDeleteKey(key.0, NCRYPT_SILENT_FLAG.0) };
    if deleted.is_ok() {
        key.0 = NCRYPT_KEY_HANDLE(0);
    }
    deleted.map_err(|err| TpmError::Failed(err.code()))
}

fn oaep() -> BCRYPT_OAEP_PADDING_INFO {
    BCRYPT_OAEP_PADDING_INFO {
        pszAlgId: BCRYPT_SHA256_ALGORITHM,
        pbLabel: std::ptr::null_mut(),
        cbLabel: 0,
    }
}

/// RSA-OAEP(SHA-256) encryption of `plain` with the key's public half.
pub(crate) fn wrap(key: &Key, plain: &[u8]) -> Result<Vec<u8>, TpmError> {
    let padding = oaep();
    let mut out = vec![0_u8; WRAPPED_LEN];
    let mut written = 0_u32;
    // SAFETY: valid key handle; `plain` and `padding` are readable and `out`
    // is writable for the whole call; `written` is a valid out pointer.
    unsafe {
        NCryptEncrypt(
            key.0,
            Some(plain),
            Some((&raw const padding).cast()),
            Some(&mut out),
            &raw mut written,
            NCRYPT_PAD_OAEP_FLAG | NCRYPT_SILENT_FLAG,
        )
    }
    .map_err(|err| TpmError::Failed(err.code()))?;
    out.truncate(written as usize);
    Ok(out)
}

/// RSA-OAEP(SHA-256) decryption inside the TPM.
pub(crate) fn unwrap(key: &Key, wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>, TpmError> {
    let padding = oaep();
    let mut out = Zeroizing::new(vec![0_u8; WRAPPED_LEN]);
    let mut written = 0_u32;
    // SAFETY: as in `wrap`; `out` is large enough for any plaintext of a
    // 2048-bit RSA block.
    unsafe {
        NCryptDecrypt(
            key.0,
            Some(wrapped),
            Some((&raw const padding).cast()),
            Some(out.as_mut_slice()),
            &raw mut written,
            NCRYPT_PAD_OAEP_FLAG | NCRYPT_SILENT_FLAG,
        )
    }
    .map_err(|err| TpmError::Failed(err.code()))?;
    out.truncate(written as usize);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{available, create, delete, open, unwrap, wrap, TpmError};

    /// Needs a TPM 2.0: creates, uses and deletes a key under a test name.
    #[test]
    #[ignore = "needs a TPM 2.0; creates and deletes a TPM key"]
    fn a_tpm_key_wraps_unwraps_and_is_gone_after_delete() {
        assert!(available(), "no Platform Crypto Provider on this machine");
        let name = format!("Aftersight Conformance {}", std::process::id());
        let key = create(&name).expect("create");
        let wrapped = wrap(&key, &[7; 32]).expect("wrap");
        assert_eq!(wrapped.len(), 256);
        assert_eq!(unwrap(&key, &wrapped).expect("unwrap").as_slice(), &[7; 32]);
        drop(key);
        delete(&name).expect("delete");
        assert_eq!(open(&name).err(), Some(TpmError::NoKey));
        delete(&name).expect("deleting nothing is success");
    }

    #[test]
    fn a_missing_tpm_key_is_no_key_or_no_provider() {
        let result = open("Aftersight Conformance Never Created");
        assert!(
            matches!(result, Err(TpmError::NoKey | TpmError::NoProvider)),
            "{:?}",
            result.err()
        );
    }
}
