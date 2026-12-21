//! Capture conformance suite (ADR 0041) against the mocks. Each OS backend
//! runs the same `aftersight_capture::conformance` checks in its own crate,
//! on its OS, with a dev-dependency on the `conformance` feature.

use std::sync::Arc;
use std::time::Duration;

use aftersight_capture::conformance::{
    ocr_engine, privacy_gate, screen_source, text_source, text_source_secure_field, trigger_source,
};
use aftersight_capture::{
    AxSnapshot, MockOcr, MockScreen, MockText, MockTriggers, ScreenSource, Trigger, TriggerKind,
};

fn front(text_nodes: Vec<String>, secure: bool) -> AxSnapshot {
    AxSnapshot {
        bundle_id: "com.example.Notes".to_owned(),
        app_name: "Notes".to_owned(),
        window_title: None,
        url: None,
        text_nodes,
        contains_secure_field: secure,
        is_private_window: false,
        truncated: false,
    }
}

#[test]
fn the_mock_screen_meets_the_contract() {
    screen_source(&MockScreen::new(1, 64, 48, 20));
}

#[test]
fn the_mock_text_source_meets_the_contract() {
    text_source(&MockText::new(front(vec!["hello".to_owned()], false)));
    text_source_secure_field(&MockText::new(front(Vec::new(), true)), "hunter2-canary");
}

#[test]
fn the_mock_ocr_meets_the_contract() {
    ocr_engine(&MockOcr::new(Vec::new(), Duration::ZERO));
}

#[test]
fn the_mock_triggers_meet_the_contract() {
    trigger_source(&MockTriggers::new(vec![Trigger::all(TriggerKind::Manual, 1)]));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_privacy_gate_holds_over_the_mock_screen() {
    privacy_gate(Arc::new(MockScreen::new(1, 64, 48, 20)) as Arc<dyn ScreenSource>).await;
}

// The checks have teeth: a backend that breaks a rule fails them.

#[test]
#[should_panic(expected = "after its deadline")]
fn a_screen_that_overruns_its_deadline_fails() {
    let screen = MockScreen::new(1, 64, 48, 20);
    screen.set_delay(Duration::from_secs(4));
    screen_source(&screen);
}

#[test]
#[should_panic(expected = "a password field's value was read")]
fn a_text_source_that_reads_a_password_fails() {
    let leaky = MockText::new(front(vec!["hunter2-canary".to_owned()], true));
    text_source_secure_field(&leaky, "hunter2-canary");
}

#[test]
#[should_panic(expected = "was not flagged")]
fn a_text_source_that_hides_a_secure_field_fails() {
    text_source_secure_field(&MockText::new(front(Vec::new(), false)), "hunter2-canary");
}

#[test]
#[should_panic(expected = "after its deadline")]
fn an_ocr_engine_that_overruns_its_deadline_fails() {
    ocr_engine(&MockOcr::new(Vec::new(), Duration::from_secs(4)));
}
