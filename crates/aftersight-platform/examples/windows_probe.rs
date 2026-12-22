//! Manual probe for the Windows platform layer (docs/testing/windows-platform.md).
//!
//! ```text
//! cargo run -p aftersight-platform --example windows_probe -- <command>
//!
//!   serve <name>                      bind the pipe, log every client and every byte it sends
//!   connect <name> [<install dir>]    connect as a client; send a dummy token only if the server passes the checks
//!   watch                             print session and power state, then every event, timestamped
//!   secure <dir>                      owner-only DACL on <dir> and a file <dir>\probe.txt
//!   verify <dir>                      print the PermReport for <dir>
//!   keystore <data dir> status        kind, availability, wrapped-file size
//!   keystore <data dir> create        load or create the master key (TPM preferred)
//!   keystore <data dir> create-dpapi  the same, DPAPI forced
//!   keystore <data dir> clear-tpm     delete the TPM key, keep master.wrapped (a cleared TPM)
//!   keystore <data dir> load          load only (what an existing data dir does at start)
//!   keystore <data dir> delete        delete the key, the TPM key and the files
//!   autostart run-key|task <label> <program> install|uninstall|status
//! ```
//!
//! Exit codes: 0 success, 1 failure, 2 usage, 3 refused or in use (the
//! expected outcome of the negative checks). Never prints key material.

