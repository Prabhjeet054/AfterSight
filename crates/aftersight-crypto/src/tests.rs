//! Key hierarchy checks. Key bytes stay inside `with_key` and are zeroized on drop.

use std::collections::{HashMap, HashSet};

use aftersight_core::{CoreError, SegmentId};
use proptest::prelude::*;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::{
    derive_key as try_derive_key, key_check_value, rewrap_audio_segment_key, rewrap_segment_key,
    unwrap_audio_segment_key, unwrap_segment_key, verify_key_check, wrap_audio_segment_key,
    wrap_segment_key, CryptoError, DerivedKey, InMemoryStore, KeyCheckFailure, KeyClass, KeyStore,
    MasterKey, ReservedClass, SegmentKey,
};

/// Derives a key for a class that is not reserved.
fn derive_key(master: &MasterKey, class: KeyClass, context: &[u8]) -> DerivedKey {
    match try_derive_key(master, class, context) {
        Ok(key) => key,
        Err(err) => panic!("{err}"),
    }
}

fn master_bytes(key: &MasterKey) -> [u8; 32] {
    key.with_key(|bytes| *bytes)
}

fn derived_bytes(key: &DerivedKey) -> [u8; 32] {
    key.with_key(|bytes| *bytes)
}

fn segment_bytes(key: &SegmentKey) -> [u8; 32] {
    key.with_key(|bytes| *bytes)
}

fn fixed_master(byte: u8) -> MasterKey {
    MasterKey::from_bytes([byte; 32])
}

fn must<T>(result: Result<T, CoreError>) -> T {
    match result {
        Ok(value) => value,
        Err(err) => panic!("{}: {}", err.code(), err.message()),
    }
}

#[test]
fn derivation_is_deterministic_and_changes_with_class_and_context() {
    let master = fixed_master(4);
    let db = derive_key(&master, KeyClass::Db, b"");
    let again = derive_key(&master, KeyClass::Db, b"");
    assert_eq!(derived_bytes(&db), derived_bytes(&again));

    let secrets = derive_key(&master, KeyClass::Secrets, b"");
    let audit = derive_key(&master, KeyClass::Audit, b"");
    let token = derive_key(&master, KeyClass::TokenHmac, b"");
    let media = derive_key(&master, KeyClass::MediaRoot, b"");
    let with_context = derive_key(&master, KeyClass::Db, b"tenant");
    let other_master = derive_key(&fixed_master(5), KeyClass::Db, b"");
    let mut distinct = HashSet::new();
    for key in [&db, &secrets, &audit, &token, &media, &with_context, &other_master] {
        assert!(distinct.insert(derived_bytes(key)));
    }
}

#[test]
fn a_thousand_random_segment_ids_do_not_collide() {
    let master = fixed_master(9);
    let mut rng = StdRng::seed_from_u64(0xA5A5_5A5A_1234_5678);
    let mut ids = HashSet::new();
    while ids.len() < 1000 {
        ids.insert(rng.random::<i64>());
    }
    let mut keys = HashMap::new();
    for id in ids {
        let derived = derive_key(&master, KeyClass::MediaSegment(SegmentId::from_raw(id)), b"seg");
        let bytes = derived_bytes(&derived);
        assert!(keys.insert(id, bytes).is_none());
    }
    let unique: HashSet<_> = keys.values().copied().collect();
    assert_eq!(unique.len(), 1000);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]
    #[test]
    fn different_segment_ids_derive_different_keys(left in any::<i64>(), right in any::<i64>()) {
        prop_assume!(left != right);
        let master = fixed_master(3);
        let a = derive_key(&master, KeyClass::MediaSegment(SegmentId::from_raw(left)), b"");
        let b = derive_key(&master, KeyClass::MediaSegment(SegmentId::from_raw(right)), b"");
        prop_assert_ne!(derived_bytes(&a), derived_bytes(&b));
    }
}

