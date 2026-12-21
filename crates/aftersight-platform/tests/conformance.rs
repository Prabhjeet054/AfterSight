//! Platform conformance suite (ADR 0041). Every OS backend must pass it.
//!
//! The contracts are generic functions over the traits (`keystore_contract`,
//! `locked_contract`, `perms_contract`, `ipc_contract`, `session_contract`).
//! CI runs them on every OS against this OS's implementation where that needs
//! no user, prompt or permission, and against the `testing` doubles where it
//! does (a keystore cannot be locked from a test). Tests that touch a real
//! store (the login keychain) are `#[ignore]`d and run on the target machine:
//!
//! ```text
//! cargo test -p aftersight-platform --test conformance -- --ignored
//! ```
//!
//! Not automated (one uid in CI): another user cannot connect. The socket is
//! `0600` in a `0700` directory (checked here) and the accept loop drops any
//! other uid. Manual check: `sudo -u otheruser nc -U <dir>/<name>` fails.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use aftersight_platform::testing::{FileKeyStore, FixedPower, MemoryKeyStore, ScriptedProbe};
use aftersight_platform::{
    Availability, ExposeSecret, IpcError, IpcTransport, KeyStore, KeyStoreError, PeerIdentity,
    PolledSession, PowerSnapshot, PowerSource, SecurePerms, SessionEvent, SessionEvents,
    SessionState, ThermalState, Unsupported, UserId,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

/// FNV-1a: identifies a key in test output without printing it.
fn fingerprint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

// ---------------------------------------------------------------- keystore --

/// The contract for an empty store: Missing is reported and never filled by
/// `load_master`; `load_or_create_master` creates once and then loads; a
/// rotation blocks loading until it is finished; delete empties the store.
fn keystore_contract(store: &dyn KeyStore) {
    assert_eq!(store.is_available(), Availability::Missing, "an empty store is Missing");
    assert_eq!(store.load_master(soon()).err(), Some(KeyStoreError::Missing));
    assert_eq!(store.is_available(), Availability::Missing, "load_master created a key");

    let created = store.load_or_create_master(soon()).expect("create");
    assert_eq!(store.is_available(), Availability::Ready);
    let loaded = store.load_master(soon()).expect("load");
    assert_eq!(created.expose_secret(), loaded.expose_secret());
    let again = store.load_or_create_master(soon()).expect("load again");
    assert_eq!(created.expose_secret(), again.expose_secret(), "a second call never replaces");

    match store.begin_rotation(soon()) {
        Ok(keys) => {
            assert_eq!(keys.previous.expose_secret(), created.expose_secret());
            assert_ne!(keys.next.expose_secret(), created.expose_secret());
            assert_eq!(store.load_master(soon()).err(), Some(KeyStoreError::RotationPending));
            assert_eq!(
                store.load_or_create_master(soon()).err(),
                Some(KeyStoreError::RotationPending),
                "a pending rotation is never resolved by creating a key"
            );
            assert_eq!(store.begin_rotation(soon()).err(), Some(KeyStoreError::RotationPending));
            store.abort_rotation(soon()).expect("abort");
            let kept = store.load_master(soon()).expect("previous stays");
            assert_eq!(kept.expose_secret(), created.expose_secret());
            let keys = store.begin_rotation(soon()).expect("rotate");
            store.commit_rotation(soon()).expect("commit");
            let current = store.load_master(soon()).expect("next is current");
            assert_eq!(current.expose_secret(), keys.next.expose_secret());
        }
        Err(KeyStoreError::Unsupported(_)) => {}
        Err(other) => panic!("rotation failed: {other}"),
    }

    store.delete_master().expect("delete");
    assert_eq!(store.is_available(), Availability::Missing);
    assert_eq!(store.load_master(soon()).err(), Some(KeyStoreError::Missing));
    store.delete_master().expect("deleting nothing is success");
}

/// The contract for a store the test can lock: Locked is reported and never
/// replaced by a new key, with or without a stored key.
fn locked_contract(store: &dyn KeyStore, set_locked: &dyn Fn(bool), created: &dyn Fn() -> u32) {
    set_locked(true);
    assert_eq!(store.is_available(), Availability::Locked);
    assert_eq!(store.load_or_create_master(soon()).err(), Some(KeyStoreError::Locked));
    assert_eq!(store.load_master(soon()).err(), Some(KeyStoreError::Locked));
    assert_eq!(created(), 0, "a locked empty store created a key");

    set_locked(false);
    let key = store.load_or_create_master(soon()).expect("create once unlocked");
    set_locked(true);
    assert_eq!(store.is_available(), Availability::Locked);
    assert_eq!(store.load_or_create_master(soon()).err(), Some(KeyStoreError::Locked));
    assert_eq!(store.delete_master(), Err(KeyStoreError::Locked), "locked: nothing deleted");
    set_locked(false);
    let same = store.load_master(soon()).expect("the same key after unlock");
    assert_eq!(key.expose_secret(), same.expose_secret());
    assert_eq!(created(), 1, "exactly one key over the whole lock cycle");
}

#[test]
fn memory_keystore_meets_the_contract() {
    keystore_contract(&MemoryKeyStore::new());
    let store = MemoryKeyStore::new();
    locked_contract(&store, &|locked| store.set_locked(locked), &|| store.created());
}

#[test]
fn file_keystore_meets_the_contract() {
    let dir = tempfile::tempdir().expect("temp");
    keystore_contract(&FileKeyStore::new(dir.path()));
    let dir = tempfile::tempdir().expect("temp");
    let store = FileKeyStore::new(dir.path());
    locked_contract(&store, &|locked| store.set_locked(locked), &|| store.created());
}

#[test]
fn an_unsupported_keystore_never_yields_a_key() {
    let store = Unsupported::new("test");
    assert!(matches!(store.is_available(), Availability::Unsupported { .. }));
    assert!(matches!(store.load_or_create_master(soon()), Err(KeyStoreError::Unsupported(_))));
    assert!(matches!(store.load_master(soon()), Err(KeyStoreError::Unsupported(_))));
}

#[test]
fn a_keystore_call_past_its_deadline_times_out_and_is_not_started() {
    let result = aftersight_platform::keystore_call(Instant::now(), || Ok(1));
    assert_eq!(result, Err(KeyStoreError::TimedOut));
    let slow =
        aftersight_platform::keystore_call(Instant::now() + Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_secs(2));
            Ok(1)
        });
    assert_eq!(slow, Err(KeyStoreError::TimedOut));
}

