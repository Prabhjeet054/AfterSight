//! `aftersight-models` install tests over real HTTPS against [`TestHost`]:
//! the production download path (the egress broker: rustls, redirect
//! allowlist, HTTPS only, no proxy, the ledger, Offline mode on) talking to a
//! local server whose throwaway CA only this test broker trusts.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use aftersight_core::TestClock;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use aftersight_models::{
    bundled_manifest_bytes, CancellationToken, InstallReason, InstalledModel, Manifest, ModelError,
    ModelId, ModelStore, NoProgress, VerifiedModelPath,
};
use aftersight_models_testkit::{
    sign_test_manifest, sign_with_other_key, test_manifest_key, FileRoute, Route, TestHost,
};

const FIVE_MB: usize = 5 * 1024 * 1024;
const URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c/ggml-test.bin";
const VERSION: &str = "5359861c";

/// A ggml file (`lmgg` magic) of `len` bytes that does not repeat.
fn ggml(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut bytes = b"lmgg".to_vec();
    while bytes.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().fold(String::new(), |mut out, byte| {
        out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
        out
    })
}

fn stt_entry(model: &str, url: &str, bytes: &[u8], licence: &str) -> Value {
    json!({
        "id": model,
        "kind": "stt",
        "version": VERSION,
        "url": url,
        "sha256": sha_hex(bytes),
        "size_bytes": bytes.len(),
        "licence": licence,
        "min_ram_mb": 500,
        "notes": "test model"
    })
}

fn signed_manifest(models: &[Value]) -> Manifest {
    let json = serde_json::to_vec_pretty(&json!({ "schema": 1, "models": models })).unwrap();
    Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key()).expect("manifest")
}

struct Rig {
    _dir: tempfile::TempDir,
    models: PathBuf,
    host: TestHost,
    store: ModelStore,
}

async fn rig(models: &[Value]) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let host = TestHost::start().await;
    let store = ModelStore::with_transport(
        &data,
        signed_manifest(models),
        Arc::new(TestClock::new(1_000_000)),
        host.transport(),
    )
    .unwrap()
    .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX)));
    Rig { _dir: dir, models: data.join("models"), host, store }
}

fn id(text: &str) -> ModelId {
    ModelId::parse(text).unwrap()
}

async fn install(rig: &Rig, model: &str) -> Result<InstalledModel, ModelError> {
    rig.store
        .download(&id(model), InstallReason::UserAction, &NoProgress, &CancellationToken::new())
        .await
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

/// `0444` or `0644` (Windows: the read-only attribute).
fn set_read_only(path: &Path, read_only: bool) {
    #[cfg(unix)]
    let permissions = fs::Permissions::from_mode(if read_only { 0o444 } else { 0o644 });
    #[cfg(windows)]
    let permissions = {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(read_only);
        permissions
    };
    fs::set_permissions(path, permissions).unwrap();
}

/// Regular files under `root`, at any depth.
fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}

fn part_file(rig: &Rig, model: &str) -> PathBuf {
    rig.models.join(".partial").join(format!("{model}@{VERSION}")).join("ggml-test.bin.part")
}

fn assert_not_installed(rig: &Rig, model: &str) {
    assert!(!rig.store.is_installed(&id(model)));
    assert!(!rig.models.join(model).exists(), "{model} has an install folder");
    assert_eq!(rig.store.open(&id(model)).unwrap_err(), ModelError::NotInstalled);
}

// 1. Happy path.

