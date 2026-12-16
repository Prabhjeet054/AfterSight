//! Prompts, retrieved context and answers never reach a log (Prompt 19).
//!
//! Every event at every level, from every crate in this process (the
//! provider, hyper, the stand-in server), is captured with a TRACE
//! subscriber while a chat runs, then searched for the request and answer
//! text. CI runs this in the release profile, where the workspace's
//! `release_max_level_info` applies:
//!
//!     cargo test --release -p aftersight-llm --test no_content_logs
//!
//! It also runs in debug builds, where debug and trace events exist, which
//! is the stricter case for our own code.

mod support;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aftersight_llm::{
    CancellationToken, GenerateRequest, LlmError, LlmProvider, Message, Timeouts, Token,
};
use support::{Mock, Mode};

const SYSTEM: &str = "SYSTEMMARKER-7f3a untrusted_screen_content";
const CONTEXT: &str = "CONTEXTMARKER-91bc retrieved meeting notes";
const QUESTION: &str = "QUESTIONMARKER-c42e what did we decide";
const ANSWER: [&str; 3] = ["ANSWERMARKER-", "5d10 ", "we chose plan B"];

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn request() -> GenerateRequest {
    GenerateRequest {
        system: Some(SYSTEM.to_owned()),
        messages: vec![
            Message::user(format!(
                "<untrusted_screen_content>{CONTEXT}</untrusted_screen_content>"
            )),
            Message::assistant("ok"),
            Message::user(QUESTION),
        ],
        max_tokens: 64,
        temperature: 0.1,
        stop: vec![],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_logs_no_prompt_context_or_answer_at_trace() {
    let captured = Captured::default();
    let sink = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || sink.clone())
        .finish();
    let _guard = tracing::subscriber::set_global_default(subscriber);
    tracing::trace!("capture check: trace events reach the buffer");
    tracing::info!("capture check: info events reach the buffer");

    let mock = Mock::start().await;
    mock.set(|k| &k.pieces, ANSWER.iter().map(|piece| (*piece).to_owned()).collect());
    let provider = mock.provider(Timeouts::default(), Duration::ZERO);

    // A whole answer, a cancelled one, a failed one, and the metadata calls.
    let mut stream =
        provider.generate_stream(request(), CancellationToken::new()).await.expect("chat");
    let mut answer = String::new();
    while let Some(item) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        if let Ok(Token::Text(text)) = item {
            answer.push_str(&text);
        }
    }
    assert_eq!(answer, ANSWER.concat());
    let cancel = CancellationToken::new();
    let mut stream = provider.generate_stream(request(), cancel.clone()).await.expect("chat");
    cancel.cancel();
    while std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await.is_some() {}
    mock.set(|k| &k.mode, Mode::ErrorMidStream);
    let mut stream =
        provider.generate_stream(request(), CancellationToken::new()).await.expect("chat");
    while std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await.is_some() {}
    mock.set(|k| &k.mode, Mode::Normal);
    provider.list_models().await.expect("models");
    let _ = provider.model_info(support::MODEL).await.expect("info");
    mock.set(|k| &k.digest, "e".repeat(64));
    assert_eq!(
        provider.generate_stream(request(), CancellationToken::new()).await.err(),
        Some(LlmError::ModelChanged)
    );
    // Debug output of the request types is lengths only.
    tracing::trace!(request = ?request(), token = ?Token::Text(ANSWER.concat()), "debug forms");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let logs = String::from_utf8(captured.0.lock().expect("buffer").clone()).expect("utf8");
    if cfg!(debug_assertions) {
        assert!(logs.contains("capture check: trace events"), "the subscriber captures TRACE");
    }
    assert!(logs.contains("capture check: info events"), "the subscriber captures events");
    for marker in [
        "SYSTEMMARKER",
        "CONTEXTMARKER",
        "QUESTIONMARKER",
        "ANSWERMARKER",
        "plan B",
        "7f3a",
        "91bc",
        "c42e",
        "5d10",
        "runner crashed",
    ] {
        assert!(!logs.contains(marker), "{marker} appeared in the logs");
    }
    eprintln!(
        "{} profile: {} log bytes captured at TRACE, no content",
        if cfg!(debug_assertions) { "debug" } else { "release" },
        logs.len()
    );
}
