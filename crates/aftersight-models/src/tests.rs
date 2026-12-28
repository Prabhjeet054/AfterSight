use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use aftersight_core::TestClock;
use bytes::Bytes;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::manifest::parse_unsigned_for_tests;
use crate::sig::encode_hex;
use crate::{
    BoxFuture, FetchBody, FetchResponse, InstallReason, Manifest, ManifestKey, ModelError,
    ModelEvent, ModelId, ModelKind, ModelPhase, ModelStore, NoProgress, Transport,
    DISK_MARGIN_BYTES, FULL_RECHECK_MS,
};

// ---------------------------------------------------------------------------
// Signing helpers. The key is a throwaway test key, never the release key.
// ---------------------------------------------------------------------------

fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

fn test_key() -> ManifestKey {
    ManifestKey::from_test_bytes(signing_key().verifying_key().to_bytes()).expect("key")
}

fn sign(json: &[u8]) -> Vec<u8> {
    let mut text = encode_hex(&signing_key().sign(json).to_bytes());
    text.push('\n');
    text.into_bytes()
}

fn signed(value: &Value) -> (Vec<u8>, Vec<u8>) {
    let json = serde_json::to_vec_pretty(value).expect("json");
    let sig = sign(&json);
    (json, sig)
}

fn load(value: &Value) -> Result<Manifest, ModelError> {
    let (json, sig) = signed(value);
    Manifest::verify(&json, &sig, &test_key())
}

fn sha_hex(bytes: &[u8]) -> String {
    encode_hex(&Sha256::digest(bytes))
}

const HF: &str = "https://huggingface.co/org/repo/resolve/0123abc/";

fn onnx_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut bytes = vec![0x08, 0x07, 0x12, 0x07];
    bytes.extend((0..len).map(|i| u8::try_from((i * 31 + usize::from(seed)) % 251).unwrap_or(0)));
    bytes
}

fn entry(id: &str, kind: &str, name: &str, bytes: &[u8], licence: &str) -> Value {
    json!({
        "id": id,
        "kind": kind,
        "version": "0123abc",
        "url": format!("{HF}{name}"),
        "sha256": sha_hex(bytes),
        "size_bytes": bytes.len(),
        "licence": licence,
        "min_ram_mb": 64,
        "notes": "test model"
    })
}

#[allow(clippy::needless_pass_by_value)] // Callers build the list inline.
fn manifest_of(models: Vec<Value>) -> Value {
    json!({ "schema": 1, "models": models })
}

// ---------------------------------------------------------------------------
// Manifest signature and rules.
// ---------------------------------------------------------------------------

#[test]
fn a_signed_manifest_verifies_and_parses() {
    let vad = onnx_bytes(100, 1);
    let manifest =
        load(&manifest_of(vec![entry("silero-vad", "vad", "silero_vad.onnx", &vad, "MIT")]))
            .expect("manifest");
    let model = manifest.get(&ModelId::parse("silero-vad").unwrap()).expect("entry");
    assert_eq!(model.kind(), ModelKind::Vad);
    assert_eq!(model.primary().name(), "silero_vad.onnx");
    assert_eq!(model.primary().sha256_hex(), sha_hex(&vad));
    assert_eq!(model.total_bytes(), vad.len() as u64);
}

#[test]
fn unsigned_and_badly_signed_manifests_are_refused() {
    let value =
        manifest_of(vec![entry("silero-vad", "vad", "silero_vad.onnx", &onnx_bytes(10, 1), "MIT")]);
    let (json, sig) = signed(&value);
    let key = test_key();
    for bad_sig in [b"".to_vec(), b"UNSIGNED\n".to_vec(), b"zz".repeat(64), vec![b'0'; 128]] {
        assert_eq!(Manifest::verify(&json, &bad_sig, &key).unwrap_err(), ModelError::Signature);
    }
    // One flipped byte in the manifest or in the signature.
    let mut tampered = json.clone();
    let at = tampered.iter().position(|&b| b == b'M').expect("licence byte");
    tampered[at] = b'X';
    assert_eq!(Manifest::verify(&tampered, &sig, &key).unwrap_err(), ModelError::Signature);
    let mut flipped = sig.clone();
    flipped[10] = if flipped[10] == b'0' { b'1' } else { b'0' };
    assert_eq!(Manifest::verify(&json, &flipped, &key).unwrap_err(), ModelError::Signature);
    // Another key.
    let other =
        ManifestKey::from_test_bytes(SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes())
            .unwrap();
    assert_eq!(Manifest::verify(&json, &sig, &other).unwrap_err(), ModelError::Signature);
    // Uppercase hex is not the canonical form.
    let upper = String::from_utf8(sig.clone()).unwrap().to_uppercase();
    assert_eq!(Manifest::verify(&json, upper.as_bytes(), &key).unwrap_err(), ModelError::Signature);
    assert!(Manifest::verify(&json, &sig, &key).is_ok());
}