#[cfg(not(windows))]
fn main() {
    eprintln!("windows_probe runs on Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let code = runtime.block_on(probe::run(&args));
    std::process::exit(code);
}

#[cfg(windows)]
mod probe {
    use std::path::Path;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aftersight_platform::{
        capture_pause_reason, AutostartMethod, IpcError, KeyStore, PipeIpc, SecurePerms,
        WindowsKeyStore, WindowsPerms, WrapBackend,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const USAGE: &str = "usage: windows_probe serve|connect|watch|secure|verify|keystore|autostart ... (see the file header)";

    /// Wall-clock time as `HH:MM:SS.mmm` UTC, for lining events up with a stopwatch.
    fn now() -> String {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let secs = ms / 1000;
        format!(
            "{:02}:{:02}:{:02}.{:03}Z",
            (secs / 3600) % 24,
            (secs / 60) % 60,
            secs % 60,
            ms % 1000
        )
    }

    pub(crate) async fn run(args: &[&str]) -> i32 {
        match args {
            ["serve", name] => serve(name).await,
            ["connect", name] => connect(PipeIpc::new(), name).await,
            ["connect", name, dir] => {
                connect(PipeIpc::with_install_dir(Path::new(dir)), name).await
            }
            ["watch"] => watch().await,
            ["secure", dir] => secure(Path::new(dir)),
            ["verify", dir] => {
                println!("{:#?}", WindowsPerms::new().verify(Path::new(dir)));
                0
            }
            ["keystore", dir, action] => keystore(Path::new(dir), action),
            ["autostart", method, label, program, action] => {
                autostart(method, label, Path::new(program), action)
            }
            _ => {
                eprintln!("{USAGE}");
                2
            }
        }
    }

    async fn serve(name: &str) -> i32 {
        let transport = aftersight_platform::ipc(Path::new("."));
        let listener = match transport.bind(name) {
            Ok(listener) => listener,
            Err(IpcError::InUse) => {
                println!("{} bind: InUse (another process holds the name)", now());
                return 3;
            }
            Err(err) => {
                println!("{} bind failed: {err}", now());
                return 1;
            }
        };
        println!("{} serving {}", now(), listener.endpoint());
        loop {
            match listener.accept().await {
                Ok(mut stream) => {
                    println!("{} client: {:?}", now(), transport.peer_identity(&stream));
                    tokio::spawn(async move {
                        let mut buffer = vec![0_u8; 4096];
                        let mut total = 0_usize;
                        while let Ok(read) = stream.read(&mut buffer).await {
                            if read == 0 {
                                break;
                            }
                            total += read;
                            println!("{} received {read} bytes (total {total})", now());
                        }
                        println!("{} client closed after {total} bytes", now());
                    });
                }
                Err(err) => {
                    println!("{} accept failed: {err}", now());
                    return 1;
                }
            }
        }
    }

    async fn connect(transport: PipeIpc, name: &str) -> i32 {
        use aftersight_platform::IpcTransport;
        match transport.connect(name).await {
            Ok(mut stream) => {
                println!("{} connected; server {:?}", now(), transport.peer_identity(&stream));
                // A dummy, never a real token: the fake-server check looks for
                // whether any byte arrives at all.
                let sent = stream.write_all(b"DUMMY-TOKEN\n").await.and(stream.flush().await);
                println!("{} sent dummy token: {}", now(), sent.is_ok());
                0
            }
            Err(IpcError::Unsafe(why)) => {
                println!("{} refused before sending anything: {why}", now());
                3
            }
            Err(IpcError::Io(err)) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                println!("{} access denied: {err}", now());
                3
            }
            Err(err) => {
                println!("{} connect failed: {err}", now());
                1
            }
        }
    }

    async fn watch() -> i32 {
        let session = aftersight_platform::session_state();
        let power = aftersight_platform::power_source();
        let state = |label: &str| {
            println!(
                "{} {label}: locked={} remote={} switched_away={} pause_reason(lock=on, remote=on)={:?} pause_reason(remote=off)={:?}",
                now(),
                session.is_locked(),
                session.is_remote_session(),
                session.is_fast_user_switched_away(),
                capture_pause_reason(&*session, true, true),
                capture_pause_reason(&*session, true, false),
            );
        };
        state("state");
        println!("{} power: {:?} thermal={:?}", now(), power.snapshot(), power.thermal());
        let mut sessions = session.events();
        let mut sleeps = power.events();
        let started = Instant::now();
        println!("{} watching; Ctrl-C to stop", now());
        loop {
            let next = std::future::poll_fn(|cx| {
                if let std::task::Poll::Ready(event) =
                    futures_core::Stream::poll_next(sessions.as_mut(), cx)
                {
                    return std::task::Poll::Ready(event.map(|e| format!("session {e:?}")));
                }
                if let std::task::Poll::Ready(event) =
                    futures_core::Stream::poll_next(sleeps.as_mut(), cx)
                {
                    return std::task::Poll::Ready(event.map(|e| format!("power {e:?}")));
                }
                std::task::Poll::Pending
            });
            match tokio::time::timeout(Duration::from_secs(30), next).await {
                Ok(Some(event)) => {
                    println!("{} +{:.3}s event: {event}", now(), started.elapsed().as_secs_f64());
                    state("after");
                }
                Ok(None) => {
                    println!("{} an event stream ended", now());
                    return 1;
                }
                Err(_) => state("still"),
            }
        }
    }

    fn secure(dir: &Path) -> i32 {
        let perms = WindowsPerms::new();
        if let Err(err) = perms.secure_dir(dir) {
            println!("secure_dir refused: {err}");
            return 3;
        }
        let file = dir.join("probe.txt");
        if std::fs::write(&file, b"probe").is_err() {
            println!("could not write {}", file.display());
            return 1;
        }
        match perms.secure_file(&file) {
            Ok(()) => {
                println!("secured {} and {}", dir.display(), file.display());
                0
            }
            Err(err) => {
                println!("secure_file failed: {err}");
                1
            }
        }
    }

    fn keystore(dir: &Path, action: &str) -> i32 {
        let deadline = || Instant::now() + Duration::from_secs(10);
        let backend =
            if action == "create-dpapi" { WrapBackend::DpapiOnly } else { WrapBackend::Auto };
        let store = WindowsKeyStore::with_backend(dir, backend);
        let wrapped = dir.join("keys").join("master.wrapped");
        let outcome = match action {
            "status" => {
                println!(
                    "kind={:?} available={:?} master.wrapped={:?} bytes",
                    store.kind(),
                    store.is_available(),
                    std::fs::metadata(&wrapped).map(|meta| meta.len()).ok()
                );
                return 0;
            }
            "create" | "create-dpapi" => store.load_or_create_master(deadline()).map(drop),
            "load" => store.load_master(deadline()).map(drop),
            "clear-tpm" => store.simulate_tpm_cleared().map(|was_tpm| {
                println!("TPM key deleted: {was_tpm} (false: the key is not TPM-wrapped)");
            }),
            "delete" => store.delete_master(),
            _ => {
                eprintln!("keystore actions: status create create-dpapi load clear-tpm delete");
                return 2;
            }
        };
        match outcome {
            Ok(()) => {
                println!("{action}: ok; kind={:?}", store.kind());
                0
            }
            Err(err @ aftersight_platform::KeyStoreError::Unavailable(_)) => {
                println!("{action}: KeyUnavailable: {err}");
                3
            }
            Err(err) => {
                println!("{action}: failed: {err}");
                1
            }
        }
    }

    fn autostart(method: &str, label: &str, program: &Path, action: &str) -> i32 {
        let method = match method {
            "run-key" => AutostartMethod::LoginItem,
            "task" => AutostartMethod::LogonTask,
            _ => {
                eprintln!("autostart method: run-key or task");
                return 2;
            }
        };
        let item = match aftersight_platform::autostart_with(label, program, method) {
            Ok(item) => item,
            Err(err) => {
                println!("autostart refused: {err}");
                return 3;
            }
        };
        let result = match action {
            "install" => item.install(),
            "uninstall" => item.uninstall(),
            "status" => Ok(()),
            _ => {
                eprintln!("autostart actions: install uninstall status");
                return 2;
            }
        };
        println!("{action}: {result:?}; installed={}", item.is_installed());
        i32::from(result.is_err())
    }
}
