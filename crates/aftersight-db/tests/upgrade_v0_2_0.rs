//! Upgrades the committed Phase 1 (v0.2.0) data directory in place (P2-03).
//!
//! The fixture under `tests/fixtures/phase1-v0.2.0` was written by the v0.2.0
//! code with master key `[0x5A; 32]`. See its README. Every test works on a
//! copy, so the committed files never change.

mod common;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aftersight_core::{AudioChunkId, FrameId, Metrics, TestClock, TokenId};
use aftersight_crypto::{
    decrypt_media_stream, derive_key, DerivedKey, KeyClass, MasterKey, MediaObject,
};
use aftersight_db::{
    verify_audit_chain, CaptureDb, DbError, NopMediaCleanup, SearchQuery, WriterSecrets,
};

/// 2026-06-01T10:00Z, the fixture's clock origin.
const T0: i64 = 1_780_308_000_000;
const UPGRADE_AT: i64 = T0 + 30 * 86_400_000;
const FIXTURE_MASTER: [u8; 32] = [0x5A; 32];
const PHASE2_TABLES: [&str; 16] = [
    "platform_info",
    "frame_context",
    "entities",
    "entity_mentions",
    "entity_fts",
    "episodes",
    "episode_entities",
    "image_index_state",
    "suggestions",
    "egress_ledger",
    "egress_grants",
    "cloud_providers",
    "lenses",
    "lens_storage",
    "lens_runs",
    "trusted_publishers",
];

struct Keys {
    db: DerivedKey,
    media_root: DerivedKey,
    audio_root: DerivedKey,
    audit: DerivedKey,
}

fn keys() -> Keys {
    let master = MasterKey::from_test_bytes(FIXTURE_MASTER);
    let derive = |class| derive_key(&master, class, b"").expect("phase 0/1 key class");
    Keys {
        db: derive(KeyClass::Db),
        media_root: derive(KeyClass::MediaRoot),
        audio_root: derive(KeyClass::AudioRoot),
        audit: derive(KeyClass::Audit),
    }
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/phase1-v0.2.0")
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
        "0.3.0-upgrade-test",
        clock,
        Arc::new(Metrics::new()),
        1,
    )
}

