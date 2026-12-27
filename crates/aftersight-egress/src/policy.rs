//! Which hosts each purpose may reach, and which addresses no purpose may.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::Url;

use crate::purpose::Purpose;

/// Hosts a model manifest URL may name: the upstream publishers' own sites.
pub const MODEL_HOSTS: &[&str] = &["huggingface.co", "github.com", "raw.githubusercontent.com"];

/// Download hosts a redirect from a model host may reach, beside
/// [`MODEL_HOSTS`]. Hugging Face serves files from its own `hf.co` CDN
/// subdomains; GitHub serves release assets from these two hosts.
pub const MODEL_REDIRECT_HOSTS: &[&str] =
    &["release-assets.githubusercontent.com", "objects.githubusercontent.com"];

/// Subdomain suffixes a model redirect may reach.
pub const MODEL_REDIRECT_HOST_SUFFIXES: &[&str] = &[".hf.co"];

/// The updater host: the release manifest and packages are on GitHub releases.
pub const UPDATE_HOSTS: &[&str] = &["github.com"];

/// Where GitHub redirects release downloads.
pub const UPDATE_REDIRECT_HOSTS: &[&str] =
    &["release-assets.githubusercontent.com", "objects.githubusercontent.com"];

/// Longest host name accepted.
pub const MAX_HOST_LEN: usize = 253;

/// True when `url` may appear in a model manifest: `https`, default port, no
/// user info, query or fragment, and a host in [`MODEL_HOSTS`].
#[must_use]
pub fn model_url_allowed(url: &Url) -> bool {
    https_shape(url)
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && domain(url).is_some_and(|host| MODEL_HOSTS.contains(&host))
}

/// True when a model download may follow a redirect to `url`. Redirect
/// targets carry signed query strings, so a query is allowed here.
#[must_use]
pub fn model_redirect_allowed(url: &Url) -> bool {
    https_shape(url)
        && url.port().is_none()
        && domain(url).is_some_and(|host| {
            MODEL_HOSTS.contains(&host)
                || MODEL_REDIRECT_HOSTS.contains(&host)
                || MODEL_REDIRECT_HOST_SUFFIXES
                    .iter()
                    .any(|suffix| host.len() > suffix.len() && host.ends_with(suffix))
        })
}

/// True when an update request may go to `url`: `https` on [`UPDATE_HOSTS`],
/// default port, no user info, query or fragment.
#[must_use]
pub fn update_url_allowed(url: &Url) -> bool {
    https_shape(url)
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && domain(url).is_some_and(|host| UPDATE_HOSTS.contains(&host))
}

/// True when an update request may follow a redirect to `url`.
#[must_use]
pub fn update_redirect_allowed(url: &Url) -> bool {
    https_shape(url)
        && url.port().is_none()
        && domain(url).is_some_and(|host| {
            UPDATE_HOSTS.contains(&host) || UPDATE_REDIRECT_HOSTS.contains(&host)
        })
}

/// `https`, no user name or password.
fn https_shape(url: &Url) -> bool {
    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
}

/// The host when it is a domain name. IP literals are never allowed: every
/// allowlist is of names, and every name is resolved and checked.
pub(crate) fn domain(url: &Url) -> Option<&str> {
    match url.host()? {
        url::Host::Domain(name) if !name.is_empty() && name.len() <= MAX_HOST_LEN => Some(name),
        url::Host::Domain(_) | url::Host::Ipv4(_) | url::Host::Ipv6(_) => None,
    }
}

/// A cloud provider's configured base: one host and port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    host: String,
    port: Option<u16>,
}

impl Endpoint {
    /// From a provider's base URL: `https`, a domain name, no user info.
    /// `None` for anything else.
    #[must_use]
    pub fn from_base_url(url: &Url) -> Option<Self> {
        if !https_shape(url) {
            return None;
        }
        let host = domain(url)?;
        Some(Self { host: host.to_ascii_lowercase(), port: url.port() })
    }

    /// The host name.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    fn matches(&self, url: &Url) -> bool {
        https_shape(url)
            && url.port() == self.port
            && domain(url).is_some_and(|host| host.eq_ignore_ascii_case(&self.host))
    }
}

/// Hosts configured at run time: cloud provider bases and lens grants.
#[derive(Debug, Default)]
pub(crate) struct HostRegistry {
    llm: HashMap<i64, Endpoint>,
    stt: HashMap<i64, Endpoint>,
    lenses: HashMap<i64, Vec<String>>,
}

impl HostRegistry {
    pub(crate) fn set_llm(&mut self, provider_id: i64, endpoint: Endpoint) {
        self.llm.insert(provider_id, endpoint);
    }

    pub(crate) fn set_stt(&mut self, provider_id: i64, endpoint: Endpoint) {
        self.stt.insert(provider_id, endpoint);
    }

