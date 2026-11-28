//! XChaCha20-Poly1305 seal bound to the secret's name.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::rngs::OsRng;
use rand::TryRngCore;
use zeroize::Zeroize;

use aftersight_core::CoreError;

const VERSION: u8 = 1;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const PREFIX: &[u8] = b"aftersight/v1/secret-value/";

/// Seals `plaintext` so it opens only for `name`.
pub(crate) fn seal(key: &[u8; 32], name: &str, plaintext: &[u8]) -> Result<Vec<u8>, CoreError> {
    let nonce = random_nonce()?;
    let aad = aad(name);
    let ciphertext = encrypt(key, &nonce, &aad, plaintext, true)?;
    let mut out = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
    out.push(VERSION);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Opens a blob sealed for `name`. A swapped or edited blob fails.
pub(crate) fn open(key: &[u8; 32], name: &str, blob: &[u8]) -> Result<Vec<u8>, CoreError> {
    if blob.len() < 1 + NONCE_LEN + TAG_LEN || blob.first() != Some(&VERSION) {
        return Err(CoreError::integrity("secret value could not be opened"));
    }
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&blob[1..1 + NONCE_LEN]);
    let ciphertext = &blob[1 + NONCE_LEN..];
    let aad = aad(name);
    encrypt(key, &nonce, &aad, ciphertext, false)
}

fn aad(name: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(PREFIX.len() + name.len());
    out.extend_from_slice(PREFIX);
    out.extend_from_slice(name.as_bytes());
    out
}

fn random_nonce() -> Result<[u8; NONCE_LEN], CoreError> {
    let mut nonce = [0u8; NONCE_LEN];
    if OsRng.try_fill_bytes(&mut nonce).is_err() {
        nonce.zeroize();
        return Err(CoreError::crypto("the operating system random source failed"));
    }
    Ok(nonce)
}

fn encrypt(
    key: &[u8; 32],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    input: &[u8],
    sealing: bool,
) -> Result<Vec<u8>, CoreError> {
    let mut cipher_key = *key;
    let cipher = XChaCha20Poly1305::new_from_slice(&cipher_key)
        .map_err(|_| CoreError::crypto("secret seal key was rejected"))?;
    cipher_key.zeroize();
    let nonce = XNonce::from(*nonce);
    let payload = Payload { msg: input, aad };
    let result =
        if sealing { cipher.encrypt(&nonce, payload) } else { cipher.decrypt(&nonce, payload) };
    result.map_err(|_| CoreError::integrity("secret value could not be opened"))
}