async fn reopen(dir: &Path, clock: &TestClock) -> CaptureDb {
    for _ in 0..50 {
        match open(dir, clock) {
            Ok(db) => return db,
            Err(DbError::AlreadyRunning) => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(err) => panic!("reopen {err:?}"),
        }
    }
    panic!("the writer lock was not released");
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

async fn table_count(db: &CaptureDb, name: &'static str) -> i64 {
    db.reader()
        .read(move |conn| {
            conn.query_row("SELECT count(*) FROM sqlite_master WHERE name = ?1", [name], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(op)
        })
        .await
        .expect("sqlite_master")
}

/// A raw SQLCipher connection on a closed copy, for writes the API does not
/// offer yet (Phase 2 rows) and for tampering.
fn raw(dir: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(dir.join("capture.db")).expect("raw open");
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
    conn.execute_batch("PRAGMA foreign_keys = ON;").expect("fk");
    conn
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn phase_1_data_dir_upgrades_in_place_with_every_row_intact() {
    let dir = fixture_copy();
    let clock = TestClock::new(UPGRADE_AT);
    let db = open(dir.path(), &clock).expect("upgrade opens");

    // Schema: migrations 1–9 untouched, 0010 to 0015 added now, in one step.
    let rows = applied(&db).await;
    let versions: Vec<i64> = rows.iter().map(|row| row.0).collect();
    assert_eq!(versions, (1..=15).collect::<Vec<_>>());
    assert!(rows[..9].iter().all(|row| row.3 < UPGRADE_AT), "v0.2.0 migration rows rewritten");
    assert_eq!(rows[9].1, "0010_phase2");
    assert_eq!(rows[9].3, UPGRADE_AT);
    assert_eq!(rows[10].1, "0011_linux_capture");
    assert_eq!(rows[11].1, "0012_cloud_spend");
    assert_eq!(rows[12].1, "0013_cloud_chat");
    assert_eq!(rows[13].1, "0014_cloud_stt");
    assert_eq!(table_count(&db, "cloud_spend").await, 1, "cloud_spend is migration 0012");
    assert_eq!(scalar_i64(&db, "SELECT schema_version FROM schema_meta WHERE id = 1").await, 15);
    for table in PHASE2_TABLES {
        assert_eq!(table_count(&db, table).await, 1, "{table}");
    }
    assert_eq!(table_count(&db, "image_vec").await, 0, "image_vec is migration 0011");
    for empty in [
        "SELECT count(*) FROM entities",
        "SELECT count(*) FROM episodes",
        "SELECT count(*) FROM egress_ledger",
        "SELECT count(*) FROM lenses",
        "SELECT count(*) FROM suggestions",
    ] {
        assert_eq!(scalar_i64(&db, empty).await, 0, "{empty}");
    }

    // Every v0.2.0 row is still there.
    for (sql, expected) in [
        ("SELECT count(*) FROM frames", 3),
        ("SELECT count(*) FROM frame_text", 3),
        ("SELECT count(*) FROM apps", 2),
        ("SELECT count(*) FROM capture_sessions", 1),
        ("SELECT count(*) FROM consent_acks", 2),
        ("SELECT count(*) FROM meetings", 1),
        ("SELECT count(*) FROM audio_chunks", 1),
        ("SELECT count(*) FROM transcripts", 1),
        ("SELECT count(*) FROM speaker_embeddings", 1),
        ("SELECT count(*) FROM chunks", 2),
        ("SELECT count(*) FROM chunk_vec", 2),
        ("SELECT count(*) FROM chat_sessions", 1),
        ("SELECT count(*) FROM chat_messages", 2),
        ("SELECT count(*) FROM models_installed", 1),
        ("SELECT count(*) FROM api_tokens", 5),
        ("SELECT count(*) FROM audit_log", 6),
        ("SELECT count(*) FROM pragma_foreign_key_check", 0),
    ] {
        assert_eq!(scalar_i64(&db, sql).await, expected, "{sql}");
    }

    // Screen text and transcripts are still searchable.
    let page = db.search(SearchQuery::new("fixturecanary")).await.expect("search");
    let mut found: Vec<i64> = page.hits.iter().map(|hit| hit.frame_id.as_raw()).collect();
    found.sort_unstable();
    assert_eq!(found, vec![1, 2, 3]);
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM transcript_fts WHERE transcript_fts MATCH 'fixturespoken'"
        )
        .await,
        1
    );
    let detail =
        db.reader().frame_detail(FrameId::from_raw(2)).await.expect("detail").expect("row");
    assert_eq!(detail.text, "fixturecanary v020 atlas roadmap token [REDACTED:APIKEY]");
    assert_eq!(detail.redaction_count, 1);

    // Chat keeps its grounded answer and its citations.
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM chat_messages WHERE grounded = 1 AND used_audio = 1 \
             AND citations IS NOT NULL AND content LIKE 'fixturechat v020%'"
        )
        .await,
        1
    );

    // Tokens keep exactly their stored grants: no Phase 2 scope was added.
    for (id, name, scope, byte) in [
        (1, "fixture-read", "read", 0x11_u8),
        (2, "fixture-audio", "read,read_audio", 0x12),
        (3, "fixture-chat", "read,chat", 0x13),
        (4, "fixture-control", "control", 0x14),
        (5, "fixture-admin", "admin", 0x15),
    ] {
        let token =
            db.reader().api_token(TokenId::from_raw(id)).await.expect("token").expect("row");
        assert_eq!(token.name, name);
        assert_eq!(token.scope, scope, "{name} changed scope");
        assert_eq!(token.hmac_hash, vec![byte; 32]);
    }
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT count(*) FROM api_tokens WHERE scope LIKE '%read_memory%' OR scope LIKE '%chat_cloud%'"
        )
        .await,
        0
    );

    // The audit chain written by v0.2.0 verifies with the same audit key.
    let audit = db.reader().audit_log().await.expect("audit");
    verify_audit_chain(&audit, &keys().audit).expect("audit chain");
    assert_eq!(db.writer().verify_audit_chain().await.expect("verify"), None);

    // Screen media (ASM1 v2, JPEG) opens with the unwrapped segment key.
    for (id, ts) in [(1_i64, T0 + 60_000), (2, T0 + 120_000), (3, T0 + 2_400_000)] {
        let detail =
            db.reader().frame_detail(FrameId::from_raw(id)).await.expect("detail").expect("row");
        let file = fs::read(dir.path().join("media").join(detail.media_path.expect("path")))
            .expect("media");
        assert_eq!(file[4], 2, "fixture media is ASM1 version 2");
        let opened = db.writer().open_segment_key(ts).await.expect("segment key");
        let mut reader =
            decrypt_media_stream(&opened.key, MediaObject::Frame(FrameId::from_raw(id)), &file[..])
                .expect("open");
        let mut plain = Vec::new();
        reader.read_to_end(&mut plain).expect("decrypt");
        let mut expected = b"FIXTURE-V020-IMAGE-".to_vec();
        expected.extend_from_slice(id.to_string().as_bytes());
        assert_eq!(plain, expected);
    }

    // Audio media opens with the unwrapped audio key, and only as audio.
    let audio_path: String = db
        .reader()
        .read(|conn| {
            conn.query_row("SELECT media_path FROM audio_chunks WHERE id = 1", [], |row| row.get(0))
                .map_err(op)
        })
        .await
        .expect("audio path");
    let file = fs::read(dir.path().join("media").join(audio_path)).expect("audio file");
    let audio = db.writer().open_audio_segment_key(T0 + 31 * 60_000).await.expect("audio key");
    let mut reader = decrypt_media_stream(
        &audio.key,
        MediaObject::AudioChunk(AudioChunkId::from_raw(1)),
        &file[..],
    )
    .expect("open audio");
    let mut plain = Vec::new();
    reader.read_to_end(&mut plain).expect("decrypt audio");
    assert_eq!(plain, b"FIXTURE-V020-OPUS-1");
    assert!(
        decrypt_media_stream(&audio.key, MediaObject::Frame(FrameId::from_raw(1)), &file[..])
            .is_err(),
        "audio opened as a frame"
    );

    // Phase 0/1 writes still work after the upgrade.
    db.writer().create_chat_session(UPGRADE_AT, "llama3.1:8b").await.expect("chat after upgrade");
    db.writer()
        .append_chained_audit(UPGRADE_AT, None, "upgrade.check", None, "ok")
        .await
        .expect("audit after upgrade");
    assert_eq!(db.writer().verify_audit_chain().await.expect("verify"), None);
    db.reader().quick_check().await.expect("quick_check");
    db.writer().flush_and_checkpoint().await.expect("checkpoint");
    drop(db);

    // Phase 2 rows can point at v0.2.0 rows.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    {
        let conn = raw(dir.path());
        conn.execute_batch(
            "INSERT INTO frame_context (frame_id, adapter_id, kind, fields, confidence)
                 VALUES (1, 'vscode', 'editor', '{\"repo\":\"billing-service\"}', 0.9);
             INSERT INTO entities (id, kind, canonical_name, first_seen, last_seen, source_classes)
                 VALUES (1, 'repo', 'billing-service', 1, 1, 3);
             INSERT INTO entity_mentions (entity_id, source, source_id, ts, span_start, span_end, extractor, confidence)
                 VALUES (1, 'frame', 1, 1, 0, 15, 'rules', 0.9),
                        (1, 'transcript', 1, 1, 0, 15, 'rules', 0.7);
             INSERT INTO episodes (started_at, ended_at, title, primary_app_id, project_entity_id, meeting_id, frame_count, boundary_reason)
                 VALUES (1, 2, 'Billing sync', 1, 1, 1, 3, 'meeting');
             INSERT INTO image_index_state (frame_id, model_id, skipped_reason) VALUES (2, 'siglip', 'no_model');",
        )
        .expect("phase 2 rows over v0.2.0 data");
    }

    // The existing forget path deletes frame 1 without tripping on a Phase 2
    // row that points at it: frame_context cascades. (Entity mentions and
    // episodes are cleaned by the Phase 2 forget in P2-29.)
    let db = reopen(dir.path(), &clock).await;
    db.writer().forget_range(T0 + 60_000, T0 + 60_000, UPGRADE_AT).await.expect("forget frame 1");
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM frames WHERE id = 1").await, 0);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM frame_context").await, 0);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM image_index_state").await, 1);
    assert_eq!(scalar_i64(&db, "SELECT count(*) FROM pragma_foreign_key_check").await, 0);
}