#[test]
fn the_bundled_manifest_is_refused_until_the_maintainer_key_is_set() {
    match ManifestKey::compiled() {
        // Placeholder key: nothing installs.
        Err(err) => {
            assert_eq!(err, ModelError::Signature);
            assert_eq!(Manifest::bundled().unwrap_err(), ModelError::Signature);
        }
        // Once the key is committed, the committed signature must verify.
        Ok(_) => {
            Manifest::bundled()
                .expect("models/manifest.json.sig must verify with models/manifest.pub");
        }
    }
}

#[test]
fn manifest_rules_refuse_unsafe_entries() {
    let bytes = onnx_bytes(10, 1);
    let good = entry("silero-vad", "vad", "silero_vad.onnx", &bytes, "MIT");
    let with = |key: &str, value: Value| {
        let mut changed = good.clone();
        changed[key] = value;
        manifest_of(vec![changed])
    };
    let cases = [
        with("url", json!("http://huggingface.co/org/repo/resolve/0123abc/silero_vad.onnx")),
        with("url", json!("https://evil.example.com/silero_vad.onnx")),
        with("url", json!("https://huggingface.co/org/repo/resolve/0123abc/")),
        with("url", json!("https://huggingface.co/org/repo/resolve/0123abc/model.pt")),
        with("url", json!("https://huggingface.co/org/repo/resolve/0123abc/pytorch_model.bin")),
        with("url", json!("https://huggingface.co/x/silero_vad.onnx?download=true")),
        with("sha256", json!("ABC")),
        with("sha256", json!(sha_hex(&bytes).to_uppercase())),
        with("size_bytes", json!(0)),
        with("size_bytes", json!(9_000_000_000_u64)),
        with("version", json!("../escape")),
        with("id", json!("../escape")),
        with("licence", json!("MIT OR GPL-3.0")),
        with("min_ram_mb", json!(0)),
        with("kind", json!("llm")),
        with("notes", json!("line\nbreak")),
        with("extra_field", json!(true)),
        manifest_of(vec![good.clone(), good.clone()]),
        manifest_of(vec![]),
        json!({ "schema": 2, "models": [good.clone()] }),
    ];
    for (index, case) in cases.iter().enumerate() {
        assert!(load(case).is_err(), "case {index} was accepted");
    }
    // A companion file must also be safe.
    let mut extra = good.clone();
    extra["files"] = json!([{ "name": "../t.json", "url": format!("{HF}../t.json"), "sha256": sha_hex(b"{}"), "size_bytes": 2 }]);
    assert!(load(&manifest_of(vec![extra])).is_err());
    // A tokenizer cannot be a model's main file.
    assert!(load(&manifest_of(vec![entry("tok", "text_embed", "tokenizer.json", b"{}", "MIT")]))
        .is_err());
}

