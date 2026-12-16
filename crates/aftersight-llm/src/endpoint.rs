//! The Ollama address, pinned once (ADR 0027).
//!
//! The base URL is parsed without DNS. `127.0.0.1` and `[::1]` are taken as
//! written; the literal name `localhost` maps to `127.0.0.1` without a lookup,
//! so `/etc/hosts` or a resolver cannot point it elsewhere. Every other host,
//! every other spelling of a loopback address (`127.1`, `0x7f.1`, `[::ffff:…]`)
//! and anything after the authority but a single `/` is refused. The client
//! then connects to this socket address directly: no resolver, no proxy.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::error::LlmError;

/// A pinned loopback socket address for Ollama.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    addr: SocketAddr,
}

impl Endpoint {
    /// Parses and pins `url`.
    ///
    /// # Errors
    ///
    /// [`LlmError::NotLoopback`] for anything but `http://127.0.0.1[:port]`,
    /// `http://[::1][:port]` or `http://localhost[:port]`, optionally with a
    /// trailing `/`.
    pub fn parse(url: &str) -> Result<Self, LlmError> {
        let rest = url.strip_prefix("http://").ok_or(LlmError::NotLoopback)?;
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.is_empty()
            || authority.bytes().any(|b| matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\'))
            || !authority.is_ascii()
        {
            return Err(LlmError::NotLoopback);
        }
        let (host, port) = split_port(authority)?;
        let ip = match host {
            "127.0.0.1" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
            "[::1]" => IpAddr::V6(Ipv6Addr::LOCALHOST),
            _ => return Err(LlmError::NotLoopback),
        };
        Ok(Self { addr: SocketAddr::new(ip, port) })
    }

    /// The pinned socket address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The `Host` header value: the pinned address, never a name.
    pub(crate) fn host_header(&self) -> String {
        self.addr.to_string()
    }
}

fn split_port(authority: &str) -> Result<(&str, u16), LlmError> {
    let (host, port) = if let Some(end) = authority.strip_prefix('[').and_then(|s| s.find(']')) {
        let host = &authority[..end + 2];
        (host, authority[end + 2..].strip_prefix(':'))
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        None => 80,
        Some(port) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            port.parse::<u16>().map_err(|_| LlmError::NotLoopback)?
        }
        Some(_) => return Err(LlmError::NotLoopback),
    };
    if port == 0 {
        return Err(LlmError::NotLoopback);
    }
    Ok((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_literals_and_localhost_are_pinned_without_dns() {
        let v4 = SocketAddr::from(([127, 0, 0, 1], 11434));
        assert_eq!(Endpoint::parse("http://127.0.0.1:11434").map(|e| e.addr()), Ok(v4));
        assert_eq!(Endpoint::parse("http://localhost:11434/").map(|e| e.addr()), Ok(v4));
        let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 11434);
        assert_eq!(Endpoint::parse("http://[::1]:11434").map(|e| e.addr()), Ok(v6));
        assert_eq!(Endpoint::parse("http://localhost").map(|e| e.addr().port()), Ok(80));
        assert_eq!(
            Endpoint::parse("http://[::1]:11434").map(|e| e.host_header()).as_deref(),
            Ok("[::1]:11434")
        );
    }

    #[test]
    fn everything_else_is_refused_before_any_connection() {
        for url in [
            "https://127.0.0.1:11434",
            "http://10.0.0.5:11434",
            "http://192.168.1.20:11434",
            "http://ollama.internal:11434",
            "http://localhost.example.com:11434",
            "http://LOCALHOST:11434",
            "http://127.1:11434",
            "http://0x7f000001:11434",
            "http://2130706433:11434",
            "http://127.0.0.2:11434",
            "http://0.0.0.0:11434",
            "http://[::]:11434",
            "http://[::ffff:127.0.0.1]:11434",
            "http://[::1%lo0]:11434",
            "http://user@127.0.0.1:11434",
            "http://127.0.0.1:11434@10.0.0.5",
            "http://127.0.0.1:11434/api",
            "http://127.0.0.1:11434?x=1",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:",
            "http://127.0.0.1:+80",
            "http://",
            "127.0.0.1:11434",
        ] {
            assert_eq!(Endpoint::parse(url), Err(LlmError::NotLoopback), "{url}");
        }
    }
}