const CHILD_DIR: &str = "AFTERSIGHT_CONFORMANCE_KEYSTORE_DIR";
const CHILD_SERVICE: &str = "AFTERSIGHT_CONFORMANCE_KEYCHAIN_SERVICE";
const CHILD_MODE: &str = "AFTERSIGHT_CONFORMANCE_MODE";

/// Runs the child half of the restart test in a new process and returns its
/// one result line.
fn child(envs: &[(&str, &str)]) -> String {
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "keystore_child_process", "--ignored", "--nocapture", "--test-threads=1"])
        .envs(envs.iter().copied())
        .output()
        .expect("child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.split_once("conformance-result=").map(|(_, rest)| rest))
        .map(str::to_owned)
        .unwrap_or_else(|| panic!("no result from the child: {stdout}"))
}

/// The child: opens the store named in the environment and reports what it got.
#[test]
#[ignore = "run by the restart tests in a separate process"]
fn keystore_child_process() {
    let store: Box<dyn KeyStore> = match (std::env::var(CHILD_DIR), std::env::var(CHILD_SERVICE)) {
        (Ok(dir), _) => Box::new(FileKeyStore::new(Path::new(&dir))),
        #[cfg(target_os = "macos")]
        (_, Ok(service)) => Box::new(aftersight_platform::MacKeychain::with_service(&service)),
        _ => return,
    };
    let mode = std::env::var(CHILD_MODE).unwrap_or_default();
    let result = if mode == "create" {
        store.load_or_create_master(soon())
    } else {
        store.load_master(soon())
    };
    match result {
        Ok(key) => println!("conformance-result=key:{:016x}", fingerprint(key.expose_secret())),
        Err(err) => println!("conformance-result=error:{err}"),
    }
}