    pub(crate) fn remove_provider(&mut self, provider_id: i64) {
        self.llm.remove(&provider_id);
        self.stt.remove(&provider_id);
    }

    /// Stores the hosts both declared in the lens manifest and granted by the
    /// user. Exact names only; a wildcard or IP literal is dropped.
    pub(crate) fn set_lens(&mut self, lens_id: i64, declared: &[String], granted: &[String]) {
        let mut hosts: Vec<String> = declared
            .iter()
            .map(|host| host.to_ascii_lowercase())
            .filter(|host| valid_exact_host(host))
            .filter(|host| granted.iter().any(|granted| granted.eq_ignore_ascii_case(host)))
            .collect();
        hosts.sort();
        hosts.dedup();
        self.lenses.insert(lens_id, hosts);
    }

    pub(crate) fn remove_lens(&mut self, lens_id: i64) {
        self.lenses.remove(&lens_id);
    }

    /// True when a request for `purpose` may start at `url`.
    pub(crate) fn request_allowed(&self, purpose: Purpose, url: &Url) -> bool {
        match purpose {
            Purpose::ModelDownload => model_url_allowed(url),
            Purpose::UpdateCheck => update_url_allowed(url),
            Purpose::CloudLlm { provider_id } => {
                self.llm.get(&provider_id).is_some_and(|endpoint| endpoint.matches(url))
            }
            Purpose::CloudStt { provider_id } => {
                self.stt.get(&provider_id).is_some_and(|endpoint| endpoint.matches(url))
            }
            Purpose::Lens { lens_id } => {
                https_shape(url)
                    && url.port().is_none()
                    && domain(url).is_some_and(|host| {
                        self.lenses.get(&lens_id).is_some_and(|hosts| {
                            hosts.iter().any(|granted| granted.eq_ignore_ascii_case(host))
                        })
                    })
            }
        }
    }

    /// True when a request for `purpose` that started at `first` may follow a
    /// redirect to `next`. Cloud and lens requests never leave their host.
    pub(crate) fn redirect_allowed(&self, purpose: Purpose, first: &Url, next: &Url) -> bool {
        match purpose {
            Purpose::ModelDownload => model_redirect_allowed(next),
            Purpose::UpdateCheck => update_redirect_allowed(next),
            Purpose::CloudLlm { .. } | Purpose::CloudStt { .. } | Purpose::Lens { .. } => {
                https_shape(next)
                    && next.port() == first.port()
                    && domain(next).is_some()
                    && domain(next) == domain(first)
                    && self.request_allowed(purpose, next)
            }
        }
    }
}

/// A lens host: lowercase letters, digits, dots and hyphens, at least one dot,
/// no wildcard, not an IP literal.
fn valid_exact_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_HOST_LEN
        && host.contains('.')
        && host.parse::<IpAddr>().is_err()
        && host.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '-')
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
}

