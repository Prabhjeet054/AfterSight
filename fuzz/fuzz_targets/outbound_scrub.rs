//! Feed arbitrary input to the outbound pipeline (P2-12). A panic, a body
//! that is not the rendered items, a second pass that finds more to remove,
//! or a re-hydration that changes text it did not pseudonymize is a crash.
//!
//! The first byte picks the source kind and the policy; the rest is the text.

#![no_main]

use std::sync::Arc;

use aftersight_scrub::outbound::{
    ChatRole, ContextSource, JsonFormat, OutboundError, OutboundPayloadBuilder, OutboundPolicy,
    PseudonymKey,
};
use libfuzzer_sys::fuzz_target;

fn policy(flags: u8) -> OutboundPolicy {
    OutboundPolicy {
        send_audio_transcripts: true,
        caller_read_audio: true,
        pseudonymize: flags & 1 == 0,
        pseudonymize_orgs: flags & 2 != 0,
        block_list: vec!["Project Falcon".to_owned(), "c:\\".to_owned()],
        local_only_hosts: vec!["*.bank.example".to_owned()],
        ..OutboundPolicy::default()
    }
}

fn source(flags: u8, text: String) -> ContextSource {
    match (flags >> 2) % 4 {
        0 => ContextSource::Frame { frame_id: 1, bundle_id: None, url: None, text },
        1 => ContextSource::Transcript { segment_id: 1, text },
        2 => ContextSource::ChatTurn { turn_id: 1, role: ChatRole::User, text, audio_derived: false },
        _ => ContextSource::Entity { entity_id: 1, name: text, audio_derived: false },
    }
}

fn run(flags: u8, text: &str) -> Result<(String, String), OutboundError> {
    let key = PseudonymKey::new([7; 32]);
    // Every capitalized pair in the input is also a "known" name.
    let words: Vec<&str> = text.split_whitespace().take(64).collect();
    let known: Vec<String> = words
        .windows(2)
        .filter(|pair| pair.iter().all(|word| word.chars().next().is_some_and(char::is_uppercase)))
        .map(|pair| pair.join(" "))
        .collect();
    let mut builder = OutboundPayloadBuilder::new(policy(flags), &key, [1; 16]).known_names(known, Vec::new());
    builder.add(source(flags, text.to_owned()))?;
    let (payload, back) = builder.build(Arc::new(JsonFormat))?;
    let item = payload.items().next().expect("one item").text.clone();
    assert!(payload.text().contains(&{
        let mut escaped = String::new();
        aftersight_scrub::outbound::json_string(&mut escaped, &item);
        escaped
    }));
    // Re-hydrating text with no token in it changes nothing.
    if !item.contains("[PERSON_") && !item.contains("[EMAIL_") && !item.contains("[PHONE_") && !item.contains("[ORG_") {
        assert_eq!(back.rehydrate(&item), item);
    }
    let _ = back.rehydrate(text);
    Ok((item, payload.text().to_owned()))
}

fuzz_target!(|data: &[u8]| {
    let Some((&flags, rest)) = data.split_first() else {
        return;
    };
    let Ok(text) = std::str::from_utf8(rest) else {
        return;
    };
    let Ok((first, _)) = run(flags, text) else {
        return;
    };
    // A second pass over what would be sent finds nothing more to remove.
    if let Ok((second, _)) = run(flags | 1, &first) {
        assert_eq!(first, second, "a second pass changed the text");
    }
});
