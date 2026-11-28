//! Feed arbitrary UTF-8 to the scrubber. A panic or a broken second pass is a crash.

#![no_main]

use libfuzzer_sys::fuzz_target;

use aftersight_scrub::{scrub, scrub_title, scrub_url, ScrubLevel};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    for level in [ScrubLevel::Standard, ScrubLevel::Strict] {
        let once = scrub(text, level);
        let twice = scrub(&once.text, level);
        assert_eq!(once.text, twice.text);
    }
    let url = scrub_url(text);
    assert_eq!(url, scrub_url(&url));
    let title = scrub_title(text);
    assert!(title.chars().count() <= 512);
    assert_eq!(title, scrub_title(&title));
});
