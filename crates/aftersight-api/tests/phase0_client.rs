//! The pinned Phase 0 client in `packages/client-ts/compat/phase0` against this daemon.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use aftersight_api::{create_token_local, serve, ApiConfig, ApiDeps};
use aftersight_core::{
    Clock, FrameId, HealthObservation, HealthReport, HealthState, Metrics, Permissions, SystemClock,
};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{
    CaptureDb, FrameWrite, NopMediaCleanup, TextSource, WriterSecrets, DEFAULT_READER_COUNT,
};

#[tokio::test]
async fn the_phase0_client_searches_the_phase1_daemon() {
    let root = PathBuf::from(format!("/tmp/as-p0-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("data")).expect("data");
    fs::create_dir_all(root.join("run")).expect("run");
    let master = MasterKey::generate().expect("rng");
    let secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("key"),
        audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("key"),
        audit_key: derive_key(&master, KeyClass::Audit, b"").expect("key"),
    };
    let db = CaptureDb::open(
        &root.join("data"),
        &derive_key(&master, KeyClass::Db, b"").expect("key"),
        secrets,
        Arc::new(NopMediaCleanup),
        "0.1.0-phase0",
        &SystemClock,
        Arc::new(Metrics::new()),
        DEFAULT_READER_COUNT,
    )
    .expect("db");
    let now = SystemClock.now_ms();
    let app = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let segment = db.writer().segment_for(now).await.expect("segment");
    db.writer()
        .try_insert_frame(FrameWrite {
            id: Some(FrameId::from_raw(7)),
            ts: now,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: Some("note".to_owned()),
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: "alpha plan".to_owned(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("insert");
    db.writer().flush_and_checkpoint().await.expect("flush");

    let (_health_tx, health) =
        tokio::sync::watch::channel(HealthReport::from_observation(HealthObservation {
            state: HealthState::Running,
            reasons: Vec::new(),
            last_frame_persisted_at: Some(now),
            last_trigger_at: None,
            progress_stale: false,
            metrics: Metrics::new().snapshot(),
            disk_free_bytes: Some(1),
            db_ok: true,
            permissions: Permissions { screen_recording: true, accessibility: true },
            recovery: None,
        }));
    let deps = ApiDeps::local(
        db.reader().clone(),
        db.writer().clone(),
        derive_key(&master, KeyClass::TokenHmac, b"").expect("key"),
        Arc::new(SystemClock),
        health,
    );
    let running = serve(
        ApiConfig {
            runtime_dir: root.join("run"),
            uds_enabled: true,
            tcp_enabled: false,
            tcp_port: 0,
        },
        deps,
    )
    .await
    .expect("serve");
    let socket = running.socket_path().expect("socket").to_path_buf();
    let token = create_token_local(&socket, "phase0", "read").await.expect("token");

    let client = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packages/client-ts");
    let bearer = token.clone();
    let output = tokio::task::spawn_blocking(move || {
        Command::new("bun")
            .args(["test", "compat/phase0/daemon.test.ts"])
            .current_dir(&client)
            .env("AFTERSIGHT_SOCKET", &socket)
            .env("AFTERSIGHT_TOKEN", &bearer)
            .output()
    })
    .await
    .expect("join")
    .expect("bun");
    let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let mut stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    stderr = stderr.replace(&token, "[redacted]");
    stdout = stdout.replace(&token, "[redacted]");
    assert!(output.status.success(), "phase 0 client failed\n{stdout}\n{stderr}");

    running.shutdown().await.expect("shutdown");
    drop(db);
    let _ = fs::remove_dir_all(&root);
}
