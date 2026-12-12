//! HTTPS fetches for model files. The only HTTP client in the daemon.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{HeaderValue, ACCEPT_ENCODING, CONTENT_RANGE, RANGE};
use reqwest::{redirect, StatusCode, Url};
use rustls_platform_verifier::BuilderVerifierExt;

use crate::error::ModelError;
use crate::policy::{manifest_url_allowed, redirect_allowed, MAX_REDIRECTS};

/// A boxed future, so [`Transport`] can be a trait object.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The start of an HTTP response body.
pub struct FetchResponse {
    /// `true` for `206 Partial Content` starting at the requested offset;
    /// `false` for `200 OK` with the whole file.
    pub partial: bool,
    /// Total size from `Content-Range` or `Content-Length`, when the server sent it.
    pub total_bytes: Option<u64>,
    /// The body.
    pub body: Box<dyn FetchBody>,
}

/// A streamed response body.
pub trait FetchBody: Send {
    /// The next chunk, or `None` at the end.
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, ModelError>>;
}

/// Fetches a manifest URL, from byte `offset` when it is above zero.
///
/// [`HttpsTransport`] is the only production implementation. Tests use an
/// in-memory one. Whatever the transport, every byte is checked against the
/// signed manifest's size and SHA-256 before a model is installed.
pub trait Transport: Send + Sync {
    /// Starts a GET.
    fn fetch<'a>(
        &'a self,
        url: &'a Url,
        offset: u64,
    ) -> BoxFuture<'a, Result<FetchResponse, ModelError>>;
}

/// HTTPS with rustls (ring provider), TLS 1.2 or 1.3, the macOS trust store
/// through the platform verifier, no proxy, no automatic retries, no
/// decompression, and redirects only within the publisher host allowlist.
pub struct HttpsTransport {
    client: reqwest::Client,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(60);

impl HttpsTransport {
    /// Builds the client.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn new() -> Result<Self, ModelError> {
        let tls = tls_builder()?
            .with_platform_verifier()
            .map_err(|_| ModelError::Network("the system trust store is unavailable"))?
            .with_no_client_auth();
        Self::build(tls, reqwest::Client::builder())
    }

    /// A client that trusts only `ca_der` and sends every allowlisted host
    /// name to `addr`. Everything else (HTTPS only, redirect allowlist, no
    /// proxy, TLS versions) is the production client.
    ///
    /// # Errors
    ///
    /// When the CA is not a certificate or the client cannot be built.
    #[cfg(feature = "test-https")]
    #[doc(hidden)]
    pub fn for_test_ca(
        ca_der: &[u8],
        addr: std::net::SocketAddr,
        hosts: &[&str],
    ) -> Result<Self, ModelError> {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(ca_der.to_vec()))
            .map_err(|_| ModelError::Network("the test CA was refused"))?;
        let tls = tls_builder()?.with_root_certificates(roots).with_no_client_auth();
        let mut builder = reqwest::Client::builder();
        for host in hosts {
            builder = builder.resolve(host, addr);
        }
        Self::build(tls, builder)
    }

    fn build(
        mut tls: rustls::ClientConfig,
        builder: reqwest::ClientBuilder,
    ) -> Result<Self, ModelError> {
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let policy = redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error(RedirectRefused)
            } else if redirect_allowed(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error(RedirectRefused)
            }
        });
        let client = builder
            .tls_backend_preconfigured(tls)
            .https_only(true)
            .no_proxy()
            .redirect(policy)
            .retry(reqwest::retry::never())
            .referer(false)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            // Generic: no user, machine, or version details.
            .user_agent("aftersight-models")
            .build()
            .map_err(|_| ModelError::Network("the HTTPS client could not be built"))?;
        Ok(Self { client })
    }
}

fn tls_builder(
) -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>, ModelError> {
    // ring has no post-quantum key exchange; aws-lc-rs would, but it ships
    // OpenSSL-licensed C that deny.toml refuses. Integrity does not rest on
    // TLS: every byte is checked against the signed manifest's SHA-256.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|_| ModelError::Network("TLS could not be configured"))
}

#[derive(Debug)]
struct RedirectRefused;

impl std::fmt::Display for RedirectRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("redirect left the model host allowlist")
    }
}

impl std::error::Error for RedirectRefused {}

impl Transport for HttpsTransport {
    fn fetch<'a>(
        &'a self,
        url: &'a Url,
        offset: u64,
    ) -> BoxFuture<'a, Result<FetchResponse, ModelError>> {
        Box::pin(async move {
            // The manifest was checked at load; check again at the call.
            if !manifest_url_allowed(url) {
                return Err(ModelError::Network("the model url is not on the allowlist"));
            }
            let mut request = self
                .client
                .get(url.clone())
                .header(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
            if offset > 0 {
                let range = HeaderValue::from_str(&range_header(offset))
                    .map_err(|_| ModelError::Network("range header could not be built"))?;
                request = request.header(RANGE, range);
            }
            let response = request.send().await.map_err(|err| {
                if err.is_redirect() {
                    ModelError::Network("a redirect left the allowed model hosts")
                } else if err.is_timeout() {
                    ModelError::Network("the model host timed out")
                } else {
                    ModelError::Network("could not reach the model host")
                }
            })?;
            if !redirect_allowed(response.url()) {
                return Err(ModelError::Network("a redirect left the allowed model hosts"));
            }
            let status = response.status();
            let (partial, total_bytes) = if status == StatusCode::PARTIAL_CONTENT {
                let range = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_content_range)
                    .ok_or(ModelError::Network("the model host sent a bad Content-Range"))?;
                if range.0 != offset {
                    return Err(ModelError::Network("the model host resumed at the wrong offset"));
                }
                (true, range.1)
            } else if status == StatusCode::OK {
                (false, response.content_length())
            } else {
                return Err(ModelError::Network("the model host refused the download"));
            };
            Ok(FetchResponse { partial, total_bytes, body: Box::new(ReqwestBody(response)) })
        })
    }
}

struct ReqwestBody(reqwest::Response);

impl FetchBody for ReqwestBody {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, ModelError>> {
        Box::pin(async move {
            self.0.chunk().await.map_err(|err| {
                if err.is_timeout() {
                    ModelError::Network("the model download stalled")
                } else {
                    ModelError::Network("the model download was interrupted")
                }
            })
        })
    }
}

fn range_header(offset: u64) -> String {
    let mut header = String::from("bytes=");
    header.push_str(&offset.to_string());
    header.push('-');
    header
}

/// Parses `bytes <start>-<end>/<total>` into the start and, when known, the total.
pub(crate) fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (span, total) = rest.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end: u64 = end.parse().ok()?;
    if end < start {
        return None;
    }
    let total = if total == "*" {
        None
    } else {
        let total: u64 = total.parse().ok()?;
        if end >= total {
            return None;
        }
        Some(total)
    };
    Some((start, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_is_parsed_strictly() {
        assert_eq!(parse_content_range("bytes 100-199/200"), Some((100, Some(200))));
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, None)));
        for bad in
            ["bytes 100-99/200", "bytes 0-200/200", "100-199/200", "bytes a-b/c", "bytes 1-2"]
        {
            assert_eq!(parse_content_range(bad), None, "{bad}");
        }
        assert_eq!(range_header(42), "bytes=42-");
    }

    #[test]
    fn the_https_client_builds() {
        assert!(HttpsTransport::new().is_ok());
    }
}
