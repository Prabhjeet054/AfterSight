//! Test-only: a local HTTPS server with a per-run CA, and a CONNECT proxy.
//! Shared by the crate's own tests (`src/e2e.rs`) and `tests/env_proxy.rs`.

#![allow(dead_code, clippy::missing_panics_doc)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{self, ServerConfig};
use tokio_rustls::TlsAcceptor;

/// What a route answers.
#[derive(Clone, Debug)]
pub enum Route {
    /// `200` with these bytes (`206` from a `Range`).
    File(Vec<u8>),
    /// `302` to this location.
    Redirect(String),
    /// `200` with `total` bytes of zeros, `chunk` bytes every `every`.
    Slow { total: usize, chunk: usize, every: Duration },
    /// This status and an empty body.
    Status(u16),
}

/// One request the server received.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    pub host: String,
    pub path: String,
    pub header_names: Vec<String>,
    pub body: Vec<u8>,
    pub body_sha256: [u8; 32],
}

#[derive(Default)]
struct State {
    routes: HashMap<(String, String), Route>,
    seen: Vec<Seen>,
}

pub struct TestServer {
    pub addr: SocketAddr,
    pub ca_der: Vec<u8>,
    connections: Arc<AtomicUsize>,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl TestServer {
    /// Serves HTTPS on `127.0.0.1` with a certificate for every name in `hosts`.
    pub async fn start(hosts: &[&str]) -> Self {
        let (ca_der, chain, key) = test_pki(hosts);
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
        let connections = Arc::new(AtomicUsize::new(0));
        let (shared, count) = (Arc::clone(&state), Arc::clone(&connections));
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                let state = Arc::clone(&shared);
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(tcp).await {
                        let _ = serve(tls, &state).await;
                    }
                });
            }
        });
        Self { addr, ca_der, connections, state, task }
    }

    pub fn route(&self, host: &str, path: &str, route: Route) {
        lock(&self.state).routes.insert((host.to_owned(), path.to_owned()), route);
    }

    pub fn seen(&self) -> Vec<Seen> {
        lock(&self.state).seen.clone()
    }

    /// TCP connections accepted so far.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

fn test_pki(hosts: &[&str]) -> (Vec<u8>, Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let ca_key = KeyPair::generate().expect("ca key");
    let mut ca = CertificateParams::new(Vec::<String>::new()).expect("ca params");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name.push(DnType::CommonName, "AfterSight egress test CA (tests only)");
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca.self_signed(&ca_key).expect("ca cert");
    let issuer = Issuer::new(ca, ca_key);
    let leaf_key = KeyPair::generate().expect("leaf key");
    let names: Vec<String> = hosts.iter().map(|host| (*host).to_owned()).collect();
    let mut leaf = CertificateParams::new(names).expect("leaf params");
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).expect("leaf cert");
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    (ca_cert.der().to_vec(), vec![leaf_cert.der().clone()], key)
}

async fn serve<S>(mut tls: S, state: &Mutex<State>) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut data = Vec::new();
    let mut buf = [0_u8; 8192];
    let head_end = loop {
        if let Some(at) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = tls.read(&mut buf).await?;
        if read == 0 || data.len() > 64 * 1024 {
            return Ok(());
        }
        data.extend_from_slice(&buf[..read]);
    };
    let text = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let method = first.next().unwrap_or_default().to_owned();
    let path = first.next().unwrap_or("/").to_owned();
    let (mut host, mut length, mut range_from, mut header_names) =
        (String::new(), 0_usize, None::<usize>, Vec::new());
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
        match name.as_str() {
            "host" => host = value.split(':').next().unwrap_or_default().to_owned(),
            "content-length" => length = value.parse().unwrap_or(0),
            "range" => {
                range_from = value
                    .strip_prefix("bytes=")
                    .and_then(|rest| rest.strip_suffix('-'))
                    .and_then(|start| start.parse().ok());
            }
            _ => {}
        }
        header_names.push(name);
    }
    let mut body = data[head_end..].to_vec();
    while body.len() < length {
        let read = tls.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buf[..read]);
    }
    let route = {
        let mut state = lock(state);
        let body_sha256 = Sha256::digest(&body).into();
        state.seen.push(Seen {
            method,
            host: host.clone(),
            path: path.clone(),
            header_names,
            body,
            body_sha256,
        });
        state.routes.get(&(host, path)).cloned()
    };
    match route {
        None => {
            tls.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await?;
        }
        Some(Route::Status(code)) => {
            let head =
                format!("HTTP/1.1 {code} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            tls.write_all(head.as_bytes()).await?;
        }
        Some(Route::Redirect(location)) => {
            let head = format!(
                "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            tls.write_all(head.as_bytes()).await?;
        }
        Some(Route::File(bytes)) => {
            let len = bytes.len();
            let start = range_from.unwrap_or(0).min(len);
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
            tls.write_all(&bytes[start..]).await?;
        }
        Some(Route::Slow { total, chunk, every }) => {
            let head =
                format!("HTTP/1.1 200 OK\r\ncontent-length: {total}\r\nconnection: close\r\n\r\n");
            tls.write_all(head.as_bytes()).await?;
            let zeros = vec![0_u8; chunk];
            let mut sent = 0;
            while sent < total {
                let n = chunk.min(total - sent);
                tls.write_all(&zeros[..n]).await?;
                tls.flush().await?;
                sent += n;
                tokio::time::sleep(every).await;
            }
        }
    }
    tls.flush().await?;
    tls.shutdown().await
}

/// A CONNECT proxy that tunnels every request to `upstream`.
pub struct TestProxy {
    pub addr: SocketAddr,
    tunnels: Arc<Mutex<Vec<(String, bool)>>>,
    task: JoinHandle<()>,
}

impl Drop for TestProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestProxy {
    pub async fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let tunnels = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&tunnels);
        let task = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0_u8; 1024];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        match client.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => head.extend_from_slice(&buf[..read]),
                        }
                    }
                    let text = String::from_utf8_lossy(&head).into_owned();
                    let target = text.split(' ').nth(1).unwrap_or_default().to_owned();
                    let auth =
                        text.to_ascii_lowercase().contains("\r\nproxy-authorization: basic ");
                    seen.lock().unwrap_or_else(PoisonError::into_inner).push((target, auth));
                    let Ok(mut server) = TcpStream::connect(upstream).await else { return };
                    if client
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                });
            }
        });
        Self { addr, tunnels, task }
    }

    /// `(CONNECT target, had Proxy-Authorization)` for every tunnel.
    pub fn tunnels(&self) -> Vec<(String, bool)> {
        self.tunnels.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}
