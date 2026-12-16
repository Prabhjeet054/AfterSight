//! The daemon's only network code is this crate (model downloads) and the
//! API's listener. This test greps the workspace so a new HTTP client or
//! outbound socket anywhere else fails CI.

use std::fs;
use std::path::{Path, PathBuf};

/// Outbound HTTP client crates. Only `aftersight-models` may depend on one.
const CLIENT_CRATES: &[&str] = &[
    "reqwest",
    "ureq",
    "isahc",
    "attohttpc",
    "curl",
    "surf",
    "awc",
    "hyper-rustls",
    "hyper-tls",
    "native-tls",
];

/// Source patterns that open an outbound connection or build an HTTP client.
const CLIENT_PATTERNS: &[&str] = &[
    "reqwest",
    "ureq::",
    "isahc",
    "attohttpc",
    "curl::",
    "surf::",
    "hyper::client",
    "hyper_util::client",
    "TcpStream",
    "UdpSocket",
    "ToSocketAddrs",
    "lookup_host",
];

/// Files outside this crate allowed to match, the patterns each may use, and
/// why.
const ALLOWED: &[(&str, &[&str], &str)] = &[
    (
        "crates/aftersight-api/src/client.rs",
        &["hyper::client", "hyper_util::client"],
        "the CLI's and app's client for the daemon's own Unix socket; never TCP",
    ),
    (
        "crates/aftersight-llm/src/http.rs",
        &["hyper::client", "TcpStream"],
        "the Ollama client (P1-19): one TCP connection to a pinned loopback address, \
         no DNS, no proxy, no redirects; its own tests in aftersight-llm/tests",
    ),
    (
        "crates/aftersight-models-testkit/src/lib.rs",
        &["TcpStream"],
        "the local HTTPS model host for tests; a dev-dependency only (checked below)",
    ),
];

/// Crates that may only ever be dev-dependencies.
const TEST_ONLY: &[&str] = &["aftersight-models-testkit"];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("workspace root")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn crate_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(root.join("crates"))
        .expect("crates/")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join("Cargo.toml").is_file())
        .collect();
    dirs.sort();
    dirs
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

#[test]
fn no_http_client_or_outbound_socket_outside_aftersight_models() {
    let root = workspace_root();
    let mut problems = Vec::new();
    let mut scanned = 0;
    for dir in crate_dirs(&root) {
        if dir.ends_with("aftersight-models") {
            continue;
        }
        let mut files = Vec::new();
        rust_files(&dir.join("src"), &mut files);
        for file in files {
            scanned += 1;
            let rel = relative(&root, &file);
            let text = fs::read_to_string(&file).expect("read");
            let allowed: &[&str] = ALLOWED
                .iter()
                .find(|(path, _, _)| *path == rel)
                .map_or(&[], |(_, patterns, _)| *patterns);
            for pattern in CLIENT_PATTERNS {
                if text.contains(pattern) && !allowed.contains(pattern) {
                    problems.push(format!("{rel}: `{pattern}`"));
                }
            }
        }
    }
    assert!(scanned > 50, "scanned only {scanned} files; the walk is broken");
    assert!(
        problems.is_empty(),
        "network code outside aftersight-models:\n{}",
        problems.join("\n")
    );
}

#[test]
fn no_crate_but_aftersight_models_depends_on_an_http_client() {
    let root = workspace_root();
    let mut problems = Vec::new();
    for dir in crate_dirs(&root) {
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
        let text = fs::read_to_string(dir.join("Cargo.toml")).expect("Cargo.toml");
        for line in text.lines() {
            let key = line.split('=').next().unwrap_or("").trim();
            if CLIENT_CRATES.contains(&key) && name != "aftersight-models" {
                problems.push(format!("{name} depends on {key}"));
            }
            // hyper's client is allowed only in the API, for its Unix-socket
            // client, and in the loopback-only Ollama client (P1-19).
            if key == "hyper"
                && line.contains("\"client\"")
                && !["aftersight-api", "aftersight-llm"].contains(&name.as_str())
            {
                problems.push(format!("{name} enables hyper's client"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn test_only_crates_are_dev_dependencies_only() {
    let root = workspace_root();
    let mut problems = Vec::new();
    let mut dev_uses = 0;
    for dir in crate_dirs(&root) {
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
        let text = fs::read_to_string(dir.join("Cargo.toml")).expect("Cargo.toml");
        let mut section = String::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                section = trimmed.to_owned();
                continue;
            }
            let key = trimmed.split('=').next().unwrap_or("").trim();
            if TEST_ONLY.contains(&key) {
                if section == "[dev-dependencies]" {
                    dev_uses += 1;
                } else {
                    problems.push(format!("{name}: {key} under {section}"));
                }
            }
        }
    }
    assert!(dev_uses > 0, "no crate uses the testkit; the scan is broken");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_models_crate_uses_rustls_and_never_native_tls() {
    let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .expect("Cargo.toml");
    let reqwest =
        text.lines().find(|line| line.starts_with("reqwest")).expect("reqwest dependency");
    assert!(reqwest.contains("default-features = false"), "{reqwest}");
    assert!(reqwest.contains("rustls-no-provider"), "{reqwest}");
    for banned in ["native-tls", "default-tls", "system-proxy", "\"rustls\""] {
        assert!(!reqwest.contains(banned), "{reqwest}");
    }
}
