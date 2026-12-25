use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use aftersight_core::TestClock;
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::migrate::Migration;
use crate::open::sibling;
use crate::rows::{NewAudit, NewFrame, TextSource};
use crate::{Db, DbError};

const APP_VERSION: &str = "0.1.0-test";
const CANARY: &str = "ZEBRA-CANARY-42";

struct Keys {
    master: MasterKey,
}

impl Keys {
    fn generate() -> Self {
        Self { master: MasterKey::generate().expect("os rng") }
    }

    fn db_key(&self) -> aftersight_crypto::DerivedKey {
        derive_key(&self.master, KeyClass::Db, b"").expect("phase 0 key class")
    }
}

fn open_at(path: &Path, keys: &Keys, clock: &TestClock) -> Db {
    Db::open(path, &keys.db_key(), APP_VERSION, clock).expect("open")
}

#[test]
fn fresh_database_migrates_once_and_reopen_is_a_no_op() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("capture.db");
    let keys = Keys::generate();
    let clock = TestClock::new(1_700_000_000_000);
    let db = open_at(&path, &keys, &clock);
    let meta = db.schema_meta().expect("meta");
    assert_eq!(meta.schema_version, 11);
    assert_eq!(meta.created_at, 1_700_000_000_000);
    assert_eq!(meta.app_version, APP_VERSION);
    let applied = db.migration_applied_at(1).expect("applied").expect("row");
    let names = db.table_names().expect("tables");
    for required in [
        "schema_meta",
        "schema_migrations",
        "capture_sessions",
        "segments",
        "apps",
        "frames",
        "frame_text",
        "api_tokens",
        "audit_log",
        "forget_requests",
        "frame_text_fts",
        "media_deletions",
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
    ] {
        assert!(names.iter().any(|name| name == required), "{required}");
    }
    let indexes = db.column_names("frames").expect("frames");
    assert!(indexes.iter().any(|name| name == "ts"));
    let segment_columns = db.column_names("segments").expect("segments");
    assert!(segment_columns.iter().any(|name| name == "wrapped_key"));
    drop(db);

    clock.advance(60_000);
    let again = open_at(&path, &keys, &clock);
    assert_eq!(again.migration_applied_at(1).expect("applied"), Some(applied));
    let meta = again.schema_meta().expect("meta");
    assert_eq!(meta.schema_version, 11);
    assert_eq!(meta.created_at, 1_700_000_000_000);
    assert_eq!(meta.app_version, APP_VERSION);
}

#[test]
fn operating_pragmas_and_integrity_checks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_at(&dir.path().join("capture.db"), &Keys::generate(), &TestClock::new(1));
    let pragmas = db.operating_pragmas().expect("pragmas");
    assert_eq!(pragmas.journal_mode, "wal");
    assert_eq!(pragmas.synchronous, 1);
    assert_eq!(pragmas.foreign_keys, 1);
    assert_eq!(pragmas.secure_delete, 1);
    assert_eq!(pragmas.temp_store, 2);
    assert_eq!(pragmas.trusted_schema, 0);
    assert_eq!(pragmas.cipher_memory_security, 1);
    db.integrity_check().expect("integrity");
    db.quick_check().expect("quick");
    #[cfg(unix)]
    assert_eq!(fs::metadata(db.path()).expect("meta").permissions().mode() & 0o777, 0o600);
}

#[test]
fn wrong_key_leaves_the_file_byte_for_byte() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("capture.db");
    let keys = Keys::generate();
    let clock = TestClock::new(1);
    drop(open_at(&path, &keys, &clock));
    let before = snapshot(&path);

    let wrong = Keys::generate();
    let err = Db::open(&path, &wrong.db_key(), APP_VERSION, &clock).expect_err("wrong key");
    assert_eq!(err, DbError::WrongKeyOrCorrupt);
    assert_eq!(snapshot(&path), before);

    let again = open_at(&path, &keys, &clock);
    assert_eq!(again.schema_meta().expect("meta").schema_version, 11);
}

#[test]
fn empty_existing_file_is_not_replaced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("capture.db");
    fs::write(&path, []).expect("touch");
    let err = Db::open(&path, &Keys::generate().db_key(), APP_VERSION, &TestClock::new(1))
        .expect_err("empty");
    assert_eq!(err, DbError::WrongKeyOrCorrupt);
    assert_eq!(fs::read(&path).expect("read"), b"");
}

// Unix only: creating a symlink on Windows needs Developer Mode or elevation.
#[cfg(unix)]
#[test]
fn symlink_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real = dir.path().join("capture.db");
    let keys = Keys::generate();
    drop(open_at(&real, &keys, &TestClock::new(1)));
    let link = dir.path().join("link.db");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    let before = fs::read(&real).expect("read");
    let err = Db::open(&link, &keys.db_key(), APP_VERSION, &TestClock::new(1)).expect_err("link");
    assert_eq!(err, DbError::Symlink);
    assert_eq!(fs::read(&real).expect("read"), before);
}