#[tokio::test]
async fn a_5_mb_model_installs_over_https_read_only_and_verified() {
    let body = ggml(FIVE_MB, 1);
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    rig.host.route(URL, Route::File(FileRoute::new(body.clone())));

    let installed = install(&rig, "whisper-test").await.expect("install");
    assert!(!installed.already_installed);
    let path = installed.path;
    let file = path.primary().to_path_buf();
    assert_eq!(path.dir(), rig.models.join("whisper-test").join(VERSION));
    assert_eq!(fs::read(&file).unwrap(), body);
    assert_eq!(sha_hex(&fs::read(&file).unwrap()), sha_hex(&body));
    #[cfg(unix)]
    {
        assert_eq!(mode(&file), 0o444);
        assert_eq!(mode(path.dir()), 0o500);
    }
    #[cfg(windows)]
    assert!(fs::metadata(&file).unwrap().permissions().readonly());
    // Nothing left in the partial area.
    assert_eq!(files_under(&rig.models.join(".partial")), Vec::<PathBuf>::new());
    // One plain GET to the manifest host.
    let seen = rig.host.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!((seen[0].host.as_str(), seen[0].range_from), ("huggingface.co", None));
    assert_eq!(rig.store.open(&id("whisper-test")).unwrap(), path);
}

#[tokio::test]
async fn a_redirect_to_the_hugging_face_cdn_is_followed() {
    let body = ggml(64 * 1024, 2);
    let cdn = "https://us.aws.cdn.hf.co/xet-bridge/ggml-test.bin?expires=1&signature=x";
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    rig.host.route(URL, Route::Redirect(cdn.to_owned()));
    rig.host.route(cdn, Route::File(FileRoute::new(body.clone())));

    let path = install(&rig, "whisper-test").await.expect("install").path;
    assert_eq!(fs::read(path.primary()).unwrap(), body);
    let hosts: Vec<String> = rig.host.seen().into_iter().map(|seen| seen.host).collect();
    assert_eq!(hosts, ["huggingface.co", "us.aws.cdn.hf.co"]);
}

// 2. Tamper on the wire.

#[tokio::test]
async fn one_flipped_byte_from_the_server_fails_and_leaves_no_file() {
    let body = ggml(FIVE_MB, 3);
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    rig.host
        .route(URL, Route::File(FileRoute { flip_at: Some(FIVE_MB / 2), ..FileRoute::new(body) }));

    let err = install(&rig, "whisper-test").await.unwrap_err();
    assert!(matches!(err, ModelError::Integrity(_)), "{err:?}");
    assert_not_installed(&rig, "whisper-test");
    // The temporary file is gone too: no file anywhere under models/.
    assert_eq!(files_under(&rig.models), Vec::<PathBuf>::new());
}

// 3. Wrong size, truncated stream, off-list redirect, plain HTTP.

#[tokio::test]
async fn a_file_larger_or_smaller_than_the_manifest_is_refused() {
    let body = ggml(256 * 1024, 4);
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;

    let mut longer = body.clone();
    longer.extend_from_slice(b"extra");
    rig.host.route(URL, Route::File(FileRoute::new(longer)));
    let err = install(&rig, "whisper-test").await.unwrap_err();
    assert!(matches!(err, ModelError::Integrity(_)), "longer: {err:?}");
    assert_not_installed(&rig, "whisper-test");
    assert_eq!(files_under(&rig.models), Vec::<PathBuf>::new());

    let shorter = body[..body.len() - 5].to_vec();
    rig.host.route(URL, Route::File(FileRoute::new(shorter)));
    let err = install(&rig, "whisper-test").await.unwrap_err();
    assert!(matches!(err, ModelError::Integrity(_) | ModelError::Network(_)), "shorter: {err:?}");
    assert_not_installed(&rig, "whisper-test");
}

#[tokio::test]
async fn a_truncated_stream_is_refused_and_nothing_is_installed() {
    let body = ggml(FIVE_MB, 5);
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    rig.host.route(
        URL,
        Route::File(FileRoute { cut_once_at: Some(FIVE_MB / 3), ..FileRoute::new(body) }),
    );

    let err = install(&rig, "whisper-test").await.unwrap_err();
    assert!(matches!(err, ModelError::Network(_)), "{err:?}");
    assert_not_installed(&rig, "whisper-test");
    // Only the resumable temporary file exists, and it is not in the model folder.
    assert_eq!(files_under(&rig.models), vec![part_file(&rig, "whisper-test")]);
}

