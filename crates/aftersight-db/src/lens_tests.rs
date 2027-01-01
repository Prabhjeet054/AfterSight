//! `lens_runs` and quarantine (P2-15, ADR 0050).

use aftersight_core::TestClock;
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::lens_sql::{lens_state, list_lens_runs, record_lens_run, register_lens};
use crate::{Db, LensRegistration, LensRunOutcome, LensRunWrite, LENS_QUARANTINE_AFTER};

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
                        (2, 'com.example.two', '1.0.0', '{}', printf('%064d', 0), 'enabled', 1);",
        )
        .expect("seed lenses");
    (dir, db)
}

fn run(lens_id: i64, outcome: LensRunOutcome) -> LensRunWrite {
    LensRunWrite {
        lens_id,
        trigger: "manual".to_owned(),
        started_at: 1_000,
        duration_ms: 12,
        fuel_used: 4_000,
        mem_peak: 65_536,
        outcome,
        error_code: (outcome != LensRunOutcome::Ok).then(|| "limit".to_owned()),
        cap_calls: "{}".to_owned(),
    }
}

fn state(db: &Db, lens: i64) -> String {
    lens_state(db.connection(), lens).unwrap_or_else(|_| panic!("state")).expect("state")
}

#[test]
fn five_consecutive_failures_quarantine_and_only_that_lens() {
    let (_dir, db) = open();
    let conn = db.connection();
    let failures = [
        LensRunOutcome::Trap,
        LensRunOutcome::Timeout,
        LensRunOutcome::Fuel,
        LensRunOutcome::Memory,
    ];
    for (n, outcome) in failures.into_iter().enumerate() {
        let tally = record_lens_run(conn, &run(1, outcome)).unwrap_or_else(|_| panic!("record"));
        assert_eq!(tally.consecutive_failures, u32::try_from(n + 1).expect("small"));
        assert!(!tally.quarantined_now);
        // Another lens's failures never add to this streak.
        record_lens_run(conn, &run(2, LensRunOutcome::Trap)).unwrap_or_else(|_| panic!("other"));
    }
    // Refusals are neutral: recorded, no reset, no failure.
    let refused = record_lens_run(conn, &run(1, LensRunOutcome::Refused))
        .unwrap_or_else(|_| panic!("refused"));
    assert_eq!(refused.consecutive_failures, 4);
    assert_eq!(state(&db, 1), "enabled");
    let fifth =
        record_lens_run(conn, &run(1, LensRunOutcome::Trap)).unwrap_or_else(|_| panic!("fifth"));
    assert_eq!(fifth.consecutive_failures, LENS_QUARANTINE_AFTER);
    assert!(fifth.quarantined_now);
    assert_eq!(state(&db, 1), "quarantined");
    let again =
        record_lens_run(conn, &run(1, LensRunOutcome::Trap)).unwrap_or_else(|_| panic!("sixth"));
    assert!(!again.quarantined_now, "quarantined once");
    // Lens 2 has four failures and is still enabled.
    assert_eq!(state(&db, 2), "enabled");
    let rows = list_lens_runs(conn, 1).unwrap_or_else(|_| panic!("list"));
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[0].run, run(1, LensRunOutcome::Trap));
}

#[test]
fn an_ok_run_resets_the_streak() {
    let (_dir, db) = open();
    let conn = db.connection();
    for _ in 0..4 {
        record_lens_run(conn, &run(1, LensRunOutcome::Fuel)).unwrap_or_else(|_| panic!("fail"));
    }
    let ok = record_lens_run(conn, &run(1, LensRunOutcome::Ok)).unwrap_or_else(|_| panic!("ok"));
    assert_eq!(ok.consecutive_failures, 0);
    for _ in 0..4 {
        record_lens_run(conn, &run(1, LensRunOutcome::Trap)).unwrap_or_else(|_| panic!("fail"));
    }
    assert_eq!(state(&db, 1), "enabled");
}

#[test]
fn labels_must_be_short_codes_never_lens_text() {
    let (_dir, db) = open();
    let conn = db.connection();
    let mut bad = run(1, LensRunOutcome::Trap);
    bad.error_code = Some("panicked at 'secret text'".to_owned());
    assert!(record_lens_run(conn, &bad).is_err());
    let mut long = run(1, LensRunOutcome::Ok);
    long.trigger = "a".repeat(65);
    assert!(record_lens_run(conn, &long).is_err());
    assert_eq!(list_lens_runs(conn, 1).unwrap_or_else(|_| panic!("list")).len(), 0);
}