/// True for an address on the public internet. Every purpose refuses the
/// rest: loopback, private (RFC 1918, ULA), link-local, carrier-grade NAT,
/// multicast, documentation, benchmarking and reserved ranges, and IPv6
/// forms that embed one of those IPv4 addresses.
#[must_use]
pub fn is_public(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(addr: Ipv4Addr) -> bool {
    let [a, b, c, _] = addr.octets();
    !(addr.is_unspecified()
        || addr.is_loopback()
        || addr.is_private()
        || addr.is_link_local()
        || addr.is_broadcast()
        || addr.is_multicast()
        || addr.is_documentation()
        || a == 0
        // 100.64.0.0/10 carrier-grade NAT.
        || (a == 100 && (64..128).contains(&b))
        // 192.0.0.0/24 IETF protocol assignments.
        || (a == 192 && b == 0 && c == 0)
        // 198.18.0.0/15 benchmarking.
        || (a == 198 && (b == 18 || b == 19))
        // 240.0.0.0/4 reserved.
        || a >= 240)
}

fn is_public_v6(addr: Ipv6Addr) -> bool {
    if let Some(v4) = embedded_v4(addr) {
        return is_public_v4(v4);
    }
    let segments = addr.segments();
    let first = segments[0];
    !(addr.is_unspecified()
        || addr.is_loopback()
        || addr.is_multicast()
        // fc00::/7 unique local.
        || (first & 0xfe00) == 0xfc00
        // fe80::/10 link-local.
        || (first & 0xffc0) == 0xfe80
        // fec0::/10 deprecated site-local.
        || (first & 0xffc0) == 0xfec0
        // 2001:db8::/32 documentation.
        || (first == 0x2001 && segments[1] == 0x0db8)
        // 100::/64 discard.
        || (first == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0))
}

/// The IPv4 address inside an IPv4-mapped (`::ffff:a.b.c.d`), IPv4-compatible
/// (`::a.b.c.d`), NAT64 (`64:ff9b::/96`) or 6to4 (`2002::/16`) address.
fn embedded_v4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = addr.segments();
    let o = addr.octets();
    let tail = Ipv4Addr::new(o[12], o[13], o[14], o[15]);
    if s[..5] == [0, 0, 0, 0, 0] && (s[5] == 0xffff || (s[5] == 0 && (s[6] != 0 || s[7] > 1))) {
        return Some(tail);
    }
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        return Some(tail);
    }
    if s[0] == 0x2002 {
        return Some(Ipv4Addr::new(o[2], o[3], o[4], o[5]));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("url")
    }

    #[test]
    fn model_urls_are_upstream_https_only() {
        assert!(model_url_allowed(&url("https://huggingface.co/org/repo/resolve/abc/f.onnx")));
        for bad in [
            "http://huggingface.co/org/f.onnx",
            "https://huggingface.co:8443/org/f.onnx",
            "https://user@huggingface.co/org/f.onnx",
            "https://huggingface.co/org/f.onnx?download=1",
            "https://huggingface.co.evil.com/org/f.onnx",
            "https://140.82.112.3/f.onnx",
            "https://[::1]/f.onnx",
        ] {
            assert!(!model_url_allowed(&url(bad)), "{bad}");
        }
    }

    #[test]
    fn update_urls_stay_on_github_releases() {
        assert!(update_url_allowed(&url(
            "https://github.com/Prabhjeet054/AfterSight/releases/latest/download/latest.json"
        )));
        assert!(update_redirect_allowed(&url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/1?sig=x"
        )));
        for bad in [
            "http://github.com/a/latest.json",
            "https://github.com:444/a/latest.json",
            "https://huggingface.co/a/latest.json",
            "https://github.com.evil.example/a/latest.json",
        ] {
            assert!(!update_url_allowed(&url(bad)), "{bad}");
        }
        assert!(!update_redirect_allowed(&url("https://cdn-lfs.hf.co/x")));
    }

    #[test]
    fn cloud_requests_go_only_to_the_configured_base_host() {
        let mut registry = HostRegistry::default();
        let endpoint = Endpoint::from_base_url(&url("https://API.provider.example/v1")).unwrap();
        registry.set_llm(4, endpoint);
        let purpose = Purpose::CloudLlm { provider_id: 4 };
        assert!(registry.request_allowed(purpose, &url("https://api.provider.example/v1/chat")));
        for bad in [
            "https://other.example/v1/chat",
            "https://api.provider.example:8443/v1/chat",
            "http://api.provider.example/v1/chat",
            "https://x.api.provider.example/v1/chat",
        ] {
            assert!(!registry.request_allowed(purpose, &url(bad)), "{bad}");
        }
        assert!(!registry.request_allowed(
            Purpose::CloudLlm { provider_id: 5 },
            &url("https://api.provider.example/")
        ));
        assert!(!registry.request_allowed(
            Purpose::CloudStt { provider_id: 4 },
            &url("https://api.provider.example/")
        ));
        let first = url("https://api.provider.example/v1/a");
        assert!(registry.redirect_allowed(
            purpose,
            &first,
            &url("https://api.provider.example/v1/b")
        ));
        assert!(!registry.redirect_allowed(purpose, &first, &url("https://cdn.example/v1/b")));
    }

    #[test]
    fn lens_hosts_are_declared_and_granted() {
        let mut registry = HostRegistry::default();
        let declared = vec![
            "api.weather.example".to_owned(),
            "*.evil.example".to_owned(),
            "tiles.example".to_owned(),
        ];
        let granted = vec!["api.weather.example".to_owned(), "*.evil.example".to_owned()];
        registry.set_lens(9, &declared, &granted);
        let lens = Purpose::Lens { lens_id: 9 };
        assert!(registry.request_allowed(lens, &url("https://api.weather.example/today")));
        assert!(
            !registry.request_allowed(lens, &url("https://tiles.example/1")),
            "declared, not granted"
        );
        assert!(
            !registry.request_allowed(lens, &url("https://a.evil.example/")),
            "wildcards never"
        );
        registry.remove_lens(9);
        assert!(!registry.request_allowed(lens, &url("https://api.weather.example/today")));
    }

    #[test]
    fn private_and_special_addresses_are_refused() {
        for bad in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.3.4",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "192.0.0.8",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "192.0.2.1",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "::127.0.0.1",
        ] {
            let addr: IpAddr = bad.parse().expect(bad);
            assert!(!is_public(addr), "{bad}");
        }
        for good in ["140.82.112.3", "1.1.1.1", "2606:4700::1111", "::ffff:140.82.112.3"] {
            let addr: IpAddr = good.parse().expect(good);
            assert!(is_public(addr), "{good}");
        }
    }
}
