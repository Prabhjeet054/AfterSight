//! Feed arbitrary bytes to the lens manifest parser. A panic, or an accepted
//! manifest that breaks its own bounds, is a crash.

#![no_main]

use libfuzzer_sys::fuzz_target;

use aftersight_lens::package::manifest::{Manifest, MAX_CAPABILITIES, MAX_TRIGGERS, NAME_MAX};

fuzz_target!(|data: &[u8]| {
    if let Ok(manifest) = Manifest::parse(data) {
        assert!(manifest.capabilities.len() <= MAX_CAPABILITIES);
        assert!(!manifest.triggers.is_empty() && manifest.triggers.len() <= MAX_TRIGGERS);
        assert!(manifest.name.chars().count() <= NAME_MAX);
        assert!(!manifest.to_json().is_empty());
    }
});
