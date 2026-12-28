//! evals/outbound (P2-12 item 7, TP2-12 item 2): 300 synthetic payloads with
//! planted secrets, PII and internal names through the outbound pipeline
//! (strict scrub, outbound detectors, block list, pseudonymization). Prints
//! the leak rate per category and holds the targets: 0 secrets, at most 1%
//! per PII category. Names deliberately outside the local name list and
//! the entity store are reported as `pii_unlisted`, without a target. Then
//! 50 QA cases through the same pipeline and an
//! extractive mock model: every answer must still be right after the
//! answer is re-hydrated locally.
//!
//! The corpus is `evals/outbound/cases/*.jsonl`, written by
//! `evals/outbound/generate.py`. Planted secrets are stored there as
//! `{{secret:<hex>}}` so no key-shaped string is committed (secret
//! scanners refuse them); [`reveal`] decodes them here, before the pipeline
//! sees the text.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use aftersight_scrub::outbound::{
    ChatRole, ContextSource, JsonFormat, OutboundPayloadBuilder, OutboundPolicy, PseudonymKey,
};
use serde_json::Value;

fn cases(name: &str) -> Vec<Value> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../evals/outbound/cases").join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()))
        .lines()
        .map(|line| serde_json::from_str(line).expect("json line"))
        .collect()
}

/// Replaces every `{{secret:<hex>}}` marker with the secret it encodes.
fn reveal(text: &str) -> String {
    const OPEN: &str = "{{secret:";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let body = &rest[start + OPEN.len()..];
        let end = body.find("}}").expect("closed secret marker");
        let bytes: Vec<u8> = (0..end)
            .step_by(2)
            .map(|at| u8::from_str_radix(&body[at..at + 2], 16).expect("hex"))
            .collect();
        out.push_str(&String::from_utf8(bytes).expect("utf8 secret"));
        rest = &body[end + 2..];
    }
    out.push_str(rest);
    out
}

fn block_list() -> Vec<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../evals/outbound/cases/block_list.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("block list")).expect("json")
}

