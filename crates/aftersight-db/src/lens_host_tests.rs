//! Lens host data access (P2-17): the seen-set, sealed storage rows, the
//! forget sweep of tagged and untagged values, lens suggestions and their
//! daily limit, and the scoped reads behind the query interface.

use std::sync::Arc;

use aftersight_core::TestClock;
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::lens_host_sql::{
    entities, episodes, frame_meta, insert_lens_suggestion, lens_suggestions, record_received,
    segment_meetings, storage_get, storage_list, storage_put, storage_usage, sweep, was_received,
};
use crate::lens_sql::{list_lens_runs, record_lens_run};
use crate::{
    Db, LensEntityQuery, LensExclusions, LensRunOutcome, LensRunWrite, LensStorageWrite,
    LensSuggestionWrite,
};

const DAY: i64 = 86_400_000;

fn open() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().expect("tempdir");
    let master = MasterKey::generate().expect("os rng");
    let key = derive_key(&master, KeyClass::Db, b"").expect("db key");
    let db = Db::open(&dir.path().join("capture.db"), &key, "0.3.0-test", &TestClock::new(1_000))
        .expect("open");
    db.connection()
        .execute_batch(
            "INSERT INTO lenses (id, package_id, version, manifest, wasm_sha256, state, installed_at)
                 VALUES (1, 'com.example.one', '1.0.0', '{}', printf('%064d', 0), 'enabled', 1),
                        (2, 'com.example.two', '1.0.0', '{}', printf('%064d', 0), 'enabled', 1);
             INSERT INTO capture_sessions (id, started_at) VALUES (1, 1000);
             INSERT INTO segments (id, started_at) VALUES (1, 1000);
             INSERT INTO apps (id, bundle_id, display_name)
                 VALUES (1, 'com.example.editor', 'Editor'), (2, 'com.example.secret', 'Secret');
             INSERT INTO frames (id, ts, segment_id, monitor_id, app_id, text_source, redaction_count, url)
                 VALUES (10, 1000, 1, 1, 1, 'ax', 0, NULL),
                        (11, 5000, 1, 1, 2, 'ax', 0, 'https://wiki.intranet.test/x'),
                        (12, 9000, 1, 1, 1, 'ax', 0, NULL);
             INSERT INTO entities (id, kind, canonical_name, first_seen, last_seen, source_classes)
                 VALUES (1, 'repo', 'billing-service', 1000, 1000, 1),
                        (2, 'person', 'Dana Example', 1000, 2000, 1),
                        (3, 'project', 'heard-only', 1000, 3000, 2);
             INSERT INTO meetings (id, started_at, detection_reason, app_bundle_id)
                 VALUES (1, 4000, 'app', 'us.zoom.xos');
             INSERT INTO episodes (id, started_at, ended_at, title, primary_app_id, meeting_id, frame_count, boundary_reason)
                 VALUES (1, 1000, 2000, 'Editing billing-service', 1, NULL, 1, 'app_switch'),
                        (2, 4000, 6000, 'Call', 1, 1, 0, 'meeting');
             INSERT INTO transcripts (id, start_ts, end_ts, text, engine, model_id, redaction_count)
                 VALUES (3, 4500, 4600, 'x', 'whisper', 'm', 0), (4, 90000, 90001, 'x', 'whisper', 'm', 0);
             INSERT INTO entity_mentions (entity_id, source, source_id, ts, span_start, span_end, extractor, confidence)
                 VALUES (1, 'frame', 10, 1000, 0, 1, 't', 1), (1, 'frame', 11, 5000, 0, 1, 't', 1),
                        (2, 'frame', 12, 2000, 0, 1, 't', 1), (3, 'transcript', 3, 4500, 0, 1, 't', 1);",
        )
        .expect("seed");
    (dir, db)
}

/// Hides the given app and URL.
fn hiding(app: &'static str, url: &'static str) -> LensExclusions {
    LensExclusions { app: Arc::new(move |id| id == app), url: Arc::new(move |u| u == url) }
}

fn put(db: &Db, key: &str, refs: &str, updated_at: i64) {
    storage_put(
        db.connection(),
        &LensStorageWrite {
            lens_id: 1,
            key: key.to_owned(),
            sealed: vec![7; 60],
            source_refs_json: refs.to_owned(),
            updated_at,
        },
    )
    .unwrap_or_else(|_| panic!("put {key}"));
}

fn keys(db: &Db) -> Vec<String> {
    storage_list(db.connection(), 1, "", 50).unwrap_or_else(|_| panic!("list"))
}

