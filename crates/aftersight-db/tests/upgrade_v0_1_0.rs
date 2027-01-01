//! Upgrades the committed Phase 0 (v0.1.0) data directory in place.
//!
//! The fixture under `tests/fixtures/phase0-v0.1.0` was written by the v0.1.0
//! code with master key `[0x5A; 32]`. See its README. Every test works on a
//! copy, so the committed files never change.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aftersight_core::{FrameId, Metrics, TestClock, TokenId};
use aftersight_crypto::{decrypt_stream, derive_key, DerivedKey, KeyClass, MasterKey};
use aftersight_db::{
    verify_audit_chain, CaptureDb, DbError, NopMediaCleanup, SearchQuery, WriterSecrets,
};

/// 2025-12-01T10:00Z, the fixture's clock origin.
const T0: i64 = 1_764_583_200_000;
const FIXTURE_MASTER: [u8; 32] = [0x5A; 32];
const PHASE1_TABLES: [&str; 15] = [
    "ocr_boxes",
    "audio_devices",
    "audio_segments",
    "audio_chunks",
    "transcripts",
    "transcript_fts",
    "speakers",
    "speaker_embeddings",
    "diarization_turns",
    "meetings",
    "consent_acks",
    "chunks",
    "chat_sessions",
    "chat_messages",
    "models_installed",
];

struct Keys {
    db: DerivedKey,
    media_root: DerivedKey,
    audio_root: DerivedKey,
    audit: DerivedKey,
}

fn keys() -> Keys {
    let master = MasterKey::from_test_bytes(FIXTURE_MASTER);
    let derive = |class| derive_key(&master, class, b"").expect("phase 0 key class");
    Keys {
        db: derive(KeyClass::Db),
        media_root: derive(KeyClass::MediaRoot),
        audio_root: derive(KeyClass::AudioRoot),
        audit: derive(KeyClass::Audit),
    }
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/phase0-v0.1.0")
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for entry in fs::read_dir(from).expect("read_dir") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

/// A private copy of the fixture data directory.
fn fixture_copy() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    copy_tree(&fixture_dir(), dir.path());
    dir
}

fn open(dir: &Path, clock: &TestClock) -> Result<CaptureDb, DbError> {
    let keys = keys();
    CaptureDb::open(
        dir,
        &keys.db,
        WriterSecrets {
            media_root: keys.media_root,
            audio_root: keys.audio_root,
            audit_key: keys.audit,
        },
        Arc::new(NopMediaCleanup),
        "0.2.0-upgrade-test",
        clock,
        Arc::new(Metrics::new()),
        1,
    )
}

fn op(err: rusqlite::Error) -> DbError {
    drop(err);
    DbError::Operation
}

async fn scalar_i64(db: &CaptureDb, sql: &'static str) -> i64 {
    db.reader()
        .read(move |conn| conn.query_row(sql, [], |row| row.get(0)).map_err(op))
        .await
        .expect(sql)
}

async fn applied(db: &CaptureDb) -> Vec<(i64, String, String, i64)> {
    db.reader()
        .read(|conn| {
            let mut statement = conn
                .prepare(
                    "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
                )
                .map_err(op)?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                .map_err(op)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(op)
        })
        .await
        .expect("schema_migrations")
}

