//! Migration 0011 (P2-09): `models_installed` accepts kind `ocr` and keeps its
//! rows; `platform_info` is written once per change.

use rusqlite::{params, Connection};

use crate::migrate::{migrate, MIGRATIONS};
use crate::write_sql::{record_platform_info, select_platform_info};
use crate::PlatformInfoRow;

const T0: i64 = 1_700_000_000_000;

fn memory() -> Connection {
    let conn = Connection::open_in_memory().expect("memory");
    crate::vec_ext::register(&conn).expect("vec0");
    conn
}

fn insert_model(conn: &Connection, id: &str, kind: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO models_installed (model_id, kind, version, sha256, path, licence, verified_at)
         VALUES (?1, ?2, 'v1', printf('%064d', 0), '/models/x', 'Apache-2.0', 1)",
        params![id, kind],
    )
}

#[test]
fn migration_11_keeps_installed_models_and_accepts_ocr() {
    let mut conn = memory();
    migrate(&mut conn, &MIGRATIONS[..10], "0.2.0", T0).expect("through 0010");
    insert_model(&conn, "silero-vad", "vad").expect("vad before");
    assert!(insert_model(&conn, "tesseract-eng", "ocr").is_err(), "0010 refuses ocr");

    migrate(&mut conn, MIGRATIONS, "0.3.0", T0 + 1).expect("0011");
    let kept: String = conn
        .query_row("SELECT kind FROM models_installed WHERE model_id = 'silero-vad'", [], |r| {
            r.get(0)
        })
        .expect("row kept");
    assert_eq!(kept, "vad");
    insert_model(&conn, "tesseract-eng", "ocr").expect("ocr after");
    assert!(insert_model(&conn, "x", "keylogger").is_err(), "other kinds still refused");
    // The primary key survived the rebuild.
    assert!(insert_model(&conn, "silero-vad", "vad").is_err());
}

#[test]
fn platform_info_is_written_once_per_change() {
    let mut conn = memory();
    migrate(&mut conn, MIGRATIONS, "0.3.0", T0).expect("schema");
    let row = |backend: &str, at: i64| PlatformInfoRow {
        os: "linux".into(),
        os_version: "Fedora Linux 45".into(),
        capture_backend: backend.into(),
        keystore_kind: "secret_service".into(),
        recorded_at: at,
    };
    assert!(select_platform_info(&conn).expect("read").is_none());
    assert!(record_platform_info(&conn, &row("portal", 1)).expect("first"));
    assert!(!record_platform_info(&conn, &row("portal", 2)).expect("same again"));
    assert!(record_platform_info(&conn, &row("x11", 3)).expect("changed"));
    let latest = select_platform_info(&conn).expect("read").expect("row");
    assert_eq!((latest.capture_backend.as_str(), latest.recorded_at), ("x11", 3));
    let rows: i64 =
        conn.query_row("SELECT count(*) FROM platform_info", [], |r| r.get(0)).expect("count");
    assert_eq!(rows, 2);
    // The table's checks still apply.
    assert!(record_platform_info(&conn, &row("vnc", 4)).is_err());
    assert!(record_platform_info(
        &conn,
        &PlatformInfoRow { os_version: String::new(), ..row("x11", 5) }
    )
    .is_err());
}
