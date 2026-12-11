//! Runs the app's real update path against a local HTTPS server, without
//! installing anything. Driven by `scripts/release/updater-local-test.sh`.
//!
//!     cargo run --features updater-local-test --example updater-https -- \
//!         <manifest url> <minisign public key> <running version>
//!
//! It builds a mock app whose updater config is the shipped one
//! (`requireSignedVersion`, no downgrades) with the given key and endpoint,
//! calls `update::check_for_update`, and, when an update is offered, calls
//! `update::verify_pending`: everything `install_update` does before
//! `install` (version match, package URL, download with signature and signed
//! version, version inside the package). Prints one JSON line:
//! `{"offered":bool,"version":..,"verified":bool,"error":..}`.
//!
//! The local certificate is self-signed, so this harness alone sets
//! `dangerousAcceptInvalidCerts`. TLS is not what is under test; the
//! shipped config does not set it, and `lib.rs` tests pin that.

use aftersight_desktop::update::{check_for_update, verify_pending, PendingUpdate};
use tauri::Manager;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [endpoint, pubkey, running] = args.as_slice() else {
        eprintln!("usage: updater-https <manifest url> <pubkey> <running version>");
        std::process::exit(2);
    };
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().version = Some(running.clone());
    context.config_mut().plugins.0.insert(
        "updater".into(),
        serde_json::json!({
            "pubkey": pubkey,
            "endpoints": [endpoint],
            "requireSignedVersion": true,
            "dangerousAcceptInvalidCerts": true,
        }),
    );
    let app = tauri::test::mock_builder()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(PendingUpdate::default())
        .build(context)
        .expect("mock app");
    let handle = app.handle().clone();
    let result = tauri::async_runtime::block_on(async move {
        let info = match check_for_update(handle.clone(), handle.state()).await {
            Ok(info) => info,
            Err(error) => {
                return serde_json::json!({"offered": false, "verified": false,
                    "error": serde_json::to_value(&error).unwrap_or_default()});
            }
        };
        if !info.available {
            return serde_json::json!({"offered": false, "verified": false, "error": null});
        }
        let version = info.version.clone().unwrap_or_default();
        let pending = handle.state::<PendingUpdate>();
        match verify_pending(&handle, &pending, &version).await {
            Ok((_, package)) => serde_json::json!({"offered": true, "version": version,
                "verified": true, "bytes": package.len(), "error": null}),
            Err(error) => serde_json::json!({"offered": true, "version": version,
                "verified": false, "error": serde_json::to_value(&error).unwrap_or_default()}),
        }
    });
    println!("{result}");
}
