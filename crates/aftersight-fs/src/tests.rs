//! Filesystem checks against temporary directories.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime};

use tempfile::tempdir;

#[cfg(target_os = "macos")]
use crate::TIME_MACHINE_EXCLUDE_XATTR;
use crate::{
    atomic_write, cleanup_stale_tmp, disk_free_bytes, ensure_private_dir, is_owner_only,
    secure_open_read, AppPaths, AtomicWriter,
};

fn mode_bits(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o777
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME"))
}

#[test]
fn ensure_private_dir_creates_0700_and_tightens_0755() {
    let temp = tempdir().unwrap();
    let created = temp.path().join("a").join("b");
    ensure_private_dir(&created).unwrap();
    assert_eq!(mode_bits(&created), 0o700);
    assert_eq!(mode_bits(&temp.path().join("a")), 0o700);

    let loose = temp.path().join("loose");
    fs::create_dir(&loose).unwrap();
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(mode_bits(&loose), 0o755);
    ensure_private_dir(&loose).unwrap();
    assert_eq!(mode_bits(&loose), 0o700);

    let real = temp.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let error = ensure_private_dir(&link).unwrap_err();
    assert_eq!(error.message(), "directory path is a symlink");
}

#[test]
fn atomic_write_is_0600_and_concurrent_writers_do_not_tear() {
    let temp = tempdir().unwrap();
    let dest = temp.path().join("frame.bin");
    thread::scope(|scope| {
        for id in 0..50u8 {
            let dest = dest.clone();
            scope.spawn(move || {
                let bytes = vec![id; 64 * 1024];
                atomic_write(&dest, &bytes).unwrap();
            });
        }
    });
    let got = fs::read(&dest).unwrap();
    assert_eq!(got.len(), 64 * 1024);
    assert!(got.iter().all(|byte| *byte == got[0]));
    assert!(got[0] < 50);
    assert_eq!(mode_bits(&dest), 0o600);
    let leftovers: Vec<_> = fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn atomic_write_refuses_a_symlink_and_leaves_the_target() {
    let temp = tempdir().unwrap();
    let secret = temp.path().join("secret");
    fs::write(&secret, b"original").unwrap();
    let dest = temp.path().join("frame");
    std::os::unix::fs::symlink(&secret, &dest).unwrap();
    let error = atomic_write(&dest, b"pwned").unwrap_err();
    assert_eq!(error.message(), "destination is a symlink");
    assert_eq!(fs::read(&secret).unwrap(), b"original");
    assert!(fs::symlink_metadata(&dest).unwrap().file_type().is_symlink());
}

#[test]
fn secure_open_read_rejects_a_symlink() {
    let temp = tempdir().unwrap();
    let real = temp.path().join("real");
    atomic_write(&real, b"frame-bytes").unwrap();
    let mut opened = secure_open_read(&real).unwrap();
    let mut buf = Vec::new();
    opened.read_to_end(&mut buf).unwrap();
    assert_eq!(buf, b"frame-bytes");

    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let error = secure_open_read(&link).unwrap_err();
    assert_eq!(error.message(), "refusing to read a symlink");
}

#[test]
fn cleanup_removes_tmp_files_older_than_one_hour() {
    let temp = tempdir().unwrap();
    let old = temp.path().join("frame.bin.tmp.abc");
    let fresh = temp.path().join("frame.bin.tmp.def");
    let keep = temp.path().join("frame.bin");
    let directory = temp.path().join("nested.tmp.dir");
    fs::write(&old, b"old").unwrap();
    fs::write(&fresh, b"fresh").unwrap();
    fs::write(&keep, b"keep").unwrap();
    fs::create_dir(&directory).unwrap();
    let stale = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    File::options().write(true).open(&old).unwrap().set_modified(stale).unwrap();

    cleanup_stale_tmp(temp.path(), Duration::from_secs(60 * 60)).unwrap();

    assert!(!old.exists());
    assert_eq!(fs::read(&fresh).unwrap(), b"fresh");
    assert_eq!(fs::read(&keep).unwrap(), b"keep");
    assert!(directory.is_dir());
}

#[test]
fn data_dir_under_documents_or_desktop_is_refused() {
    let home = home();
    for folder in ["Documents", "Desktop"] {
        let error = AppPaths::from_root(home.join(folder)).unwrap_err();
        assert_eq!(error.message(), "data directory must not live in Documents or Desktop");
    }
    let escaped = AppPaths::from_root(home.join("Documents").join("..")).unwrap();
    #[cfg(not(target_os = "linux"))]
    assert!(escaped.data_dir().ends_with("Library/Application Support/Aftersight"));
    #[cfg(target_os = "linux")]
    assert!(escaped.data_dir().ends_with(".local/share/aftersight"));

    let temp = tempdir().unwrap();
    let paths = AppPaths::from_root(temp.path()).unwrap();
    assert_eq!(paths.config_dir(), paths.data_dir());
    assert_eq!(paths.media_dir(), paths.data_dir().join("media"));
    assert_eq!(paths.runtime_dir(), paths.data_dir().join("run"));
    assert_ne!(paths.runtime_dir(), Path::new("/tmp"));
}

#[cfg(not(target_os = "linux"))]
#[test]
fn system_layout_uses_application_support_and_logs() {
    let paths = AppPaths::system().unwrap();
    let home = home();
    assert_eq!(
        paths.data_dir(),
        home.join("Library").join("Application Support").join("Aftersight")
    );
    assert_eq!(paths.config_dir(), paths.data_dir());
    assert_eq!(paths.logs_dir(), home.join("Library").join("Logs").join("Aftersight"));
    assert_eq!(paths.runtime_dir(), paths.data_dir().join("run"));
}

/// Linux: XDG directories (the environment is read, not changed: other
/// tests run in parallel), and the socket name.
#[cfg(target_os = "linux")]
#[test]
fn linux_layout_follows_xdg() {
    let paths = AppPaths::system().unwrap();
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home().join(".local").join("share"));
    assert_eq!(paths.data_dir(), data_home.join("aftersight"));
    assert_eq!(paths.config_dir(), paths.data_dir());
    assert_eq!(paths.logs_dir(), paths.data_dir().join("logs"));
    match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()) {
        Some(runtime) => assert_eq!(paths.runtime_dir(), runtime.join("aftersight")),
        None => assert_eq!(paths.runtime_dir(), paths.data_dir().join("run")),
    }
    assert_eq!(crate::API_SOCKET_NAME, "api.sock");

    let temp = tempdir().unwrap();
    let rooted = AppPaths::from_root(temp.path()).unwrap();
    assert_eq!(rooted.data_dir(), temp.path().join(".local/share/aftersight"));
    assert_eq!(rooted.runtime_dir(), rooted.data_dir().join("run"));
    rooted.prepare().unwrap();
    assert!(is_owner_only(rooted.runtime_dir()).unwrap());
}