#[test]
fn the_committed_manifest_lists_the_phase_1_models_with_allowed_licences() {
    let (json, _) = crate::bundled_manifest_bytes();
    let manifest = parse_unsigned_for_tests(json).expect("models/manifest.json passes every rule");
    let kinds: Vec<ModelKind> = manifest.entries().iter().map(crate::ModelEntry::kind).collect();
    for kind in [
        ModelKind::Vad,
        ModelKind::Stt,
        ModelKind::DiarizeSeg,
        ModelKind::SpeakerEmbed,
        ModelKind::TextEmbed,
        ModelKind::Ocr,
    ] {
        assert!(kinds.contains(&kind), "{}", kind.as_str());
    }
    for id in [
        "silero-vad",
        "whisper-base.en",
        "whisper-small",
        "whisper-small.en",
        "whisper-large-v3-turbo-q5",
        "tesseract-eng",
    ] {
        assert!(manifest.get(&ModelId::parse(id).unwrap()).is_some(), "{id}");
    }
    for entry in manifest.entries() {
        assert!(entry.licence_allowed(), "{} has licence {}", entry.id(), entry.licence());
        assert!(!entry.licence().contains("NC"), "{}", entry.id());
    }
    // The default STT model id in settings is in the manifest.
    assert!(manifest.get(&ModelId::parse("whisper-small").unwrap()).is_some());
    let attributed: Vec<&str> = manifest.attributions().iter().map(|e| e.id().as_str()).collect();
    assert_eq!(attributed, vec!["parakeet-tdt-0.6b-v3"]);
    let parakeet = manifest.get(&ModelId::parse("parakeet-tdt-0.6b-v3").unwrap()).unwrap();
    assert!(parakeet.optional());
    assert!(parakeet.notes().starts_with("Attribution:"));
    let e5 = manifest.get(&ModelId::parse("multilingual-e5-small").unwrap()).unwrap();
    assert_eq!(e5.files().len(), 2);
    assert_eq!(e5.files()[1].name(), "tokenizer.json");
    // Linux OCR (P2-09): one pinned traineddata file.
    let tesseract = manifest.get(&ModelId::parse("tesseract-eng").unwrap()).unwrap();
    assert_eq!(tesseract.kind(), ModelKind::Ocr);
    assert_eq!(tesseract.files()[0].name(), "eng.traineddata");
    assert_eq!(tesseract.files()[0].format(), crate::FileFormat::Traineddata);
}

// ---------------------------------------------------------------------------
// An in-memory transport.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Behaviour {
    /// Stop with a network error after this many body bytes, once.
    cut_after: Option<usize>,
    /// Answer every request with 200 and the whole file.
    ignore_range: bool,
    /// Never send a body chunk.
    hang: bool,
    /// Bytes appended after the real file.
    extra: Vec<u8>,
}

#[derive(Default)]
struct FakeTransport {
    files: Mutex<HashMap<String, Vec<u8>>>,
    behaviour: Mutex<Behaviour>,
    requests: Mutex<Vec<(String, u64)>>,
}

impl FakeTransport {
    fn serve(&self, name: &str, bytes: &[u8]) {
        self.files.lock().unwrap().insert(format!("{HF}{name}"), bytes.to_vec());
    }
    fn set(&self, change: impl FnOnce(&mut Behaviour)) {
        change(&mut self.behaviour.lock().unwrap());
    }
    fn requests(&self) -> Vec<(String, u64)> {
        self.requests.lock().unwrap().clone()
    }
}

struct FakeBody {
    chunks: Vec<Bytes>,
    fail_at_end: bool,
    hang: bool,
}

impl FetchBody for FakeBody {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, ModelError>> {
        Box::pin(async move {
            if self.hang {
                std::future::pending::<()>().await;
            }
            if self.chunks.is_empty() {
                return if self.fail_at_end {
                    Err(ModelError::Network("the model download was interrupted"))
                } else {
                    Ok(None)
                };
            }
            Ok(Some(self.chunks.remove(0)))
        })
    }
}

impl Transport for FakeTransport {
    fn fetch<'a>(
        &'a self,
        url: &'a Url,
        offset: u64,
    ) -> BoxFuture<'a, Result<FetchResponse, ModelError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push((url.to_string(), offset));
            let file = self
                .files
                .lock()
                .unwrap()
                .get(url.as_str())
                .cloned()
                .ok_or(ModelError::Network("not found"))?;
            let mut behaviour = self.behaviour.lock().unwrap();
            let partial = offset > 0 && !behaviour.ignore_range;
            let start = if partial { usize::try_from(offset).unwrap() } else { 0 };
            let mut body: Vec<u8> = file[start..].to_vec();
            body.extend_from_slice(&behaviour.extra);
            let mut fail_at_end = false;
            if let Some(cut) = behaviour.cut_after.take() {
                body.truncate(cut);
                fail_at_end = true;
            }
            let chunks = body.chunks(7).map(Bytes::copy_from_slice).collect();
            Ok(FetchResponse {
                partial,
                total_bytes: Some(file.len() as u64),
                body: Box::new(FakeBody { chunks, fail_at_end, hang: behaviour.hang }),
            })
        })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    data: std::path::PathBuf,
    transport: Arc<FakeTransport>,
    clock: Arc<TestClock>,
    store: ModelStore,
}

