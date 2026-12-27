//! Which hosts a manifest URL, and a redirect, may name. The lists and checks
//! live in `aftersight-egress`, which enforces them on every request
//! (purpose `ModelDownload`); manifest validation uses the same functions.

use url::Url;

/// Hosts a manifest `url` may name: the upstream publishers' own sites.
pub const MANIFEST_HOSTS: &[&str] = aftersight_egress::MODEL_HOSTS;

/// Download hosts a redirect from a manifest host may reach, beside
/// [`MANIFEST_HOSTS`].
pub const REDIRECT_HOSTS: &[&str] = aftersight_egress::MODEL_REDIRECT_HOSTS;

/// Subdomain suffixes a redirect may reach.
pub const REDIRECT_HOST_SUFFIXES: &[&str] = aftersight_egress::MODEL_REDIRECT_HOST_SUFFIXES;

/// Most redirects one download may follow.
pub const MAX_REDIRECTS: usize = aftersight_egress::MAX_REDIRECTS;

/// True when `url` may appear in the manifest: `https`, default port, no user
/// info, query, or fragment, and a host in [`MANIFEST_HOSTS`].
#[must_use]
pub fn manifest_url_allowed(url: &Url) -> bool {
    aftersight_egress::model_url_allowed(url)
}

/// True when a download may follow a redirect to `url`. Redirect targets carry
/// signed query strings, so a query is allowed here.
#[must_use]
pub fn redirect_allowed(url: &Url) -> bool {
    aftersight_egress::model_redirect_allowed(url)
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
