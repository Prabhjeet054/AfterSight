//! Name resolution with the address check every purpose shares.
//!
//! The broker resolves a host and refuses it before connecting when any
//! answer is not public ([`crate::policy::is_public`]). The HTTP clients
//! resolve through the same [`Gate`], so a second lookup at connect time
//! (DNS rebinding) is checked too, and every redirect hop is checked.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};

use crate::policy::is_public;

/// A boxed future, so resolvers and sinks can be trait objects.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Resolves a host name to addresses. [`SystemResolver`] in production.
pub trait Resolver: Send + Sync {
    /// The addresses for `host`.
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>>;
}

/// The operating system's resolver (`getaddrinfo`), on a blocking thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host, 0)).await?;
            Ok(addrs.map(|addr| addr.ip()).collect())
        })
    }
}

/// Why a host was refused before connecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddrRefusal {
    /// The name did not resolve.
    Unresolved,
    /// An answer is loopback, private, link-local or otherwise not public.
    NotPublic,
}

/// Resolution plus the address check.
pub(crate) struct Gate {
    resolver: Arc<dyn Resolver>,
    /// Test-only host pins (`test-network`): reached as given, unchecked.
    pins: HashMap<String, SocketAddr>,
    /// The configured proxy host: the user chose it, so it may be on the
    /// local network. Targets reached through it are still checked.
    proxy_host: Option<String>,
    /// Hosts of cloud providers the user marked "private gateway" (P2-13),
    /// by provider id: their answers may be private. Every request to one is
    /// marked in the ledger.
    private: RwLock<HashMap<i64, String>>,
}

impl Gate {
    pub(crate) fn new(
        resolver: Arc<dyn Resolver>,
        pins: HashMap<String, SocketAddr>,
        proxy_host: Option<String>,
    ) -> Self {
        let pins = pins.into_iter().map(|(host, addr)| (host.to_ascii_lowercase(), addr)).collect();
        Self {
            resolver,
            pins,
            proxy_host: proxy_host.map(|host| host.to_ascii_lowercase()),
            private: RwLock::new(HashMap::new()),
        }
    }

    /// Marks (or, with `None`, unmarks) a provider's host as a private gateway.
    pub(crate) fn set_private(&self, provider_id: i64, host: Option<&str>) {
        let mut private = self.private.write().unwrap_or_else(PoisonError::into_inner);
        match host {
            Some(host) => {
                private.insert(provider_id, host.to_ascii_lowercase());
            }
            None => {
                private.remove(&provider_id);
            }
        }
    }

    /// True when `host` belongs to a provider marked as a private gateway.
    pub(crate) fn is_private_gateway(&self, host: &str) -> bool {
        self.private
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .any(|private| private.eq_ignore_ascii_case(host))
    }

    /// The addresses to connect to, port 0 unless pinned. Refused when the
    /// name does not resolve or any answer is not public.
    pub(crate) async fn check(&self, host: &str) -> Result<Vec<SocketAddr>, AddrRefusal> {
        let host = host.to_ascii_lowercase();
        if let Some(addr) = self.pins.get(&host) {
            return Ok(vec![*addr]);
        }
        let answers = self.resolver.resolve(&host).await.map_err(|_| AddrRefusal::Unresolved)?;
        if self.proxy_host.as_deref() == Some(host.as_str()) || self.is_private_gateway(&host) {
            return non_empty(answers.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect());
        }
        if answers.iter().any(|ip| !is_public(*ip)) {
            return Err(AddrRefusal::NotPublic);
        }
        non_empty(answers.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect())
    }

    /// True when `host` is reached through the configured proxy's own
    /// resolution, so a local lookup failure is not a refusal.
    pub(crate) fn has_proxy(&self) -> bool {
        self.proxy_host.is_some()
    }
}

fn non_empty(addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, AddrRefusal> {
    if addrs.is_empty() {
        Err(AddrRefusal::Unresolved)
    } else {
        Ok(addrs)
    }
}

/// The [`Gate`] as reqwest's resolver.
pub(crate) struct GateResolver(pub(crate) Arc<Gate>);

#[derive(Debug)]
struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("address refused by the egress policy")
    }
}

impl std::error::Error for Refused {}

impl reqwest::dns::Resolve for GateResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let gate = Arc::clone(&self.0);
        Box::pin(async move {
            let addrs = gate.check(name.as_str()).await.map_err(|_| Box::new(Refused))?;
            let addrs: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MapResolver(HashMap<&'static str, Vec<IpAddr>>);

    impl Resolver for MapResolver {
        fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
            let found = self.0.get(host).cloned();
            Box::pin(async move { found.ok_or_else(|| io::Error::other("nxdomain")) })
        }
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("ip")
    }

    #[tokio::test]
    async fn any_private_answer_refuses_the_host() {
        let resolver = MapResolver(HashMap::from([
            ("public.example", vec![ip("140.82.112.3")]),
            ("mixed.example", vec![ip("140.82.112.3"), ip("10.0.0.5")]),
            ("loop.example", vec![ip("127.0.0.1")]),
            ("proxy.corp", vec![ip("10.1.1.1")]),
        ]));
        let gate = Gate::new(Arc::new(resolver), HashMap::new(), Some("proxy.corp".to_owned()));
        assert!(gate.check("public.example").await.is_ok());
        assert_eq!(gate.check("mixed.example").await, Err(AddrRefusal::NotPublic));
        assert_eq!(gate.check("LOOP.example").await, Err(AddrRefusal::NotPublic));
        assert_eq!(gate.check("missing.example").await, Err(AddrRefusal::Unresolved));
        assert!(gate.check("proxy.corp").await.is_ok(), "the configured proxy may be local");
    }

    #[tokio::test]
    async fn only_a_marked_private_gateway_may_resolve_privately() {
        let resolver = MapResolver(HashMap::from([
            ("llm.corp.example", vec![ip("10.2.3.4")]),
            ("other.corp.example", vec![ip("10.2.3.5")]),
        ]));
        let gate = Gate::new(Arc::new(resolver), HashMap::new(), None);
        assert_eq!(gate.check("llm.corp.example").await, Err(AddrRefusal::NotPublic));
        gate.set_private(7, Some("LLM.corp.example"));
        assert!(gate.check("llm.corp.example").await.is_ok());
        assert!(gate.is_private_gateway("llm.corp.example"));
        assert_eq!(gate.check("other.corp.example").await, Err(AddrRefusal::NotPublic));
        gate.set_private(7, None);
        assert_eq!(gate.check("llm.corp.example").await, Err(AddrRefusal::NotPublic));
    }
}