fn fixture(models: Vec<Value>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let transport = Arc::new(FakeTransport::default());
    let clock = Arc::new(TestClock::new(1_000_000));
    let manifest = load(&manifest_of(models)).expect("manifest");
    let store = ModelStore::with_transport(&data, manifest, clock.clone(), transport.clone())
        .unwrap()
        .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX)));
    Fixture { _dir: dir, data, transport, clock, store }
}

fn id(text: &str) -> ModelId {
    ModelId::parse(text).unwrap()
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

async fn install(fx: &Fixture, model: &str) -> Result<crate::InstalledModel, ModelError> {
    fx.store
        .download(&id(model), InstallReason::UserAction, &NoProgress, &CancellationToken::new())
        .await
}

fn embed_fixture() -> (Fixture, Vec<u8>, Vec<u8>) {
    let weights = onnx_bytes(5_000, 3);
    let tokenizer = b"{\"model\": {\"type\": \"Unigram\"}}".to_vec();
    let mut model = entry("e5-small", "text_embed", "model.onnx", &weights, "MIT");
    model["files"] = json!([{
        "name": "tokenizer.json",
        "url": format!("{HF}tokenizer.json"),
        "sha256": sha_hex(&tokenizer),
        "size_bytes": tokenizer.len()
    }]);
    let fx = fixture(vec![model]);
    fx.transport.serve("model.onnx", &weights);
    fx.transport.serve("tokenizer.json", &tokenizer);
    (fx, weights, tokenizer)
}

// ---------------------------------------------------------------------------
// Download and install.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn install_verifies_and_locks_the_files() {
    let (fx, weights, tokenizer) = embed_fixture();
    let events = Arc::new(Mutex::new(Vec::<ModelEvent>::new()));
    let sink = {
        let events = events.clone();
        move |event: ModelEvent| events.lock().unwrap().push(event)
    };
    let installed = fx
        .store
        .download(&id("e5-small"), InstallReason::UserAction, &sink, &CancellationToken::new())
        .await
        .expect("install");
    assert!(!installed.already_installed);
    let path = installed.path;
    assert_eq!(fs::read(path.primary()).unwrap(), weights);
    assert_eq!(fs::read(path.file("tokenizer.json").unwrap()).unwrap(), tokenizer);
    assert_eq!(path.dir(), fx.data.join("models/e5-small/0123abc"));
    #[cfg(unix)]
    {
        assert_eq!(mode(&fx.data.join("models")), 0o700);
        assert_eq!(mode(&fx.data.join("models/e5-small")), 0o700);
        assert_eq!(mode(path.dir()), 0o500);
        assert_eq!(mode(path.primary()), 0o444);
        assert_eq!(mode(path.file("tokenizer.json").unwrap()), 0o444);
    }
    #[cfg(windows)]
    assert!(fs::metadata(path.primary()).unwrap().permissions().readonly());
    assert!(
        fs::read_dir(fx.data.join("models/.partial")).unwrap().next().is_none(),
        "partial folder left behind"
    );

    let events = events.lock().unwrap().clone();
    assert_eq!(events.first().unwrap().phase, ModelPhase::Started);
    assert_eq!(events.last().unwrap().phase, ModelPhase::Installed);
    assert!(events.iter().all(|e| e.model.as_str() == "e5-small"));
    assert!(events.iter().any(|e| e.phase == ModelPhase::Verifying));
    let total = (weights.len() + tokenizer.len()) as u64;
    assert!(events.iter().all(|e| e.total_bytes == total && e.done_bytes <= total));

    // Opening again needs no network and no full hash (it is cached).
    let checks = fx.store.full_checks();
    assert_eq!(fx.store.open(&id("e5-small")).unwrap(), path);
    assert_eq!(fx.store.full_checks(), checks);
    // A second install is a no-op.
    let again = install(&fx, "e5-small").await.unwrap();
    assert!(again.already_installed);
    assert_eq!(fx.transport.requests().len(), 2);
}

