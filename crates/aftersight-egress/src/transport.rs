//! One HTTP client per purpose class, all with the same TLS and proxy policy.
//!
//! - rustls with the ring provider, TLS 1.2 or 1.3, the OS trust store plus
//!   the Mozilla roots (rustls-platform-verifier with extra roots).
//! - HTTPS only; HTTP/2 or HTTP/1.1 by ALPN; no decompression, no cookies,
//!   no automatic retries, no `Referer`.
//! - No automatic redirects: the broker follows them itself, checking each
//!   hop against the purpose's allowlist.
//! - Proxy: only [`ProxyConfig`], from `settings.egress.proxy`. The
//!   environment (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`) is
//!   never read: `no_proxy()` turns reqwest's system lookup off before an
//!   explicit proxy is added.
//! - DNS through [`GateResolver`], which refuses non-public answers.

use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::error::EgressError;
use crate::purpose::{PurposeClass, CONNECT_TIMEOUT};
use crate::resolve::{Gate, GateResolver};

/// An explicit proxy from `settings.egress.proxy`, with its credentials from
/// the secrets store.
#[derive(Clone)]
pub struct ProxyConfig {
    url: Url,
    no_proxy: Vec<String>,
    credentials: Option<ProxyCredentials>,
}

/// A proxy user name and password, read from the secrets store.
#[derive(Clone)]
pub struct ProxyCredentials {
    /// User name.
    pub username: String,
    /// Password.
    pub password: SecretString,
}

impl ProxyConfig {
    /// From the settings value. `Ok(None)` for `proxy = "none"`.
    ///
    /// # Errors
    ///
    /// [`EgressError::Config`] when the URL is not `http(s)://host[:port]`
    /// (settings validation refuses that already).
    pub fn from_settings(
        setting: &aftersight_config::ProxySetting,
        credentials: Option<ProxyCredentials>,
    ) -> Result<Option<Self>, EgressError> {
        match setting {
            aftersight_config::ProxySetting::Off(_) => Ok(None),
            aftersight_config::ProxySetting::Explicit(explicit) => {
                if !aftersight_config::valid_proxy_url(&explicit.url) {
                    return Err(EgressError::Config("the proxy URL is not valid"));
                }
                let url = Url::parse(&explicit.url)
                    .map_err(|_| EgressError::Config("the proxy URL is not valid"))?;
                Ok(Some(Self { url, no_proxy: explicit.no_proxy.clone(), credentials }))
            }
        }
    }

    /// The proxy host, which may be on the local network.
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        self.url.host_str()
    }

    fn to_reqwest(&self) -> Result<reqwest::Proxy, EgressError> {
        let mut proxy = reqwest::Proxy::all(self.url.as_str())
            .map_err(|_| EgressError::Config("the proxy URL is not valid"))?;
        if let Some(credentials) = &self.credentials {
            proxy = proxy.basic_auth(&credentials.username, credentials.password.expose_secret());
        }
        let list = self.no_proxy.join(",");
        // Built from the settings list only; `NoProxy::from_env` is never called.
        proxy = proxy.no_proxy(reqwest::NoProxy::from_string(&list));
        Ok(proxy)
    }
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProxyConfig")
            .field("host", &self.url.host_str())
            .field("credentials", &self.credentials.is_some())
            .finish_non_exhaustive()
    }
}

/// Trust roots for the clients.
pub(crate) enum Trust {
    /// OS store plus the Mozilla roots.
    Platform,
    /// Only this CA. Tests only (`test-network`).
    #[cfg(any(test, feature = "test-network"))]
    TestCa(Vec<u8>),
}

/// The four clients, indexed by [`PurposeClass::index`].
pub(crate) struct Clients {
    clients: [reqwest::Client; 4],
}

impl Clients {
    pub(crate) fn build(
        trust: &Trust,
        gate: &Arc<Gate>,
        proxy: Option<&ProxyConfig>,
        time_divisor: u32,
    ) -> Result<Self, EgressError> {
        let tls = tls_config(trust)?;
        let build = |class: PurposeClass| -> Result<reqwest::Client, EgressError> {
            // Turn the environment proxy lookup off first, then add ours.
            let mut builder = reqwest::Client::builder().no_proxy();
            if let Some(proxy) = proxy {
                builder = builder.proxy(proxy.to_reqwest()?);
            }
            builder
                .tls_backend_preconfigured(tls.clone())
                .https_only(true)
                .dns_resolver(GateResolver(Arc::clone(gate)))
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .referer(false)
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(class.read_timeout() / time_divisor.max(1))
                // Generic: no user, machine or version details.
                .user_agent("aftersight")
                .build()
                .map_err(|_| EgressError::Config("an HTTPS client could not be built"))
        };
        Ok(Self {
            clients: [
                build(PurposeClass::Models)?,
                build(PurposeClass::Updates)?,
                build(PurposeClass::Cloud)?,
                build(PurposeClass::Lens)?,
            ],
        })
    }

    pub(crate) fn get(&self, class: PurposeClass) -> &reqwest::Client {
        &self.clients[class.index()]
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    // ring has no post-quantum key exchange; aws-lc-rs would, but it ships
    // OpenSSL-licensed C that deny.toml refuses.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

fn tls_config(trust: &Trust) -> Result<rustls::ClientConfig, EgressError> {
    let provider = provider();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|_| EgressError::Config("TLS could not be configured"))?;
    let mut config = match trust {
        Trust::Platform => {
            let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned();
            let verifier =
                rustls_platform_verifier::Verifier::new_with_extra_roots(roots, provider)
                    .map_err(|_| EgressError::Config("the system trust store is unavailable"))?;
            // Not "dangerous": this is the platform verifier, which checks the
            // chain against the OS store and the Mozilla roots.
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth()
        }
        #[cfg(any(test, feature = "test-network"))]
        Trust::TestCa(der) => {
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(rustls::pki_types::CertificateDer::from(der.clone()))
                .map_err(|_| EgressError::Config("the test CA was refused"))?;
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::resolve::SystemResolver;

    #[test]
    fn the_production_clients_build() {
        let gate = Arc::new(Gate::new(Arc::new(SystemResolver), HashMap::new(), None));
        assert!(Clients::build(&Trust::Platform, &gate, None, 1).is_ok());
    }

    #[test]
    fn proxy_comes_only_from_settings() {
        let none = aftersight_config::ProxySetting::default();
        assert!(ProxyConfig::from_settings(&none, None).expect("none").is_none());
        let explicit =
            aftersight_config::ProxySetting::Explicit(aftersight_config::ExplicitProxy {
                url: "http://proxy.corp:3128".to_owned(),
                no_proxy: vec!["intranet.corp".to_owned()],
            });
        let proxy = ProxyConfig::from_settings(&explicit, None).expect("valid").expect("some");
        assert_eq!(proxy.host(), Some("proxy.corp"));
        let bad = aftersight_config::ProxySetting::Explicit(aftersight_config::ExplicitProxy {
            url: "http://user:pw@proxy.corp:3128".to_owned(),
            no_proxy: Vec::new(),
        });
        assert!(ProxyConfig::from_settings(&bad, None).is_err());
    }
}
