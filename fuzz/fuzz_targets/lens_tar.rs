//! Feed arbitrary bytes to the lens package tar reader. A panic is a crash;
//! so is an accepted archive the writer would not reproduce byte for byte.

#![no_main]

use libfuzzer_sys::fuzz_target;

use aftersight_lens::package::tar;

fuzz_target!(|data: &[u8]| {
    if let Ok(entries) = tar::read(data) {
        assert_eq!(tar::write(&entries).expect("accepted entries rewrite"), data);
    }
});
