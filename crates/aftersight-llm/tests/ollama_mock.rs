//! `OllamaProvider` against a stand-in Ollama (`support`).

mod support;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use aftersight_governor::{Cost, Governor, WorkClass};
use aftersight_llm::{
    CancellationToken, Finish, FinishReason, GenerateRequest, Governed, ListenerCheck, LlmError,
    LlmProvider, Message, OllamaConfig, OllamaProvider, TimeoutKind, Timeouts, Token, TokenStream,
    DIGEST_CHECK_TTL,
};
use support::{eventually, Mock, Mode, DIGEST, MODEL};

fn request() -> GenerateRequest {
    GenerateRequest {
        system: Some("Answer briefly.".to_owned()),
        messages: vec![Message::user("Say hello")],
        max_tokens: 32,
        temperature: 0.0,
        stop: vec!["\n\n".to_owned()],
        context_tokens: None,
    }
}

fn fast() -> Timeouts {
    Timeouts {
        connect: Duration::from_secs(2),
        first_token: Duration::from_millis(400),
        idle: Duration::from_millis(300),
        metadata: Duration::from_secs(2),
    }
}

async fn next(stream: &mut TokenStream) -> Option<Result<Token, LlmError>> {
    std::future::poll_fn(|context| stream.as_mut().poll_next(context)).await
}

async fn collect(mut stream: TokenStream) -> (String, Vec<Result<Token, LlmError>>) {
    let mut text = String::new();
    let mut items = Vec::new();
    while let Some(item) = next(&mut stream).await {
        if let Ok(Token::Text(piece)) = &item {
            text.push_str(piece);
        }
        items.push(item);
    }
    (text, items)
}

#[tokio::test]
async fn an_answer_streams_token_by_token_and_ends_with_done() {
    let mock = Mock::start().await;
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    let stream =
        provider.generate_stream(request(), CancellationToken::new()).await.expect("start");
    let (text, items) = collect(stream).await;
    assert_eq!(text, "Hello!");
    assert_eq!(items.len(), 4, "three text tokens and done");
    assert_eq!(
        items.last(),
        Some(&Ok(Token::Done(Finish { reason: FinishReason::Stop, output_tokens: Some(3) })))
    );
    let sent = mock.knobs.last_chat.lock().expect("last").clone().expect("chat body");
    assert_eq!(sent["model"], MODEL);
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["think"], false, "reasoning models answer directly");
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["messages"][1]["content"], "Say hello");
    assert_eq!(sent["options"]["num_predict"], 32);
    assert!(sent.get("tools").is_none(), "no tool calling is ever offered");
}

#[tokio::test]
async fn models_and_model_details_come_from_tags_and_show() {
    let mock = Mock::start().await;
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    let models = provider.list_models().await.expect("models");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].name, MODEL);
    assert_eq!(models[0].digest, DIGEST);
    assert_eq!(models[0].quantization.as_deref(), Some("Q4_K_M"));
    let info = provider.model_info("tiny").await.expect("info, :latest implied");
    assert_eq!(
        (info.digest.as_str(), info.context_len, info.size),
        (DIGEST, Some(131_072), 1_234_567)
    );
    assert_eq!(info.family.as_deref(), Some("llama"));
    assert_eq!(provider.model_info("absent:latest").await, Err(LlmError::ModelMissing));
    assert_eq!(provider.model_info("bad id!").await, Err(LlmError::Invalid("model id")));
}