/// The restart contract: a key created in one process is the key the next
/// process loads, and a deleted key is reported missing, never re-created by
/// `load_master`.
fn restart_contract(envs: &[(&str, &str)], delete: &dyn Fn()) {
    let with = |mode: &'static str| {
        let mut all = envs.to_vec();
        all.push((CHILD_MODE, mode));
        child(&all)
    };
    let first = with("create");
    assert!(first.starts_with("key:"), "{first}");
    assert_eq!(with("load"), first, "a new process loads the same key");
    assert_eq!(with("create"), first, "create in a new process does not replace it");
    delete();
    assert_eq!(with("load"), "error:master key is missing", "Missing is reported");
    assert_eq!(with("load"), "error:master key is missing", "and load never created one");
}

#[test]
fn the_master_key_survives_a_process_restart() {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().to_str().expect("utf-8 temp dir").to_owned();
    let store = FileKeyStore::new(dir.path());
    restart_contract(&[(CHILD_DIR, &path)], &|| store.delete_master().expect("delete"));
    assert_eq!(store.created(), 1, "one key over four processes");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "writes login-keychain items under a conformance-only service name"]
fn the_login_keychain_meets_the_contract_and_survives_a_restart() {
    use aftersight_platform::MacKeychain;
    let service = format!("com.aftersight.platform.conformance.{}", std::process::id());
    let store = MacKeychain::with_service(&service);
    struct Cleanup<'a>(&'a MacKeychain);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self.0.delete_master();
        }
    }
    let _cleanup = Cleanup(&store);
    keystore_contract(&store);
    restart_contract(&[(CHILD_SERVICE, &service)], &|| store.delete_master().expect("delete"));
}

// ------------------------------------------------------------- permissions --

/// The contract on POSIX modes: owner-only results; `verify` catches a
/// planted world-readable file and a group-writable parent; symlinks are
/// refused.
#[cfg(unix)]
fn perms_contract(perms: &dyn SecurePerms) {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| std::fs::symlink_metadata(path).expect("meta").permissions().mode();
    let set = |path: &Path, bits: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).expect("chmod");
    };
    let root = tempfile::tempdir().expect("temp");

    // New nested directories: owner-only, verified secure.
    let data = root.path().join("data/nested");
    perms.secure_dir(&data).expect("secure_dir");
    assert_eq!(mode(&data) & 0o777, 0o700);
    let report = perms.verify(&data);
    assert!(report.is_secure(), "{report:?}");
    assert_eq!(report.network_mount, Some(false));

    // An existing loose directory is tightened.
    set(&data, 0o755);
    assert!(!perms.verify(&data).owner_only);
    perms.secure_dir(&data).expect("tighten");
    assert_eq!(mode(&data) & 0o777, 0o700);

    // A file: tightened to owner-only.
    let file = data.join("capture.db");
    std::fs::write(&file, b"x").expect("file");
    set(&file, 0o644);
    perms.secure_file(&file).expect("secure_file");
    assert_eq!(mode(&file) & 0o777, 0o600);
    assert!(perms.verify(&file).is_secure());

    // A planted world-readable file inside the secure directory is found.
    let planted = data.join("sub/planted.txt");
    perms.secure_dir(planted.parent().expect("parent")).expect("sub");
    std::fs::write(&planted, b"x").expect("planted");
    set(&planted, 0o644);
    let report = perms.verify(&data);
    assert!(!report.is_secure());
    assert_eq!(report.loose_entries, vec![Path::new("sub/planted.txt").to_path_buf()]);
    perms.secure_file(&planted).expect("fix");
    assert!(perms.verify(&data).is_secure());

    // A group-writable parent is reported, even though the child is fine.
    let shared = root.path().join("shared");
    std::fs::create_dir(&shared).expect("shared");
    set(&shared, 0o770);
    let inside = shared.join("data");
    perms.secure_dir(&inside).expect("child dir");
    let report = perms.verify(&inside);
    assert!(report.owner_only);
    assert_eq!(
        report.writable_ancestor.as_deref(),
        Some(&*std::fs::canonicalize(&shared).expect("c"))
    );
    assert!(!report.is_secure());
    set(&shared, 0o700);
    assert!(perms.verify(&inside).is_secure(), "secure once the parent is fixed");

    // Symlinks: refused for files and directories, never followed.
    let target = root.path().join("target");
    std::fs::write(&target, b"x").expect("target");
    set(&target, 0o644);
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    assert!(perms.secure_file(&link).is_err());
    assert_eq!(mode(&target) & 0o777, 0o644, "the target was not touched");
    assert!(perms.verify(&link).is_symlink);
    assert!(!perms.verify(&link).is_secure());
    let dir_link = root.path().join("dir-link");
    std::os::unix::fs::symlink(&data, &dir_link).expect("symlink");
    assert!(perms.secure_dir(&dir_link).is_err());
    let report = perms.verify(&root.path().join("missing"));
    assert!(!report.exists && !report.is_secure());
}

