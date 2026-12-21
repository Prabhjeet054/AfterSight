//! Network-boundary checks that stay with this crate: the model host for
//! tests is a dev-dependency only, and downloads use rustls, never native TLS.
//!
//! The workspace-wide "no HTTP client or outbound socket outside one crate"
//! grep that lived here in Phase 1 is now `scripts/ci/single-egress.sh`
//! (Phase 2 Prompt 01), which allows only `aftersight-egress` (and, until
//! Prompt 11 moves model downloads onto the broker, this crate).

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
