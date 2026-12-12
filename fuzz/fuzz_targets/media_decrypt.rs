//! Feed arbitrary bytes to the ASM1 parser and decrypt paths.
//!
//! Covers version 1 and version 2 headers, both content types, and the
//! content-type check. The first input byte picks the object the caller
//! expects; the rest is the file.

#![no_main]

use std::io;

use libfuzzer_sys::fuzz_target;

use aftersight_core::{AudioChunkId, FrameId};
use aftersight_crypto::{decrypt_media_stream, parse_header, MediaObject, SegmentKey};

fuzz_target!(|data: &[u8]| {
    let Some((&selector, file)) = data.split_first() else {
        return;
    };
    let object = if selector & 1 == 0 {
        MediaObject::Frame(FrameId::from_raw(1))
    } else {
        MediaObject::AudioChunk(AudioChunkId::from_raw(1))
    };
    let _ = parse_header(file);
    let key = SegmentKey::new([0x5a; 32]);
    let Ok(mut reader) = decrypt_media_stream(&key, object, file) else {
        return;
    };
    let mut sink = io::sink();
    let _ = io::copy(&mut reader, &mut sink);
});
