//! Test-only: installs a Silero file through the real `ModelStore`, so the
//! VAD is opened from a genuine `VerifiedModelPath` and never from a bare
//! path. The manifest entry is the repository's `silero-vad` entry (same URL,
//! hash, and size), re-signed with the throwaway test key; the local test
//! host serves the bytes. A file that does not match the pinned hash is
//! refused by the store.

use std::path::Path;
use std::sync::Arc;

use aftersight_core::TestClock;
use aftersight_models::{
    CancellationToken, InstallReason, Manifest, ModelId, ModelStore, NoProgress, VerifiedModelPath,
};
use aftersight_models_testkit::{
    sign_test_manifest, test_manifest_key, FileRoute, Route, TestHost,
};

/// The `silero-vad` entry of `models/manifest.json`.
pub fn silero_entry() -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models/manifest.json");
    let text = std::fs::read(path).expect("models/manifest.json");
    let manifest: serde_json::Value = serde_json::from_slice(&text).expect("manifest json");
    manifest["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|model| model["id"] == "silero-vad")
        .cloned()
        .expect("silero-vad entry")
}

/// The cached model from `python3 -I evals/vad/fetch_model.py`, if fetched.
pub fn cached_model() -> Option<std::path::PathBuf> {
    let entry = silero_entry();
    let sha = entry["sha256"].as_str()?;
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../evals/vad/.cache")
        .join(format!("silero-vad-{}.onnx", &sha[..16]));
    path.exists().then_some(path)
}

/// Installs `model_bytes` under `data_dir` and opens it.
pub async fn install(data_dir: &Path, model_bytes: Vec<u8>) -> VerifiedModelPath {
    let entry = silero_entry();
    let url = entry["url"].as_str().expect("url").to_owned();
    let json =
        serde_json::to_vec(&serde_json::json!({ "schema": 1, "models": [entry] })).expect("json");
    let manifest = Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key())
        .expect("test manifest");
    let host = TestHost::start().await;
    host.route(&url, Route::File(FileRoute::new(model_bytes)));
    let store = ModelStore::with_transport(
        data_dir,
        manifest,
        Arc::new(TestClock::new(1_700_000_000_000)),
        host.transport(),
    )
    .expect("store")
    .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX)));
    let id = ModelId::parse("silero-vad").expect("id");
    store
        .download(&id, InstallReason::AudioConsent, &NoProgress, &CancellationToken::new())
        .await
        .expect("install silero-vad");
    store.open(&id).expect("open verified model")
}
