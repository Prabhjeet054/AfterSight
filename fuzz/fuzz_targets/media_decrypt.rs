//! Feed arbitrary bytes to the ASM1 parser and decrypt path.

#![no_main]

use std::io;

use libfuzzer_sys::fuzz_target;

use aftersight_core::FrameId;
use aftersight_crypto::{decrypt_stream, SegmentKey};

fuzz_target!(|data: &[u8]| {
    let key = SegmentKey::new([0x5a; 32]);
    let frame = FrameId::from_raw(1);
    let Ok(mut reader) = decrypt_stream(&key, frame, data) else {
        return;
    };
    let mut sink = io::sink();
    let _ = io::copy(&mut reader, &mut sink);
});
