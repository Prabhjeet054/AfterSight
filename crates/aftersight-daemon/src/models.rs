//! Model installs: `aftersight-models` downloads and verifies, the daemon
//! records the verified install in `models_installed`.
//!
//! Called only for a user action (UI or CLI) or, for the VAD model, with audio
//! consent. Nothing here runs at startup.

use aftersight_core::Clock;
use aftersight_db::{DbWriter, ModelInstalledRow, WriteError};
use aftersight_models::{
    CancellationToken, InstallReason, ModelError, ModelId, ModelStore, ProgressSink,
    VerifiedModelPath,
};

/// Why an install did not finish.
#[derive(Debug, thiserror::Error)]
pub enum ModelInstallError {
    /// Download or verification failed. Nothing was installed.
    #[error(transparent)]
    Model(#[from] ModelError),
    /// The model is installed and verified but the record was not written.
    #[error(transparent)]
    Record(#[from] WriteError),
}

/// Downloads and verifies `id`, then records it in `models_installed`.
///
/// The row is written only after [`ModelStore::open`] has re-verified the
/// installed files, so a row always names a model that verified.
pub async fn install_model(
    store: &ModelStore,
    writer: &DbWriter,
    clock: &dyn Clock,
    id: &ModelId,
    reason: InstallReason,
    progress: &dyn ProgressSink,
    cancel: &CancellationToken,
) -> Result<VerifiedModelPath, ModelInstallError> {
    store.download(id, reason, progress, cancel).await?;
    let path = store.open(id)?;
    let entry = store.manifest().get(id).ok_or(ModelError::NotInManifest)?;
    let row = ModelInstalledRow {
        model_id: id.as_str().to_owned(),
        kind: entry.kind().as_str().to_owned(),
        version: entry.version().to_owned(),
        sha256: entry.primary().sha256_hex(),
        path: path.dir().to_string_lossy().into_owned(),
        licence: entry.licence().to_owned(),
        verified_at: clock.now_ms(),
    };
    writer.record_model_installed(row).await?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Arc;

    use aftersight_core::{Metrics, TestClock};
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};
    use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets, DEFAULT_READER_COUNT};
    use aftersight_models::{
        CancellationToken, InstallReason, Manifest, ModelId, ModelStore, NoProgress,
    };
    use aftersight_models_testkit::{
        sign_test_manifest, test_manifest_key, FileRoute, Route, TestHost,
    };
    use sha2::{Digest, Sha256};

    const URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c/ggml-test.bin";

    fn ggml_5mb() -> Vec<u8> {
        let mut bytes = b"lmgg".to_vec();
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        while bytes.len() < 5 * 1024 * 1024 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            bytes.extend_from_slice(&state.to_le_bytes());
        }
        bytes.truncate(5 * 1024 * 1024);
        bytes
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().fold(String::new(), |mut out, byte| {
            out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
            out.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
            out
        })
    }

    #[tokio::test]
    async fn a_5_mb_model_installs_over_https_and_is_recorded() {
        let dir = tempfile::tempdir().expect("temp");
        let data = dir.path().join("data");
        fs::create_dir_all(&data).expect("data");
        let clock = Arc::new(TestClock::new(1_700_000_000_000));

        let master = MasterKey::generate().expect("rng");
        let secrets = WriterSecrets {
            media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("key"),
            audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("key"),
            audit_key: derive_key(&master, KeyClass::Audit, b"").expect("key"),
        };
        let db = CaptureDb::open(
            &data,
            &derive_key(&master, KeyClass::Db, b"").expect("key"),
            secrets,
            Arc::new(NopMediaCleanup),
            "0.1.0-test",
            clock.as_ref(),
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("db");

        let body = ggml_5mb();
        let sha = hex(&Sha256::digest(&body));
        let json = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "models": [{
                "id": "whisper-test", "kind": "stt", "version": "5359861c", "url": URL,
                "sha256": sha, "size_bytes": body.len(), "licence": "MIT",
                "min_ram_mb": 500, "notes": "test model"
            }]
        }))
        .expect("json");
        let manifest = Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key())
            .expect("manifest");
        let host = TestHost::start().await;
        host.route(URL, Route::File(FileRoute::new(body.clone())));
        let store = ModelStore::with_transport(&data, manifest, clock.clone(), host.transport())
            .expect("store")
            .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX)));

        let id = ModelId::parse("whisper-test").expect("id");
        let path = super::install_model(
            &store,
            db.writer(),
            clock.as_ref(),
            &id,
            InstallReason::UserAction,
            &NoProgress,
            &CancellationToken::new(),
        )
        .await
        .expect("install");

        let file = path.primary();
        assert_eq!(fs::read(file).expect("read"), body);
        #[cfg(unix)]
        {
            assert_eq!(fs::metadata(file).expect("meta").permissions().mode() & 0o777, 0o444);
            assert_eq!(fs::metadata(path.dir()).expect("meta").permissions().mode() & 0o777, 0o500);
        }
        #[cfg(windows)]
        assert!(fs::metadata(file).expect("meta").permissions().readonly());

        let rows = db.reader().models_installed().await.expect("rows");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(
            (row.model_id.as_str(), row.kind.as_str(), row.version.as_str(), row.licence.as_str()),
            ("whisper-test", "stt", "5359861c", "MIT")
        );
        assert_eq!(row.sha256, sha);
        assert_eq!(Path::new(&row.path), path.dir());
        assert_eq!(row.verified_at, 1_700_000_000_000);
    }

    #[tokio::test]
    async fn a_failed_install_writes_no_row() {
        let dir = tempfile::tempdir().expect("temp");
        let data = dir.path().join("data");
        fs::create_dir_all(&data).expect("data");
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let master = MasterKey::generate().expect("rng");
        let db = CaptureDb::open(
            &data,
            &derive_key(&master, KeyClass::Db, b"").expect("key"),
            WriterSecrets {
                media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("key"),
                audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("key"),
                audit_key: derive_key(&master, KeyClass::Audit, b"").expect("key"),
            },
            Arc::new(NopMediaCleanup),
            "0.1.0-test",
            clock.as_ref(),
            Arc::new(Metrics::new()),
            DEFAULT_READER_COUNT,
        )
        .expect("db");
        let body = ggml_5mb();
        let json = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "models": [{
                "id": "whisper-test", "kind": "stt", "version": "5359861c", "url": URL,
                "sha256": hex(&Sha256::digest(&body)), "size_bytes": body.len(), "licence": "MIT",
                "min_ram_mb": 500, "notes": "test model"
            }]
        }))
        .expect("json");
        let manifest = Manifest::verify(&json, &sign_test_manifest(&json), &test_manifest_key())
            .expect("manifest");
        let host = TestHost::start().await;
        host.route(URL, Route::File(FileRoute { flip_at: Some(12_345), ..FileRoute::new(body) }));
        let store = ModelStore::with_transport(&data, manifest, clock.clone(), host.transport())
            .expect("store")
            .with_disk_probe(Arc::new(|_: &Path| Ok(u64::MAX)));

        let err = super::install_model(
            &store,
            db.writer(),
            clock.as_ref(),
            &ModelId::parse("whisper-test").expect("id"),
            InstallReason::UserAction,
            &NoProgress,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, super::ModelInstallError::Model(_)), "{err:?}");
        assert_eq!(db.reader().models_installed().await.expect("rows"), Vec::new());
    }
}
