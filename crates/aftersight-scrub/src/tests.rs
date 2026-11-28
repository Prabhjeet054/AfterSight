//! Detector checks. Failures name the case, not a stored secret from the corpus.

use std::sync::Arc;

use proptest::prelude::*;

use aftersight_core::render_redacted_json_line;

use crate::{scrub, scrub_title, scrub_url, Label, ScrubLevel, ScrubRedactor, TITLE_MAX_CHARS};

const POSITIVES: &str = include_str!("../tests/corpus/positives.txt");
const NEGATIVES: &str = include_str!("../tests/corpus/negatives.txt");

/// Splits provider-token shapes in the committed corpus. See `tests/corpus/generate.py`.
const FIXTURE_GAP: &str = "~ ~";

fn cases(corpus: &str) -> Vec<String> {
    corpus
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.replace(FIXTURE_GAP, ""))
        .collect()
}

fn payload_absent(line: &str, level: ScrubLevel) -> bool {
    let (text, payload) = line.split_once('\t').unwrap_or((line, line));
    !scrub(text, level).text.contains(payload)
}

#[test]
fn corpus_meets_the_recall_and_false_positive_targets() {
    let positives = cases(POSITIVES);
    let negatives = cases(NEGATIVES);
    assert!(positives.len() >= 150, "positives {}", positives.len());
    assert!(negatives.len() >= 150, "negatives {}", negatives.len());

    let mut standard_hits = 0usize;
    for level in [ScrubLevel::Strict, ScrubLevel::Standard] {
        let misses: Vec<&str> = positives
            .iter()
            .map(String::as_str)
            .filter(|line| !payload_absent(line, level))
            .collect();
        let hits = positives.len() - misses.len();
        if level == ScrubLevel::Standard {
            standard_hits = hits;
        }
        let recall = hits as f64 / positives.len() as f64;
        println!(
            "{level:?} recall {hits}/{} = {recall:.4} misses: {}",
            positives.len(),
            if misses.is_empty() { "none".to_string() } else { misses.join(" | ") },
        );
        let required = if level == ScrubLevel::Strict { 0.99 } else { 0.97 };
        assert!(recall + f64::EPSILON >= required, "{level:?} recall {recall:.4}");
    }

    let false_positives: Vec<&str> = negatives
        .iter()
        .map(String::as_str)
        .filter(|line| scrub(line, ScrubLevel::Standard).text != *line)
        .collect();
    let rate = false_positives.len() as f64 / negatives.len() as f64;
    let precision = standard_hits as f64 / (standard_hits + false_positives.len()) as f64;
    println!(
        "standard false positives {}/{} = {rate:.4}: {}",
        false_positives.len(),
        negatives.len(),
        if false_positives.is_empty() { "none".to_string() } else { false_positives.join(" | ") },
    );
    println!(
        "standard precision {standard_hits}/{} = {precision:.4}",
        standard_hits + false_positives.len()
    );
    assert!(rate <= 0.03, "standard false positive rate {rate:.4}");
}

#[test]
fn visa_luhn_connection_url_pem_and_otp() {
    let visa = "4111 1111 1111 1111";
    let scrubbed = scrub(visa, ScrubLevel::Standard);
    assert!(scrubbed.text.contains("[REDACTED:CREDITCARD]"), "{}", scrubbed.text);
    assert!(!scrubbed.text.contains("4111"));
    assert_eq!(scrubbed.counts.get(&Label::CreditCard).copied(), Some(1));

    let invalid = "4111 1111 1111 1112";
    assert_eq!(scrub(invalid, ScrubLevel::Standard).text, invalid);
    assert!(scrub(invalid, ScrubLevel::Strict).text.contains("[REDACTED:CREDITCARD]"));

    let connection = concat!("postgres", "://u:p@host/db");
    let scrubbed = scrub(connection, ScrubLevel::Standard);
    assert!(scrubbed.text.contains("[REDACTED:CONNECTIONSTRING]"), "{}", scrubbed.text);
    assert!(!scrubbed.text.contains("u:p"));

    let url = scrub_url("https://x.com/a?token=abc&page=2");
    assert!(!url.contains("abc"), "{url}");
    assert!(url.contains("page=2"), "{url}");
    assert!(url.contains("token=[REDACTED]"), "{url}");
    assert!(!url.contains('#'));

    let mut pem = String::from(concat!("-----BEGIN ", "RSA PRIVATE KEY-----\n"));
    for _ in 0..28 {
        pem.push_str("FAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKE\n");
    }
    pem.push_str(concat!("-----END ", "RSA PRIVATE KEY-----\n"));
    assert_eq!(pem.lines().count(), 30);
    let scrubbed = scrub(&pem, ScrubLevel::Standard);
    assert!(scrubbed.text.contains("[REDACTED:PRIVATEKEY]"), "{}", scrubbed.text);
    assert!(!scrubbed.text.contains("FAKEFAKE"));
    assert!(!scrubbed.text.contains("BEGIN"));
    assert_eq!(scrubbed.redaction_count(), 1);

    let otp = "Your code is 482913";
    let scrubbed = scrub(otp, ScrubLevel::Standard);
    assert!(scrubbed.text.contains("[REDACTED:OTP]"), "{}", scrubbed.text);
    assert!(!scrubbed.text.contains("482913"));
}

