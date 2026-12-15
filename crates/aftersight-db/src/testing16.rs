//! Testing prompt 16, items 1 and 2: vectors are encrypted at rest, and a
//! plain SQLite with sqlite-vec loaded cannot read the database.

use std::path::Path;

use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::index_sql::{self, ChunkBatch, IndexSource, VECTOR_DIM};
use crate::index_tests::{chunk, chunk_frames, file_has, frame, open, seed, CAP, T0};
use crate::migrate::{migrate, MIGRATIONS};

/// A vector no model would produce: 384 distinct values in an obvious
/// arithmetic pattern, so its bytes are unmistakable in a file.
fn pattern() -> Vec<f32> {
    (0..VECTOR_DIM)
        .map(|i| 0.000_123_4 * f32::from(u16::try_from(i).expect("dim")) + 0.042_42)
        .collect()
}

/// Several 32-byte slices of the vector's little-endian bytes: a hit on any
/// one of them would be a leak, wherever the page boundaries fall.
fn needles(vector: &[f32]) -> Vec<Vec<u8>> {
    let bytes: Vec<u8> = vector.iter().flat_map(|value| value.to_le_bytes()).collect();
    (0..bytes.len() - 32).step_by(97).map(|start| bytes[start..start + 32].to_vec()).collect()
}

fn leaked(path: &Path, vector: &[f32]) -> bool {
    needles(vector).iter().any(|needle| file_has(path, needle))
}

/// Item 1. The vector is checked in the WAL right after its write, and in
/// the main file after the checkpoint. The same check finds it in an
/// unencrypted copy of the schema, so a miss means encryption, not a broken
/// grep.
#[tokio::test]
async fn item1_vector_bytes_are_in_neither_the_database_nor_the_wal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let id = frame(&db, &seeded, T0, "item one").await;
    let chunks = chunk_frames(&db, &[(id, T0)]).await;
    let vector = pattern();
    let stored = db
        .writer()
        .index_vectors("model-a", vec![(chunks[0], vector.clone())], T0, CAP)
        .await
        .expect("store");
    assert_eq!(stored.stored, 1);
    let hits = db.reader().nearest_chunks("model-a", vector.clone(), 1).await.expect("knn");
    assert_eq!(hits[0].chunk_id, chunks[0], "the vector is stored and searchable");
    assert!(hits[0].distance < 1e-6);

    let (main, wal) = (dir.path().join("capture.db"), dir.path().join("capture.db-wal"));
    assert!(std::fs::metadata(&wal).map_or(0, |m| m.len()) > 0, "the write is in the WAL");
    assert!(!leaked(&wal, &vector), "vector bytes in the WAL");
    assert!(!leaked(&main, &vector), "vector bytes in the database before the checkpoint");
    db.writer().flush_and_checkpoint().await.expect("checkpoint");
    assert!(!leaked(&main, &vector), "vector bytes in the database after the checkpoint");
    assert!(!leaked(&wal, &vector), "vector bytes in the WAL after the checkpoint");
    eprintln!(
        "item1: {} needles of 32 bytes; database {} bytes, wal {} bytes; no hit",
        needles(&vector).len(),
        std::fs::metadata(&main).map_or(0, |m| m.len()),
        std::fs::metadata(&wal).map_or(0, |m| m.len()),
    );

    // The control: the same schema, unencrypted, does show the bytes.
    let plain = dir.path().join("plain.db");
    let mut conn = rusqlite::Connection::open(&plain).expect("plain");
    crate::vec_ext::register(&conn).expect("vec0");
    conn.execute_batch("PRAGMA journal_mode = WAL;").expect("wal");
    migrate(&mut conn, MIGRATIONS, "0.2.0", T0).expect("schema");
    conn.execute_batch(
        "INSERT INTO apps (id, bundle_id, display_name) VALUES (1, 'a', 'A');
         INSERT INTO segments (id, started_at, ended_at) VALUES (1, 0, 1);
         INSERT INTO frames (id, ts, segment_id, monitor_id, app_id, text_source, redaction_count)
             VALUES (1, 0, 1, 1, 1, 'none', 0);",
    )
    .expect("frame");
    let batch =
        ChunkBatch { chunks: vec![chunk(IndexSource::Frame, 0, vec![1])], ..ChunkBatch::default() };
    index_sql::write_chunks(&conn, &batch).map_err(|_| ()).expect("chunk");
    index_sql::store_vectors(&conn, "m", &[(1, vector.clone())], 0, CAP)
        .map_err(|_| ())
        .expect("store");
    assert!(leaked(&dir.path().join("plain.db-wal"), &vector), "control: plain WAL shows it");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").expect("checkpoint");
    assert!(leaked(&plain, &vector), "control: plain database shows it");
}

/// Item 2. A plain connection (no key) with sqlite-vec registered, the macOS
/// `sqlite3` shell, and `SQLCipher` with a different key all fail to read it.
#[tokio::test]
async fn item2_plain_sqlite_with_sqlite_vec_cannot_open_the_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let seeded = seed(&db).await;
    let id = frame(&db, &seeded, T0, "item two").await;
    let chunks = chunk_frames(&db, &[(id, T0)]).await;
    db.writer()
        .index_vectors("model-a", vec![(chunks[0], pattern())], T0, CAP)
        .await
        .expect("store");
    db.writer().flush_and_checkpoint().await.expect("checkpoint");
    let path = dir.path().join("capture.db");

    let plain = rusqlite::Connection::open(&path).expect("a plain open is lazy");
    crate::vec_ext::register(&plain).expect("sqlite-vec loads on the plain connection");
    // Every statement reads the header first, so even sqlite-vec's own
    // functions fail on this file.
    for sql in [
        "SELECT vec_version()",
        "SELECT count(*) FROM chunk_vec",
        "SELECT count(*) FROM sqlite_master",
        "SELECT count(*) FROM frame_text",
    ] {
        let error =
            plain.query_row(sql, [], |row| row.get::<_, rusqlite::types::Value>(0)).expect_err(sql);
        assert!(error.to_string().contains("file is not a database"), "{sql}: {error}");
    }
    eprintln!("item2: plain connection with sqlite-vec registered: file is not a database");

    let shell = std::process::Command::new("/usr/bin/sqlite3")
        .arg(&path)
        .arg("SELECT count(*) FROM chunk_vec;")
        .output();
    if let Ok(output) = shell {
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "the sqlite3 shell read the database");
        assert!(said.contains("file is not a database"), "{said}");
        eprintln!("item2: /usr/bin/sqlite3: {}", said.trim());
    }

    let other = derive_key(&MasterKey::generate().expect("rng"), KeyClass::Db, b"").expect("key");
    let wrong = crate::open::connect(&path, &other);
    assert!(matches!(wrong, Err(crate::DbError::WrongKeyOrCorrupt)), "a different key opened it");
}