#[tokio::test]
async fn an_interrupted_download_resumes_with_a_range_request() {
    let (fx, weights, _) = embed_fixture();
    fx.transport.set(|b| b.cut_after = Some(2_000));
    let err = install(&fx, "e5-small").await.unwrap_err();
    assert!(matches!(err, ModelError::Network(_)), "{err:?}");
    let part = fx.data.join("models/.partial/e5-small@0123abc/model.onnx.part");
    assert_eq!(fs::metadata(&part).unwrap().len(), 2_000);

    install(&fx, "e5-small").await.expect("resume");
    let offsets: Vec<u64> = fx.transport.requests().iter().map(|(_, offset)| *offset).collect();
    assert_eq!(offsets[..2], [0, 2_000]);
    assert_eq!(fs::read(fx.store.open(&id("e5-small")).unwrap().primary()).unwrap(), weights);
}

#[tokio::test]
async fn a_server_that_ignores_range_restarts_the_file() {
    let (fx, weights, _) = embed_fixture();
    fx.transport.set(|b| b.cut_after = Some(1_000));
    assert!(install(&fx, "e5-small").await.is_err());
    fx.transport.set(|b| b.ignore_range = true);
    install(&fx, "e5-small").await.expect("restart from zero");
    assert_eq!(fs::read(fx.store.open(&id("e5-small")).unwrap().primary()).unwrap(), weights);
}

#[tokio::test]
async fn a_tampered_partial_file_fails_the_full_hash_and_is_discarded() {
    let (fx, _, _) = embed_fixture();
    fx.transport.set(|b| b.cut_after = Some(2_000));
    assert!(install(&fx, "e5-small").await.is_err());
    let part = fx.data.join("models/.partial/e5-small@0123abc/model.onnx.part");
    let mut bytes = fs::read(&part).unwrap();
    bytes[100] ^= 0xff;
    fs::write(&part, bytes).unwrap();

    // The resume fetches only the tail, but the full-file hash catches the prefix.
    let err = install(&fx, "e5-small").await.unwrap_err();
    assert!(matches!(err, ModelError::Integrity(_)), "{err:?}");
    assert!(!part.exists(), "a file that failed its hash must not resume");
    assert!(!fx.store.is_installed(&id("e5-small")));
    install(&fx, "e5-small").await.expect("a fresh download succeeds");
}

#[tokio::test]
async fn wrong_or_oversized_bytes_are_never_installed() {
    let (fx, _, _) = embed_fixture();
    fx.transport.serve("model.onnx", &onnx_bytes(5_000, 99));
    assert!(matches!(install(&fx, "e5-small").await.unwrap_err(), ModelError::Integrity(_)));
    assert!(!fx.store.is_installed(&id("e5-small")));

    let (fx, _, _) = embed_fixture();
    fx.transport.set(|b| b.extra = vec![0; 10]);
    assert!(matches!(install(&fx, "e5-small").await.unwrap_err(), ModelError::Integrity(_)));
    assert!(!fx.store.is_installed(&id("e5-small")));
}

#[tokio::test]
async fn a_pickle_with_a_pinned_hash_is_still_refused_by_content() {
    let mut pickle = b"PK\x03\x04".to_vec();
    pickle.extend(onnx_bytes(100, 1));
    let fx = fixture(vec![entry("sneaky", "vad", "model.onnx", &pickle, "MIT")]);
    fx.transport.serve("model.onnx", &pickle);
    let err = install(&fx, "sneaky").await.unwrap_err();
    assert_eq!(err, ModelError::Integrity("model file is an archive or a pickle"));
    assert!(!fx.store.is_installed(&id("sneaky")));
}

