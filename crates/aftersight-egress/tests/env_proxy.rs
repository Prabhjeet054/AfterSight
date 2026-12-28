//! Proxy environment variables are never read (ADR 0046): with every one of
//! them pointing at a mock proxy, the mock receives nothing and the request
//! goes straight to the server. Its own test binary, because it sets
//! process-wide environment variables.

mod support;

use std::sync::Arc;

use aftersight_core::SystemClock;
use aftersight_egress::{
    EgressBroker, EgressConfig, Initiator, MemoryAudit, MemoryLedger, TestNetwork, Url,
};
use support::server::{Route, TestProxy, TestServer};

#[tokio::test]
async fn proxy_environment_variables_are_ignored() {
    let server = TestServer::start(&["huggingface.co"]).await;
    server.route("huggingface.co", "/m/model.onnx", Route::File(b"direct".to_vec()));
    let proxy = TestProxy::start(server.addr).await;
    let proxy_url = format!("http://127.0.0.1:{}", proxy.addr.port());
    for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    {
        std::env::set_var(name, &proxy_url);
    }
    std::env::remove_var("NO_PROXY");
    std::env::remove_var("no_proxy");

    let ledger = Arc::new(MemoryLedger::new());
    let broker = EgressBroker::for_test_network(
        EgressConfig::default(),
        TestNetwork {
            ca_der: server.ca_der.clone(),
            pins: vec![("huggingface.co".to_owned(), server.addr)],
            resolver: None,
            time_divisor: 1,
        },
        ledger.clone(),
        Arc::new(MemoryAudit::default()),
        Arc::new(SystemClock),
    )
    .expect("broker");
    let url = Url::parse("https://huggingface.co/m/model.onnx").expect("url");
    let response = broker.model_download(&url, 0, Initiator::User).await.expect("direct");
    assert_eq!(response.bytes().await.expect("body"), b"direct");
    assert!(proxy.tunnels().is_empty(), "the environment proxy received {:?}", proxy.tunnels());
    assert_eq!(server.seen().len(), 1);
    assert_eq!(ledger.records().len(), 1);
}