#[cfg(unix)]
#[test]
fn this_os_secure_perms_meet_the_contract() {
    perms_contract(&*aftersight_platform::secure_perms());
}

#[test]
fn unsupported_perms_refuse_and_never_report_secure() {
    let perms = Unsupported::new("test");
    let dir = tempfile::tempdir().expect("temp");
    assert!(perms.secure_dir(dir.path()).is_err());
    assert!(!perms.verify(dir.path()).is_secure());
}

// --------------------------------------------------------------------- IPC --

// Windows runs it once the named pipe lands (P2-05).
#[cfg_attr(windows, allow(dead_code))]
async fn ipc_contract(transport: &dyn IpcTransport, name: &str) {
    let listener = transport.bind(name).expect("bind");
    let server = async {
        let mut stream = listener.accept().await.expect("accept");
        let peer = transport.peer_identity(&stream).expect("peer of the client");
        let mut buf = [0_u8; 4];
        stream.read_exact(&mut buf).await.expect("read");
        stream.write_all(b"pong").await.expect("write");
        (peer, buf)
    };
    let client = async {
        let mut stream = transport.connect(name).await.expect("connect");
        let peer = transport.peer_identity(&stream).expect("peer of the server");
        stream.write_all(b"ping").await.expect("write");
        let mut buf = [0_u8; 4];
        stream.read_exact(&mut buf).await.expect("read");
        (peer, buf)
    };
    let ((client_peer, got_ping), (server_peer, got_pong)) = tokio::join!(server, client);
    assert_eq!(&got_ping, b"ping");
    assert_eq!(&got_pong, b"pong");
    for peer in [&client_peer, &server_peer] {
        assert!(peer.is_current_user(), "{peer:?}");
        assert_eq!(peer.pid, Some(std::process::id()), "the peer is this test process");
        let exe = peer.exe_path.as_ref().expect("peer executable");
        assert_eq!(
            std::fs::canonicalize(exe).expect("exe"),
            std::fs::canonicalize(std::env::current_exe().expect("exe")).expect("exe")
        );
    }
    let stranger = PeerIdentity {
        user: match client_peer.user.clone() {
            UserId::Uid(uid) => UserId::Uid(uid.wrapping_add(1)),
            UserId::Sid(sid) => UserId::Sid(format!("{sid}-1")),
        },
        ..client_peer
    };
    assert!(!stranger.is_current_user());

    // Squatting defense: a second listener on a live name fails.
    assert!(matches!(transport.bind(name), Err(IpcError::InUse)), "a live endpoint was taken");
    // The first listener still serves.
    let still = async {
        let _accepted = listener.accept().await.expect("accept");
    };
    let connect = async { transport.connect(name).await.expect("connect") };
    let ((), _stream) = tokio::join!(still, connect);

    // Once the listener is gone the name can be bound again.
    drop(listener);
    let again = transport.bind(name).expect("rebind after the listener stopped");
    drop(again);
    assert!(matches!(transport.connect(name).await, Err(IpcError::NotListening)));
    for bad in ["", "a/b", "..", "."] {
        assert!(matches!(transport.bind(bad), Err(IpcError::BadName)), "{bad:?}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn this_os_ipc_meets_the_contract() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("temp");
    let runtime = dir.path().join("run");
    let transport = aftersight_platform::ipc(&runtime);
    ipc_contract(&*transport, "conformance.sock").await;

    // Only the same user: the socket is 0600 in a 0700 directory.
    let listener = transport.bind("conformance.sock").expect("bind");
    let mode = |path: &Path| std::fs::metadata(path).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode(&runtime.join("conformance.sock")), 0o600);
    assert_eq!(mode(&runtime), 0o700);
    drop(listener);
    assert!(!runtime.join("conformance.sock").exists(), "dropping removes the socket");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_socket_is_replaced_and_a_planted_file_or_symlink_is_refused() {
    let dir = tempfile::tempdir().expect("temp");
    let runtime = dir.path().join("run");
    let transport = aftersight_platform::ipc(&runtime);
    std::fs::create_dir(&runtime).expect("run");

    // A crashed process leaves its socket file behind; nothing listens on it.
    let stale = runtime.join("stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&stale).expect("stale"));
    assert!(stale.exists());
    drop(transport.bind("stale.sock").expect("a stale socket is replaced"));

    std::fs::write(runtime.join("file.sock"), b"not a socket").expect("file");
    assert!(matches!(transport.bind("file.sock"), Err(IpcError::Unsafe(_))));
    assert!(runtime.join("file.sock").exists(), "a planted file is not removed");

    std::os::unix::fs::symlink(dir.path().join("elsewhere"), runtime.join("link.sock"))
        .expect("symlink");
    assert!(matches!(transport.bind("link.sock"), Err(IpcError::Unsafe(_))));
}

#[tokio::test]
async fn unsupported_ipc_refuses() {
    let transport = Unsupported::new("test");
    assert!(matches!(transport.bind("x"), Err(IpcError::Unsupported(_))));
    assert!(matches!(transport.connect("x").await, Err(IpcError::Unsupported(_))));
}

// ----------------------------------------------------------------- session --

async fn next_event(events: &mut SessionEvents) -> SessionEvent {
    let next = std::future::poll_fn(|cx| events.as_mut().poll_next(cx));
    tokio::time::timeout(Duration::from_secs(5), next)
        .await
        .expect("an event within 5 s")
        .expect("the stream is open")
}

/// The contract for a session source driven by a scripted hook.
async fn session_contract(session: &dyn SessionState, probe: &ScriptedProbe) {
    assert!(!session.is_locked());
    let mut events = session.events();
    probe.set_locked(true);
    assert_eq!(next_event(&mut events).await, SessionEvent::Locked);
    assert!(session.is_locked());
    probe.set_locked(false);
    assert_eq!(next_event(&mut events).await, SessionEvent::Unlocked);
    probe.set_switched_away(true);
    assert_eq!(next_event(&mut events).await, SessionEvent::SwitchedAway);
    assert!(session.is_fast_user_switched_away());
    probe.set_switched_away(false);
    assert_eq!(next_event(&mut events).await, SessionEvent::SwitchedBack);
    probe.set_remote(true);
    assert_eq!(next_event(&mut events).await, SessionEvent::RemoteConnected);
    assert!(session.is_remote_session());
    probe.set_remote(false);
    assert_eq!(next_event(&mut events).await, SessionEvent::RemoteDisconnected);
}

#[tokio::test]
async fn the_session_event_stream_reports_scripted_lock_and_unlock() {
    let session = PolledSession::new(ScriptedProbe::new(), Duration::from_millis(10));
    // `PolledSession::probe` is the hook: the same event code the OS probes use.
    struct View<'a>(&'a PolledSession<ScriptedProbe>);
    impl SessionState for View<'_> {
        fn is_locked(&self) -> bool {
            self.0.is_locked()
        }
        fn is_remote_session(&self) -> bool {
            self.0.is_remote_session()
        }
        fn is_fast_user_switched_away(&self) -> bool {
            self.0.is_fast_user_switched_away()
        }
        fn events(&self) -> SessionEvents {
            self.0.events()
        }
    }
    session_contract(&View(&session), session.probe()).await;
}

#[test]
fn an_unknown_session_reads_as_locked() {
    let session = Unsupported::new("test");
    assert!(session.is_locked());
    assert!(session.is_fast_user_switched_away());
}

#[tokio::test]
async fn this_os_session_state_answers() {
    let session = aftersight_platform::session_state();
    let _ = session.is_locked();
    let _ = session.is_fast_user_switched_away();
    drop(session.events());
}

// ---------------------------------------------------- power, process, login --

#[test]
fn power_readings_are_consistent() {
    let fixed = FixedPower::new();
    fixed.set_power(PowerSnapshot::battery(42));
    fixed.set_thermal(ThermalState::Serious);
    assert_eq!(fixed.on_battery(), Some(true));
    assert_eq!(fixed.battery_pct(), Some(42));
    assert_eq!(fixed.thermal(), ThermalState::Serious);

    let real = aftersight_platform::power_source();
    let snapshot = real.snapshot();
    assert!(snapshot.battery_percent.is_none_or(|percent| percent <= 100));
    assert_eq!(real.on_battery(), snapshot.on_battery);
    if cfg!(target_os = "macos") {
        assert_ne!(real.thermal(), ThermalState::Unknown, "macOS reports a thermal state");
    }
}

#[test]
fn this_process_is_identified() {
    let identity = aftersight_platform::process_identity();
    if cfg!(windows) {
        return; // P2-05
    }
    let me = std::process::id();
    let exe = identity.exe_path(me).expect("own executable");
    assert_eq!(
        std::fs::canonicalize(exe).expect("exe"),
        std::fs::canonicalize(std::env::current_exe().expect("exe")).expect("exe")
    );
    assert_eq!(identity.code_signer(me), None, "a test binary has no Developer ID");
    if cfg!(target_os = "macos") {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let pids = identity.tcp_listeners(listener.local_addr().expect("addr")).expect("table");
        assert_eq!(pids, vec![me]);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_launch_agent_installs_and_uninstalls_without_launchctl() {
    use aftersight_platform::{Autostart, LaunchAgent};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("temp");
    let agents = dir.path().join("LaunchAgents");
    let agent = LaunchAgent::in_dir(
        "com.aftersight.conformance",
        Path::new("/Applications/Aftersight.app/Contents/MacOS/aftersightd"),
        &agents,
        false,
    )
    .expect("agent");
    assert!(!agent.is_installed());
    agent.install().expect("install");
    assert!(agent.is_installed());
    let mode = std::fs::metadata(agent.plist_path()).expect("plist").permissions().mode();
    assert_eq!(mode & 0o022, 0, "launchd refuses a group- or world-writable plist");
    let text = std::fs::read_to_string(agent.plist_path()).expect("plist");
    assert!(text.contains("<string>com.aftersight.conformance</string>"));
    agent.install().expect("install again replaces");
    agent.uninstall().expect("uninstall");
    assert!(!agent.is_installed());
    agent.uninstall().expect("uninstalling nothing is success");
}
