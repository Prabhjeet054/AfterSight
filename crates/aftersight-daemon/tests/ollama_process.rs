//! The fake-Ollama defence with the real macOS port-owner probe (Prompt 19,
//! ADR 0027, T39). The daemon is where the probe (`aftersight-capture-macos`)
//! meets the check (`aftersight-llm`).
#![cfg(target_os = "macos")]

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_capture_macos::MacPortOwnerProbe;
use aftersight_llm::{
    CancellationToken, GenerateRequest, ListenerCheck, LlmError, LlmProvider, Message,
    OllamaConfig, OllamaProcessCheck, OllamaProvider, PinnedModel, Timeouts, Token,
    DIGEST_CHECK_TTL,
};

fn check() -> OllamaProcessCheck {
    OllamaProcessCheck::new(Arc::new(MacPortOwnerProbe))
}

/// A program that is not Ollama listening on a loopback port (this test
/// process, unsigned) is refused with a reason naming the program.
#[test]
fn a_fake_ollama_listener_is_refused() {
    let fake = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = fake.local_addr().expect("addr");
    let refused = check().verify(addr);
    let Err(LlmError::NotOllama(why)) = refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert!(why.contains("not the ollama binary inside Ollama.app"), "{why}");
    let exe = std::env::current_exe().expect("exe");
    let name = exe.file_name().expect("name").to_string_lossy().into_owned();
    assert!(why.contains(&name), "the reason names the program: {why}");
}

/// The real port: a non-Ollama process (this unsigned test binary) bound to
/// 127.0.0.1:11434 is refused, through the provider with its default URL.
/// Needs 11434 free (Ollama stopped). Run with
///
///     cargo test -p aftersight-daemon --test ollama_process -- --ignored fake_on_11434
#[tokio::test]
#[ignore = "binds 127.0.0.1:11434; Ollama must not be running"]
async fn a_fake_ollama_on_11434_is_refused() {
    let fake = tokio::net::TcpListener::bind("127.0.0.1:11434").await.expect("11434 is free");
    let refused = check().verify(fake.local_addr().expect("addr"));
    assert!(
        matches!(&refused, Err(LlmError::NotOllama(why)) if why.contains("not the ollama binary")),
        "{refused:?}"
    );
    let provider = OllamaProvider::new(
        OllamaConfig {
            url: aftersight_config::DEFAULT_OLLAMA_URL.to_owned(),
            pinned: Some(PinnedModel { name: "m:latest".to_owned(), digest: "a".repeat(64) }),
            timeouts: Timeouts::default(),
            digest_ttl: DIGEST_CHECK_TTL,
        },
        Arc::new(check()),
    )
    .expect("loopback");
    let request = GenerateRequest {
        system: None,
        messages: vec![Message::user("secret question")],
        max_tokens: 8,
        temperature: 0.0,
        stop: vec![],
        context_tokens: None,
    };
    let started = provider.generate_stream(request, CancellationToken::new()).await;
    let Err(LlmError::NotOllama(why)) = started else { panic!("not refused") };
    eprintln!("refused: {why}");
    let accepted = tokio::time::timeout(Duration::from_millis(200), fake.accept()).await;
    assert!(accepted.is_err(), "the fake on 11434 received a connection");
}

#[test]
fn nobody_listening_is_refused() {
    let addr = {
        let gone = TcpListener::bind("127.0.0.1:0").expect("bind");
        gone.local_addr().expect("addr")
    };
    assert!(matches!(check().verify(addr), Err(LlmError::NotOllama(_))));
}

/// The same refusal through the provider: nothing is sent to the fake.
#[tokio::test]
async fn the_provider_sends_nothing_to_a_fake_ollama() {
    let fake = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = fake.local_addr().expect("addr");
    let provider = OllamaProvider::new(
        OllamaConfig {
            url: format!("http://{addr}"),
            pinned: Some(PinnedModel { name: "m:latest".to_owned(), digest: "a".repeat(64) }),
            timeouts: Timeouts::default(),
            digest_ttl: DIGEST_CHECK_TTL,
        },
        Arc::new(check()),
    )
    .expect("loopback");
    let request = GenerateRequest {
        system: None,
        messages: vec![Message::user("secret question")],
        max_tokens: 8,
        temperature: 0.0,
        stop: vec![],
        context_tokens: None,
    };
    let started = provider.generate_stream(request, CancellationToken::new()).await;
    assert!(matches!(started, Err(LlmError::NotOllama(_))));
    assert!(matches!(provider.list_models().await, Err(LlmError::NotOllama(_))));
    let accepted = tokio::time::timeout(Duration::from_millis(200), fake.accept()).await;
    assert!(accepted.is_err(), "the fake received a connection");
}

/// A real Ollama.app on 127.0.0.1:11434 with at least one model. Run with
///
///     cargo test -p aftersight-daemon --test ollama_process -- --ignored --nocapture
///
/// Optional: `AFTERSIGHT_TEST_OLLAMA_MODEL` picks the model (default: the
/// first installed). Prints the first-token latency.
#[tokio::test]
#[ignore = "needs Ollama.app running with a model"]
async fn real_ollama_says_hello() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 11434));
    check().verify(addr).expect("the listener on 11434 is the signed Ollama binary");
    let discover = OllamaProvider::new(
        OllamaConfig {
            url: "http://127.0.0.1:11434".to_owned(),
            pinned: None,
            timeouts: Timeouts::default(),
            digest_ttl: DIGEST_CHECK_TTL,
        },
        Arc::new(check()),
    )
    .expect("loopback");
    let models = discover.list_models().await.expect("models");
    let wanted = std::env::var("AFTERSIGHT_TEST_OLLAMA_MODEL").ok();
    let model = models
        .iter()
        .find(|model| wanted.as_deref().is_none_or(|wanted| model.name == wanted))
        .expect("an installed model");
    let info = discover.model_info(&model.name).await.expect("info");
    eprintln!(
        "model {} ({:?}, context {:?}, {} bytes)",
        model.name, info.family, info.context_len, info.size
    );
    let provider = OllamaProvider::new(
        OllamaConfig {
            url: "http://127.0.0.1:11434".to_owned(),
            pinned: Some(PinnedModel { name: model.name.clone(), digest: model.digest.clone() }),
            timeouts: Timeouts::default(),
            digest_ttl: DIGEST_CHECK_TTL,
        },
        Arc::new(check()),
    )
    .expect("loopback");
    let request = GenerateRequest {
        system: None,
        messages: vec![Message::user("Say hello")],
        max_tokens: 32,
        temperature: 0.0,
        stop: vec![],
        context_tokens: None,
    };
    let sent = Instant::now();
    let mut stream =
        provider.generate_stream(request, CancellationToken::new()).await.expect("chat");
    let mut first = None;
    let mut answer = String::new();
    let mut done = None;
    while let Some(item) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        match item.expect("token") {
            Token::Text(text) => {
                first.get_or_insert_with(|| sent.elapsed());
                answer.push_str(&text);
            }
            Token::Done(finish) => done = Some(finish),
        }
    }
    let first = first.expect("at least one token");
    eprintln!(
        "first token after {} ms, whole answer after {} ms, finish {done:?}",
        first.as_millis(),
        sent.elapsed().as_millis()
    );
    eprintln!("answer: {answer}");
    assert!(done.is_some());
    assert!(answer.to_lowercase().contains("hello") || answer.to_lowercase().contains("hi"));
}