#[test]
fn a_registered_lens_starts_enabled_and_package_ids_are_unique() {
    let (_dir, db) = open();
    let conn = db.connection();
    let lens = LensRegistration {
        package_id: "com.example.three".to_owned(),
        version: "1.0.0".to_owned(),
        wasm_sha256: [0xab; 32],
        installed_at: 5,
    };
    let id = register_lens(conn, &lens).unwrap_or_else(|_| panic!("register"));
    assert_eq!(state(&db, id), "enabled");
    assert!(register_lens(conn, &lens).is_err(), "duplicate package id");
    let quoted = LensRegistration { package_id: "x'; DROP TABLE lenses; --".to_owned(), ..lens };
    assert!(register_lens(conn, &quoted).is_err());
}

// ------------------------------------------------ packages and trust (P2-16)

mod packages {
    use aftersight_crypto::{derive_key, DerivedKey, KeyClass, MasterKey};

    use super::{open, state};
    use crate::lens_sql::{
        activate_lens, apply_revocation, get_lens, insert_installing_lens, lens_by_package,
        list_trusted_publishers, set_lens_state, trust_publisher, uninstall_lens,
        untrust_publisher, update_lens,
    };
    use crate::{
        LensActivation, LensInstallWrite, LensStateWrite, LensUpdateWrite, PublisherRemoval,
        RevocationOutcome, RevocationWrite, TrustedPublisherWrite,
    };

    const KEY_ID: &str = "0123456789abcdef0123456789abcdef";
    const BUILTIN: &str = "aaaabbbbccccddddeeeeffff00001111";

    fn audit_key() -> DerivedKey {
        derive_key(&MasterKey::generate().expect("rng"), KeyClass::Audit, b"").expect("audit")
    }