#[tokio::test]
async fn second_open_is_a_no_op() {
    let dir = fixture_copy();
    let clock = TestClock::new(UPGRADE_AT);
    let first = open(dir.path(), &clock).expect("upgrade");
    let before = applied(&first).await;
    drop(first);
    clock.advance(86_400_000);
    let second = reopen(dir.path(), &clock).await;
    assert_eq!(applied(&second).await, before);
    assert_eq!(
        scalar_i64(&second, "SELECT schema_version FROM schema_meta WHERE id = 1").await,
        15
    );
    assert_eq!(scalar_i64(&second, "SELECT count(*) FROM transcripts").await, 1);
}

#[tokio::test]
async fn keyword_transcript_and_hybrid_search_match_v0_2_0() {
    let dir = fixture_copy();
    let clock = TestClock::new(UPGRADE_AT);
    let db = open(dir.path(), &clock).expect("upgrade");
    assert_eq!(scalar_i64(&db, "SELECT schema_version FROM schema_meta WHERE id = 1").await, 15);
    let expected = fs::read_to_string(fixture_dir().join("search_baseline.txt")).expect("baseline");
    let expected: Vec<&str> = expected.lines().collect();
    let got = common::search_baseline::run(&db).await;
    assert_eq!(got.len(), expected.len());
    for (got, expected) in got.iter().zip(expected) {
        assert_eq!(got, expected, "search changed across the upgrade");
    }
    // The baseline really exercised vectors, not a keyword fallback.
    assert!(expected_has(&got, "hybrid:invoice mode=Hybrid degraded=None"));
    assert!(expected_has(&got, "[Keyword, Semantic]"));
    assert!(expected_has(&got, "semantic:seed3 mode=Semantic degraded=None"));
}