#[test]
fn url_strips_userinfo_and_fragments() {
    let scrubbed = scrub_url(concat!("https", "://user:secret@host/a?token=abc&page=2#frag"));
    assert!(!scrubbed.contains("secret"), "{scrubbed}");
    assert!(!scrubbed.contains("user:"), "{scrubbed}");
    assert!(!scrubbed.contains("frag"), "{scrubbed}");
    assert!(scrubbed.contains("page=2"), "{scrubbed}");
    assert!(scrubbed.starts_with("https://host/"), "{scrubbed}");
}

#[test]
fn title_is_scrubbed_and_truncated() {
    let title = format!("password={}{}", "hunter2", "a".repeat(600));
    let scrubbed = scrub_title(&title);
    assert!(scrubbed.chars().count() <= TITLE_MAX_CHARS);
    assert!(!scrubbed.contains("hunter2"));
}

#[test]
fn overlapping_jwt_keeps_one_specific_label() {
    let jwt = concat!(
        "eyJ",
        "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.",
        "eyJ",
        "zdWIiOiJmYWtlIn0.ZmFrZXNpZ25hdHVyZWZha2VmYWtl"
    );
    let scrubbed = scrub(jwt, ScrubLevel::Standard);
    assert_eq!(scrubbed.spans.len(), 1);
    assert_eq!(scrubbed.spans[0].label, Label::Jwt);
    assert!(!scrubbed.text.contains("eyJ"));
}

#[test]
fn known_seed_phrase_is_redacted() {
    let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    let scrubbed = scrub(phrase, ScrubLevel::Standard);
    assert!(scrubbed.text.contains("[REDACTED:SEEDPHRASE]"), "{}", scrubbed.text);
    assert!(!scrubbed.text.contains("abandon"));
}

#[test]
fn glued_email_and_card_stay_redacted() {
    let raw = [
        74, 60, 64, 122, 109, 109, 109, 36, 109, 109, 194, 133, 10, 56, 56, 56, 56, 48, 56, 56, 56,
        56, 56, 46, 64, 122, 46, 109, 109, 122, 122, 46, 64, 122, 46, 109, 122, 46, 64, 122, 46,
        109, 105, 109, 109, 109, 125, 109, 194, 133, 10, 56, 56, 56, 56, 56, 56, 56, 46, 64, 122,
        46, 109, 109, 122, 122, 56, 56, 48, 56, 56, 56, 56, 56, 56, 56, 56, 56, 56, 56, 56, 56, 56,
        56,
    ];
    let text = String::from_utf8(raw.to_vec()).unwrap();
    for level in [ScrubLevel::Standard, ScrubLevel::Strict] {
        let once = scrub(&text, level);
        let twice = scrub(&once.text, level);
        assert_eq!(once.text, twice.text);
        assert!(!once.text.contains("@z.mmzz"), "{}", once.text);
    }
}

#[test]
fn marker_label_is_not_a_second_cue() {
    let raw = [
        100, 0, 0, 100, 0, 0, 0, 80, 119, 100, 39, 0, 0, 65, 10, 54, 54, 54, 54, 54, 54, 54, 54, 0,
        0, 0, 0, 80, 119, 100, 54, 10, 39, 54, 0, 0, 54, 65, 54, 54, 54, 54, 54, 0, 0, 0,
    ];
    let text = String::from_utf8(raw.to_vec()).unwrap();
    for level in [ScrubLevel::Standard, ScrubLevel::Strict] {
        let once = scrub(&text, level);
        let twice = scrub(&once.text, level);
        assert_eq!(once.text, twice.text);
    }
}

#[test]
fn unicode_does_not_panic_and_scrubbing_is_idempotent() {
    let samples = [
        "",
        "héllo",
        "密码 password=sëcret",
        "🔑",
        "a\u{0301}",
        "password=hunter2",
        "[REDACTED:PASSWORD]",
    ];
    for sample in samples {
        for level in [ScrubLevel::Standard, ScrubLevel::Strict] {
            let once = scrub(sample, level);
            let twice = scrub(&once.text, level);
            assert_eq!(once.text, twice.text, "{sample}");
        }
        let _ = scrub_url(sample);
        let title = scrub_title(sample);
        assert!(title.chars().count() <= TITLE_MAX_CHARS);
    }
}

#[test]
fn tracing_layer_redacts_an_openai_key() {
    let key = concat!("sk-proj-", "FAKESECRETFAKESECRETFAKE");
    let line = render_redacted_json_line(Arc::new(ScrubRedactor), || {
        tracing::info!("user saw {key}");
    });
    assert!(!line.contains(key), "{line}");
    assert!(line.contains("REDACTED"), "{line}");
}

#[test]
fn stopwords_are_sorted() {
    assert!(crate::context::stopwords_are_sorted());
    assert_eq!(scrub("the secret of the plan", ScrubLevel::Strict).text, "the secret of the plan");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn scrub_never_panics_and_is_idempotent(chars in proptest::collection::vec(any::<char>(), 0..96)) {
        let text: String = chars.into_iter().collect();
        for level in [ScrubLevel::Standard, ScrubLevel::Strict] {
            let once = scrub(&text, level);
            let twice = scrub(&once.text, level);
            prop_assert_eq!(once.text, twice.text);
        }
        let url = scrub_url(&text);
        prop_assert_eq!(url.clone(), scrub_url(&url));
        let title = scrub_title(&text);
        prop_assert!(title.chars().count() <= TITLE_MAX_CHARS);
        prop_assert_eq!(title.clone(), scrub_title(&title));
    }
}
