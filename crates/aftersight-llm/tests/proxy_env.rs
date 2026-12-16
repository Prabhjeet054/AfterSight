//! Proxy environment variables are never read: with every proxy variable
//! pointing at a stand-in proxy, the proxy sees no connection. Its own test
//! binary, because it changes the process environment.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aftersight_llm::{CancellationToken, GenerateRequest, LlmProvider, Message, Timeouts};
use support::Mock;

#[tokio::test]
async fn proxy_variables_are_ignored() {
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let proxy_url = format!("http://{}", proxy.local_addr().expect("addr"));
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        while proxy.accept().await.is_ok() {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"]
    {
        // SAFETY (edition 2021: safe): this test binary has no other threads
        // reading the environment at this point.
        std::env::set_var(name, &proxy_url);
    }
    std::env::remove_var("NO_PROXY");
    std::env::remove_var("no_proxy");

    let mock = Mock::start().await;
    let provider = mock.provider(Timeouts::default(), Duration::ZERO);
    assert_eq!(provider.list_models().await.expect("direct").len(), 1);
    let request = GenerateRequest {
        system: None,
        messages: vec![Message::user("hi")],
        max_tokens: 8,
        temperature: 0.0,
        stop: vec![],
        context_tokens: None,
    };
    let mut stream =
        provider.generate_stream(request, CancellationToken::new()).await.expect("direct");
    while std::future::poll_fn(|context| stream.as_mut().poll_next(context)).await.is_some() {}
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "the proxy received a connection");
    assert!(mock.knobs.chats.load(Ordering::SeqCst) == 1, "the request went straight to Ollama");
}