#[test]
fn plain_sqlite_cannot_list_tables_and_canary_is_absent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("capture.db");
    let keys = Keys::generate();
    let db = open_at(&path, &keys, &TestClock::new(10));
    let app = db.upsert_app("com.example.canary", "Canary").expect("app");
    let segment = db.insert_segment(10, None, Some("seg-1")).expect("segment");
    let frame = db
        .insert_frame(NewFrame {
            ts: 10,
            segment_id: segment,
            monitor_id: 1,
            app_id: app,
            window_title: Some("title"),
            url: None,
            media_path: None,
            phash: Some(&[1, 2, 3, 4]),
            text_source: TextSource::Ax,
            redaction_count: 0,
        })
        .expect("frame");
    db.insert_frame_text(frame, CANARY).expect("text");
    let stored = db.frame_text(frame).expect("read").expect("row");
    assert_eq!(stored.text, CANARY);
    assert_eq!(stored.char_len, i64::try_from(CANARY.chars().count()).expect("len"));
    drop(db);

    let tables =
        Command::new("sqlite3").arg(&path).arg(".tables").output().expect("sqlite3 is installed");
    let listed = String::from_utf8_lossy(&tables.stdout);
    assert!(!listed.contains("frames"), "{listed}");
    // `.tables` exits 0 on this sqlite when the file is not a database.
    // A real query is what reports the encryption.
    let query = Command::new("sqlite3")
        .arg(&path)
        .arg("SELECT name FROM sqlite_master;")
        .output()
        .expect("sqlite3 is installed");
    assert!(!query.status.success());
    let combined = [query.stdout.as_slice(), query.stderr.as_slice()].concat();
    let rendered = String::from_utf8_lossy(&combined);
    assert!(rendered.to_ascii_lowercase().contains("not a database"), "{rendered}");
    assert!(!rendered.contains("frames"), "{rendered}");

    let bytes = fs::read(&path).expect("db");
    assert!(bytes.len() >= 16);
    assert_ne!(&bytes[..16], b"SQLite format 3\0");
    assert!(!files_contain(&path, CANARY));
    assert!(!files_contain(&path, "com.example.canary"));
}

#[test]
fn edited_past_migration_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("capture.db");
    let keys = Keys::generate();
    let clock = TestClock::new(5);
    let original = [Migration {
        version: 1,
        name: "marker",
        sql: "CREATE TABLE marker (id INTEGER PRIMARY KEY);",
    }];
    drop(
        Db::open_with_migrations(&path, &keys.db_key(), APP_VERSION, &clock, &original)
            .expect("first"),
    );
    let edited = [Migration {
        version: 1,
        name: "marker",
        sql: "CREATE TABLE marker (id INTEGER PRIMARY KEY, extra INTEGER);",
    }];
    let err = Db::open_with_migrations(&path, &keys.db_key(), APP_VERSION, &clock, &edited)
        .expect_err("tamper");
    assert_eq!(err, DbError::MigrationTampered);
    let db = Db::open_with_migrations(&path, &keys.db_key(), APP_VERSION, &clock, &original)
        .expect("original still opens");
    let columns = db.column_names("marker").expect("columns");
    assert_eq!(columns, vec!["id".to_string()]);
}

#[test]
fn foreign_key_rejects_text_for_a_missing_frame() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_at(&dir.path().join("capture.db"), &Keys::generate(), &TestClock::new(1));
    let err =
        db.insert_frame_text(aftersight_core::FrameId::from_raw(99), "orphan").expect_err("fk");
    assert_eq!(err, DbError::Constraint);
    assert!(db.frame_text(aftersight_core::FrameId::from_raw(99)).expect("read").is_none());
}

#[test]
fn app_name_is_bound_and_cannot_drop_frames() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_at(&dir.path().join("capture.db"), &Keys::generate(), &TestClock::new(1));
    let payload = "x'); DROP TABLE frames;--";
    let id = db.upsert_app("com.example.inject", payload).expect("insert");
    let found = db.apps_by_display_name(payload).expect("search");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, id);
    assert_eq!(found[0].display_name, payload);
    assert!(db.table_names().expect("tables").iter().any(|name| name == "frames"));
    assert_eq!(db.recent_frames(10).expect("frames"), Vec::new());
    let rendered = format!("{found:?}");
    assert!(!rendered.contains(payload));
    assert!(!rendered.contains("DROP"));
}

#[test]
fn rows_round_trip_and_debug_omits_secrets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_at(&dir.path().join("capture.db"), &Keys::generate(), &TestClock::new(20));
    let session = db.start_session(20).expect("session");
    db.end_session(session, 30, Some("stopped")).expect("end");
    let ended = db.capture_session(session).expect("read").expect("row");
    assert_eq!(ended.stopped_at, Some(30));
    assert_eq!(ended.stop_reason.as_deref(), Some("stopped"));

    let token = db.insert_api_token("cli", "read", &[7u8; 32], 20).expect("token");
    let audit_id = db
        .insert_audit(NewAudit {
            ts: 21,
            actor_token_id: Some(token),
            action: "search",
            target: Some("frames"),
            result: "ok",
            prev_hmac: None,
            hmac: &[9u8; 32],
        })
        .expect("audit");
    let audit = db.audit(audit_id).expect("read").expect("row");
    assert_eq!(audit.hmac, vec![9u8; 32]);
    assert!(!format!("{audit:?}").contains("09"));

    let forget = db.insert_forget_request(1, 20, 25).expect("forget");
    let row = db.forget_request(forget).expect("read").expect("row");
    assert_eq!(row.from_ts, 1);
    assert_eq!(row.completed_at, None);
}

#[test]
fn sql_is_not_built_with_format() {
    crate::sql_lint::assert_no_formatted_sql();
}

fn snapshot(path: &Path) -> Vec<(String, Vec<u8>)> {
    ["", "-wal", "-shm"]
        .into_iter()
        .map(|suffix| sibling(path, suffix))
        .filter(|candidate| candidate.is_file())
        .map(|candidate| {
            let name = candidate.file_name().expect("name").to_string_lossy().into_owned();
            (name, fs::read(&candidate).expect("read"))
        })
        .collect()
}

fn files_contain(path: &Path, needle: &str) -> bool {
    snapshot(path)
        .into_iter()
        .any(|(_, bytes)| bytes.windows(needle.len()).any(|window| window == needle.as_bytes()))
}
