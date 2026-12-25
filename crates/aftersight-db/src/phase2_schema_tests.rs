//! Migration 0010 (P2-03): every Phase 2 table except `image_vec`, its indexes,
//! constraints, cascades, and the entity search triggers.

use aftersight_core::TestClock;
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use rusqlite::{params, Connection};

use crate::Db;

const PHASE_2_TABLES: [&str; 16] = [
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

/// (index name, table, columns in order) required by P2-03.
const PHASE_2_INDEXES: [(&str, &str, &[&str]); 7] = [
    ("idx_entity_mentions_entity", "entity_mentions", &["entity_id"]),
    ("idx_entity_mentions_source", "entity_mentions", &["source", "source_id"]),
    ("idx_episodes_started", "episodes", &["started_at"]),
    ("idx_frame_context_frame", "frame_context", &["frame_id"]),
    ("idx_suggestions_state_created", "suggestions", &["state", "created_at"]),
    ("idx_egress_ledger_ts", "egress_ledger", &["ts"]),
    ("idx_lens_runs_lens_started", "lens_runs", &["lens_id", "started_at"]),
];

fn open() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().expect("tempdir");
    let master = MasterKey::generate().expect("os rng");
    let key = derive_key(&master, KeyClass::Db, b"").expect("db key");
    let db = Db::open(&dir.path().join("capture.db"), &key, "0.3.0-test", &TestClock::new(1_000))
        .expect("open");
    (dir, db)
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).expect(sql)
}

fn seed_frame(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO capture_sessions (id, started_at) VALUES (1, 1000);
         INSERT INTO segments (id, started_at) VALUES (1, 1000);
         INSERT INTO apps (id, bundle_id, display_name) VALUES (1, 'com.example.editor', 'Editor');
         INSERT INTO frames (id, ts, segment_id, monitor_id, app_id, text_source, redaction_count)
             VALUES (1, 1000, 1, 1, 1, 'ax', 0);",
    )
    .expect("seed frame");
}

#[test]
fn migration_10_creates_every_phase_2_table_but_not_image_vec() {
    let (_dir, db) = open();
    let names = db.table_names().expect("tables");
    for table in PHASE_2_TABLES {
        assert!(names.iter().any(|name| name == table), "{table} missing");
    }
    assert!(!names.iter().any(|name| name == "image_vec"), "image_vec belongs to P2-23");
    let conn = db.connection();
    // 0011 (P2-09) runs after 0010.
    assert_eq!(count(conn, "SELECT schema_version FROM schema_meta"), 11);
    assert_eq!(
        count(
            conn,
            "SELECT count(*) FROM schema_migrations WHERE version = 10 AND name = '0010_phase2'"
        ),
        1
    );
}