#[tokio::test]
async fn a_redirect_to_another_host_is_refused_before_any_request_reaches_it() {
    let body = ggml(64 * 1024, 6);
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    let evil = "https://evil.example/ggml-test.bin";
    rig.host.route(URL, Route::Redirect(evil.to_owned()));
    rig.host.route(evil, Route::File(FileRoute::new(body)));

    let err = install(&rig, "whisper-test").await.unwrap_err();
    assert_eq!(err, ModelError::Network("a redirect left the allowed model hosts"));
    assert!(
        rig.host.seen().iter().all(|seen| seen.host != "evil.example"),
        "{:?}",
        rig.host.seen()
    );
    assert_not_installed(&rig, "whisper-test");
    assert_eq!(files_under(&rig.models), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn a_redirect_to_plain_http_on_an_allowed_host_is_refused() {
    let body = ggml(64 * 1024, 7);
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    rig.host.route(URL, Route::Redirect(URL.replacen("https://", "http://", 1)));

    let err = install(&rig, "whisper-test").await.unwrap_err();
    assert!(matches!(err, ModelError::Network(_)), "{err:?}");
    assert_eq!(rig.host.seen().len(), 1);
    assert_not_installed(&rig, "whisper-test");
}

#[tokio::test]
async fn a_plain_http_url_is_refused_by_the_manifest_and_by_the_client() {
    let body = ggml(1024, 8);
    let http = URL.replacen("https://", "http://", 1);
    let json = serde_json::to_vec(&json!({
        "schema": 1,
        "models": [stt_entry("whisper-test", &http, &body, "MIT")]
    }))
    .unwrap();
    // A correctly signed manifest with an http URL still does not load.
    let err =
        Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key()).unwrap_err();
    assert!(matches!(err, ModelError::Manifest(_)), "{err:?}");

    // The client itself refuses it before connecting.
    let host = TestHost::start().await;
    let transport = host.transport();
    let result = transport.fetch(&Url::parse(&http).unwrap(), 0).await;
    assert!(matches!(result, Err(ModelError::Network(_))));
    assert_eq!(host.seen(), Vec::new());
}

// 4. Manifest signature.

#[test]
fn an_edited_hash_without_re_signing_and_another_key_are_refused() {
    // The committed manifest, signed with the test key.
    let (committed, _) = bundled_manifest_bytes();
    let signature = sign_test_manifest(committed);
    let key = test_manifest_key();
    let manifest = Manifest::verify(committed, &signature, &key).expect("re-signed manifest");
    let whisper = manifest.get(&id("whisper-small")).expect("whisper-small");

    // Change one hex digit of whisper-small's hash, keep the old signature.
    let text = std::str::from_utf8(committed).unwrap();
    let hash = whisper.primary().sha256_hex();
    let mut edited_hash = hash.clone().into_bytes();
    edited_hash[0] = if edited_hash[0] == b'0' { b'1' } else { b'0' };
    let edited = text.replacen(&hash, std::str::from_utf8(&edited_hash).unwrap(), 1);
    assert_ne!(edited, text);
    assert_eq!(
        Manifest::verify(edited.as_bytes(), &signature, &key).unwrap_err(),
        ModelError::Signature
    );

    // The unchanged manifest signed by another key.
    assert_eq!(
        Manifest::verify(committed, &sign_with_other_key(committed), &key).unwrap_err(),
        ModelError::Signature
    );
}

// 5. Load-time check.

#[tokio::test]
async fn a_byte_flipped_on_disk_fails_open_and_the_loader_never_sees_the_path() {
    let body = ggml(FIVE_MB, 9);
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    rig.host.route(URL, Route::File(FileRoute::new(body)));
    install(&rig, "whisper-test").await.expect("install");

    // Stand-in for the speech-to-text loader (P1-09): like every loader, it
    // takes a VerifiedModelPath and nothing else.
    let loads = AtomicUsize::new(0);
    let stt_load = |path: VerifiedModelPath| {
        loads.fetch_add(1, Ordering::SeqCst);
        drop(path);
    };
    let load = |store: &ModelStore| store.open(&id("whisper-test")).map(stt_load);

    load(&rig.store).expect("first load");
    assert_eq!(loads.load(Ordering::SeqCst), 1);

    // Flip one byte in place, as another process with the user's rights could.
    let file = rig.models.join("whisper-test").join(VERSION).join("ggml-test.bin");
    set_read_only(&file, false);
    let mut bytes = fs::read(&file).unwrap();
    bytes[FIVE_MB / 2] ^= 1;
    fs::write(&file, &bytes).unwrap();
    set_read_only(&file, true);

    let err = load(&rig.store).unwrap_err();
    assert!(matches!(err, ModelError::Integrity(_)), "{err:?}");
    assert_eq!(loads.load(Ordering::SeqCst), 1, "the loader received an unverified path");
}

// 7. Licence.

#[tokio::test]
async fn a_non_commercial_licence_refuses_install_without_a_request() {
    let body = ggml(1024, 10);
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "CC-BY-NC-4.0")]).await;
    rig.host.route(URL, Route::File(FileRoute::new(body)));

    assert_eq!(install(&rig, "whisper-test").await.unwrap_err(), ModelError::Licence);
    assert_eq!(rig.host.seen(), Vec::new());
    assert_eq!(files_under(&rig.models), Vec::<PathBuf>::new());
}

