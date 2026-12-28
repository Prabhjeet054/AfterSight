//! Test-only support for `aftersight-models`.
//!
//! Purpose: a local HTTPS server that stands in for the model hosts, with a
//! CA generated per run that only [`TestHost::transport`] trusts, and a
//! throwaway manifest signing key.
//!
//! Invariants: only ever a dev-dependency (checked by `scripts/check_deps.py`
//! and `aftersight-models/tests/network_boundary.rs`); the transport it hands
//! out is the production egress broker with the trust store and DNS swapped
//! (`EgressBroker::for_test_network`), nothing else: Offline mode, the host
//! allowlist, redirects and the ledger behave as in production.
//!
//! Must never: be linked into the daemon, the CLI, or the app; sign anything
//! with the release manifest key.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ed25519_dalek::{Signer, SigningKey};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{self, ServerConfig};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use url::Url;

use aftersight_core::SystemClock;
use aftersight_egress::{
    AdminAudit, EgressBroker, EgressConfig, LedgerSink, MemoryAudit, MemoryLedger, TestNetwork,
};
use aftersight_models::{BrokerTransport, ManifestKey, Transport};

/// Host names the test host answers for. All but `evil.example` and
/// `api.provider.test` are on the production model allowlist;
/// `evil.example` is the off-list redirect target, and `api.provider.test`
/// stands in for a cloud provider's base host in broker tests.
pub const TEST_HOSTS: &[&str] = &[
    "api.provider.test",
    "huggingface.co",
    "us.aws.cdn.hf.co",
    "github.com",
    "release-assets.githubusercontent.com",
    "raw.githubusercontent.com",
    "evil.example",
];

/// What the host does for one URL.
#[derive(Clone, Debug)]
pub enum Route {
    /// Serve bytes.
    File(FileRoute),
    /// `302 Found` to this location.
    Redirect(String),
    /// A status and a body sent in pieces, for streaming APIs (P2-13).
    Stream(StreamRoute),
}

/// A response sent piece by piece, without `Content-Length` (the body ends
/// when the connection closes), like a provider's server-sent events.
#[derive(Clone, Debug)]
pub struct StreamRoute {
    /// The status code.
    pub status: u16,
    /// Extra response headers.
    pub headers: Vec<(String, String)>,
    /// The pieces, in order.
    pub chunks: Vec<Vec<u8>>,
    /// The pause before each piece after the first.
    pub every: Duration,
    /// After this many pieces, hold the connection open and send nothing
    /// more (a stalled provider).
    pub stall_after: Option<usize>,
}

impl StreamRoute {
    /// `200` with `text/event-stream` and these pieces, sent at once.
    #[must_use]
    pub fn events(chunks: Vec<Vec<u8>>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
            chunks,
            every: Duration::ZERO,
            stall_after: None,
        }
    }

    /// This status and a JSON body.
    #[must_use]
    pub fn status(status: u16, body: &[u8]) -> Self {
        Self {
            status,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            chunks: vec![body.to_vec()],
            every: Duration::ZERO,
            stall_after: None,
        }
    }
}

/// A file and the ways the host can misbehave while serving it.
#[derive(Clone, Debug, Default)]
pub struct FileRoute {
    /// The bytes.
    pub body: Vec<u8>,
    /// Flip the low bit of this byte on the wire.
    pub flip_at: Option<usize>,
    /// Close the connection after this many bytes of the file, once. The next
    /// request is served in full (for resume tests).
    pub cut_once_at: Option<usize>,
    /// Answer `200` with the whole file even when a `Range` was asked for.
    pub ignore_range: bool,
}

impl FileRoute {
    /// Serves `body` correctly.
    #[must_use]
    pub fn new(body: Vec<u8>) -> Self {
        Self { body, ..Self::default() }
    }
}

/// One request the host received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    /// The request method.
    pub method: String,
    /// Every request header, names lowercased. Test memory only.
    pub headers: Vec<(String, String)>,
    /// The request body.
    pub body: Vec<u8>,
    /// `Host` header without a port.
    pub host: String,
    /// Request target: path and query.
    pub path: String,
    /// Start of a `Range: bytes=N-` request.
    pub range_from: Option<u64>,
    /// SHA-256 (lowercase hex) of the request body, when it had one.
    pub body_sha256: Option<String>,
}

#[derive(Default)]
struct State {
    routes: HashMap<(String, String), Route>,
    seen: Vec<Seen>,
}

/// A local HTTPS server that impersonates the model hosts for tests.
pub struct TestHost {
    addr: SocketAddr,
    ca_der: Vec<u8>,
    state: Arc<Mutex<State>>,
    ledger: Arc<MemoryLedger>,
    task: JoinHandle<()>,
}