#[tokio::test]
async fn cancelling_mid_stream_ends_the_stream_and_closes_the_connection() {
    let mock = Mock::start().await;
    mock.set(|k| &k.pieces, (0..200).map(|i| format!("w{i} ")).collect());
    mock.set(|k| &k.gap, Duration::from_millis(20));
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    let cancel = CancellationToken::new();
    let mut stream = provider.generate_stream(request(), cancel.clone()).await.expect("start");
    assert!(matches!(next(&mut stream).await, Some(Ok(Token::Text(_)))));
    cancel.cancel();
    let mut after = 0;
    while next(&mut stream).await.is_some() {
        after += 1;
    }
    assert!(after < 5, "the stream ends promptly after cancel ({after} more items)");
    assert!(eventually(&mock.knobs.client_closed).await, "the server saw the connection close");
    assert!(!mock.knobs.completed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn dropping_the_stream_closes_the_connection() {
    let mock = Mock::start().await;
    mock.set(|k| &k.pieces, (0..200).map(|i| format!("w{i} ")).collect());
    mock.set(|k| &k.gap, Duration::from_millis(20));
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    let mut stream =
        provider.generate_stream(request(), CancellationToken::new()).await.expect("start");
    assert!(next(&mut stream).await.is_some());
    drop(stream);
    assert!(eventually(&mock.knobs.client_closed).await, "the server saw the connection close");
}

#[tokio::test]
async fn cancelling_before_the_answer_starts_sends_nothing() {
    let mock = Mock::start().await;
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let started = provider.generate_stream(request(), cancel).await;
    assert_eq!(started.err(), Some(LlmError::Cancelled));
    assert_eq!(mock.knobs.chats.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_slow_first_token_times_out() {
    let mock = Mock::start().await;
    mock.set(|k| &k.first_delay, Duration::from_millis(1_500));
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    let outcome = match provider.generate_stream(request(), CancellationToken::new()).await {
        Err(error) => error,
        Ok(stream) => collect(stream).await.1.into_iter().find_map(Result::err).expect("error"),
    };
    assert_eq!(outcome, LlmError::Timeout(TimeoutKind::FirstToken));
    assert!(eventually(&mock.knobs.client_closed).await, "the connection is closed");
}

#[tokio::test]
async fn a_stall_between_tokens_times_out() {
    let mock = Mock::start().await;
    mock.set(|k| &k.gap, Duration::from_millis(1_500));
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    let stream =
        provider.generate_stream(request(), CancellationToken::new()).await.expect("start");
    let (text, items) = collect(stream).await;
    assert_eq!(text, "Hel", "the first token arrived before the stall");
    assert_eq!(items.last(), Some(&Err(LlmError::Timeout(TimeoutKind::Idle))));
}

#[tokio::test]
async fn nothing_listening_is_a_connect_error() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let provider = OllamaProvider::new(
        OllamaConfig {
            url: format!("http://127.0.0.1:{port}"),
            pinned: None,
            timeouts: fast(),
            digest_ttl: DIGEST_CHECK_TTL,
        },
        Arc::new(support::TrustTestServer),
    )
    .expect("loopback");
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    assert_eq!(provider.list_models().await, Err(LlmError::Connect(addr)));
}

#[tokio::test]
async fn a_changed_digest_is_refused_until_re_confirmed() {
    let mock = Mock::start().await;
    let provider = mock.provider(fast(), Duration::ZERO);
    let first = provider.generate_stream(request(), CancellationToken::new()).await.expect("ok");
    drop(collect(first).await);
    let chats = mock.knobs.chats.load(Ordering::SeqCst);
    mock.set(|k| &k.digest, "f".repeat(64));
    let refused = provider.generate_stream(request(), CancellationToken::new()).await;
    assert_eq!(refused.err(), Some(LlmError::ModelChanged));
    assert_eq!(LlmError::ModelChanged.to_string(), "model changed, re-confirm in settings");
    assert_eq!(mock.knobs.chats.load(Ordering::SeqCst), chats, "no prompt was sent");
}

#[tokio::test]
async fn a_digest_check_is_trusted_for_five_minutes() {
    let mock = Mock::start().await;
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    drop(
        collect(provider.generate_stream(request(), CancellationToken::new()).await.expect("ok"))
            .await,
    );
    let before = mock.knobs.requests.load(Ordering::SeqCst);
    drop(
        collect(provider.generate_stream(request(), CancellationToken::new()).await.expect("ok"))
            .await,
    );
    assert_eq!(mock.knobs.requests.load(Ordering::SeqCst), before + 1, "chat only, no tags call");
}

#[tokio::test]
async fn redirects_are_refused_and_never_followed() {
    // A LAN target, then a loopback target that is itself a working mock:
    // neither is followed, and the second sees no request at all.
    let trap = Mock::start().await;
    let mock = Mock::start().await;
    mock.set(|k| &k.mode, Mode::Redirect);
    for target in ["http://10.0.0.5:11434/api/tags".to_owned(), format!("{}/api/tags", trap.url())]
    {
        mock.set(|k| &k.redirect_to, target.clone());
        let provider = mock.provider(fast(), Duration::ZERO);
        assert_eq!(provider.list_models().await, Err(LlmError::Redirect), "{target}");
        assert_eq!(provider.model_info(MODEL).await, Err(LlmError::Redirect), "{target}");
        let started = provider.generate_stream(request(), CancellationToken::new()).await;
        assert_eq!(started.err(), Some(LlmError::Redirect), "{target}");
    }
    assert_eq!(trap.knobs.requests.load(Ordering::SeqCst), 0, "the redirect target was contacted");
}

/// Counts verify calls: a refused address must not get as far as the
/// listener check, let alone a connection.
struct Counting(std::sync::atomic::AtomicUsize);

impl ListenerCheck for Counting {
    fn verify(&self, _addr: SocketAddr) -> Result<(), LlmError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn lan_addresses_and_names_that_resolve_elsewhere_are_refused_without_dns() {
    // `*.nip.io` and `*.sslip.io` resolve to the address in their name:
    // two LAN addresses and, last, one that resolves to loopback. All are
    // refused because a name other than `localhost` is never resolved.
    let urls = [
        "http://10.0.0.5:11434",
        "http://10.0.0.5.nip.io:11434",
        "http://192-168-1-20.sslip.io:11434",
        "http://ollama.lan:11434",
        "http://localhost.10.0.0.5.nip.io:11434",
        "http://127.0.0.1.nip.io:11434",
    ];
    for url in urls {
        let check = Arc::new(Counting(std::sync::atomic::AtomicUsize::new(0)));
        let built = OllamaProvider::new(
            OllamaConfig {
                url: url.to_owned(),
                pinned: Some(support::pinned()),
                timeouts: fast(),
                digest_ttl: DIGEST_CHECK_TTL,
            },
            Arc::clone(&check) as Arc<dyn ListenerCheck>,
        );
        assert_eq!(built.err(), Some(LlmError::NotLoopback), "{url}");
        assert_eq!(check.0.load(Ordering::SeqCst), 0, "{url}");
        assert!(
            !aftersight_config::is_loopback_http_url(url),
            "settings validation refuses {url} too"
        );
    }
}

#[tokio::test]
async fn a_server_that_accepts_and_never_answers_times_out() {
    // The connection is made; no response head ever comes.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let timeouts = Timeouts { metadata: Duration::from_millis(300), ..fast() };
    let provider = OllamaProvider::new(
        OllamaConfig {
            url: format!("http://{addr}"),
            pinned: Some(support::pinned()),
            timeouts,
            digest_ttl: DIGEST_CHECK_TTL,
        },
        Arc::new(support::TrustTestServer),
    )
    .expect("loopback");
    assert_eq!(provider.list_models().await, Err(LlmError::Timeout(TimeoutKind::Response)));
}

#[test]
fn the_default_timeouts_are_the_specified_ones() {
    let timeouts = Timeouts::default();
    assert_eq!(
        (timeouts.connect, timeouts.first_token, timeouts.idle),
        (Duration::from_secs(2), Duration::from_secs(30), Duration::from_secs(15))
    );
}

#[tokio::test]
async fn an_error_line_mid_stream_ends_with_a_server_error_without_its_text() {
    let mock = Mock::start().await;
    mock.set(|k| &k.mode, Mode::ErrorMidStream);
    let provider = mock.provider(fast(), DIGEST_CHECK_TTL);
    let stream =
        provider.generate_stream(request(), CancellationToken::new()).await.expect("start");
    let (_, items) = collect(stream).await;
    let error = items.last().cloned().expect("item").expect_err("error");
    assert_eq!(error, LlmError::Server);
    assert!(!error.to_string().contains("crashed"));
}

struct Refuse;

impl ListenerCheck for Refuse {
    fn verify(&self, _addr: SocketAddr) -> Result<(), LlmError> {
        Err(LlmError::NotOllama("test: not the signed ollama binary".to_owned()))
    }
}

#[tokio::test]
async fn a_failed_listener_check_refuses_before_any_request() {
    let mock = Mock::start().await;
    let provider = mock.provider_with(fast(), DIGEST_CHECK_TTL, Arc::new(Refuse));
    assert!(matches!(provider.list_models().await, Err(LlmError::NotOllama(_))));
    assert!(matches!(provider.model_info(MODEL).await, Err(LlmError::NotOllama(_))));
    let started = provider.generate_stream(request(), CancellationToken::new()).await;
    assert!(matches!(started, Err(LlmError::NotOllama(_))));
    assert_eq!(mock.knobs.requests.load(Ordering::SeqCst), 0, "nothing reached the server");
}

#[tokio::test]
async fn no_pinned_model_is_refused() {
    let mock = Mock::start().await;
    let provider = OllamaProvider::new(
        OllamaConfig {
            url: mock.url(),
            pinned: None,
            timeouts: fast(),
            digest_ttl: Duration::ZERO,
        },
        Arc::new(support::TrustTestServer),
    )
    .expect("loopback");
    let started = provider.generate_stream(request(), CancellationToken::new()).await;
    assert_eq!(started.err(), Some(LlmError::NoModel));
    assert_eq!(mock.knobs.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn non_loopback_addresses_are_refused_at_construction() {
    for url in ["http://10.0.0.5:11434", "http://ollama.lan:11434", "http://127.0.0.1:11434/x"] {
        let built = OllamaProvider::new(
            OllamaConfig {
                url: url.to_owned(),
                pinned: None,
                timeouts: Timeouts::default(),
                digest_ttl: DIGEST_CHECK_TTL,
            },
            Arc::new(support::TrustTestServer),
        );
        assert_eq!(built.err(), Some(LlmError::NotLoopback), "{url}");
    }
}

#[tokio::test]
async fn a_chat_holds_the_llm_permit_so_background_work_waits() {
    let mock = Mock::start().await;
    mock.set(|k| &k.gap, Duration::from_millis(50));
    let governor = Governor::standalone();
    let provider = Governed::new(mock.provider(fast(), DIGEST_CHECK_TTL), Arc::clone(&governor));
    let embed = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("embed before chat");
    let mut stream =
        provider.generate_stream(request(), CancellationToken::new()).await.expect("start");
    assert!(embed.should_yield(), "running embedding yields to the chat");
    drop(embed);
    assert!(governor.try_acquire(WorkClass::Embed, Cost::ONE).is_none(), "new embedding waits");
    while let Some(item) = next(&mut stream).await {
        if matches!(item, Ok(Token::Done(_))) {
            break;
        }
    }
    assert!(
        governor.try_acquire(WorkClass::Embed, Cost::ONE).is_some(),
        "the permit is given back when the answer is done"
    );
    // A second chat waits for the first; cancelling it while it waits returns.
    let held = governor.try_acquire(WorkClass::Llm, Cost::ONE).expect("llm");
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(provider.generate_stream(request(), cancel).await.err(), Some(LlmError::Cancelled));
    drop(held);
    let _ = DIGEST;
}
