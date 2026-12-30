//! The compiled-component cache (ADR 0050 decision 6).
//!
//! An entry is wasmtime's serialized component, encrypted as ASM1 (content
//! type `lens-component`) with the lens's own key and bound to its lens id.
//! The file name is the SHA-256 of the lens id, the wasm's SHA-256, the
//! wasmtime version, the architecture and wasmtime's compatibility hash
//! (compiler settings and detected CPU features); the plaintext starts with
//! the wasm's SHA-256 again.
//!
//! Loading an entry:
//!
//! 1. ASM1 authenticates every chunk under the lens key and lens id. A file
//!    written by anyone without the key, or for another lens, fails here.
//! 2. The embedded wasm SHA-256 must equal the one being loaded. An entry
//!    whose source hash differs is deleted and never loaded.
//! 3. wasmtime's own checks (`Component::deserialize`): its version, the
//!    engine configuration and the CPU features. A mismatch is a miss.
//!
//! Any failure deletes the entry and recompiles from the wasm.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use aftersight_core::LensId;
use aftersight_crypto::{
    decrypt_lens_component_stream, encrypt_lens_component_to_file, LensKey, MediaKeyId,
};
use sha2::{Digest, Sha256};
use wasmtime::component::Component;

use crate::engine::LensEngine;
use crate::error::LensError;

const ENTRY_MAGIC: &[u8; 4] = b"ALC1";

/// Largest cache entry read back, bytes.
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;

/// SHA-256 of a component's bytes.
#[must_use]
pub fn wasm_sha256(wasm: &[u8]) -> [u8; 32] {
    Sha256::digest(wasm).into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

pub(crate) fn key_id(lens: LensId) -> MediaKeyId {
    let digest = Sha256::new()
        .chain_update(b"aftersight/lens-cache-key-id/v1\0")
        .chain_update(lens.as_raw().to_be_bytes())
        .finalize();
    let mut id = [0u8; MediaKeyId::LEN];
    id.copy_from_slice(&digest[..MediaKeyId::LEN]);
    MediaKeyId::new(id)
}

/// What a lookup did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheOutcome {
    /// A valid entry was loaded.
    Hit,
    /// No entry: compiled and stored.
    Miss,
    /// An entry was refused (tampered, wrong lens, other source hash, or
    /// wasmtime refused it), deleted, and the component recompiled.
    Rejected,
}

/// The cache directory. It must be private to the daemon (the data
/// directory's `cache/lenses`), though nothing in it is readable without the
/// lens keys.
#[derive(Clone, Debug)]
pub struct ComponentCache {
    dir: PathBuf,
}

impl ComponentCache {
    /// A cache in `dir`, created if missing.
    ///
    /// # Errors
    ///
    /// [`LensError::Cache`] when the directory cannot be created.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, LensError> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|_| LensError::Cache)?;
        Ok(Self { dir })
    }

    /// The entry's path for this lens's wasm on this engine.
    #[must_use]
    pub fn entry_path(&self, engine: &LensEngine, lens: LensId, wasm_sha: &[u8; 32]) -> PathBuf {
        let name = Sha256::new()
            .chain_update(b"aftersight/lens-cache/v1\0")
            .chain_update(lens.as_raw().to_be_bytes())
            .chain_update(wasm_sha)
            .chain_update(engine.compatibility_key())
            .finalize();
        self.dir.join(format!("{}.alc", hex(&name)))
    }

    /// Loads the compiled component, or compiles and stores it.
    ///
    /// # Errors
    ///
    /// The compile error when the wasm itself is refused. A cache that cannot
    /// be written is not an error: the component is returned uncached.
    pub fn load_or_compile(
        &self,
        engine: &LensEngine,
        lens: LensId,
        key: &LensKey,
        wasm: &[u8],
    ) -> Result<(Component, CacheOutcome), LensError> {
        let sha = wasm_sha256(wasm);
        let path = self.entry_path(engine, lens, &sha);
        let mut outcome = CacheOutcome::Miss;
        if path.exists() {
            if let Some(component) = read_entry(engine, lens, key, &sha, &path) {
                return Ok((component, CacheOutcome::Hit));
            }
            let _ = std::fs::remove_file(&path);
            outcome = CacheOutcome::Rejected;
        }
        let component = engine.compile(wasm)?;
        if let Ok(serialized) = component.serialize() {
            let mut plain = Vec::with_capacity(ENTRY_MAGIC.len() + sha.len() + serialized.len());
            plain.extend_from_slice(ENTRY_MAGIC);
            plain.extend_from_slice(&sha);
            plain.extend_from_slice(&serialized);
            if encrypt_lens_component_to_file(key, &key_id(lens), lens, plain.as_slice(), &path)
                .is_err()
            {
                let _ = std::fs::remove_file(&path);
            }
        }
        Ok((component, outcome))
    }
}

/// Decrypts, checks the source hash, then lets wasmtime check the rest.
fn read_entry(
    engine: &LensEngine,
    lens: LensId,
    key: &LensKey,
    wasm_sha: &[u8; 32],
    path: &Path,
) -> Option<Component> {
    let file = File::open(path).ok()?;
    let mut reader = decrypt_lens_component_stream(key, lens, file).ok()?;
    let mut plain = Vec::new();
    reader.by_ref().take(MAX_ENTRY_BYTES + 1).read_to_end(&mut plain).ok()?;
    if plain.len() as u64 > MAX_ENTRY_BYTES {
        return None;
    }
    let body = plain.strip_prefix(ENTRY_MAGIC.as_slice())?;
    let (source, serialized) = body.split_at_checked(wasm_sha.len())?;
    if source != wasm_sha {
        return None;
    }
    deserialize(engine, serialized)
}

/// The crate's one `unsafe` call (ADR 0050 "As built").
#[allow(unsafe_code)]
fn deserialize(engine: &LensEngine, serialized: &[u8]) -> Option<Component> {
    // SAFETY: `Component::deserialize` requires bytes produced by
    // `Component::serialize` on a compatible engine that nobody else could
    // have modified, because wasmtime trusts the machine code in them. These
    // bytes were produced by `Component::serialize` in `load_or_compile`, and
    // reached here only after ASM1 authenticated every chunk under this
    // lens's key and id (an attacker without the key cannot forge or edit an
    // entry) and the embedded source hash matched the wasm being loaded.
    // wasmtime itself then checks its version, the engine configuration and
    // the CPU features before using them.
    unsafe { Component::deserialize(engine.engine(), serialized) }.ok()
}