fn expected_has(lines: &[String], needle: &str) -> bool {
    lines.iter().any(|line| line.contains(needle))
}

/// Rewrites the stored checksum of `version` on a closed, upgraded copy, as
/// an attacker with the key (or a bad downgrade-and-edit) would.
async fn tampered_open(version: i64) -> DbError {
    let dir = fixture_copy();
    let clock = TestClock::new(UPGRADE_AT);
    drop(open(dir.path(), &clock).expect("upgrade"));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let conn = raw(dir.path());
    let changed = conn
        .execute(
            "UPDATE schema_migrations SET checksum = ?1 WHERE version = ?2",
            rusqlite::params!["00".repeat(32), version],
        )
        .expect("tamper");
    assert_eq!(changed, 1);
    drop(conn);
    open(dir.path(), &clock).expect_err("tampered migration accepted")
}

#[tokio::test]
async fn a_tampered_phase_2_migration_record_is_refused() {
    // Migration 10 (`0010_phase2`) is the plan's "migration 0004".
    assert_eq!(tampered_open(10).await, DbError::MigrationTampered);
}

#[tokio::test]
async fn a_tampered_phase_1_migration_record_is_refused() {
    assert_eq!(tampered_open(4).await, DbError::MigrationTampered);
    assert_eq!(tampered_open(9).await, DbError::MigrationTampered);
}

#[tokio::test]
async fn a_database_from_a_newer_schema_is_refused() {
    // A database claiming a migration this build does not know (a downgrade
    // from a later Aftersight) is refused rather than opened.
    let dir = fixture_copy();
    let clock = TestClock::new(UPGRADE_AT);
    drop(open(dir.path(), &clock).expect("upgrade"));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let conn = raw(dir.path());
    conn.execute(
        "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES (99, '0099_future', ?1, 1)",
        ["99".repeat(32)],
    )
    .expect("future row");
    drop(conn);
    assert_eq!(
        open(dir.path(), &clock).expect_err("future schema accepted"),
        DbError::UnsupportedSchema
    );
}

#[tokio::test]
async fn an_interrupted_upgrade_leaves_the_v0_2_0_schema_intact() {
    // Migration 0010 runs in one transaction: if any statement fails, nothing
    // of it is kept. Simulate a failure by planting a table the migration
    // creates, then check the database is exactly as v0.2.0 left it.
    let dir = fixture_copy();
    {
        let conn = raw(dir.path());
        conn.execute_batch("CREATE TABLE lens_runs (x INTEGER);").expect("plant");
    }
    let clock = TestClock::new(UPGRADE_AT);
    assert!(open(dir.path(), &clock).is_err(), "migration ran over a conflicting table");
    let conn = raw(dir.path());
    let version: i64 = conn
        .query_row("SELECT max(version) FROM schema_migrations", [], |row| row.get(0))
        .expect("max");
    assert_eq!(version, 9);
    let phase2: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('entities', 'egress_ledger', 'lenses')",
            [],
            |row| row.get(0),
        )
        .expect("tables");
    assert_eq!(phase2, 0, "a partial Phase 2 schema was committed");
}

#[test]
fn committed_fixture_is_still_v0_2_0() {
    let bytes = fs::read(fixture_dir().join("capture.db")).expect("fixture");
    assert_ne!(&bytes[..16], b"SQLite format 3\0", "fixture must stay encrypted");
    assert!(!fixture_dir().join("capture.db-wal").exists());
    let settings = fs::read_to_string(fixture_dir().join("settings.toml")).expect("settings");
    assert!(settings.contains("schema_version = 2"));
    let conn = raw(&fixture_dir());
    let version: i64 = conn
        .query_row("SELECT max(version) FROM schema_migrations", [], |row| row.get(0))
        .expect("max");
    assert_eq!(version, 9, "the committed fixture was upgraded");
}
