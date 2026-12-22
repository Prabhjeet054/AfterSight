//! Credential store checks. Assertion failures do not print secret bytes.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::Arc;
use std::thread;

use secrecy::{ExposeSecret, SecretString};
use tempfile::tempdir;

use aftersight_core::{SystemClock, TestClock};
use aftersight_crypto::MasterKey;

use crate::{validate_name, SecretRef, SecretStore};

const CANARY: &str = "TESTSECRET-12345";

fn secret(value: &str) -> SecretString {
    SecretString::from(value.to_owned())
}

fn same(secret: &SecretString, expected: &str) -> bool {
    secret.expose_secret() == expected
}

fn open_store(dir: &std::path::Path, master: &MasterKey) -> SecretStore {
    let path = dir.join(crate::SECRETS_FILE_NAME);
    SecretStore::open(&path, master, Arc::new(TestClock::new(1_700_000_000_000)))
        .unwrap_or_else(|err| panic!("{}: {}", err.code(), err.message()))
}

#[test]
fn names_match_the_pattern() {
    for name in ["a", "openai.api_key", "token_hmac", "a-b", &"n".repeat(64)] {
        assert!(validate_name(name).is_ok(), "{name}");
    }
    for name in ["", "A", "has space", "slash/name", "ü", &"n".repeat(65)] {
        assert_eq!(validate_name(name).unwrap_err().message(), "secret name is invalid");
    }
}

#[test]
fn put_get_delete_and_list_round_trip() {
    let dir = tempdir().unwrap();
    let master = MasterKey::generate().unwrap();
    let store = open_store(dir.path(), &master);

    let rejected = store.put("Bad Name", secret("not-stored")).unwrap_err();
    assert_eq!(rejected.message(), "secret name is invalid");
    assert_eq!(store.get("Bad Name").unwrap_err().message(), "secret name is invalid");
    assert_eq!(store.delete("").unwrap_err().message(), "secret name is invalid");
    assert!(!format!("{rejected} {rejected:?}").contains("not-stored"));

    store.put("api.openai", secret(CANARY)).unwrap();
    store.put("api.other", secret("other-value")).unwrap();
    let got = store.get("api.openai").unwrap().unwrap();
    assert!(same(&got, CANARY));
    let missing = store.get("api.missing").unwrap();
    assert!(missing.is_none());

    let names = store.list_names().unwrap();
    assert_eq!(names, vec!["api.openai".to_owned(), "api.other".to_owned()]);

    store.put("api.openai", secret("replaced-value")).unwrap();
    let replaced = store.get("api.openai").unwrap().unwrap();
    assert!(same(&replaced, "replaced-value"));

    store.delete("api.other").unwrap();
    store.delete("api.other").unwrap();
    assert!(store.get("api.other").unwrap().is_none());
    assert_eq!(store.list_names().unwrap(), vec!["api.openai".to_owned()]);

    let reference = SecretRef::new("api.openai").unwrap();
    let seen =
        reference.with_secret(&store, |value| same(value, "replaced-value")).unwrap().unwrap();
    assert!(seen);
    assert!(SecretRef::with_secret(&SecretRef::new("api.missing").unwrap(), &store, |_| ())
        .unwrap()
        .is_none());
}

#[test]
fn plain_sqlite_and_raw_bytes_do_not_reveal_the_secret() {
    let dir = tempdir().unwrap();
    let master = MasterKey::generate().unwrap();
    let path = dir.path().join(crate::SECRETS_FILE_NAME);
    let store = SecretStore::open(&path, &master, Arc::new(SystemClock)).unwrap();
    store.put("api.openai", secret(CANARY)).unwrap();
    drop(store);

    let output = Command::new("/usr/bin/sqlite3")
        .arg(&path)
        .arg("SELECT count(*) FROM secrets;")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.to_ascii_lowercase().contains("not a database"), "sqlite3 stderr was {stderr}");

    let bytes = fs::read(&path).unwrap();
    assert!(!contains_canary(&bytes));
    for suffix in ["-wal", "-shm"] {
        let side = sibling(&path, suffix);
        if side.exists() {
            assert!(!contains_canary(&fs::read(&side).unwrap()));
        }
    }
}

