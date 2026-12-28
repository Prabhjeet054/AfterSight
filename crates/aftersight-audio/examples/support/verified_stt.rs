//! Test and eval only: installs a speech-to-text model through the real
//! `ModelStore`, so engines are opened from a genuine `VerifiedModelPath` and
//! never from a bare path.
//!
//! The manifest entry is the repository's own (same URLs, hashes, sizes),
//! re-signed with the throwaway test key, because the release manifest key
//! is not in the repository. The local test host serves the files fetched by
//! `python3 -I evals/stt/fetch_models.py`; the store checks every byte
//! against the pinned SHA-256 as it installs, and again whenever it opens.
//! The installed store is kept under `evals/stt/.cache/store`, so a later
//! run re-verifies instead of reinstalling.

#![allow(dead_code)] // Each user takes the parts it needs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aftersight_core::TestClock;
use aftersight_models::{
    CancellationToken, InstallReason, Manifest, ModelId, ModelStore, NoProgress, VerifiedModelPath,
};
use aftersight_models_testkit::{
    sign_test_manifest, test_manifest_key, FileRoute, Route, TestHost,
};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The `models/manifest.json` entry for `id`.
pub fn entry(id: &str) -> serde_json::Value {
    let text = std::fs::read(repo().join("models/manifest.json")).expect("models/manifest.json");
    let manifest: serde_json::Value = serde_json::from_slice(&text).expect("manifest json");
    manifest["models"]
        .as_array()
        .expect("models")
        .iter()
        .find(|model| model["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("{id} is not in models/manifest.json"))
}

/// `(name, url)` of every file of `id`, the main file first.
pub fn files(id: &str) -> Vec<(String, String)> {
    let model = entry(id);
    let url = model["url"].as_str().expect("url").to_owned();
    let name = url.rsplit('/').next().expect("file name").to_owned();
    let mut out = vec![(name, url)];
    for extra in model["files"].as_array().into_iter().flatten() {
        out.push((
            extra["name"].as_str().expect("name").to_owned(),
            extra["url"].as_str().expect("url").to_owned(),
        ));
    }
    out
}

/// Where `fetch_models.py` keeps `id`'s files.
pub fn fetched_dir(id: &str) -> PathBuf {
    // STT and VAD models are fetched by evals/stt, diarization models by
    // evals/diarization, text-embedding models by evals/embed.
    let stt = repo().join("evals/stt/.cache/models").join(id);
    ["evals/diarization/.cache/models", "evals/embed/.cache/models"]
        .iter()
        .map(|cache| repo().join(cache).join(id))
        .find(|dir| !stt.exists() && dir.exists())
        .unwrap_or(stt)
}

/// Whether every file of `id` has been fetched.
pub fn is_fetched(id: &str) -> bool {
    files(id).iter().all(|(name, _)| fetched_dir(id).join(name).exists())
}

/// The persistent eval store.
pub fn store_dir() -> PathBuf {
    repo().join("evals/stt/.cache/store")
}

fn test_manifest(id: &str) -> Manifest {
    let json = serde_json::to_vec(&serde_json::json!({ "schema": 1, "models": [entry(id)] }))
        .expect("json");
    Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key())
        .expect("test manifest")
}

/// Opens `id` from the store under `data_dir` if it is installed, without
/// starting the test host, so it works with the network denied
/// (`sandbox-exec`). The store's own transport is never used to open.
pub fn open_installed(data_dir: &Path, id: &str) -> Option<VerifiedModelPath> {
    let store = ModelStore::without_network(
        data_dir,
        test_manifest(id),
        Arc::new(TestClock::new(1_700_000_000_000)),
    )
    .expect("store");
    let model_id = ModelId::parse(id).expect("id");
    store
        .is_installed(&model_id)
        .then(|| store.open(&model_id).unwrap_or_else(|error| panic!("open {id}: {error}")))
}

/// Opens `id` from the store under `data_dir`, installing it from the
/// fetched files first if needed.
pub async fn open_or_install(data_dir: &Path, id: &str) -> VerifiedModelPath {
    if let Some(verified) = open_installed(data_dir, id) {
        return verified;
    }
    let host = TestHost::start().await;
    let store = ModelStore::with_transport(
        data_dir,
        test_manifest(id),
        Arc::new(TestClock::new(1_700_000_000_000)),
        host.transport(),
    )
    .expect("store")
    .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX)));
    let model_id = ModelId::parse(id).expect("id");
    {
        assert!(
            is_fetched(id),
            "fetch {id} first: python3 -I evals/<stt|diarization|embed>/fetch_models.py"
        );
        for (name, url) in files(id) {
            let bytes = std::fs::read(fetched_dir(id).join(&name)).expect("fetched file");
            host.route(&url, Route::File(FileRoute::new(bytes)));
        }
        store
            .download(&model_id, InstallReason::UserAction, &NoProgress, &CancellationToken::new())
            .await
            .unwrap_or_else(|error| panic!("install {id}: {error}"));
    }
    store.open(&model_id).unwrap_or_else(|error| panic!("open {id}: {error}"))
}

/// Uninstalls `id` from the store under `data_dir`, as the user removing a
/// model does.
pub fn remove_installed(data_dir: &Path, id: &str) {
    let store = ModelStore::without_network(
        data_dir,
        test_manifest(id),
        Arc::new(TestClock::new(1_700_000_000_000)),
    )
    .expect("store");
    store
        .remove(&ModelId::parse(id).expect("id"))
        .unwrap_or_else(|error| panic!("remove {id}: {error}"));
}
