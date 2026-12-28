use std::sync::Arc;

use super::{
    class, pseudonym_token, ChatRole, ContextSource, ItemId, JsonFormat, OutboundError,
    OutboundPayloadBuilder, OutboundPolicy, PseudonymKey, PseudonymKind,
};

/// One request's nonce, fixed so tokens are predictable in tests.
const NONCE: [u8; 16] = [4; 16];

fn key() -> Arc<PseudonymKey> {
    Arc::new(PseudonymKey::new([3; 32]))
}

fn policy() -> OutboundPolicy {
    OutboundPolicy {
        local_only_bundle_ids: vec!["com.1password.1password".to_owned()],
        local_only_hosts: vec!["*.bank.example".to_owned(), "health.example".to_owned()],
        send_audio_transcripts: false,
        caller_read_audio: false,
        pseudonymize: true,
        pseudonymize_orgs: false,
        block_list: vec!["Project Falcon".to_owned()],
    }
}

fn frame(id: i64, text: &str) -> ContextSource {
    ContextSource::Frame {
        frame_id: id,
        bundle_id: Some("com.apple.Notes".to_owned()),
        url: None,
        text: text.to_owned(),
    }
}

/// Testing P2-12 item 1: each refusal has its own stable code.
#[test]
fn refusals_have_stable_codes() {
    let mut builder = OutboundPayloadBuilder::new(policy(), &key(), NONCE);
    let cases = [
        (
            ContextSource::Frame {
                frame_id: 1,
                bundle_id: Some("COM.1password.1password".to_owned()),
                url: None,
                text: "vault".to_owned(),
            },
            OutboundError::LocalOnlyApp,
            "AS-OUTBOUND-001",
        ),
        (
            ContextSource::Frame {
                frame_id: 2,
                bundle_id: Some("com.apple.Safari".to_owned()),
                url: Some("https://user@login.Bank.example:443/accounts".to_owned()),
                text: "balance".to_owned(),
            },
            OutboundError::LocalOnlyHost,
            "AS-OUTBOUND-002",
        ),
        (
            ContextSource::Transcript { segment_id: 3, text: "we agreed".to_owned() },
            OutboundError::AudioNotAllowed,
            "AS-OUTBOUND-003",
        ),
        (
            ContextSource::Image { bytes: vec![0xff, 0xd8, 0xff] },
            OutboundError::Image,
            "AS-OUTBOUND-004",
        ),
        (ContextSource::Binary { bytes: vec![0; 8] }, OutboundError::Binary, "AS-OUTBOUND-005"),
        (
            ContextSource::Vector { values: vec![0.1; 384] },
            OutboundError::Vector,
            "AS-OUTBOUND-006",
        ),
        (frame(4, "data:image/png;base64,iVBORw0KGgo="), OutboundError::Image, "AS-OUTBOUND-004"),
        (frame(5, "\u{1}\u{2}\u{3}\u{4}x"), OutboundError::Binary, "AS-OUTBOUND-005"),
        (
            ContextSource::ChatTurn {
                turn_id: 6,
                role: ChatRole::Assistant,
                text: "per the call".to_owned(),
                audio_derived: true,
            },
            OutboundError::AudioNotAllowed,
            "AS-OUTBOUND-003",
        ),
        (
            ContextSource::Entity {
                entity_id: 7,
                name: "Spoken Name".to_owned(),
                audio_derived: true,
            },
            OutboundError::AudioNotAllowed,
            "AS-OUTBOUND-003",
        ),
    ];
    for (source, error, code) in cases {
        let shown = format!("{source:?}");
        assert_eq!(builder.add(source), Err(error), "{shown}");
        assert_eq!(error.code(), code);
    }
    // Exact host and subdomains of a *.pattern; a plain pattern is exact.
    let ok = ContextSource::Frame {
        frame_id: 8,
        bundle_id: None,
        url: Some("https://www.health.example.org/".to_owned()),
        text: "public page".to_owned(),
    };
    assert!(builder.add(ok).is_ok());
    assert!(builder
        .add(ContextSource::Frame {
            frame_id: 9,
            bundle_id: None,
            url: Some("https://bank.example".to_owned()),
            text: "x".to_owned()
        })
        .is_err());
}

