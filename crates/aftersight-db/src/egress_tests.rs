//! `egress_ledger` appends through the writer: one chain under the audit key,
//! separate from `audit_log`, metadata only (P2-11, ADR 0046).

use std::sync::Arc;

use aftersight_core::{Metrics, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::egress_sql::{append_chained, list_all, verify_egress_chain};
use crate::{CaptureDb, DbError, EgressLedgerWrite, NopMediaCleanup, WriteError, WriterSecrets};

fn row(i: u64) -> EgressLedgerWrite {
    EgressLedgerWrite {
        ts: 1_000 + i64::try_from(i).expect("small"),
        purpose: if i.is_multiple_of(2) { "cloud_stt".to_owned() } else { "lens:4".to_owned() },
        host: "api.provider.example".to_owned(),
        bytes_out: 100 + i,
        bytes_in: 7,
        data_classes: 1,
        redaction_count: 2,
        pseudonym_count: 1,
        payload_sha256: Some("ab".repeat(32)),
        approval: Some(if i.is_multiple_of(3) {
            "grant:9".to_owned()
        } else {
            "preview".to_owned()
        }),
        outcome: "ok".to_owned(),
        private_gateway: false,
        provider_id: None,
        audio_ms: None,
    }
}

fn open(dir: &std::path::Path, master: &MasterKey) -> CaptureDb {
    let key = |class| derive_key(master, class, b"").expect("key class");
    CaptureDb::open(
        dir,
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.3.0-egress",
        &TestClock::new(1_000),
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open")
}

#[tokio::test]
async fn a_hundred_rows_make_one_verified_chain() {
    let dir = tempfile::tempdir().expect("dir");
    let master = MasterKey::generate().expect("rng");
    let db = open(dir.path(), &master);
    for i in 0..100 {
        db.writer().append_egress_ledger(row(i)).await.expect("append");
    }
    // The audit log has its own chain; an audit row in between changes nothing.
    db.writer()
        .append_chained_audit(5, None, "egress.offline_off", None, "ok")
        .await
        .expect("audit");
    db.writer().append_egress_ledger(row(100)).await.expect("append");
    assert_eq!(db.writer().verify_egress_chain().await.expect("verify"), None);
    assert_eq!(db.writer().verify_audit_chain().await.expect("verify"), None);

    let rows = db.reader().egress_ledger(i64::MIN, i64::MAX, None, 1_000).await.expect("list");
    assert_eq!(rows.len(), 101);
    assert_eq!(rows[0].row, row(0));
    assert_eq!(rows[0].prev_hmac.as_deref(), Some(&crate::EGRESS_GENESIS[..]));
    let lens = db
        .reader()
        .egress_ledger(1_000, 1_010, Some("lens:4".to_owned()), 100)
        .await
        .expect("filter");
    assert_eq!(lens.len(), 5);
}

#[tokio::test]
async fn malformed_rows_are_refused() {
    let dir = tempfile::tempdir().expect("dir");
    let master = MasterKey::generate().expect("rng");
    let db = open(dir.path(), &master);
    let bad = [
        EgressLedgerWrite { purpose: "telemetry".to_owned(), ..row(0) },
        EgressLedgerWrite { purpose: "lens:".to_owned(), ..row(0) },
        EgressLedgerWrite { host: String::new(), ..row(0) },
        EgressLedgerWrite { host: "a".repeat(254), ..row(0) },
        EgressLedgerWrite { payload_sha256: Some("AB".repeat(32)), ..row(0) },
        EgressLedgerWrite { payload_sha256: Some("ab".to_owned()), ..row(0) },
        EgressLedgerWrite { approval: Some("auto".to_owned()), ..row(0) },
        EgressLedgerWrite { outcome: String::new(), ..row(0) },
        EgressLedgerWrite { bytes_out: u64::MAX, ..row(0) },
    ];
    for (case, write) in bad.into_iter().enumerate() {
        let result = db.writer().append_egress_ledger(write).await;
        assert!(matches!(result, Err(WriteError::Db(DbError::Invalid))), "case {case}: {result:?}");
    }
    let listed = db.reader().egress_ledger(i64::MIN, i64::MAX, None, 10).await.expect("list");
    assert!(listed.is_empty(), "{} rows", listed.len());
}

#[test]
fn a_tampered_row_breaks_the_chain_there() {
    let master = MasterKey::generate().expect("rng");
    let key = derive_key(&master, KeyClass::Audit, b"").expect("audit key");
    let other =
        derive_key(&MasterKey::generate().expect("rng"), KeyClass::Audit, b"").expect("key");
    let conn = rusqlite::Connection::open_in_memory().expect("memory");
    conn.execute_batch(
        "CREATE TABLE egress_ledger (
            id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, purpose TEXT NOT NULL,
            host TEXT NOT NULL, bytes_out INTEGER NOT NULL, bytes_in INTEGER NOT NULL,
            data_classes INTEGER NOT NULL, redaction_count INTEGER NOT NULL,
            pseudonym_count INTEGER NOT NULL, payload_sha256 TEXT, approval TEXT,
            outcome TEXT NOT NULL, prev_hmac BLOB, hmac BLOB NOT NULL,
            private_gateway INTEGER NOT NULL DEFAULT 0, provider_id INTEGER, audio_ms INTEGER
        );",
    )
    .expect("schema");
    for i in 0..5 {
        append_chained(&conn, &key, &row(i)).expect("append");
    }
    let rows = list_all(&conn).expect("list");
    assert!(verify_egress_chain(&rows, &key).is_ok());
    assert_eq!(verify_egress_chain(&rows, &other).expect_err("other key").row_id, rows[0].id);
    for edit in [
        "UPDATE egress_ledger SET bytes_out = 1 WHERE id = 3",
        "UPDATE egress_ledger SET host = 'elsewhere.example' WHERE id = 3",
        "UPDATE egress_ledger SET outcome = 'refused_offline' WHERE id = 3",
    ] {
        let tx = conn.unchecked_transaction().expect("tx");
        tx.execute_batch(edit).expect(edit);
        let tampered = list_all(&tx).expect("list");
        assert_eq!(verify_egress_chain(&tampered, &key).expect_err(edit).row_id, 3, "{edit}");
        tx.rollback().expect("rollback");
    }
    let tx = conn.unchecked_transaction().expect("tx");
    tx.execute_batch("DELETE FROM egress_ledger WHERE id = 2").expect("delete");
    let gap = list_all(&tx).expect("list");
    assert_eq!(verify_egress_chain(&gap, &key).expect_err("deleted").row_id, 3);
}

/// P2-13: a row sent to a private gateway is stored marked and verifies;
/// rows without the mark verify as before, and clearing a stored mark
/// breaks the chain there.
#[tokio::test]
async fn private_gateway_rows_are_marked_and_chained() {
    let dir = tempfile::tempdir().expect("dir");
    let master = MasterKey::generate().expect("rng");
    let db = open(dir.path(), &master);
    let writer = db.writer();
    writer.append_egress_ledger(row(0)).await.expect("plain");
    writer
        .append_egress_ledger(EgressLedgerWrite { private_gateway: true, ..row(1) })
        .await
        .expect("marked");
    writer.append_egress_ledger(row(2)).await.expect("plain");
    assert_eq!(writer.verify_egress_chain().await.expect("verify"), None);
    let rows = db.reader().egress_ledger(0, i64::MAX, None, 10).await.expect("rows");
    assert_eq!(
        rows.iter().map(|r| r.row.private_gateway).collect::<Vec<_>>(),
        [false, true, false]
    );
    let key = derive_key(&master, KeyClass::Audit, b"").expect("audit key");
    let mut tampered = rows.clone();
    tampered[1].row.private_gateway = false;
    assert_eq!(verify_egress_chain(&tampered, &key).expect_err("cleared mark").row_id, rows[1].id);
}

/// P2-14: a cloud STT row records its provider, the audio length and the
/// meeting approval; all three are in the chain.
#[tokio::test(flavor = "multi_thread")]
async fn cloud_stt_rows_carry_provider_audio_length_and_meeting_approval() {
    let dir = tempfile::tempdir().expect("dir");
    let master = MasterKey::generate().expect("rng");
    let db = open(dir.path(), &master);
    let writer = db.writer();
    writer.append_egress_ledger(row(0)).await.expect("plain");
    let stt = EgressLedgerWrite {
        approval: Some("meeting:12".to_owned()),
        provider_id: Some(3),
        audio_ms: Some(29_500),
        data_classes: 16,
        ..row(2)
    };
    writer.append_egress_ledger(stt).await.expect("stt");
    assert_eq!(writer.verify_egress_chain().await.expect("verify"), None);
    let rows = db.reader().egress_ledger(0, i64::MAX, None, 10).await.expect("rows");
    assert_eq!(rows[1].row.provider_id, Some(3));
    assert_eq!(rows[1].row.audio_ms, Some(29_500));
    assert_eq!(rows[1].row.approval.as_deref(), Some("meeting:12"));
    let key = derive_key(&master, KeyClass::Audit, b"").expect("audit key");
    for tamper in [
        |row: &mut EgressLedgerWrite| row.audio_ms = Some(1),
        |row: &mut EgressLedgerWrite| row.provider_id = None,
        |row: &mut EgressLedgerWrite| row.approval = Some("meeting:13".to_owned()),
    ] {
        let mut tampered = rows.clone();
        tamper(&mut tampered[1].row);
        assert_eq!(verify_egress_chain(&tampered, &key).expect_err("tampered").row_id, rows[1].id);
    }
    for bad in [
        EgressLedgerWrite { approval: Some("meeting:".to_owned()), ..row(0) },
        EgressLedgerWrite { provider_id: Some(0), ..row(0) },
        EgressLedgerWrite { audio_ms: Some(u64::MAX), ..row(0) },
    ] {
        assert!(writer.append_egress_ledger(bad).await.is_err());
    }
}