async fn table_exists(db: &CaptureDb, name: &'static str) -> bool {
    db.reader()
        .read(move |conn| {
            conn.query_row("SELECT count(*) FROM sqlite_master WHERE name = ?1", [name], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(op)
        })
        .await
        .expect("sqlite_master")
        == 1
}

#[tokio::test]
async fn phase_0_data_dir_upgrades_in_place_with_every_row_intact() {
    let dir = fixture_copy();
    let clock = TestClock::new(T0 + 10_000_000);
    let db = open(dir.path(), &clock).expect("upgrade opens");

    // Schema: the three Phase 0 migrations untouched, 0004 to 0014 added.
    let rows = applied(&db).await;
    let versions: Vec<i64> = rows.iter().map(|row| row.0).collect();
    assert_eq!(versions, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    assert_eq!(rows[3].1, "0004_phase1");
    assert_eq!(rows[4].1, "0005_transcription");
    assert_eq!(rows[5].1, "0006_speakers");
    assert!(rows[..3].iter().all(|row| row.3 < T0 + 10_000_000), "phase 0 rows were rewritten");
    assert_eq!(rows[3].3, T0 + 10_000_000);
    assert_eq!(rows[4].3, T0 + 10_000_000);
    assert_eq!(rows[5].3, T0 + 10_000_000);
    assert_eq!(rows[6].1, "0007_semantic");
    assert_eq!(rows[6].3, T0 + 10_000_000);
    assert_eq!(rows[7].1, "0008_image_redaction");
    assert_eq!(rows[8].1, "0009_chat");
    assert_eq!(rows[9].1, "0010_phase2");
    assert_eq!(rows[10].1, "0011_linux_capture");
    assert_eq!(rows[11].1, "0012_cloud_spend");
    assert_eq!(rows[12].1, "0013_cloud_chat");
    assert_eq!(rows[13].1, "0014_cloud_stt");
    assert_eq!(scalar_i64(&db, "SELECT schema_version FROM schema_meta WHERE id = 1").await, 16);
    // Phase 0 images are marked for the image-redaction backfill (ADR 0028).
    assert_eq!(
        scalar_i64(&db, "SELECT count(*) FROM frames WHERE image_redaction = 0").await,
        scalar_i64(&db, "SELECT count(*) FROM frames").await
    );
    for table in PHASE1_TABLES {
        assert!(table_exists(&db, table).await, "{table}");
    }
    // The vector tables (Prompt P1-16), empty, with nothing indexed yet.
    assert!(table_exists(&db, "chunk_vec").await);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM chunk_vec").await, 0);
    assert_eq!(scalar_i64(&db, "SELECT frames_done FROM index_state").await, 0);

    // Phase 0 rows are all there.
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM frames").await, 3);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM frame_text").await, 3);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM apps").await, 2);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM segments").await, 2);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM capture_sessions").await, 1);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM pragma_foreign_key_check").await, 0);

    let notes = db.reader().frame_detail(FrameId::from_raw(2)).await.expect("detail").expect("row");
    assert_eq!(notes.ts, T0 + 120_000);
    assert_eq!(notes.window_title.as_deref(), Some("Release notes"));
    assert_eq!(notes.url.as_deref(), Some("https://example.com/notes"));
    assert_eq!(notes.bundle_id, "com.apple.Safari");
    assert_eq!(notes.redaction_count, 1);
    assert_eq!(notes.text, "fixturecanary release notes mention [REDACTED:APIKEY]");

    // Still searchable through the Phase 0 index.
    let page = db.search(SearchQuery::new("fixturecanary")).await.expect("search");
    let mut found: Vec<i64> = page.hits.iter().map(|hit| hit.frame_id.as_raw()).collect();
    found.sort_unstable();
    assert_eq!(found, vec![1, 2, 3]);
    let roadmap = db.search(SearchQuery::new("roadmap")).await.expect("search");
    assert_eq!(roadmap.hits.len(), 1);
    assert_eq!(roadmap.hits[0].frame_id.as_raw(), 1);

    // Token scopes and hashes are unchanged.
    let read = db.reader().api_token(TokenId::from_raw(1)).await.expect("token").expect("row");
    assert_eq!(read.name, "fixture-read");
    assert_eq!(read.scope, "read");
    assert_eq!(read.hmac_hash, vec![0x11; 32]);
    let control = db.reader().api_token(TokenId::from_raw(2)).await.expect("token").expect("row");
    assert_eq!(control.scope, "control");
    assert_eq!(control.hmac_hash, vec![0x22; 32]);

    // The audit chain written by v0.1.0 verifies with the same audit key.
    let audit = db.reader().audit_log().await.expect("audit");
    assert_eq!(audit.len(), 1);
    verify_audit_chain(&audit, &keys().audit).expect("audit chain");
    assert_eq!(db.writer().verify_audit_chain().await.expect("verify"), None);

    // Media written as ASM1 version 1 opens with the unwrapped segment key.
    for (id, ts) in [(1_i64, T0 + 60_000), (2, T0 + 120_000), (3, T0 + 3_700_000)] {
        let detail =
            db.reader().frame_detail(FrameId::from_raw(id)).await.expect("detail").expect("row");
        let relative = detail.media_path.expect("media path");
        let file = fs::read(dir.path().join("media").join(&relative)).expect("media file");
        assert_eq!(file[4], 1, "fixture media is ASM1 version 1");
        let opened = db.writer().open_segment_key(ts).await.expect("segment key");
        let mut reader =
            decrypt_stream(&opened.key, FrameId::from_raw(id), &file[..]).expect("open");
        let mut plain = Vec::new();
        reader.read_to_end(&mut plain).expect("decrypt");
        let mut expected = b"FIXTURE-IMAGE-".to_vec();
        expected.extend_from_slice(id.to_string().as_bytes());
        assert_eq!(plain, expected);
    }

    // Phase 0 writes still work after the upgrade.
    let app = db.writer().upsert_app("com.apple.TextEdit", "TextEdit").await.expect("app");
    assert_eq!(app.as_raw(), 1);
    db.reader().quick_check().await.expect("quick_check");
}