#[test]
fn required_indexes_exist_with_their_columns_in_order() {
    let (_dir, db) = open();
    let conn = db.connection();
    for (index, table, columns) in PHASE_2_INDEXES {
        let owner: String = conn
            .query_row(
                "SELECT tbl_name FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [index],
                |row| row.get(0),
            )
            .unwrap_or_else(|_| panic!("{index} missing"));
        assert_eq!(owner, table, "{index}");
        let mut statement =
            conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno").expect("info");
        let got: Vec<String> = statement
            .query_map([index], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("names");
        assert_eq!(got, columns, "{index}");
    }
}

#[test]
fn frame_children_cascade_and_entity_children_follow_their_entity() {
    let (_dir, db) = open();
    let conn = db.connection();
    seed_frame(conn);
    conn.execute_batch(
        "INSERT INTO frame_context (frame_id, adapter_id, kind, fields, confidence)
             VALUES (1, 'vscode', 'editor', '{\"repo\":\"billing\"}', 0.9);
         INSERT INTO image_index_state (frame_id, model_id, embedded_at) VALUES (1, 'siglip', 2000);
         INSERT INTO entities (id, kind, canonical_name, first_seen, last_seen, source_classes)
             VALUES (1, 'repo', 'billing-service', 1000, 1000, 1);
         INSERT INTO entity_mentions (entity_id, source, source_id, ts, span_start, span_end, extractor, confidence)
             VALUES (1, 'frame', 1, 1000, 0, 7, 'rules', 0.8);
         INSERT INTO episodes (id, started_at, ended_at, title, primary_app_id, project_entity_id, frame_count, boundary_reason)
             VALUES (1, 1000, 2000, 'Editing billing-service', 1, 1, 1, 'app_switch');
         INSERT INTO episode_entities (episode_id, entity_id, weight) VALUES (1, 1, 1.0);",
    )
    .expect("children");
    conn.execute("DELETE FROM frames WHERE id = 1", []).expect("delete frame");
    assert_eq!(count(conn, "SELECT count(*) FROM frame_context"), 0);
    assert_eq!(count(conn, "SELECT count(*) FROM image_index_state"), 0);

    conn.execute("DELETE FROM entities WHERE id = 1", []).expect("delete entity");
    assert_eq!(count(conn, "SELECT count(*) FROM entity_mentions"), 0);
    assert_eq!(count(conn, "SELECT count(*) FROM episode_entities"), 0);
    // The episode survives without its project.
    assert_eq!(count(conn, "SELECT count(*) FROM episodes WHERE project_entity_id IS NULL"), 1);
    assert_eq!(count(conn, "SELECT count(*) FROM pragma_foreign_key_check"), 0);
}

#[test]
fn entity_search_follows_inserts_renames_and_deletes() {
    let (_dir, db) = open();
    let conn = db.connection();
    let hits = |word: &str| -> i64 {
        conn.query_row("SELECT count(*) FROM entity_fts WHERE entity_fts MATCH ?1", [word], |row| {
            row.get(0)
        })
        .expect("match")
    };
    conn.execute(
        "INSERT INTO entities (id, kind, canonical_name, aliases, first_seen, last_seen, source_classes)
         VALUES (7, 'project', 'Atlas migration', '[\"atlas\"]', 1, 1, 1)",
        [],
    )
    .expect("entity");
    assert_eq!(hits("atlas"), 1);
    conn.execute(
        "UPDATE entities SET canonical_name = 'Borealis', aliases = '[]' WHERE id = 7",
        [],
    )
    .expect("rename");
    assert_eq!(hits("atlas"), 0);
    assert_eq!(hits("borealis"), 1);
    conn.execute("DELETE FROM entities WHERE id = 7", []).expect("delete");
    assert_eq!(hits("borealis"), 0);
}

#[test]
fn constraints_refuse_unsafe_or_malformed_rows() {
    let (_dir, db) = open();
    let conn = db.connection();
    let refused = |sql: &str| assert!(conn.execute_batch(sql).is_err(), "accepted: {sql}");
    // A grant longer than 30 days, or used beyond its limit.
    refused(
        "INSERT INTO egress_grants (purpose, data_classes, max_requests, max_bytes, created_at, expires_at)
         VALUES ('cloud_llm', 1, 1, 1, 0, 2592000001)",
    );
    refused(
        "INSERT INTO egress_grants (purpose, data_classes, max_requests, max_bytes, used_requests, created_at, expires_at)
         VALUES ('cloud_llm', 1, 1, 1, 2, 0, 1000)",
    );
    // A ledger row with an unknown purpose, a short hash, or a free-form approval.
    refused(
        "INSERT INTO egress_ledger (ts, purpose, host, outcome, hmac) VALUES (1, 'telemetry', 'h', 'ok', x'00')",
    );
    refused(
        "INSERT INTO egress_ledger (ts, purpose, host, payload_sha256, outcome, hmac)
         VALUES (1, 'cloud_llm', 'h', 'abc', 'ok', x'00')",
    );
    refused(
        "INSERT INTO egress_ledger (ts, purpose, host, approval, outcome, hmac)
         VALUES (1, 'cloud_llm', 'h', 'auto', 'ok', x'00')",
    );
    // A provider reached over plain HTTP.
    refused(
        "INSERT INTO cloud_providers (kind, base_url, secret_ref, created_at)
         VALUES ('openai', 'http://api.example.com', 'cloud.openai', 1)",
    );
    // A lens key that is not a 73-byte wrapped key, and a bad state.
    refused(
        "INSERT INTO lenses (package_id, version, manifest, wasm_sha256, state, installed_at, wrapped_key)
         VALUES ('com.example.lens', '1.0.0', '{}', printf('%064d', 0), 'enabled', 1, x'0011')",
    );
    refused(
        "INSERT INTO lenses (package_id, version, manifest, wasm_sha256, state, installed_at)
         VALUES ('com.example.lens', '1.0.0', '{}', printf('%064d', 0), 'running', 1)",
    );
    // Suggestions from an unknown source, or snoozed without a time.
    refused(
        "INSERT INTO suggestions (kind, created_at, title, body, source) VALUES ('k', 1, 't', 'b', 'cloud')",
    );
    refused(
        "INSERT INTO suggestions (kind, created_at, title, body, source, state)
         VALUES ('k', 1, 't', 'b', 'engine', 'snoozed')",
    );
    // Malformed JSON in a JSON column.
    refused(
        "INSERT INTO entities (kind, canonical_name, aliases, first_seen, last_seen, source_classes)
         VALUES ('person', 'Dana', 'not json', 1, 1, 1)",
    );

    // The same shapes, done right, are accepted.
    conn.execute_batch(
        "INSERT INTO trusted_publishers (key_id, public_key, display_name, added_at, added_by)
             VALUES ('aftersight-2026', zeroblob(32), 'Aftersight', 1, 'builtin');
         INSERT INTO cloud_providers (id, kind, base_url, secret_ref, created_at)
             VALUES (1, 'anthropic', 'https://api.anthropic.com', 'cloud.anthropic', 1);
         INSERT INTO egress_grants (purpose, provider_id, data_classes, max_requests, max_bytes, created_at, expires_at)
             VALUES ('cloud_llm', 1, 1, 3, 65536, 0, 2592000000);
         INSERT INTO lenses (id, package_id, publisher_key_id, version, manifest, wasm_sha256, state, installed_at, wrapped_key)
             VALUES (1, 'com.aftersight.digest', 'aftersight-2026', '1.0.0', '{}', printf('%064d', 0), 'enabled', 1, zeroblob(73));
         INSERT INTO lens_storage (lens_id, key, value, updated_at) VALUES (1, 'k', x'00', 1);
         INSERT INTO lens_runs (lens_id, trigger, started_at, duration_ms, fuel_used, mem_peak, outcome)
             VALUES (1, 'daily', 1, 5, 100, 1024, 'ok');
         INSERT INTO egress_ledger (ts, purpose, host, payload_sha256, approval, outcome, hmac)
             VALUES (1, 'lens:1', 'api.example.com', printf('%064d', 0), 'grant:1', 'ok', x'00');
         INSERT INTO suggestions (kind, created_at, title, body, source) VALUES ('followup', 1, 't', 'b', 'lens:1');
         INSERT INTO platform_info (os, os_version, capture_backend, keystore_kind, recorded_at)
             VALUES ('linux', '24.04', 'portal', 'secret_service', 1);",
    )
    .expect("valid rows");
    // Uninstalling a lens removes its storage and runs with it.
    conn.execute("DELETE FROM lenses WHERE id = ?1", params![1]).expect("uninstall");
    assert_eq!(count(conn, "SELECT count(*) FROM lens_storage"), 0);
    assert_eq!(count(conn, "SELECT count(*) FROM lens_runs"), 0);
}

#[test]
fn the_migration_holds_no_transaction_statements() {
    let sql = include_str!("../migrations/0010_phase2.sql");
    let code: String = sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    let upper = code.to_ascii_uppercase();
    assert!(!upper.contains("BEGIN TRANSACTION") && !upper.contains("COMMIT"));
    assert!(!upper.contains("BEGIN;") && !upper.contains("ROLLBACK"));
}