// 8. Resume.

#[tokio::test]
async fn an_interrupted_download_resumes_with_range_and_verifies_the_whole_file() {
    let body = ggml(FIVE_MB, 11);
    let half = FIVE_MB / 2;
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    rig.host.route(
        URL,
        Route::File(FileRoute { cut_once_at: Some(half), ..FileRoute::new(body.clone()) }),
    );

    let err = install(&rig, "whisper-test").await.unwrap_err();
    assert!(matches!(err, ModelError::Network(_)), "{err:?}");
    let part = part_file(&rig, "whisper-test");
    assert_eq!(fs::metadata(&part).unwrap().len(), half as u64);
    #[cfg(unix)]
    assert_eq!(mode(&part), 0o600);

    let path = install(&rig, "whisper-test").await.expect("resume").path;
    assert_eq!(sha_hex(&fs::read(path.primary()).unwrap()), sha_hex(&body));
    let ranges: Vec<Option<u64>> =
        rig.host.seen().into_iter().map(|seen| seen.range_from).collect();
    assert_eq!(ranges, [None, Some(half as u64)]);
    assert!(!part.exists());
}

#[tokio::test]
async fn a_tampered_partial_file_fails_the_full_hash_after_resume() {
    let body = ggml(FIVE_MB, 12);
    let half = FIVE_MB / 2;
    let rig = rig(&[stt_entry("whisper-test", URL, &body, "MIT")]).await;
    rig.host.route(
        URL,
        Route::File(FileRoute { cut_once_at: Some(half), ..FileRoute::new(body.clone()) }),
    );
    install(&rig, "whisper-test").await.unwrap_err();

    // Change one byte of the first half on disk. The server sends only the
    // second half on resume, so only the full-file hash can catch this.
    let part = part_file(&rig, "whisper-test");
    let mut bytes = fs::read(&part).unwrap();
    bytes[10] ^= 1;
    fs::write(&part, &bytes).unwrap();

    let err = install(&rig, "whisper-test").await.unwrap_err();
    assert!(matches!(err, ModelError::Integrity(_)), "{err:?}");
    assert_not_installed(&rig, "whisper-test");
    assert!(!part.exists(), "the bad partial file was kept");

    // A clean retry downloads from zero and installs.
    let path = install(&rig, "whisper-test").await.expect("retry").path;
    assert_eq!(fs::read(path.primary()).unwrap(), body);
    let ranges: Vec<Option<u64>> =
        rig.host.seen().into_iter().map(|seen| seen.range_from).collect();
    assert_eq!(ranges, [None, Some(half as u64), None]);
}