#[test]
fn wrapped_segment_key_round_trips_and_rejects_a_different_root() {
    let segment = SegmentId::from_raw(42);
    let root = derive_key(&fixed_master(1), KeyClass::MediaRoot, b"");
    let other = derive_key(&fixed_master(2), KeyClass::MediaRoot, b"");
    let (segment_key, wrapped) = must(wrap_segment_key(&root, segment));
    let opened = must(unwrap_segment_key(&root, segment, &wrapped));
    assert_eq!(segment_bytes(&segment_key), segment_bytes(&opened));
    let Err(wrong) = unwrap_segment_key(&other, segment, &wrapped) else {
        panic!("a different media root opened the segment key");
    };
    assert_eq!(wrong.message(), "wrapped segment key could not be opened");
    let Err(moved) = unwrap_segment_key(&root, SegmentId::from_raw(43), &wrapped) else {
        panic!("the wrapped key opened for a different segment");
    };
    assert_eq!(moved.message(), "wrapped segment key could not be opened");

    let rewrapped = must(rewrap_segment_key(&root, &other, segment, &wrapped));
    let after = must(unwrap_segment_key(&other, segment, &rewrapped));
    assert_eq!(segment_bytes(&segment_key), segment_bytes(&after));
    assert!(unwrap_segment_key(&root, segment, &rewrapped).is_err());
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Phase 0 keys for master `[0x5A; 32]`, recorded by running the v0.1.0 code
/// (commit 7a8144f, the last change to this crate before Phase 1) and checked
/// against an independent HKDF-SHA256 (RFC 5869, empty salt) over the
/// documented info strings.
/// If any value changes, every v0.1.0 database, media file, token hash, and
/// audit chain becomes unreadable. Never update these values to make a test pass.
#[test]
fn phase_0_key_classes_derive_byte_identical_keys() {
    let master = fixed_master(0x5A);
    let golden: [(KeyClass, &[u8], &str); 7] = [
        (KeyClass::Db, b"", "71c963cfb22ae4ef39c6a80a7f9ad38f60c5d615b2d94b5726125815ec729261"),
        (
            KeyClass::MediaRoot,
            b"",
            "c20a887bca516961f5a6da58fa7a235425e0f1d19f8b764f76dd2e2441d3fbea",
        ),
        (
            KeyClass::MediaSegment(SegmentId::from_raw(7)),
            b"seg",
            "2b7561c75fd4c401fe0813036ed818c8293dde8824152dd45e270ccd3fcc412b",
        ),
        (
            KeyClass::Secrets,
            b"",
            "5687da27d2cc86a182ad8f3b066ad102bfc9926dec297c81d259290740180396",
        ),
        (
            KeyClass::TokenHmac,
            b"",
            "40287e3f09d67fa635c78558532d4a7378446471007e52a5a26e740cc4085de2",
        ),
        (KeyClass::Audit, b"", "5bac4473bb0d22a4b4fe85477e61aaf464d1520bc1cd1c2b3facaa371185c5de"),
        (
            KeyClass::Db,
            b"tenant",
            "cfcaa57309400830ca0b1e87f3395756715a4d632018aee9f89606037863a266",
        ),
    ];
    for (class, context, expected) in golden {
        let derived = derive_key(&master, class, context);
        assert_eq!(hex(&derived_bytes(&derived)), expected, "class {}", class.label());
    }
}

#[test]
fn reserved_classes_derive_nothing() {
    let master = fixed_master(1);
    let Err(sync) = try_derive_key(&master, KeyClass::SyncRoot, b"") else {
        panic!("SyncRoot derived a key");
    };
    assert_eq!(sync, CryptoError::Reserved(ReservedClass::SyncRoot));
    let Err(lens) = try_derive_key(&master, KeyClass::Lens, b"ctx") else {
        panic!("Lens derived a key");
    };
    assert_eq!(lens, CryptoError::Reserved(ReservedClass::Lens));
    let core: CoreError = lens.into();
    assert_eq!(core.kind(), aftersight_core::ErrorKind::Crypto);
    assert_eq!(core.message(), "key class is reserved for a later phase");
}

#[test]
fn audio_classes_are_distinct_from_every_phase_0_class() {
    let master = fixed_master(4);
    let audio_root = derived_bytes(&derive_key(&master, KeyClass::AudioRoot, b""));
    for class in
        [KeyClass::Db, KeyClass::MediaRoot, KeyClass::Secrets, KeyClass::TokenHmac, KeyClass::Audit]
    {
        assert_ne!(audio_root, derived_bytes(&derive_key(&master, class, b"")));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]
    #[test]
    fn audio_segment_keys_differ_from_media_segment_keys(id in any::<i64>(), other in any::<i64>()) {
        let master = fixed_master(6);
        let segment = SegmentId::from_raw(id);
        let audio = derived_bytes(&derive_key(&master, KeyClass::AudioSegment(segment), b""));
        let media = derived_bytes(&derive_key(&master, KeyClass::MediaSegment(segment), b""));
        prop_assert_ne!(audio, media);
        prop_assume!(id != other);
        let audio_other = derive_key(&master, KeyClass::AudioSegment(SegmentId::from_raw(other)), b"");
        prop_assert_ne!(audio, derived_bytes(&audio_other));
    }
}

#[test]
fn a_thousand_segment_ids_give_no_audio_media_collision() {
    let master = fixed_master(10);
    let mut rng = StdRng::seed_from_u64(0x0A0D_10AA);
    let mut seen = HashSet::new();
    for _ in 0..1000 {
        let segment = SegmentId::from_raw(rng.random::<i64>());
        assert!(seen.insert(derived_bytes(&derive_key(
            &master,
            KeyClass::AudioSegment(segment),
            b""
        ))));
        assert!(seen.insert(derived_bytes(&derive_key(
            &master,
            KeyClass::MediaSegment(segment),
            b""
        ))));
    }
    assert_eq!(seen.len(), 2000);
}

#[test]
fn wrapped_audio_keys_round_trip_and_never_open_as_media() {
    let master = fixed_master(1);
    let segment = SegmentId::from_raw(42);
    let audio_root = derive_key(&master, KeyClass::AudioRoot, b"");
    let media_root = derive_key(&master, KeyClass::MediaRoot, b"");
    let (segment_key, wrapped) = must(wrap_audio_segment_key(&audio_root, segment));
    let opened = must(unwrap_audio_segment_key(&audio_root, segment, &wrapped));
    assert_eq!(segment_bytes(&segment_key), segment_bytes(&opened));

    // Wrong root, wrong segment, and the screen-media domain all fail.
    assert!(unwrap_audio_segment_key(&media_root, segment, &wrapped).is_err());
    assert!(unwrap_audio_segment_key(&audio_root, SegmentId::from_raw(43), &wrapped).is_err());
    assert!(unwrap_segment_key(&audio_root, segment, &wrapped).is_err());
    // A screen key wrapped under the same root bytes does not open as audio.
    let (_, media_wrapped) = must(wrap_segment_key(&audio_root, segment));
    assert!(unwrap_audio_segment_key(&audio_root, segment, &media_wrapped).is_err());

    let next_root = derive_key(&fixed_master(2), KeyClass::AudioRoot, b"");
    let rewrapped = must(rewrap_audio_segment_key(&audio_root, &next_root, segment, &wrapped));
    let after = must(unwrap_audio_segment_key(&next_root, segment, &rewrapped));
    assert_eq!(segment_bytes(&segment_key), segment_bytes(&after));
    assert!(unwrap_audio_segment_key(&audio_root, segment, &rewrapped).is_err());
}

#[test]
fn key_check_detects_a_wrong_master_key() {
    let master = fixed_master(8);
    let check = key_check_value(&master);
    assert!(verify_key_check(&master, check.as_bytes()).is_ok());
    let wrong = verify_key_check(&fixed_master(9), check.as_bytes()).unwrap_err();
    assert_eq!(wrong, KeyCheckFailure::WrongKey);
    assert_eq!(wrong.error().message(), "master key does not match the stored data");
    let corrupt = verify_key_check(&master, &check.as_bytes()[..16]).unwrap_err();
    assert_eq!(corrupt, KeyCheckFailure::CorruptData);
    assert_eq!(corrupt.error().message(), "stored key check is corrupt");
}

#[test]
fn memory_store_rotates_without_replacing_the_current_key_early() {
    let store = InMemoryStore::new();
    let first = must(store.load_or_create_master());
    let loaded = must(store.load_or_create_master());
    assert_eq!(master_bytes(&first), master_bytes(&loaded));

    let rotation = must(store.rotate_master());
    assert_eq!(master_bytes(rotation.previous()), master_bytes(&first));
    assert_ne!(master_bytes(rotation.next()), master_bytes(&first));
    let Err(blocked) = store.load_or_create_master() else {
        panic!("load created or returned a key during rotation");
    };
    assert_eq!(blocked.message(), "key rotation is incomplete");
    assert_ne!(
        key_check_value(rotation.previous()).as_bytes(),
        key_check_value(rotation.next()).as_bytes()
    );

    must(store.commit_rotation());
    let current = must(store.load_or_create_master());
    assert_eq!(master_bytes(&current), master_bytes(rotation.next()));
    must(store.destroy_master());
    let created = must(store.load_or_create_master());
    assert_ne!(master_bytes(&created), master_bytes(&current));
}

#[test]
fn dropping_a_master_key_zeroes_its_bytes() {
    let key = MasterKey::from_bytes([0x5A; 32]);
    let raw = Box::into_raw(Box::new(key));
    unsafe {
        // SAFETY: Test-only. `raw` is the unique heap allocation from `Box::into_raw`.
        // `drop_in_place` runs `MasterKey`'s destructor, which zeroizes the 32 key
        // bytes, and does not free the allocation. The read checks those bytes.
        // `dealloc` frees that same allocation once, after the read.
        std::ptr::drop_in_place(raw);
        let bytes = std::slice::from_raw_parts(raw.cast::<u8>(), 32);
        assert_eq!(bytes, &[0u8; 32]);
        std::alloc::dealloc(raw.cast::<u8>(), std::alloc::Layout::new::<MasterKey>());
    }
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "creates and deletes the login-keychain item com.aftersight.master"]
fn keychain_item_is_created_loaded_and_not_synchronizable() {
    use std::process::Command;

    use crate::{MacKeychainStore, MASTER_KEY_SERVICE};

    let store = MacKeychainStore::new();
    let probe = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", MASTER_KEY_SERVICE])
        .output()
        .unwrap();
    assert!(!probe.status.success(), "refusing to replace an existing master key item");

    let created = must(store.load_or_create_master());
    let loaded = must(store.load_or_create_master());
    let cleanup = scopeguard_destroy(&store);
    assert_eq!(master_bytes(&created), master_bytes(&loaded));

    let found = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", MASTER_KEY_SERVICE])
        .output()
        .unwrap();
    assert!(found.status.success());
    let listing = format!(
        "{}{}",
        String::from_utf8_lossy(&found.stdout),
        String::from_utf8_lossy(&found.stderr)
    );
    assert!(listing.contains(MASTER_KEY_SERVICE));
    // The login keychain is the file keychain. iCloud Keychain items live in a
    // different store, and `find-generic-password` does not print a sync flag
    // for a file-keychain item. The item is written with synchronizable false
    // and WhenUnlockedThisDeviceOnly.
    assert!(listing.contains("login.keychain"), "keychain listing was {listing}");
    assert!(!listing.to_ascii_lowercase().contains("icloud"), "keychain listing was {listing}");
    drop(cleanup);
    let after = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", MASTER_KEY_SERVICE])
        .output()
        .unwrap();
    assert!(!after.status.success());
}

#[cfg(target_os = "macos")]
fn scopeguard_destroy(store: &crate::MacKeychainStore) -> impl Drop {
    let _ = store;
    KeychainCleanup
}

#[cfg(target_os = "macos")]
struct KeychainCleanup;

#[cfg(target_os = "macos")]
impl Drop for KeychainCleanup {
    fn drop(&mut self) {
        let _ = crate::MacKeychainStore::new().destroy_master();
    }
}
