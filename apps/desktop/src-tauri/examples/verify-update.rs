//! Checks an updater package the way the app does before installing it.
//!
//! ```sh
//! cargo run --example verify-update -- <Aftersight.app.tar.gz> <.sig> <version> [pubkey]
//! ```
//!
//! 1. The minisign signature (Ed25519) verifies against the public key in
//!    `tauri.conf.json`, or the base64 key given as the fourth argument.
//! 2. The signed trusted comment carries `version:<version>`.
//! 3. The `.app` inside has `CFBundleShortVersionString` equal to `<version>`.
//!
//! Exit 0 when all hold, 1 otherwise. The release workflow runs it on the
//! artifacts it is about to publish.

use std::process::ExitCode;

use aftersight_desktop::update::{bundle_version, PUBKEY_PLACEHOLDER};
use base64::Engine as _;
use minisign_verify::{PublicKey, Signature};

fn decode(text: &str) -> Result<String, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|error| format!("not base64: {error}"))?;
    String::from_utf8(bytes).map_err(|_| "not UTF-8".to_owned())
}

fn configured_pubkey() -> Result<String, String> {
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../tauri.conf.json")).map_err(|e| e.to_string())?;
    let key = config["plugins"]["updater"]["pubkey"].as_str().unwrap_or_default().to_owned();
    if key.is_empty() || key == PUBKEY_PLACEHOLDER {
        return Err("tauri.conf.json has no updater public key".to_owned());
    }
    Ok(key)
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [package, signature, version, rest @ ..] = args.as_slice() else {
        return Err("usage: verify-update <package> <signature> <version> [pubkey]".to_owned());
    };
    let pubkey = match rest.first() {
        Some(key) => key.clone(),
        None => configured_pubkey()?,
    };
    let package = std::fs::read(package).map_err(|e| format!("package: {e}"))?;
    let signature = std::fs::read_to_string(signature).map_err(|e| format!("signature: {e}"))?;
    let key = PublicKey::decode(&decode(&pubkey)?).map_err(|e| format!("public key: {e}"))?;
    let signature =
        Signature::decode(&decode(&signature)?).map_err(|e| format!("signature: {e}"))?;
    key.verify(&package, &signature, false)
        .map_err(|e| format!("signature does not verify: {e}"))?;
    let signed = signature
        .trusted_comment()
        .split('\t')
        .find_map(|field| field.strip_prefix("version:"))
        .ok_or("the signature does not carry a version (sign with --app-version)")?;
    let expected = semver::Version::parse(version.trim_start_matches('v'))
        .map_err(|e| format!("version: {e}"))?;
    let signed = semver::Version::parse(signed.trim_start_matches('v'))
        .map_err(|e| format!("signed version: {e}"))?;
    if signed != expected {
        return Err(format!("signed for {signed}, expected {expected}"));
    }
    let bundle = bundle_version(&package).map_err(|e| e.message)?;
    if bundle != expected {
        return Err(format!("the app inside is {bundle}, expected {expected}"));
    }
    println!("ok: signature, signed version, and bundle version are {expected}");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("verify-update: {message}");
            ExitCode::FAILURE
        }
    }
}
