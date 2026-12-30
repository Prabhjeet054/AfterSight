//! Open arbitrary bytes as an unsigned lens package (tar, manifest, README,
//! icon re-encoding). A panic is a crash.

#![no_main]

use libfuzzer_sys::fuzz_target;

use aftersight_lens::VerifiedPackage;

fuzz_target!(|data: &[u8]| {
    let host = semver::Version::new(0, 3, 0);
    let _ = VerifiedPackage::open(data, &[], true, &host);
});
