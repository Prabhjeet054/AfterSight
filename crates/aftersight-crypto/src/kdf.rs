//! HKDF-SHA256 from the master key. Salt is empty. Info is versioned.

use hkdf::Hkdf;
use sha2::Sha256;

use crate::class::KeyClass;
use crate::secret::{DerivedKey, MasterKey};

/// Derives a 32-byte key.
///
/// Info is `aftersight/v1/<class>/<context>`. For [`KeyClass::MediaSegment`] the
/// segment id is inserted as 8 big-endian bytes:
/// `aftersight/v1/media-segment/<id>/<context>`. The same master, class, and
/// context always produce the same key. A different class, segment id, or
/// context produces a different key.
pub fn derive_key(master: &MasterKey, class: KeyClass, context: &[u8]) -> DerivedKey {
    let info = info_bytes(class, context);
    let mut okm = zeroize::Zeroizing::new([0u8; 32]);
    master.with_key(|bytes| {
        let hkdf = Hkdf::<Sha256>::new(None, bytes);
        // 32 bytes is within HKDF-SHA256's limit of 255 * 32 bytes.
        hkdf.expand(&info, okm.as_mut()).expect("HKDF-SHA256 accepts a 32-byte output");
    });
    DerivedKey::from_bytes(*okm)
}

fn info_bytes(class: KeyClass, context: &[u8]) -> Vec<u8> {
    let mut info = Vec::with_capacity(48 + context.len());
    info.extend_from_slice(b"aftersight/v1/");
    info.extend_from_slice(class.label().as_bytes());
    info.push(b'/');
    if let Some(segment) = class.segment() {
        info.extend_from_slice(&segment.as_raw().to_be_bytes());
        info.push(b'/');
    }
    info.extend_from_slice(context);
    info
}
