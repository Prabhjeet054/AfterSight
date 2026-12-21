//! P2-03: every token in the v0.2.0 upgrade fixture keeps exactly its scopes
//! after the Phase 2 upgrade. Read through the real `Grant` parser, so a
//! stored value that silently started meaning more would fail here.

use std::path::Path;
use std::sync::Arc;

use aftersight_api::{Grant, Scope, ALL_SCOPES};
use aftersight_core::{Metrics, TestClock, TokenId};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets};

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for entry in std::fs::read_dir(from).expect("read_dir") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

/// What each Phase 1 grant permitted in v0.2.0. Phase 2 scopes: never, except `admin`.
fn v0_2_0_permits(stored: &str, scope: Scope) -> bool {
    let held: Vec<&str> = stored.split(',').collect();
    match scope {
        _ if held == ["admin"] => true,
        Scope::ReadMemory | Scope::ChatCloud => false,
        Scope::Read => held.contains(&"read") || held.contains(&"control"),
        other => held.contains(&other.as_str()),
    }
}

#[tokio::test]
async fn every_fixture_token_keeps_exactly_its_scopes_after_upgrade() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../aftersight-db/tests/fixtures/phase1-v0.2.0");
    let dir = tempfile::tempdir().expect("tempdir");
    copy_tree(&fixture, dir.path());
    let master = MasterKey::from_test_bytes([0x5A; 32]);
    let key = |class| derive_key(&master, class, b"").expect("key class");
    let db = CaptureDb::open(
        dir.path(),
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.3.0-scope-test",
        &TestClock::new(1_780_308_000_000 + 30 * 86_400_000),
        Arc::new(Metrics::new()),
        1,
    )
    .expect("upgrade");
    let schema: i64 = db
        .reader()
        .read(|conn| {
            conn.query_row("SELECT schema_version FROM schema_meta WHERE id = 1", [], |row| {
                row.get(0)
            })
            .map_err(|_| aftersight_db::DbError::Operation)
        })
        .await
        .expect("schema_meta");
    assert_eq!(schema, 10, "the fixture was not upgraded to the Phase 2 schema");

    let expected = [
        (1, "fixture-read", "read"),
        (2, "fixture-audio", "read,read_audio"),
        (3, "fixture-chat", "read,chat"),
        (4, "fixture-control", "control"),
        (5, "fixture-admin", "admin"),
    ];
    for (id, name, stored) in expected {
        let token =
            db.reader().api_token(TokenId::from_raw(id)).await.expect("token").expect("row");
        assert_eq!(token.name, name);
        assert_eq!(token.scope, stored, "{name}: stored grant changed");
        let grant = Grant::parse(&token.scope).expect("v0.2.0 grant still parses");
        assert_eq!(grant.as_string(), stored, "{name}: canonical form changed");
        for scope in ALL_SCOPES {
            assert_eq!(
                grant.permits(scope),
                v0_2_0_permits(stored, scope),
                "{name} and {scope}: permission changed across the upgrade"
            );
        }
    }
    // Only admin reaches the Phase 2 scopes, and implicitly.
    let admin = Grant::parse("admin").expect("admin");
    assert!(admin.permits(Scope::ReadMemory) && admin.permits(Scope::ChatCloud));
}
