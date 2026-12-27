//! Network-boundary checks that stay with this crate: the model host for
//! tests is a dev-dependency only, and this crate has no HTTP or TLS client
//! of its own: downloads go through `aftersight-egress` (P2-11).
//!
//! The workspace-wide "no HTTP client or outbound socket outside one crate"
//! grep is `scripts/ci/single-egress.sh`, which allows only `aftersight-egress`.

use std::fs;
use std::path::{Path, PathBuf};

/// Crates that may only ever be dev-dependencies.
const TEST_ONLY: &[&str] = &["aftersight-models-testkit"];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("workspace root")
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
fn the_models_crate_has_no_http_or_tls_client() {
    let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .expect("Cargo.toml");
    for banned in ["reqwest", "hyper", "rustls", "native-tls", "ureq", "curl"] {
        assert!(
            !text.lines().any(|line| line.trim_start().starts_with(banned)),
            "aftersight-models depends on {banned}; downloads go through aftersight-egress"
        );
    }
    assert!(text.contains("aftersight-egress"), "downloads go through aftersight-egress");
}