impl Drop for TestHost {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestHost {
    /// Starts the host on `127.0.0.1` with a fresh CA and a certificate for
    /// every name in [`TEST_HOSTS`].
    ///
    /// # Panics
    ///
    /// When the certificates cannot be made or the port cannot be bound.
    pub async fn start() -> Self {
        let (ca_der, chain, key) = test_pki();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .expect("server certificate");
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let state = Arc::clone(&shared);
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(tcp).await {
                        let _ = serve(tls, &state).await;
                    }
                });
            }
        });
        Self { addr, ca_der, state, ledger: Arc::new(MemoryLedger::new()), task }
    }

    /// Sets what `url` returns.
    ///
    /// # Panics
    ///
    /// When `url` is not an absolute URL with a host.
    pub fn route(&self, url: &str, route: Route) {
        let url = Url::parse(url).expect("route url");
        let mut target = url.path().to_owned();
        if let Some(query) = url.query() {
            target.push('?');
            target.push_str(query);
        }
        let key = (url.host_str().expect("host").to_owned(), target);
        lock(&self.state).routes.insert(key, route);
    }

    /// Every request so far, in order.
    #[must_use]
    pub fn seen(&self) -> Vec<Seen> {
        lock(&self.state).seen.clone()
    }

    /// The production download path: [`BrokerTransport`] over an egress
    /// broker that trusts only this host's CA and sends [`TEST_HOSTS`] to it.
    /// Offline mode is on, as on a fresh install. Records go to
    /// [`Self::ledger`].
    ///
    /// # Panics
    ///
    /// When the broker cannot be built.
    #[must_use]
    pub fn transport(&self) -> Arc<dyn Transport> {
        Arc::new(BrokerTransport::new(self.broker()))
    }

    /// The broker behind [`Self::transport`].
    ///
    /// # Panics
    ///
    /// When the broker cannot be built.
    #[must_use]
    pub fn broker(&self) -> Arc<EgressBroker> {
        let ledger: Arc<dyn LedgerSink> = self.ledger.clone();
        self.broker_with(EgressConfig::default(), ledger, Arc::new(MemoryAudit::default()))
    }

    /// A broker for this host with another config, ledger and audit sink.
    ///
    /// # Panics
    ///
    /// When the broker cannot be built.
    #[must_use]
    pub fn broker_with(
        &self,
        config: EgressConfig,
        ledger: Arc<dyn LedgerSink>,
        audit: Arc<dyn AdminAudit>,
    ) -> Arc<EgressBroker> {
        self.broker_scaled(config, ledger, audit, 1)
    }

    /// [`Self::broker_with`] with every timeout divided by `time_divisor`,
    /// for timeout tests.
    ///
    /// # Panics
    ///
    /// When the broker cannot be built.
    #[must_use]
    pub fn broker_scaled(
        &self,
        config: EgressConfig,
        ledger: Arc<dyn LedgerSink>,
        audit: Arc<dyn AdminAudit>,
        time_divisor: u32,
    ) -> Arc<EgressBroker> {
        let test = TestNetwork {
            ca_der: self.ca_der.clone(),
            pins: TEST_HOSTS.iter().map(|host| ((*host).to_owned(), self.addr)).collect(),
            resolver: None,
            time_divisor,
        };
        Arc::new(
            EgressBroker::for_test_network(config, test, ledger, audit, Arc::new(SystemClock))
                .expect("broker"),
        )
    }

    /// Ledger records written by [`Self::transport`] and [`Self::broker`].
    #[must_use]
    pub fn ledger(&self) -> Vec<aftersight_egress::LedgerRecord> {
        self.ledger.records()
    }
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn test_pki() -> (Vec<u8>, Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let ca_key = KeyPair::generate().expect("ca key");
    let mut ca = CertificateParams::new(Vec::<String>::new()).expect("ca params");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name.push(DnType::CommonName, "AfterSight test CA (tests only)");
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca.self_signed(&ca_key).expect("ca cert");
    let issuer = Issuer::new(ca, ca_key);

    let leaf_key = KeyPair::generate().expect("leaf key");
    let names: Vec<String> = TEST_HOSTS.iter().map(|host| (*host).to_owned()).collect();
    let mut leaf = CertificateParams::new(names).expect("leaf params");
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).expect("leaf cert");

    let ca_der = ca_cert.der().to_vec();
    let chain = vec![leaf_cert.der().clone()];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    (ca_der, chain, key)
}

/// The request body after `head` and its SHA-256 (hex): `Some((empty,
/// None))` when it has none, and `None` when the client hung up first.
async fn read_body(
    tls: &mut TlsStream<TcpStream>,
    head: &[u8],
    content_length: usize,
) -> std::io::Result<Option<(Vec<u8>, Option<String>)>> {
    use std::fmt::Write as _;

    if content_length == 0 {
        return Ok(Some((Vec::new(), None)));
    }
    let start =
        head.windows(4).position(|window| window == b"\r\n\r\n").map_or(head.len(), |at| at + 4);
    let mut body = head[start..].to_vec();
    let mut buf = [0_u8; 1024];
    while body.len() < content_length {
        let read = tls.read(&mut buf).await?;
        if read == 0 {
            return Ok(None);
        }
        body.extend_from_slice(&buf[..read]);
    }
    body.truncate(content_length);
    let digest = <sha2::Sha256 as sha2::Digest>::digest(&body);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(Some((body, Some(hex))))
}