#[test]
fn transcripts_need_both_the_setting_and_read_audio() {
    for (setting, scope, allowed) in
        [(false, false, false), (true, false, false), (false, true, false), (true, true, true)]
    {
        let mut policy = policy();
        policy.send_audio_transcripts = setting;
        policy.caller_read_audio = scope;
        let mut builder = OutboundPayloadBuilder::new(policy, &key(), NONCE);
        let result =
            builder.add(ContextSource::Transcript { segment_id: 1, text: "ok".to_owned() });
        assert_eq!(result.is_ok(), allowed, "{setting} {scope}");
    }
}

#[test]
fn everything_is_scrubbed_and_pseudonymized_before_rendering() {
    let mut builder = OutboundPayloadBuilder::new(policy(), &key(), NONCE)
        .known_names(vec!["Dana Whitfield".to_owned()], Vec::new());
    builder
        .add(frame(
            11,
            // The key is split so the source holds no key-shaped string.
            concat!(
                "Dana Whitfield <dana.whitfield@acme.example> +1 415 555 0101 at 221B Baker \
                 Street, key sk-",
                "ant-REDACTEDREDACTEDREDACTED0001, wiki at wiki.acme.corp 10.1.2.3, \
                 file /Users/dana/Desktop/plan.key about Project Falcon.",
            ),
        ))
        .unwrap();
    builder
        .add(frame(12, "Priya Raman owns ORB-1182; Priya will ship Friday. Whitfield agreed."))
        .unwrap();
    builder.question("What did Dana decide about the launch?").unwrap();
    let (payload, back) = builder.build(Arc::new(JsonFormat)).unwrap();
    let text = payload.text();
    for leaked in [
        "Dana",
        "Whitfield",
        "dana.whitfield",
        "415 555",
        "Baker",
        "sk-ant-",
        "wiki.acme.corp",
        "10.1.2.3",
        "/Users/dana",
        "Falcon",
        "Priya",
        "Raman",
    ] {
        assert!(!text.contains(leaked), "{leaked} in {text}");
    }
    for kept in [
        "ORB-1182",
        "ship Friday",
        "launch",
        "[REDACTED:ADDRESS]",
        "[REDACTED:BLOCKED]",
        "[REDACTED:USERPATH]",
    ] {
        assert!(text.contains(kept), "{kept} missing from {text}");
    }
    let dana = pseudonym_token(&key().for_request(&NONCE), PseudonymKind::Person, "Dana Whitfield");
    assert_eq!(
        text.matches(&dana).count(),
        3,
        "full name, last name, first name in the question: {text}"
    );
    assert!(text.contains("[EMAIL_") && text.contains("[PHONE_"));
    assert_eq!(payload.data_classes(), class::SCREEN_TEXT | class::CHAT_HISTORY);
    assert!(payload.redaction_count() >= 6, "{}", payload.redaction_count());
    assert_eq!(payload.pseudonym_count(), 4, "Dana, Priya, the email and the phone");
    assert_eq!(back.len(), 4);
    let answer = format!("{dana} decided to delay; ask [PERSON_1].");
    assert_eq!(back.rehydrate(&answer), "Dana Whitfield decided to delay; ask [PERSON_1].");
    assert!(!format!("{payload:?}").contains("ORB"), "Debug shows sizes only");
}

#[test]
fn pseudonymize_off_redacts_contacts_and_keeps_names() {
    let mut policy = policy();
    policy.pseudonymize = false;
    let mut builder = OutboundPayloadBuilder::new(policy, &key(), NONCE);
    builder.add(frame(1, "Priya Raman, priya@acme.example")).unwrap();
    let (payload, back) = builder.build(Arc::new(JsonFormat)).unwrap();
    assert!(payload.text().contains("Priya Raman") && payload.text().contains("[REDACTED:EMAIL]"));
    assert!(back.is_empty());
}

#[test]
fn the_same_name_in_five_items_is_one_token() {
    let mut builder = OutboundPayloadBuilder::new(policy(), &key(), NONCE);
    for id in 1..=5 {
        builder.add(frame(id, &format!("Item {id}: Ngozi Adeyemi signed off."))).unwrap();
    }
    let (payload, _) = builder.build(Arc::new(JsonFormat)).unwrap();
    let token = pseudonym_token(&key().for_request(&NONCE), PseudonymKind::Person, "Ngozi Adeyemi");
    assert_eq!(payload.text().matches(&token).count(), 5, "{}", payload.text());
    assert_eq!(payload.pseudonym_count(), 1);
}