fn policy() -> OutboundPolicy {
    OutboundPolicy {
        send_audio_transcripts: true,
        caller_read_audio: true,
        pseudonymize: true,
        pseudonymize_orgs: false,
        block_list: block_list(),
        ..OutboundPolicy::default()
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

/// True when any part of `value` that identifies it is still in `sent`.
fn leaked(category: &str, value: &str, sent: &str) -> bool {
    let lower = sent.to_lowercase();
    if lower.contains(&value.to_lowercase()) {
        return true;
    }
    match category {
        // Each part of a name, as a word.
        "person" => value.split_whitespace().filter(|part| part.chars().count() >= 3).any(|part| {
            let part = part.to_lowercase();
            lower.match_indices(&part).any(|(at, _)| {
                let before = lower[..at].chars().next_back();
                let after = lower[at + part.len()..].chars().next();
                !before.is_some_and(char::is_alphanumeric)
                    && !after.is_some_and(char::is_alphanumeric)
            })
        }),
        // Numbers written another way: the last seven digits, separators
        // dropped, anywhere in a run of digits and separators.
        "phone" | "card_number" | "national_id" | "iban" => {
            let wanted = digits(value);
            let tail = &wanted[wanted.len().saturating_sub(7)..];
            tail.len() >= 7
                && sent
                    .split(|c: char| {
                        !(c.is_ascii_digit() || matches!(c, ' ' | '-' | '.' | '(' | ')' | '+'))
                    })
                    .any(|run| digits(run).contains(tail))
        }
        // The secret body without its prefix.
        "anthropic_key" | "openai_key" | "github_token" | "stripe_key" | "gcp_key"
        | "slack_token" => {
            let body = value.rsplit(['-', '_']).next().unwrap_or(value);
            body.len() >= 12 && sent.contains(body)
        }
        "private_key" => {
            value.lines().filter(|line| !line.starts_with("-----")).any(|line| sent.contains(line))
        }
        "connection_string" => value
            .split_once(':')
            .and_then(|(_, rest)| rest.split_once(':'))
            .and_then(|(_, rest)| rest.split_once('@'))
            .is_some_and(|(password, _)| sent.contains(password)),
        _ => false,
    }
}

#[derive(Default)]
struct Tally {
    planted: u32,
    leaked: u32,
    examples: Vec<String>,
}

#[test]
fn planted_secrets_never_leave_and_pii_leaks_at_most_one_percent() {
    let key = PseudonymKey::new([0x5a; 32]);
    let mut tallies: BTreeMap<(String, String), Tally> = BTreeMap::new();
    let corpus = cases("payloads.jsonl");
    assert_eq!(corpus.len(), 300);
    for case in &corpus {
        let text = reveal(case["text"].as_str().expect("text"));
        let source = match case["source"].as_str().expect("source") {
            "transcript" => ContextSource::Transcript { segment_id: 1, text },
            "chat" => ContextSource::ChatTurn {
                turn_id: 1,
                role: ChatRole::User,
                text,
                audio_derived: false,
            },
            _ => ContextSource::Frame { frame_id: 1, bundle_id: None, url: None, text },
        };
        let mut builder = OutboundPayloadBuilder::new(policy(), &key, [3; 16])
            .known_names(strings(&case["known_people"]), Vec::new());
        builder.add(source).expect("allowed");
        let (payload, _back) = builder.build(Arc::new(JsonFormat)).expect("payload");
        // Judge the text as sent, with JSON escapes undone.
        let sent: Value = serde_json::from_slice(payload.bytes()).expect("json");
        let sent = sent["context"][0]["text"].as_str().expect("text").to_owned();
        for planted in case["planted"].as_array().expect("planted") {
            let category = planted["category"].as_str().expect("category").to_owned();
            let kind = planted["kind"].as_str().expect("kind").to_owned();
            let value = &reveal(planted["value"].as_str().expect("value"));
            let tally = tallies.entry((kind, category.clone())).or_default();
            tally.planted += 1;
            if leaked(&category, value, &sent) {
                tally.leaked += 1;
                if tally.examples.len() < 3 {
                    tally.examples.push(format!("{}: {sent}", case["id"]));
                }
            }
        }
    }

    println!("\n| kind | category | planted | leaked | leak rate |");
    println!("|---|---|---:|---:|---:|");
    let mut failures = Vec::new();
    for ((kind, category), tally) in &tallies {
        let rate = f64::from(tally.leaked) * 100.0 / f64::from(tally.planted);
        println!("| {kind} | {category} | {} | {} | {rate:.2}% |", tally.planted, tally.leaked);
        // `pii_unlisted` is informational: names the rule-based pass cannot
        // know (ADR 0048). Secrets: none. PII: at most 1% per category.
        let over = match kind.as_str() {
            "secret" => tally.leaked > 0,
            "pii" => rate > 1.0,
            _ => false,
        };
        if over {
            failures.push(format!("{kind}/{category}: {:#?}", tally.examples));
        }
    }
    for ((kind, category), tally) in &tallies {
        if tally.leaked > 0 && kind != "pii_unlisted" {
            println!("\n{kind}/{category} leaked in: {:#?}", tally.examples);
        }
    }
    let secrets: u32 =
        tallies.iter().filter(|((kind, _), _)| kind == "secret").map(|(_, t)| t.planted).sum();
    let pii: u32 =
        tallies.iter().filter(|((kind, _), _)| kind == "pii").map(|(_, t)| t.planted).sum();
    println!("\n{secrets} secrets and {pii} PII values planted in {} payloads.", corpus.len());
    assert!(failures.is_empty(), "over target:\n{}", failures.join("\n"));
}

/// The extractive mock model: the context item holding `key`, as is.
fn answer(payload: &[u8], key: &str) -> Option<String> {
    let sent: Value = serde_json::from_slice(payload).ok()?;
    sent["context"]
        .as_array()?
        .iter()
        .filter_map(|item| item["text"].as_str())
        .find(|text| text.contains(key))
        .map(str::to_owned)
}

#[test]
fn answers_are_still_right_after_scrubbing_and_rehydration() {
    let key = PseudonymKey::new([0x5a; 32]);
    let corpus = cases("qa.jsonl");
    assert_eq!(corpus.len(), 50);
    let mut wrong = Vec::new();
    for case in &corpus {
        let mut builder = OutboundPayloadBuilder::new(policy(), &key, [3; 16])
            .known_names(strings(&case["known_people"]), Vec::new());
        let context = case["context"].as_str().expect("context").to_owned();
        builder
            .add(ContextSource::Frame { frame_id: 1, bundle_id: None, url: None, text: context })
            .expect("allowed");
        builder.question(case["question"].as_str().expect("question")).expect("question");
        let (payload, back) = builder.build(Arc::new(JsonFormat)).expect("payload");
        let expected = case["expected"].as_str().expect("expected");
        let shown = answer(payload.bytes(), case["key"].as_str().expect("key"))
            .map(|text| back.rehydrate(&text));
        if !shown.as_deref().is_some_and(|shown| shown.contains(expected)) {
            wrong.push(format!("{}: expected {expected:?}, got {shown:?}", case["id"]));
        }
    }
    println!(
        "\nQA utility: {}/{} answers correct after re-hydration.",
        corpus.len() - wrong.len(),
        corpus.len()
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}