#[tokio::test]
async fn second_open_is_a_no_op() {
    let dir = fixture_copy();
    let clock = TestClock::new(T0 + 10_000_000);
    let first = open(dir.path(), &clock).expect("upgrade");
    let before = applied(&first).await;
    drop(first);
    // Let the writer actor release its lock.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    clock.advance(86_400_000);
    let second = open(dir.path(), &clock).expect("reopen");
    assert_eq!(applied(&second).await, before);
    assert_eq!(
        scalar_i64(&second, "SELECT schema_version FROM schema_meta WHERE id = 1").await,
        16
    );
    assert_eq!(scalar_i64(&second, "SELECT count(*) FROM frames").await, 3);
}

#[tokio::test]
async fn a_tampered_migration_record_is_refused() {
    let dir = fixture_copy();
    let clock = TestClock::new(T0 + 10_000_000);
    drop(open(dir.path(), &clock).expect("upgrade"));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Rewrite the stored checksum of migration 4, as an attacker with the key
    // (or a bad downgrade-and-edit) would.
    let conn = rusqlite::Connection::open(dir.path().join("capture.db")).expect("raw open");
    keys().db.with_key(|bytes| {
        let mut pragma = String::from("PRAGMA key = \"x'");
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in bytes {
            pragma.push(char::from(HEX[usize::from(byte >> 4)]));
            pragma.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        pragma.push_str("'\";");
        conn.execute_batch(&pragma).expect("key");
    });
    let changed = conn
        .execute("UPDATE schema_migrations SET checksum = ?1 WHERE version = 4", ["00".repeat(32)])
        .expect("tamper");
    assert_eq!(changed, 1);
    drop(conn);

    let err = open(dir.path(), &clock).expect_err("tampered migration accepted");
    assert_eq!(err, DbError::MigrationTampered);
}

#[test]
fn committed_fixture_is_still_phase_0() {
    // Guards against a test accidentally upgrading the committed copy.
    let bytes = fs::read(fixture_dir().join("capture.db")).expect("fixture");
    assert_ne!(&bytes[..16], b"SQLite format 3\0", "fixture must stay encrypted");
    assert!(!fixture_dir().join("capture.db-wal").exists());
    let settings = fs::read_to_string(fixture_dir().join("settings.toml")).expect("settings");
    assert!(settings.contains("schema_version = 1"));
}
