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