#[tokio::test]
async fn disk_space_needs_the_model_plus_two_gigabytes() {
    let (fx, weights, tokenizer) = embed_fixture();
    let needed = (weights.len() + tokenizer.len()) as u64 + DISK_MARGIN_BYTES;
    let store = fx.store.with_disk_probe(Arc::new(move |_: &Path| Ok(needed - 1)));
    let err = store
        .download(
            &id("e5-small"),
            InstallReason::UserAction,
            &NoProgress,
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(err.unwrap_err(), ModelError::DiskSpace);
    assert!(fx.transport.requests().is_empty(), "no download starts without the space");
    let store = store.with_disk_probe(Arc::new(move |_: &Path| Ok(needed)));
    store
        .download(
            &id("e5-small"),
            InstallReason::UserAction,
            &NoProgress,
            &CancellationToken::new(),
        )
        .await
        .expect("exactly enough space");
}

#[tokio::test]
async fn cancelling_stops_the_download_and_keeps_the_partial_data() {
    let (fx, _, _) = embed_fixture();
    fx.transport.set(|b| b.hang = true);
    let cancel = CancellationToken::new();
    let events = Arc::new(Mutex::new(Vec::<ModelPhase>::new()));
    let sink = {
        let events = events.clone();
        move |event: ModelEvent| events.lock().unwrap().push(event.phase)
    };
    let model = id("e5-small");
    let task = fx.store.download(&model, InstallReason::UserAction, &sink, &cancel);
    let canceller = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(task, canceller);
    assert_eq!(result.unwrap_err(), ModelError::Cancelled);
    assert_eq!(events.lock().unwrap().last(), Some(&ModelPhase::Cancelled));
    assert!(fx.data.join("models/.partial/e5-small@0123abc").is_dir());
    assert!(!fx.store.is_installed(&id("e5-small")));
}

#[tokio::test]
async fn licence_consent_and_manifest_gates_refuse_before_any_request() {
    let bytes = onnx_bytes(100, 1);
    let fx = fixture(vec![
        entry("nc-model", "text_embed", "nc.onnx", &bytes, "CC-BY-NC-4.0"),
        entry("whisper-x", "stt", "x.onnx", &bytes, "MIT"),
        entry("silero-vad", "vad", "silero_vad.onnx", &bytes, "MIT"),
    ]);
    fx.transport.serve("silero_vad.onnx", &bytes);
    assert_eq!(install(&fx, "nc-model").await.unwrap_err(), ModelError::Licence);
    assert_eq!(install(&fx, "not-listed").await.unwrap_err(), ModelError::NotInManifest);
    let never = CancellationToken::new();
    let (stt, vad) = (id("whisper-x"), id("silero-vad"));
    let refused = fx.store.download(&stt, InstallReason::AudioConsent, &NoProgress, &never).await;
    assert!(matches!(refused.unwrap_err(), ModelError::NotAllowed(_)));
    assert_eq!(fx.transport.requests(), Vec::new());
    fx.store
        .download(&vad, InstallReason::AudioConsent, &NoProgress, &never)
        .await
        .expect("VAD installs with audio consent");
}

// ---------------------------------------------------------------------------
// Verified loads.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_rehashes_a_changed_file_and_refuses_it() {
    let (fx, _, _) = embed_fixture();
    let path = install(&fx, "e5-small").await.unwrap().path;
    // Same size, different bytes: the inode stays, ctime changes.
    let primary = path.primary().to_path_buf();
    #[cfg(unix)]
    fs::set_permissions(&primary, fs::Permissions::from_mode(0o644)).unwrap();
    #[cfg(windows)]
    {
        let mut writable = fs::metadata(&primary).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        writable.set_readonly(false);
        fs::set_permissions(&primary, writable).unwrap();
    }
    let mut bytes = fs::read(&primary).unwrap();
    bytes[50] ^= 1;
    fs::write(&primary, &bytes).unwrap();
    let err = fx.store.open(&id("e5-small")).unwrap_err();
    assert_eq!(err, ModelError::Integrity("model file hash does not match the manifest"));
    let report = fx.store.verify_all();
    assert_eq!(report.len(), 1);
    assert!(report[0].1.is_err());

    // A damaged install is replaced by the next install, never loaded.
    install(&fx, "e5-small").await.expect("reinstall");
    assert!(fx.store.open(&id("e5-small")).is_ok());
}