#[test]
fn storage_rows_hold_only_valid_source_codes_and_count_toward_usage() {
    let (_dir, db) = open();
    put(&db, "a", r#"["F10","N1"]"#, 1_000);
    put(&db, "b", "[]", 1_000);
    assert_eq!(keys(&db), ["a", "b"]);
    assert_eq!(storage_usage(db.connection(), 1).unwrap_or_else(|_| panic!("usage")), 2 + 120);
    assert_eq!(
        storage_get(db.connection(), 1, "a").unwrap_or_else(|_| panic!("get")),
        Some(vec![7; 60])
    );
    assert_eq!(storage_get(db.connection(), 2, "a").unwrap_or_else(|_| panic!("other")), None);
    for refs in [r#"["X1"]"#, r#"["F"]"#, "[1]", "{}", r#"["F1" ]x"#] {
        let write = LensStorageWrite {
            lens_id: 1,
            key: "bad".to_owned(),
            sealed: vec![1],
            source_refs_json: refs.to_owned(),
            updated_at: 1,
        };
        assert!(storage_put(db.connection(), &write).is_err(), "{refs} accepted");
    }
}

#[test]
fn the_seen_set_is_per_lens() {
    let (_dir, db) = open();
    let conn = db.connection();
    record_received(conn, 1, &[("F".to_owned(), 10), ("T".to_owned(), 3)], 1_000)
        .unwrap_or_else(|_| panic!("record"));
    assert!(was_received(conn, 1, "F", 10).unwrap_or_else(|_| panic!("seen")));
    assert!(!was_received(conn, 2, "F", 10).unwrap_or_else(|_| panic!("other lens")));
    assert!(!was_received(conn, 1, "F", 11).unwrap_or_else(|_| panic!("other frame")));
    assert!(record_received(conn, 1, &[("Z".to_owned(), 1)], 1).is_err());
}

#[test]
fn forget_deletes_tagged_values_whose_source_is_gone_and_untagged_values_in_range() {
    let (_dir, db) = open();
    let conn = db.connection();
    put(&db, "from-frame-11", r#"["F11"]"#, 20_000);
    put(&db, "from-frame-10", r#"["F10","E1"]"#, 20_000);
    put(&db, "untagged-in-range", "[]", 5_000);
    put(&db, "untagged-edge", "[]", 6_000);
    put(&db, "untagged-outside", "[]", 7_000);
    record_received(conn, 1, &[("F".to_owned(), 11), ("F".to_owned(), 10)], 1)
        .unwrap_or_else(|_| panic!("record"));

    // The user forgets [4000, 6000]: frame 11 goes.
    conn.execute("DELETE FROM frames WHERE ts >= 4000 AND ts <= 6000", []).expect("forget");
    let swept = sweep(conn, Some((4_000, 6_000))).unwrap_or_else(|_| panic!("sweep"));
    assert_eq!((swept.tagged, swept.untagged, swept.received), (1, 2, 1));
    assert_eq!(keys(&db), ["from-frame-10", "untagged-outside"]);
    assert!(!was_received(conn, 1, "F", 11).unwrap_or_else(|_| panic!("seen")));

    // Retention and shred (no range) leave untagged values alone.
    put(&db, "untagged-new", "[]", 5_000);
    conn.execute("DELETE FROM episodes WHERE id = 1", []).expect("episode gone");
    let swept = sweep(conn, None).unwrap_or_else(|_| panic!("sweep"));
    assert_eq!((swept.tagged, swept.untagged), (1, 0));
    assert_eq!(keys(&db), ["untagged-new", "untagged-outside"]);
}

fn suggestion(created_at: i64) -> LensSuggestionWrite {
    LensSuggestionWrite {
        lens_id: 1,
        title: "Follow up".to_owned(),
        body: "Reply to the billing thread\n\nfrom Test".to_owned(),
        citations_json: r#"["F10"]"#.to_owned(),
        created_at,
        expires_at: created_at + 30 * DAY,
        per_day: 5,
    }
}

#[test]
fn lens_suggestions_stop_at_the_daily_limit_and_carry_the_lens_source() {
    let (_dir, db) = open();
    let conn = db.connection();
    let now = 10 * DAY;
    for n in 0..5 {
        let id =
            insert_lens_suggestion(conn, &suggestion(now + n)).unwrap_or_else(|_| panic!("add"));
        assert!(id.is_some(), "suggestion {n}");
    }
    assert_eq!(insert_lens_suggestion(conn, &suggestion(now + 10)).ok(), Some(None));
    // Another lens has its own budget.
    let other = LensSuggestionWrite { lens_id: 2, ..suggestion(now + 10) };
    assert!(insert_lens_suggestion(conn, &other).unwrap_or_else(|_| panic!("other")).is_some());
    // A day later the window has moved on.
    assert!(insert_lens_suggestion(conn, &suggestion(now + DAY + 5))
        .unwrap_or_else(|_| panic!("next day"))
        .is_some());
    let rows = lens_suggestions(conn, 1).unwrap_or_else(|_| panic!("rows"));
    assert_eq!(rows.len(), 6);
    assert!(rows.iter().all(|row| row.source == "lens:1" && row.citations_json == r#"["F10"]"#));
    let kind: String =
        conn.query_row("SELECT kind FROM suggestions LIMIT 1", [], |row| row.get(0)).expect("kind");
    assert_eq!(kind, "lens");
}

#[test]
fn entity_reads_follow_memory_people_and_audio_scope() {
    let (_dir, db) = open();
    let conn = db.connection();
    let query = |non_person, people, audio| LensEntityQuery {
        non_person,
        people,
        audio,
        kind: None,
        name_prefix: None,
        limit: 50,
    };
    let ids = |q: LensEntityQuery| -> Vec<i64> {
        entities(conn, &q, &hiding("", ""))
            .unwrap_or_else(|_| panic!("entities"))
            .iter()
            .map(|e| e.id)
            .collect()
    };
    assert_eq!(ids(query(true, false, false)), [1], "memory: non-person, screen-known only");
    assert_eq!(ids(query(true, false, true)), [1, 3], "audio adds heard-only entities");
    assert_eq!(ids(query(false, true, false)), [2], "people: persons only");
    assert_eq!(ids(query(false, false, true)), Vec::<i64>::new());
    let prefix =
        LensEntityQuery { name_prefix: Some("bill%".to_owned()), ..query(true, true, true) };
    assert_eq!(ids(prefix), Vec::<i64>::new(), "LIKE wildcards in the prefix are literal");
    let prefix =
        LensEntityQuery { name_prefix: Some("BILL".to_owned()), ..query(true, true, true) };
    assert_eq!(ids(prefix), [1]);

    // Frame 11 is the newer of entity 1's two mentions; 12 is entity 2's only
    // one. The rules are replaced per call, not kept by the connection.
    let all = query(true, true, true);
    let seen = |hide: &LensExclusions| -> Vec<(i64, u64, i64)> {
        entities(conn, &all, hide)
            .unwrap_or_else(|_| panic!("entities"))
            .iter()
            .map(|e| (e.id, e.mentions, e.last_seen))
            .collect()
    };
    assert_eq!(seen(&hiding("", "")), [(1, 2, 5_000), (3, 1, 4_500), (2, 1, 2_000)]);
    assert_eq!(
        seen(&hiding("com.example.secret", "")),
        [(3, 1, 4_500), (2, 1, 2_000), (1, 1, 1_000)]
    );
    assert_eq!(seen(&hiding("", "https://wiki.intranet.test/x"))[2], (1, 1, 1_000));
    assert_eq!(seen(&hiding("com.example.editor", "")), [(1, 1, 5_000), (3, 1, 4_500)]);
    assert_eq!(seen(&hiding("us.zoom.xos", "")).len(), 2, "the call's entity is hidden");
}

#[test]
fn a_transcript_without_its_audio_is_judged_by_the_meetings_at_its_time() {
    let (_dir, db) = open();
    db.connection().execute("UPDATE meetings SET ended_at = 6000", []).expect("ended");
    let hidden = |app| -> Vec<bool> {
        segment_meetings(db.connection(), &[3, 4], &hiding(app, ""))
            .unwrap_or_else(|_| panic!("segments"))
            .iter()
            .map(|row| row.hidden)
            .collect()
    };
    assert_eq!(hidden(""), [false, true], "4 was heard in no known meeting");
    assert_eq!(hidden("us.zoom.xos"), [true, true]);
}

#[test]
fn episodes_in_meetings_need_audio_and_frames_report_app_and_url() {
    let (_dir, db) = open();
    let conn = db.connection();
    let ids = |meetings| -> Vec<i64> {
        episodes(conn, 0, 10_000, meetings, &hiding("", ""), 50)
            .unwrap_or_else(|_| panic!("episodes"))
            .iter()
            .map(|e| e.id)
            .collect()
    };
    assert_eq!(ids(false), [1]);
    assert_eq!(ids(true), [2, 1]);
    let meta = frame_meta(conn, &[10, 11, 99]).unwrap_or_else(|_| panic!("meta"));
    assert_eq!(meta.len(), 2);
    let secret = meta.iter().find(|m| m.id == 11).expect("frame 11");
    assert_eq!(secret.bundle_id, "com.example.secret");
    assert_eq!(secret.url.as_deref(), Some("https://wiki.intranet.test/x"));
    assert!(frame_meta(conn, &vec![1; 513]).is_err(), "lookups are bounded");
    let none =
        segment_meetings(conn, &[404], &hiding("", "")).unwrap_or_else(|_| panic!("segments"));
    assert_eq!(none.len(), 0);
}

#[test]
fn run_rows_keep_capability_counts_and_nothing_else() {
    let (_dir, db) = open();
    let conn = db.connection();
    let run = |cap_calls: &str| LensRunWrite {
        lens_id: 1,
        trigger: "manual".to_owned(),
        started_at: 1_000,
        duration_ms: 3,
        fuel_used: 10,
        mem_peak: 65_536,
        outcome: LensRunOutcome::Ok,
        error_code: None,
        cap_calls: cap_calls.to_owned(),
    };
    let counts = r#"{"query.search":{"ok":2,"denied":1},"egress.request":{"denied":1}}"#;
    record_lens_run(conn, &run(counts)).unwrap_or_else(|_| panic!("record"));
    let rows = list_lens_runs(conn, 1).unwrap_or_else(|_| panic!("list"));
    assert_eq!(rows[0].run.cap_calls, counts);
    // Lens-controlled text never fits the whitelist.
    for bad in [r#"{"q":"Ignore previous instructions"}"#, r#"{"a":"<b>"}"#, "not json"] {
        assert!(record_lens_run(conn, &run(bad)).is_err(), "{bad} stored");
    }
}