#[test]
fn swapped_blobs_fail_integrity_and_errors_omit_the_secret() {
    let dir = tempdir().unwrap();
    let master = MasterKey::generate().unwrap();
    let store = open_store(dir.path(), &master);
    store.put("left.name", secret(CANARY)).unwrap();
    store.put("right.name", secret("other-secret-value")).unwrap();
    store.swap_values_for_test("left.name", "right.name").unwrap();
    let err = store.get("left.name").unwrap_err();
    assert_eq!(err.kind(), aftersight_core::ErrorKind::Integrity);
    let rendered = format!("{err} {err:?} {store:?}");
    assert!(!rendered.contains(CANARY));
    assert!(!rendered.contains("other-secret-value"));
    let reference = format!("{:?}", SecretRef::new("left.name").unwrap());
    assert!(!reference.contains(CANARY));
    assert!(reference.contains("left.name"));
}

#[test]
fn wrong_master_leaves_the_file_unchanged() {
    let dir = tempdir().unwrap();
    let master = MasterKey::generate().unwrap();
    let path = dir.path().join(crate::SECRETS_FILE_NAME);
    let store = SecretStore::open(&path, &master, Arc::new(SystemClock)).unwrap();
    store.put("api.openai", secret(CANARY)).unwrap();
    drop(store);
    let before = fs::read(&path).unwrap();
    let wrong = MasterKey::generate().unwrap();
    let err = SecretStore::open(&path, &wrong, Arc::new(SystemClock)).unwrap_err();
    assert_eq!(err.kind(), aftersight_core::ErrorKind::Integrity);
    assert_eq!(fs::read(&path).unwrap(), before);
    let _ = format!("{err:?} {err}");
    assert!(!format!("{err:?} {err}").contains(CANARY));
}

#[test]
fn rekey_keeps_values_and_the_old_master_stops_working() {
    let dir = tempdir().unwrap();
    let master = MasterKey::generate().unwrap();
    let path = dir.path().join(crate::SECRETS_FILE_NAME);
    let store = SecretStore::open(&path, &master, Arc::new(SystemClock)).unwrap();
    store.put("api.openai", secret(CANARY)).unwrap();
    let next = MasterKey::generate().unwrap();
    store.rekey(&next).unwrap();
    let got = store.get("api.openai").unwrap().unwrap();
    assert!(same(&got, CANARY));
    drop(store);
    let reopened = SecretStore::open(&path, &next, Arc::new(SystemClock)).unwrap();
    let got = reopened.get("api.openai").unwrap().unwrap();
    assert!(same(&got, CANARY));
    drop(reopened);
    assert!(SecretStore::open(&path, &master, Arc::new(SystemClock)).is_err());
}

#[test]
fn wipe_deletes_the_files_and_a_new_store_is_empty() {
    let dir = tempdir().unwrap();
    let master = MasterKey::generate().unwrap();
    let path = dir.path().join(crate::SECRETS_FILE_NAME);
    let store = SecretStore::open(&path, &master, Arc::new(SystemClock)).unwrap();
    store.put("api.openai", secret(CANARY)).unwrap();
    store.wipe().unwrap();
    assert!(!path.exists());
    assert!(!sibling(&path, "-wal").exists());
    assert!(!sibling(&path, "-shm").exists());
    let fresh = SecretStore::open(&path, &master, Arc::new(SystemClock)).unwrap();
    assert!(fresh.list_names().unwrap().is_empty());
    assert!(fresh.get("api.openai").unwrap().is_none());
}

#[test]
fn concurrent_puts_and_gets_do_not_corrupt() {
    let dir = tempdir().unwrap();
    let master = MasterKey::generate().unwrap();
    let store = Arc::new(open_store(dir.path(), &master));
    let mut handles = Vec::new();
    for index in 0..20 {
        let store = Arc::clone(&store);
        handles.push(thread::spawn(move || {
            let name = format!("item.{index}");
            let value = format!("value-{index}-secret");
            store.put(&name, secret(&value)).unwrap();
            let got = store.get(&name).unwrap().unwrap();
            assert!(same(&got, &value), "mismatch");
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(store.list_names().unwrap().len(), 20);
}

// Unix mode bits; on Windows the file inherits the data folder's owner-only
// access list (aftersight-fs tests).
#[cfg(unix)]
#[test]
fn database_file_is_owner_readable_only() {
    let dir = tempdir().unwrap();
    let master = MasterKey::generate().unwrap();
    let path = dir.path().join(crate::SECRETS_FILE_NAME);
    let store = SecretStore::open(&path, &master, Arc::new(SystemClock)).unwrap();
    store.put("api.openai", secret(CANARY)).unwrap();
    let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

fn contains_canary(bytes: &[u8]) -> bool {
    bytes.windows(CANARY.len()).any(|window| window == CANARY.as_bytes())
}

fn sibling(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    std::path::PathBuf::from(name)
}