// Unix only: creating a symlink on Windows needs Developer Mode or elevation.
#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_model_file_is_refused() {
    let (fx, _, _) = embed_fixture();
    let path = install(&fx, "e5-small").await.unwrap().path;
    let dir = path.dir().to_path_buf();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let decoy = fx.data.join("decoy.onnx");
    fs::copy(path.primary(), &decoy).unwrap();
    fs::remove_file(path.primary()).unwrap();
    std::os::unix::fs::symlink(&decoy, path.primary()).unwrap();
    assert!(fx.store.open(&id("e5-small")).is_err());
}

#[tokio::test]
async fn the_full_hash_reruns_every_seven_days() {
    let (fx, _, _) = embed_fixture();
    install(&fx, "e5-small").await.unwrap();
    let before = fx.store.full_checks();
    fx.clock.advance(FULL_RECHECK_MS - 1);
    let _ = fx.store.open(&id("e5-small")).unwrap();
    assert_eq!(fx.store.full_checks(), before, "cached within 7 days");
    fx.clock.advance(1);
    let _ = fx.store.open(&id("e5-small")).unwrap();
    assert_eq!(fx.store.full_checks(), before + 1, "full check after 7 days");
    let _ = fx.store.open(&id("e5-small")).unwrap();
    assert_eq!(fx.store.full_checks(), before + 1, "cached again");
}

#[tokio::test]
async fn remove_deletes_locked_folders_and_open_then_fails() {
    let (fx, _, _) = embed_fixture();
    install(&fx, "e5-small").await.unwrap();
    fx.store.remove(&id("e5-small")).expect("remove");
    assert!(!fx.data.join("models/e5-small").exists());
    assert_eq!(fx.store.open(&id("e5-small")).unwrap_err(), ModelError::NotInstalled);
    assert!(fx.data.join("models").is_dir());
}

#[test]
fn errors_never_carry_a_url_or_path() {
    for err in [
        ModelError::Signature,
        ModelError::Network("could not reach the model host"),
        ModelError::Integrity("model file hash does not match the manifest"),
        ModelError::DiskSpace,
    ] {
        let text = err.to_string();
        assert!(!text.contains("http") && !text.contains('/'), "{text}");
        assert!(text.starts_with("AS-MODEL-"));
    }
}

// ---------------------------------------------------------------------------
// Live: the real HTTPS path against the real publishers. Run by hand:
// cargo test -p aftersight-models -- --ignored live_
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "downloads about 8 MB from GitHub and Hugging Face"]
async fn live_install_over_https_from_the_committed_manifest() {
    let (json, _) = crate::bundled_manifest_bytes();
    let mut value: Value = serde_json::from_slice(json).unwrap();
    let keep = ["silero-vad", "pyannote-segmentation-3.0"];
    value["models"]
        .as_array_mut()
        .unwrap()
        .retain(|m| keep.contains(&m["id"].as_str().unwrap_or("")));
    assert_eq!(value["models"].as_array().unwrap().len(), 2);
    // Re-signed with the test key: this exercises the transport, not the release key.
    let manifest = load(&value).expect("manifest");
    let dir = tempfile::tempdir().unwrap();
    let broker = Arc::new(
        aftersight_egress::EgressBroker::new(
            aftersight_egress::EgressConfig::default(),
            Arc::new(aftersight_egress::MemoryLedger::new()),
            Arc::new(aftersight_egress::MemoryAudit::default()),
            Arc::new(TestClock::new(1)),
        )
        .expect("broker"),
    );
    let store =
        ModelStore::new(dir.path(), manifest, Arc::new(TestClock::new(1)), broker).expect("store");
    for model in keep {
        let installed = store
            .download(&id(model), InstallReason::UserAction, &NoProgress, &CancellationToken::new())
            .await
            .unwrap_or_else(|err| panic!("{model}: {err}"));
        assert!(!installed.already_installed);
        #[cfg(unix)]
        assert_eq!(mode(installed.path.primary()), 0o444);
        assert!(store.open(&id(model)).is_ok());
    }
    assert!(store.verify_all().iter().all(|(_, result)| result.is_ok()));
}
