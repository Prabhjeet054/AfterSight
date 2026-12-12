//! Which hosts a manifest URL, and a redirect, may name.

use reqwest::Url;

/// Hosts a manifest `url` may name: the upstream publishers' own sites.
pub const MANIFEST_HOSTS: &[&str] = &["huggingface.co", "github.com", "raw.githubusercontent.com"];

/// Download hosts a redirect from a manifest host may reach, beside
/// [`MANIFEST_HOSTS`]. Hugging Face serves files from its own `hf.co` CDN
/// subdomains; GitHub serves release assets from these two hosts.
pub const REDIRECT_HOSTS: &[&str] =
    &["release-assets.githubusercontent.com", "objects.githubusercontent.com"];

/// Subdomain suffixes a redirect may reach.
pub const REDIRECT_HOST_SUFFIXES: &[&str] = &[".hf.co"];

/// Most redirects one download may follow.
pub const MAX_REDIRECTS: usize = 5;

/// True when `url` may appear in the manifest: `https`, default port, no user
/// info, query, or fragment, and a host in [`MANIFEST_HOSTS`].
#[must_use]
pub fn manifest_url_allowed(url: &Url) -> bool {
    https_shape(url)
        && url.query().is_none()
        && url.fragment().is_none()
        && domain(url).is_some_and(|host| MANIFEST_HOSTS.contains(&host))
}

/// True when a download may follow a redirect to `url`. Redirect targets carry
/// signed query strings, so a query is allowed here.
#[must_use]
pub fn redirect_allowed(url: &Url) -> bool {
    https_shape(url)
        && domain(url).is_some_and(|host| {
            MANIFEST_HOSTS.contains(&host)
                || REDIRECT_HOSTS.contains(&host)
                || REDIRECT_HOST_SUFFIXES
                    .iter()
                    .any(|suffix| host.len() > suffix.len() && host.ends_with(suffix))
        })
}

fn https_shape(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
}

/// The host when it is a domain name. IP literals are never allowed.
fn domain(url: &Url) -> Option<&str> {
    match url.host()? {
        url::Host::Domain(name) => Some(name),
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => None,
    }
}

/// The last path segment, which must equal the file name the manifest gives.
pub(crate) fn last_segment(url: &Url) -> Option<&str> {
    url.path_segments()?.next_back().filter(|segment| !segment.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("url")
    }

    #[test]
    fn manifest_urls_are_upstream_https_only() {
        assert!(manifest_url_allowed(&url("https://huggingface.co/org/repo/resolve/abc/f.onnx")));
        assert!(manifest_url_allowed(&url("https://github.com/o/r/releases/download/t/f.onnx")));
        for bad in [
            "http://huggingface.co/org/repo/resolve/abc/f.onnx",
            "https://huggingface.co:8443/org/f.onnx",
            "https://user@huggingface.co/org/f.onnx",
            "https://huggingface.co/org/f.onnx?download=1",
            "https://huggingface.co/org/f.onnx#x",
            "https://huggingface.co.evil.com/org/f.onnx",
            "https://evil-huggingface.co/f.onnx",
            "https://us.aws.cdn.hf.co/f.onnx",
            "https://140.82.112.3/f.onnx",
            "https://[::1]/f.onnx",
            "file:///etc/passwd",
        ] {
            assert!(!manifest_url_allowed(&url(bad)), "{bad}");
        }
    }

    #[test]
    fn redirects_stay_on_the_publishers_cdns() {
        for good in [
            "https://us.aws.cdn.hf.co/xet-bridge-us/abc?X-Amz-Signature=1",
            "https://cas-bridge.xethub.hf.co/x",
            "https://cdn-lfs.hf.co/x",
            "https://release-assets.githubusercontent.com/github-production-release-asset/1/2",
            "https://raw.githubusercontent.com/o/r/sha/f.onnx",
        ] {
            assert!(redirect_allowed(&url(good)), "{good}");
        }
        for bad in [
            "http://cdn-lfs.hf.co/x",
            "https://hf.co.evil.com/x",
            "https://evilhf.co/x",
            "https://hf.co/x",
            "https://githubusercontent.com/x",
            "https://gist.githubusercontent.com/x",
            "https://example.com/x",
            "https://10.0.0.1/x",
        ] {
            assert!(!redirect_allowed(&url(bad)), "{bad}");
        }
    }
}