#[test]
fn removing_an_item_re_renders_without_it() {
    let mut builder = OutboundPayloadBuilder::new(policy(), &key(), NONCE);
    let first = builder.add(frame(1, "alpha fact")).unwrap();
    let second = builder.add(frame(2, "beta fact")).unwrap();
    let (payload, _) = builder.build(Arc::new(JsonFormat)).unwrap();
    assert_eq!(
        payload.text(),
        r#"{"context":[{"item":1,"kind":"screen","text":"alpha fact"},{"item":2,"kind":"screen","text":"beta fact"}]}"#
    );
    let trimmed = payload.without(&[second]).unwrap();
    assert_eq!(trimmed.text(), r#"{"context":[{"item":1,"kind":"screen","text":"alpha fact"}]}"#);
    assert_ne!(trimmed.sha256(), payload.sha256());
    assert_eq!(trimmed.items().map(|item| item.id).collect::<Vec<_>>(), [first]);
    assert_eq!(trimmed.without(&[first]).unwrap_err(), OutboundError::Empty);
    assert_eq!(payload.without(&[ItemId(9)]).unwrap_err(), OutboundError::UnknownItem);
    assert!(
        !payload.text().contains("\"1\"") && !payload.text().contains("frame_id"),
        "no source ids are sent"
    );
}

/// Found by the `outbound_scrub` fuzz target: a multi-byte character across
/// byte 5 panicked the `data:` check.
#[test]
fn text_with_a_wide_character_near_the_start_is_accepted() {
    let mut builder = OutboundPayloadBuilder::new(policy(), &key(), NONCE);
    assert!(builder.add(frame(1, "p{\u{f39e}n tail")).is_ok());
    assert!(builder.add(frame(2, "abcd\u{e9}xyz")).is_ok());
    assert_eq!(builder.add(frame(3, "DATA:image/png;base64,AAAA")), Err(OutboundError::Image));
}

#[test]
fn an_empty_request_is_refused() {
    let builder = OutboundPayloadBuilder::new(policy(), &key(), NONCE);
    assert_eq!(builder.build(Arc::new(JsonFormat)).unwrap_err(), OutboundError::Empty);
}

#[test]
fn json_escapes_control_and_separator_characters() {
    let mut builder = OutboundPayloadBuilder::new(policy(), &key(), NONCE);
    builder.add(frame(1, "quote \" back \\ line\nsep\u{2028}end")).unwrap();
    let (payload, _) = builder.build(Arc::new(JsonFormat)).unwrap();
    assert!(
        payload.text().contains(r#"quote \" back \\ line\nsep\u2028end"#),
        "{}",
        payload.text()
    );
}

/// Testing P2-12 item 3: 10,000 random pairs of different names never share
/// a token (per pair the chance is 10^-8), and inside one request a
/// collision is resolved, so all 3,000 names there get distinct tokens.
#[test]
fn different_names_never_share_a_token() {
    let key = key();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..10_000 {
        let a = format!("Given{} Family{}", next() % 1_000_000, next() % 1_000_000);
        let b = format!("Given{} Family{}", next() % 1_000_000, next() % 1_000_000);
        if super::normalize(PseudonymKind::Person, &a)
            == super::normalize(PseudonymKind::Person, &b)
        {
            continue;
        }
        assert_ne!(
            pseudonym_token(&key, PseudonymKind::Person, &a),
            pseudonym_token(&key, PseudonymKind::Person, &b),
            "{a} / {b}"
        );
    }
    let mut builder = OutboundPayloadBuilder::new(policy(), &key, NONCE);
    let names: Vec<String> = (0..3_000).map(|index| format!("Zq{index} Xv{index}")).collect();
    let builder_names = names.clone();
    builder = builder.known_names(builder_names, Vec::new());
    builder.add(frame(1, &names.join(", "))).unwrap();
    let (payload, back) = builder.build(Arc::new(JsonFormat)).unwrap();
    assert_eq!(payload.pseudonym_count(), 3_000);
    assert_eq!(back.len(), 3_000);
}