/// Linux: a data directory under a world-writable directory without the
/// sticky bit is refused; under sticky `/tmp`-like directories it is not.
#[cfg(target_os = "linux")]
#[test]
fn linux_refuses_a_world_writable_parent() {
    let temp = tempdir().unwrap();
    let open = temp.path().join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    let error = AppPaths::from_root(&open).unwrap_err();
    assert_eq!(
        error.message(),
        "data directory must not be under a directory other users can write to"
    );
    fs::set_permissions(&open, fs::Permissions::from_mode(0o1777)).unwrap();
    AppPaths::from_root(&open).unwrap().prepare().unwrap();
    assert_eq!(crate::network_mount(temp.path()), Some(false));
}

#[test]
fn disk_free_bytes_reads_the_temp_volume() {
    let temp = tempdir().unwrap();
    let free = disk_free_bytes(temp.path()).unwrap();
    assert!(free > 0);
    let missing = temp.path().join("missing");
    assert!(disk_free_bytes(&missing).is_err());
    let real = temp.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(disk_free_bytes(&link).unwrap_err().message(), "refusing to stat a symlink");
}

#[test]
fn owner_only_means_no_group_or_other_bits_and_no_symlink() {
    let temp = tempdir().unwrap();
    let file = temp.path().join("frame.bin");
    atomic_write(&file, b"x").unwrap();
    assert!(is_owner_only(&file).unwrap());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(!is_owner_only(&file).unwrap());
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert!(!is_owner_only(&link).unwrap());
    assert!(is_owner_only(&temp.path().join("missing")).is_err());
}

#[test]
fn atomic_writer_commit_replaces_the_destination_and_drop_removes_the_temp_file() {
    let temp = tempdir().unwrap();
    let dest = temp.path().join("frame.asm");
    {
        let mut writer = AtomicWriter::create(&dest).unwrap();
        writer.write_all(b"partial").unwrap();
    }
    assert!(!dest.exists());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);

    let mut writer = AtomicWriter::create(&dest).unwrap();
    writer.write_all(b"ciphertext").unwrap();
    writer.commit().unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"ciphertext");
    assert_eq!(mode_bits(&dest), 0o600);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn prepare_sets_the_time_machine_exclusion_xattr() {
    let temp = tempdir().unwrap();
    let paths = AppPaths::from_root(temp.path()).unwrap();
    paths.prepare().unwrap();
    assert_eq!(mode_bits(paths.data_dir()), 0o700);
    assert_eq!(mode_bits(paths.media_dir()), 0o700);
    assert_eq!(mode_bits(paths.runtime_dir()), 0o700);
    for path in [paths.data_dir(), paths.media_dir()] {
        let output = Command::new("/usr/bin/xattr").arg("-l").arg(path).output().unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(
            listing.contains(TIME_MACHINE_EXCLUDE_XATTR),
            "xattr listing for {} was {listing}",
            path.display()
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn documents_spelled_in_any_ascii_case_is_refused() {
    let error = AppPaths::from_root(home().join("documents")).unwrap_err();
    assert_eq!(error.message(), "data directory must not live in Documents or Desktop");
}