    fn ok<T, E>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|_| panic!("statement failed"))
    }

    fn publisher(key_id: &str, added_by: &str) -> TrustedPublisherWrite {
        TrustedPublisherWrite {
            key_id: key_id.to_owned(),
            public_key: [7; 32],
            display_name: "Example Lenses".to_owned(),
            added_by: added_by.to_owned(),
            revocation_url: Some("https://lenses.example.com/revoked".to_owned()),
            added_at: 10,
        }
    }

    fn install(conn: &rusqlite::Connection, key: &DerivedKey, package: &str) -> i64 {
        let id = ok(insert_installing_lens(
            conn,
            &LensInstallWrite {
                package_id: package.to_owned(),
                version: "1.0.0".to_owned(),
                publisher_key_id: Some(KEY_ID.to_owned()),
                manifest_json: "{}".to_owned(),
                wasm_sha256: [1; 32],
                granted_caps_json: r#"["storage"]"#.to_owned(),
                installed_at: 20,
            },
        ));
        ok(activate_lens(
            conn,
            key,
            &LensActivation { lens_id: id, wrapped_key: vec![1; 73], at: 21 },
        ));
        id
    }

    fn audit_actions(conn: &rusqlite::Connection, key: &DerivedKey) -> Vec<(String, String)> {
        let rows = ok(crate::audit::list_audit(conn));
        assert!(crate::audit::verify_audit_chain(&rows, key).is_ok(), "audit chain intact");
        rows.into_iter().map(|row| (row.action, row.result)).collect()
    }

    #[test]
    fn install_starts_disabled_until_its_key_is_stored_and_is_audited() {
        let (_dir, db) = open();
        let conn = db.connection();
        let key = audit_key();
        assert!(ok(trust_publisher(conn, &key, &publisher(KEY_ID, "user"))));
        let id = ok(insert_installing_lens(
            conn,
            &LensInstallWrite {
                package_id: "com.example.notes".to_owned(),
                version: "1.0.0".to_owned(),
                publisher_key_id: Some(KEY_ID.to_owned()),
                manifest_json: "{}".to_owned(),
                wasm_sha256: [1; 32],
                granted_caps_json: "[]".to_owned(),
                installed_at: 20,
            },
        ));
        let row = ok(get_lens(conn, id)).expect("row");
        assert_eq!(
            (row.state.as_str(), row.state_reason.as_deref()),
            ("disabled", Some("installing"))
        );
        assert!(row.wrapped_key.is_none());
        let activation = LensActivation { lens_id: id, wrapped_key: vec![1; 73], at: 21 };
        ok(activate_lens(conn, &key, &activation));
        assert_eq!(state(&db, id), "enabled");
        assert!(activate_lens(conn, &key, &activation).is_err(), "only once");
        assert!(ok(lens_by_package(conn, "com.example.notes")).is_some());
        let actions = audit_actions(conn, &key);
        assert_eq!(actions.last().map(|a| a.0.as_str()), Some("lens_install"));
    }

    #[test]
    fn an_update_applies_only_over_the_version_it_replaces() {
        let (_dir, db) = open();
        let conn = db.connection();
        let key = audit_key();
        ok(trust_publisher(conn, &key, &publisher(KEY_ID, "user")));
        let id = install(conn, &key, "com.example.notes");
        let update = |from: &str| LensUpdateWrite {
            lens_id: id,
            from_version: from.to_owned(),
            version: "1.1.0".to_owned(),
            manifest_json: "{}".to_owned(),
            wasm_sha256: [2; 32],
            granted_caps_json: r#"["storage","suggest"]"#.to_owned(),
            at: 30,
        };
        assert!(update_lens(conn, &key, &update("0.9.0")).is_err());
        ok(update_lens(conn, &key, &update("1.0.0")));
        let row = ok(get_lens(conn, id)).expect("row");
        assert_eq!(row.version, "1.1.0");
        assert_eq!(row.wasm_sha256, "02".repeat(32));
        assert!(update_lens(conn, &key, &update("1.0.0")).is_err(), "no longer current");
    }

    #[test]
    fn quarantine_has_a_reason_and_is_never_lifted_by_enable() {
        let (_dir, db) = open();
        let conn = db.connection();
        let key = audit_key();
        ok(trust_publisher(conn, &key, &publisher(KEY_ID, "user")));
        let id = install(conn, &key, "com.example.notes");
        let change = |state: &str, reason: Option<&str>| LensStateWrite {
            lens_id: id,
            state: state.to_owned(),
            reason: reason.map(str::to_owned),
            at: 40,
        };
        assert!(set_lens_state(conn, &key, &change("disabled", None)).is_err(), "reason needed");
        assert!(set_lens_state(conn, &key, &change("enabled", Some("user"))).is_err());
        assert!(set_lens_state(conn, &key, &change("quarantined", Some("Revoked!"))).is_err());
        assert!(ok(set_lens_state(conn, &key, &change("disabled", Some("user")))));
        assert!(ok(set_lens_state(conn, &key, &change("enabled", None))));
        assert!(ok(set_lens_state(conn, &key, &change("quarantined", Some("revoked:malware")))));
        assert!(!ok(set_lens_state(conn, &key, &change("enabled", None))), "stays quarantined");
        let row = ok(get_lens(conn, id)).expect("row");
        assert_eq!(
            (row.state.as_str(), row.state_reason.as_deref()),
            ("quarantined", Some("revoked:malware"))
        );
        // The schema refuses free text as a reason even past the code.
        assert!(conn
            .execute("UPDATE lenses SET state_reason = 'Has spaces' WHERE id = ?1", [id])
            .is_err());
        let actions = audit_actions(conn, &key);
        assert!(actions.contains(&("lens_quarantine".to_owned(), "revoked:malware".to_owned())));
    }

    #[test]
    fn uninstall_shreds_the_key_storage_and_by_default_suggestions() {
        let (_dir, db) = open();
        let conn = db.connection();
        let key = audit_key();
        ok(trust_publisher(conn, &key, &publisher(KEY_ID, "user")));
        for keep in [false, true] {
            let package = if keep { "com.example.kept" } else { "com.example.gone" };
            let id = install(conn, &key, package);
            let mut source = String::from("lens:");
            source.push_str(&id.to_string());
            conn.execute(
                "INSERT INTO lens_storage (lens_id, key, value, updated_at) VALUES (?1, 'k', x'00', 1)",
                [id],
            )
            .expect("storage");
            for from in [source.as_str(), "engine"] {
                conn.execute(
                    "INSERT INTO suggestions (kind, created_at, title, body, source)
                     VALUES ('lens', 1, 't', 'b', ?1)",
                    [from],
                )
                .expect("suggestion");
            }
            let tally = ok(uninstall_lens(conn, &key, id, keep, 50)).expect("existed");
            assert_eq!(tally.storage_rows, 1);
            assert_eq!(
                (tally.suggestions_deleted, tally.suggestions_kept),
                if keep { (0, 1) } else { (1, 0) }
            );
            assert!(ok(get_lens(conn, id)).is_none());
            let left: i64 = conn
                .query_row("SELECT count(*) FROM suggestions WHERE source = ?1", [&source], |r| {
                    r.get(0)
                })
                .expect("count");
            assert_eq!(left, i64::from(keep));
            let storage: i64 = conn
                .query_row("SELECT count(*) FROM lens_storage WHERE lens_id = ?1", [id], |r| {
                    r.get(0)
                })
                .expect("count");
            assert_eq!(storage, 0);
            assert!(ok(uninstall_lens(conn, &key, id, keep, 51)).is_none());
        }
        let engine: i64 = conn
            .query_row("SELECT count(*) FROM suggestions WHERE source = 'engine'", [], |r| r.get(0))
            .expect("count");
        assert_eq!(engine, 2, "other suggestions untouched");
        let actions = audit_actions(conn, &key);
        assert!(actions.contains(&("lens_uninstall".to_owned(), "ok".to_owned())));
        assert!(actions.contains(&("lens_uninstall".to_owned(), "ok_kept_suggestions".to_owned())));
    }

    #[test]
    fn publishers_are_trusted_explicitly_and_removed_only_when_unused() {
        let (_dir, db) = open();
        let conn = db.connection();
        let key = audit_key();
        assert!(ok(trust_publisher(conn, &key, &publisher(BUILTIN, "builtin"))));
        assert!(ok(trust_publisher(conn, &key, &publisher(KEY_ID, "user"))));
        assert!(!ok(trust_publisher(conn, &key, &publisher(KEY_ID, "user"))), "already trusted");
        for bad in [
            publisher("builtin", "user"),
            publisher(KEY_ID, "admin"),
            publisher("ABCDEF0123456789ABCDEF0123456789", "user"),
            TrustedPublisherWrite {
                display_name: " padded".to_owned(),
                ..publisher("ff".repeat(16).as_str(), "user")
            },
            TrustedPublisherWrite {
                display_name: "a\u{7}b".to_owned(),
                ..publisher("fe".repeat(16).as_str(), "user")
            },
            TrustedPublisherWrite {
                revocation_url: Some("http://x.example".to_owned()),
                ..publisher("fd".repeat(16).as_str(), "user")
            },
        ] {
            assert!(trust_publisher(conn, &key, &bad).is_err(), "{bad:?}");
        }
        assert_eq!(ok(list_trusted_publishers(conn)).len(), 2);
        let id = install(conn, &key, "com.example.notes");
        assert_eq!(ok(untrust_publisher(conn, &key, BUILTIN, 1)), PublisherRemoval::Builtin);
        assert_eq!(ok(untrust_publisher(conn, &key, KEY_ID, 1)), PublisherRemoval::InUse);
        ok(uninstall_lens(conn, &key, id, false, 2));
        assert_eq!(ok(untrust_publisher(conn, &key, KEY_ID, 3)), PublisherRemoval::Removed);
        assert_eq!(ok(untrust_publisher(conn, &key, KEY_ID, 4)), PublisherRemoval::Unknown);
        audit_actions(conn, &key);
    }

    #[test]
    fn a_revocation_list_quarantines_only_its_publishers_lenses_and_never_replays() {
        let (_dir, db) = open();
        let conn = db.connection();
        let key = audit_key();
        let other = "fedcba9876543210fedcba9876543210";
        ok(trust_publisher(conn, &key, &publisher(KEY_ID, "user")));
        ok(trust_publisher(conn, &key, &publisher(other, "user")));
        let mine = install(conn, &key, "com.example.mine");
        let theirs = ok(insert_installing_lens(
            conn,
            &LensInstallWrite {
                package_id: "com.other.lens".to_owned(),
                version: "1.0.0".to_owned(),
                publisher_key_id: Some(other.to_owned()),
                manifest_json: "{}".to_owned(),
                wasm_sha256: [1; 32],
                granted_caps_json: "[]".to_owned(),
                installed_at: 20,
            },
        ));
        ok(activate_lens(
            conn,
            &key,
            &LensActivation { lens_id: theirs, wrapped_key: vec![1; 73], at: 21 },
        ));
        let list = |sequence| RevocationWrite {
            key_id: KEY_ID.to_owned(),
            sequence,
            // The second entry names another publisher's lens: not applied.
            quarantine: vec![
                (mine, "revoked:key_compromise".to_owned()),
                (theirs, "revoked:x".to_owned()),
            ],
            at: 60,
        };
        assert_eq!(
            ok(apply_revocation(conn, &key, &list(3))),
            RevocationOutcome::Applied(vec![mine])
        );
        assert_eq!(state(&db, mine), "quarantined");
        assert_eq!(state(&db, theirs), "enabled");
        assert_eq!(ok(apply_revocation(conn, &key, &list(3))), RevocationOutcome::Stale);
        assert_eq!(ok(apply_revocation(conn, &key, &list(2))), RevocationOutcome::Stale);
        let unknown = RevocationWrite { key_id: "00".repeat(16), ..list(9) };
        assert_eq!(ok(apply_revocation(conn, &key, &unknown)), RevocationOutcome::UnknownPublisher);
        let bad = RevocationWrite { quarantine: vec![(mine, "Free text".to_owned())], ..list(10) };
        assert!(apply_revocation(conn, &key, &bad).is_err());
        assert_eq!(
            ok(list_trusted_publishers(conn))
                .iter()
                .find(|p| p.key_id == KEY_ID)
                .map(|p| p.revocation_seq),
            Some(3)
        );
    }

    #[test]
    fn five_failures_record_the_failures_reason() {
        let (_dir, db) = open();
        let conn = db.connection();
        for _ in 0..5 {
            ok(crate::lens_sql::record_lens_run(conn, &super::run(1, crate::LensRunOutcome::Trap)));
        }
        let row = ok(get_lens(conn, 1)).expect("row");
        assert_eq!(row.state_reason.as_deref(), Some("failures"));
    }

    // ------------------------------------------- TP2-16: uninstall canary

    const STORED_CANARY: &str = "lens-stored-canary-7f3a91c2";
    const SUGGESTED_CANARY: &str = "lens-suggested-canary-58b0e4d6";
    /// A recognisable 73-byte wrapped key.
    const WRAPPED: [u8; 73] = [0xA7; 73];

    /// A lens that stored the canary in `lens_storage` (key and value) and
    /// emitted a suggestion carrying another, plus a kept engine suggestion.
    fn lens_with_canaries(conn: &rusqlite::Connection, key: &DerivedKey) -> i64 {
        ok(trust_publisher(conn, key, &publisher(KEY_ID, "user")));
        let id = ok(insert_installing_lens(
            conn,
            &LensInstallWrite {
                package_id: "com.example.canary".to_owned(),
                version: "1.0.0".to_owned(),
                publisher_key_id: Some(KEY_ID.to_owned()),
                manifest_json: "{}".to_owned(),
                wasm_sha256: [3; 32],
                granted_caps_json: r#"["storage","suggest"]"#.to_owned(),
                installed_at: 20,
            },
        ));
        ok(activate_lens(
            conn,
            key,
            &LensActivation { lens_id: id, wrapped_key: WRAPPED.to_vec(), at: 21 },
        ));
        for n in 0..40_i64 {
            let mut name = String::from(STORED_CANARY);
            name.push_str(&n.to_string());
            let mut value = Vec::from(STORED_CANARY.as_bytes());
            value.extend_from_slice(&[b'v'; 512]);
            conn.execute(
                "INSERT INTO lens_storage (lens_id, key, value, source_refs, updated_at)
                 VALUES (?1, ?2, ?3, '[]', 1)",
                rusqlite::params![id, name, value],
            )
            .expect("storage");
        }
        let mut source = String::from("lens:");
        source.push_str(&id.to_string());
        conn.execute(
            "INSERT INTO suggestions (kind, created_at, title, body, source)
             VALUES ('lens', 1, 'From the lens', ?1, ?2), ('lens', 1, 'Kept', 'engine body', 'engine')",
            rusqlite::params![SUGGESTED_CANARY, source],
        )
        .expect("suggestions");
        id
    }

    fn count(conn: &rusqlite::Connection, sql: &str, id: i64) -> i64 {
        conn.query_row(sql, [id], |row| row.get(0)).expect("count")
    }

    fn uninstall_and_check_rows(conn: &rusqlite::Connection, key: &DerivedKey, id: i64) {
        let tally = ok(uninstall_lens(conn, key, id, false, 50)).expect("existed");
        assert_eq!((tally.storage_rows, tally.suggestions_deleted), (40, 1));
        assert_eq!(count(conn, "SELECT count(*) FROM lens_storage WHERE lens_id = ?1", id), 0);
        assert_eq!(
            count(conn, "SELECT count(*) FROM lenses WHERE id = ?1", id),
            0,
            "row and key gone"
        );
        assert_eq!(
            count(
                conn,
                "SELECT count(*) FROM lenses WHERE wrapped_key IS NOT NULL AND id = ?1",
                id
            ),
            0
        );
        assert_eq!(
            count(conn, "SELECT count(*) FROM suggestions WHERE source = 'engine' AND ?1 > 0", id),
            1
        );
        crate::lifecycle::checkpoint(conn).map_err(|_| ()).expect("checkpoint");
    }

    fn grep(dir: &std::path::Path, file: &str) -> [bool; 3] {
        let main = dir.join(file);
        let mut wal = file.to_owned();
        wal.push_str("-wal");
        let wal = dir.join(wal);
        let has = |needle: &[u8]| {
            crate::index_tests::file_has(&main, needle)
                || crate::index_tests::file_has(&wal, needle)
        };
        [has(STORED_CANARY.as_bytes()), has(SUGGESTED_CANARY.as_bytes()), has(&WRAPPED)]
    }

    /// The real, encrypted database: the canary a lens stored is readable
    /// through SQL before uninstall, and a raw grep of the database and its
    /// WAL never finds it, before or after the checkpoint.
    #[test]
    fn uninstall_leaves_no_canary_in_the_encrypted_database_or_wal() {
        let (dir, db) = open();
        let conn = db.connection();
        let key = audit_key();
        let id = lens_with_canaries(conn, &key);
        let stored: i64 = conn
            .query_row(
                "SELECT count(*) FROM lens_storage WHERE lens_id = ?1 AND instr(value, ?2) > 0",
                rusqlite::params![id, STORED_CANARY.as_bytes()],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(stored, 40, "the lens's values are stored");
        assert_eq!(grep(dir.path(), "capture.db"), [false; 3], "encrypted at rest");
        uninstall_and_check_rows(conn, &key, id);
        assert_eq!(grep(dir.path(), "capture.db"), [false; 3]);
        let audit = audit_actions(conn, &key);
        assert!(audit.contains(&("lens_uninstall".to_owned(), "ok".to_owned())));
    }

    /// `SQLCipher` hides everything from a raw grep, so the encrypted test
    /// above cannot show that deleted bytes are gone. This runs the same
    /// production uninstall and checkpoint on an unencrypted database with
    /// the same schema and pragmas (`secure_delete`, WAL), where a raw grep
    /// sees what is left: the canary is there before and gone after.
    #[test]
    fn uninstall_leaves_no_canary_bytes_in_an_unencrypted_copy_of_the_schema() {
        use crate::index_tests::T0;
        use crate::migrate::{migrate, MIGRATIONS};
        let dir = tempfile::tempdir().expect("tempdir");
        let mut conn = rusqlite::Connection::open(dir.path().join("plain.db")).expect("open");
        crate::vec_ext::register(&conn).expect("vec0");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA secure_delete = ON; PRAGMA foreign_keys = ON;",
        )
        .expect("pragmas");
        migrate(&mut conn, MIGRATIONS, "0.3.0", T0).expect("schema");
        let key = audit_key();
        let id = lens_with_canaries(&conn, &key);
        crate::lifecycle::checkpoint(&conn).map_err(|_| ()).expect("checkpoint");
        assert_eq!(grep(dir.path(), "plain.db"), [true; 3], "a raw grep sees them first");
        uninstall_and_check_rows(&conn, &key, id);
        assert_eq!(
            grep(dir.path(), "plain.db"),
            [false; 3],
            "stored canary, suggestion canary and wrapped key gone from the file and the WAL"
        );
    }
}
