//! DPAPI in user scope: the fallback wrap when there is no TPM.
//!
//! `CRYPTPROTECT_UI_FORBIDDEN`, no local-machine flag (only this Windows user
//! can unprotect), and a fixed application entropy value. The entropy ships
//! in the binary, so it is a speed bump against other software that calls
//! `CryptUnprotectData` on any blob it finds, not a secret (ADR 0042).

use windows::core::w;
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use zeroize::Zeroizing;

use super::util::Local;

/// The fixed application entropy. Changing it makes every DPAPI blob
/// unreadable: never change it.
const ENTROPY: &[u8] = b"com.aftersight.master-key.dpapi.v1";

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).unwrap_or(0),
        pbData: bytes.as_ptr().cast_mut(),
    }
}

/// Copies an output blob and frees it (zeroing it first when `secret`).
fn take(out: &CRYPT_INTEGER_BLOB, secret: bool) -> Zeroizing<Vec<u8>> {
    let _free = Local(out.pbData.cast());
    if out.pbData.is_null() {
        return Zeroizing::new(Vec::new());
    }
    let len = out.cbData as usize;
    // SAFETY: on success DPAPI returns `cbData` readable bytes at `pbData`,
    // allocated with LocalAlloc and freed by `_free` after this copy.
    let copy = Zeroizing::new(unsafe { std::slice::from_raw_parts(out.pbData, len) }.to_vec());
    if secret {
        // SAFETY: the same `len` writable bytes, still allocated.
        unsafe { std::ptr::write_bytes(out.pbData, 0, len) };
    }
    copy
}

/// Encrypts `plain` for the current Windows user.
pub(crate) fn protect(plain: &[u8]) -> Result<Vec<u8>, &'static str> {
    let input = blob(plain);
    let entropy = blob(ENTROPY);
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` and `entropy` point at slices that outlive the call;
    // `out` is a valid out pointer whose buffer `take` frees.
    unsafe {
        CryptProtectData(
            &raw const input,
            w!("Aftersight master key"),
            Some(&raw const entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut out,
        )
    }
    .map_err(|_| "Windows could not protect the master key (DPAPI)")?;
    Ok(take(&out, false).to_vec())
}

/// Decrypts a blob from [`protect`]. Fails for another user, another PC
/// (without a roaming credential), or after the user's DPAPI keys were reset.
pub(crate) fn unprotect(wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>, &'static str> {
    let input = blob(wrapped);
    let entropy = blob(ENTROPY);
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`; the plaintext buffer is zeroed and freed by
    // `take`.
    unsafe {
        CryptUnprotectData(
            &raw const input,
            None,
            Some(&raw const entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut out,
        )
    }
    .map_err(|_| "Windows could not unprotect the master key for this user (DPAPI)")?;
    Ok(take(&out, true))
}

#[cfg(test)]
mod tests {
    use super::{protect, unprotect};

    #[test]
    fn dpapi_round_trips_and_refuses_a_tampered_blob() {
        let wrapped = protect(&[9; 32]).expect("protect");
        assert_ne!(&wrapped[..], &[9; 32]);
        assert_eq!(unprotect(&wrapped).expect("unprotect").as_slice(), &[9; 32]);
        let mut tampered = wrapped;
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(unprotect(&tampered).is_err());
    }
}
