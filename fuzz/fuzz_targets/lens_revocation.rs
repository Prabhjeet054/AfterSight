//! Feed arbitrary bytes to the revocation-list reader with a fixed key. A
//! panic is a crash.

#![no_main]

use libfuzzer_sys::fuzz_target;

use aftersight_lens::{PublisherKey, RevocationList};

fuzz_target!(|data: &[u8]| {
    // The Ed25519 base point: a valid, not weak, public key.
    let key = PublisherKey::from_hex("5866666666666666666666666666666666666666666666666666666666666666")
        .expect("valid key");
    let _ = RevocationList::verify(data, &key);
});
