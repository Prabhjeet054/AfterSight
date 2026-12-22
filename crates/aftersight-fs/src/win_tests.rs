//! The Windows versions of `tests.rs`: private access lists instead of mode
//! bits, `%LOCALAPPDATA%` instead of `~/Library`.

use std::fs;
use std::io::Write;
use std::path::Path;

use tempfile::tempdir;

use crate::os::looser_than_private_dir;
use crate::{
    atomic_write, disk_free_bytes, ensure_private_dir, is_owner_only, secure_open_read, AppPaths,
    AtomicWriter,
};

fn private(path: &Path) -> bool {
    !looser_than_private_dir(path, &fs::symlink_metadata(path).unwrap())
}

#[test]
fn ensure_private_dir_applies_a_protected_owner_only_dacl() {
    let temp = tempdir().unwrap();
    let created = temp.path().join("a").join("b");
    ensure_private_dir(&created).unwrap();
    assert!(private(&created) && private(&temp.path().join("a")));
    let loose = temp.path().join("loose");
    fs::create_dir(&loose).unwrap();
    assert!(!private(&loose), "a new directory inherits the temp folder's entries");
    ensure_private_dir(&loose).unwrap();
    assert!(private(&loose));
}

#[test]
fn atomic_writes_are_private_and_replace_the_destination() {
    let temp = tempdir().unwrap();
    ensure_private_dir(temp.path()).unwrap();
    let dest = temp.path().join("frame.bin");
    atomic_write(&dest, b"one").unwrap();
    atomic_write(&dest, b"two").unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"two");
    assert!(private(&dest));
    assert!(is_owner_only(&dest).unwrap());
    {
        let mut writer = AtomicWriter::create(&dest).unwrap();
        writer.write_all(b"partial").unwrap();
    }
    assert_eq!(fs::read(&dest).unwrap(), b"two", "a dropped writer changes nothing");
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    let mut read = String::new();
    std::io::Read::read_to_string(&mut secure_open_read(&dest).unwrap(), &mut read).unwrap();
    assert_eq!(read, "two");
}

#[test]
fn links_are_refused_where_the_runner_may_create_them() {
    let temp = tempdir().unwrap();
    let real = temp.path().join("real.txt");
    fs::write(&real, b"x").unwrap();
    let link = temp.path().join("link.txt");
    // Creating a symlink needs Developer Mode or an elevated token.
    if std::os::windows::fs::symlink_file(&real, &link).is_err() {
        return;
    }
    assert!(secure_open_read(&link).is_err());
    assert!(atomic_write(&link, b"y").is_err());
    assert_eq!(fs::read(&real).unwrap(), b"x");
}

#[test]
fn layout_is_local_app_data_and_network_paths_are_refused() {
    let paths = AppPaths::system().unwrap();
    let local = std::env::var_os("LOCALAPPDATA").unwrap();
    assert!(paths.data_dir().starts_with(Path::new(&local)));
    assert!(paths.data_dir().ends_with("Aftersight"));
    assert_eq!(paths.logs_dir(), paths.data_dir().join("logs"));
    assert_eq!(paths.runtime_dir(), paths.data_dir().join("run"));
    let error = AppPaths::from_root(r"\\server\share\home").unwrap_err();
    assert!(error.message().contains("network"));
    let profile = std::env::var_os("USERPROFILE").unwrap();
    let error = AppPaths::from_root(Path::new(&profile).join("documents")).unwrap_err();
    assert!(error.message().contains("Documents"));
}

#[test]
fn disk_free_bytes_reads_the_temp_volume() {
    let temp = tempdir().unwrap();
    assert!(disk_free_bytes(temp.path()).unwrap() > 0);
    assert!(disk_free_bytes(&temp.path().join("missing")).is_err());
}