/// A [`Route::Stream`]: the head, then each chunk, maybe stalling.
async fn serve_stream(tls: &mut TlsStream<TcpStream>, stream: &StreamRoute) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let mut head = format!("HTTP/1.1 {} Status\r\nconnection: close\r\n", stream.status);
    for (name, value) in &stream.headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    tls.write_all(head.as_bytes()).await?;
    tls.flush().await?;
    for (index, chunk) in stream.chunks.iter().enumerate() {
        if stream.stall_after == Some(index) {
            // Hold the connection open until the client gives up.
            std::future::pending::<()>().await;
        }
        if index > 0 && !stream.every.is_zero() {
            tokio::time::sleep(stream.every).await;
        }
        tls.write_all(chunk).await?;
        tls.flush().await?;
    }
    if stream.stall_after == Some(stream.chunks.len()) {
        std::future::pending::<()>().await;
    }
    Ok(())
}

// One request, read then answered; test-only.
#[allow(clippy::too_many_lines)]
async fn serve(mut tls: TlsStream<TcpStream>, state: &Mutex<State>) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut buf = [0_u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = tls.read(&mut buf).await?;
        if read == 0 || head.len() > 16 * 1024 {
            return Ok(());
        }
        head.extend_from_slice(&buf[..read]);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let method = request_line.split(' ').next().unwrap_or_default().to_owned();
    let path = request_line.split(' ').nth(1).unwrap_or("/").to_owned();
    let mut headers = Vec::new();
    let mut host = String::new();
    let mut range_from = None;
    let mut content_length = 0_usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        headers.push((name.trim().to_ascii_lowercase(), value.to_owned()));
        match name.trim().to_ascii_lowercase().as_str() {
            "host" => host = value.split(':').next().unwrap_or_default().to_owned(),
            "content-length" => content_length = value.parse().unwrap_or(0),
            "range" => {
                range_from = value
                    .strip_prefix("bytes=")
                    .and_then(|rest| rest.strip_suffix('-'))
                    .and_then(|start| start.parse().ok());
            }
            _ => {}
        }
    }
    let Some((body, body_sha256)) = read_body(&mut tls, &head, content_length).await? else {
        return Ok(());
    };
    let route = {
        let mut state = lock(state);
        state.seen.push(Seen {
            method,
            headers,
            body,
            host: host.clone(),
            path: path.clone(),
            range_from,
            body_sha256,
        });
        match state.routes.get_mut(&(host, path)) {
            Some(Route::File(file)) => {
                let served = file.clone();
                file.cut_once_at = None;
                Some(Route::File(served))
            }
            other => other.cloned(),
        }
    };
    match route {
        None => {
            tls.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await?;
        }
        Some(Route::Stream(stream)) => serve_stream(&mut tls, &stream).await?,
        Some(Route::Redirect(location)) => {
            let head = format!(
                "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            tls.write_all(head.as_bytes()).await?;
        }
        Some(Route::File(file)) => {
            let mut body = file.body;
            if let Some(at) = file.flip_at {
                body[at] ^= 1;
            }
            let len = body.len();
            let start = match range_from {
                Some(from) if !file.ignore_range => usize::try_from(from).unwrap_or(usize::MAX),
                _ => 0,
            };
            if start > len {
                tls.write_all(
                    b"HTTP/1.1 416 Range Not Satisfiable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await?;
                return tls.shutdown().await;
            }
            let head = if start > 0 {
                format!(
                    "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes {start}-{}/{len}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    len.saturating_sub(1),
                    len - start
                )
            } else {
                format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n")
            };
            tls.write_all(head.as_bytes()).await?;
            let end = file.cut_once_at.filter(|&cut| cut > start && cut < len).unwrap_or(len);
            tls.write_all(&body[start..end]).await?;
            tls.flush().await?;
            if end < len {
                // Drop the connection mid-body, without a TLS close.
                return Ok(());
            }
        }
    }
    tls.shutdown().await
}

/// The throwaway manifest key's public half. Never the release key.
///
/// # Panics
///
/// Never: the fixed seed makes a valid key.
#[must_use]
pub fn test_manifest_key() -> ManifestKey {
    ManifestKey::from_test_bytes(test_signing_key().verifying_key().to_bytes()).expect("test key")
}

/// Signs `json` with the throwaway key, in the `.sig` file format.
#[must_use]
pub fn sign_test_manifest(json: &[u8]) -> Vec<u8> {
    let mut text = encode_hex(&test_signing_key().sign(json).to_bytes());
    text.push('\n');
    text.into_bytes()
}

/// Signs `json` with another throwaway key that [`test_manifest_key`] does not accept.
#[must_use]
pub fn sign_with_other_key(json: &[u8]) -> Vec<u8> {
    let mut text = encode_hex(&SigningKey::from_bytes(&[8; 32]).sign(json).to_bytes());
    text.push('\n');
    text.into_bytes()
}

fn test_signing_key() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    out
}
