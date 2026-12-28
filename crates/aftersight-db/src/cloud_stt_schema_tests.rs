//! Migration 0014 (P2-14): `transcripts` and `egress_ledger` are rebuilt with
//! wider CHECKs. The rebuild keeps every row and id, and above all does not
//! cascade: dropping the old transcripts table with foreign keys on would
//! delete every diarization turn.

use rusqlite::{params, Connection};

use crate::migrate::{migrate, MIGRATIONS};

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).expect(sql)
}

#[test]
fn the_rebuild_keeps_transcripts_turns_and_ledger_rows_and_widens_the_checks() {
    let mut conn = Connection::open_in_memory().expect("db");
    crate::vec_ext::register(&conn).expect("vec");
    conn.execute_batch("PRAGMA foreign_keys = ON").expect("fk");
    let before = MIGRATIONS.iter().position(|m| m.name == "0014_cloud_stt").expect("0014");
    migrate(&mut conn, &MIGRATIONS[..before], "0.2.0", 1_000).expect("to 13");
    conn.execute_batch(
        "INSERT INTO speakers (id, label, is_self, created_at) VALUES (4, 'Priya', 0, 1000);
         INSERT INTO transcripts (id, chunk_id, start_ts, end_ts, text, engine, model_id, redaction_count)
             VALUES (7, NULL, 1000, 2000, 'the orbit launch', 'whisper', 'whisper-small', 0);
         INSERT INTO diarization_turns (id, transcript_id, speaker_id, start_ts, end_ts, confidence)
             VALUES (9, 7, 4, 1000, 2000, 0.9);
         INSERT INTO egress_ledger (id, ts, purpose, host, approval, outcome, hmac, private_gateway)
             VALUES (3, 1000, 'cloud_llm', 'api.example.com', 'grant:2', 'ok', x'00', 1);",
    )
    .expect("seed");

    migrate(&mut conn, MIGRATIONS, "0.3.0", 2_000).expect("to 14");

    assert_eq!(count(&conn, "PRAGMA foreign_keys"), 1, "foreign keys are back on");
    assert_eq!(count(&conn, "SELECT count(*) FROM diarization_turns WHERE transcript_id = 7"), 1);
    assert_eq!(count(&conn, "SELECT id FROM transcripts WHERE text = 'the orbit launch'"), 7);
    assert_eq!(count(&conn, "SELECT private_gateway FROM egress_ledger WHERE id = 3"), 1);
    // The cascade still works on the rebuilt table.
    conn.execute("DELETE FROM transcripts WHERE id = 7", []).expect("delete");
    assert_eq!(count(&conn, "SELECT count(*) FROM diarization_turns"), 0);

    let transcript = |engine: &str| {
        conn.execute(
            "INSERT INTO transcripts (start_ts, end_ts, text, engine, model_id, redaction_count)
             VALUES (1, 2, 'x', ?1, 'm', 0)",
            params![engine],
        )
    };
    assert!(transcript("cloud:openai").is_ok());
    assert!(transcript("cloud:deepgram").is_ok());
    assert!(transcript("cloud:other").is_err());
    let approval = |approval: &str| {
        conn.execute(
            "INSERT INTO egress_ledger (ts, purpose, host, approval, outcome, hmac, provider_id, audio_ms)
             VALUES (1, 'cloud_stt', 'api.deepgram.com', ?1, 'ok', x'00', 2, 29500)",
            params![approval],
        )
    };
    assert!(approval("meeting:12").is_ok());
    assert!(approval("meeting:x").is_err());
    assert_eq!(
        count(&conn, "SELECT audio_ms FROM egress_ledger WHERE approval = 'meeting:12'"),
        29_500
    );
    for index in ["idx_transcripts_start", "idx_transcripts_chunk", "idx_egress_ledger_ts"] {
        let found: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                params![index],
                |row| row.get(0),
            )
            .expect("index");
        assert_eq!(found, 1, "{index}");
    }
    assert_eq!(count(&conn, "SELECT count(*) FROM sqlite_master WHERE name LIKE '%_v14'"), 0);
}
