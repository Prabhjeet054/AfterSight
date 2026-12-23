//! Manual probe for the Linux platform layer (docs/testing/linux-platform.md).
//!
//! ```text
//! cargo run -p aftersight-platform --example linux_probe -- <command>
//!
//!   watch [<seconds>]                  print session and power state, then every event, timestamped
//!   once                               print session and power state once
//!   keystore secret-service status     availability of the Secret Service item
//!   keystore secret-service create     load or create the master key
//!   keystore secret-service load       load only (what a keyed data dir does at start)
//!   keystore secret-service delete     delete the item
//!   keystore passphrase <dir> status   blob present, availability
//!   keystore passphrase <dir> create   unlock with AFTERSIGHT_PROBE_PASSPHRASE, load or create
//!   keystore passphrase <dir> load     unlock with AFTERSIGHT_PROBE_PASSPHRASE, load only
//!   verify <dir>                       refuse or accept <dir> as a data folder
//!   listeners <port>                   this user's processes and other users' system accounts on 127.0.0.1:<port>
//!   autostart <label> <program> unit|install|uninstall|status   the systemd user unit
//!   ipc-serve <dir> <name> <seconds>   bind <name> in <dir> (0700); print each accepted peer (SO_PEERCRED)
//!   ipc-connect <dir> <name>           connect and print the server's line, or the refusal
//! ```
//!
//! Exit codes: 0 success, 1 failure, 2 usage, 3 refused, locked or missing
//! (the expected outcome of the negative checks). Never prints key material:
//! a loaded key is shown only as its length.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("linux_probe runs on Linux only");
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let code = runtime.block_on(probe::run(&args));
    std::process::exit(code);
}

#[cfg(target_os = "linux")]
mod probe {
    use std::net::SocketAddr;
    use std::path::Path;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use aftersight_platform::{
        Autostart, ExposeSecret, KeyStore, KeyStoreError, PassphraseKeyStore, SecretServiceStore,
        SecretString, SystemdUnit,
    };

    const USAGE: &str =
        "usage: linux_probe watch|once|keystore|verify|listeners|autostart ... (see the file header)";
    const DEADLINE: Duration = Duration::from_secs(30);

    /// Wall-clock time as `HH:MM:SS.mmm` UTC.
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
            ["watch"] => watch(None).await,
            ["watch", secs] => match secs.parse() {
                Ok(secs) => watch(Some(Duration::from_secs(secs))).await,
                Err(_) => usage(),
            },
            ["once"] => {
                state("state");
                0
            }
            ["keystore", "secret-service", action] => {
                keystore(&SecretServiceStore::new(), action, None)
            }
            ["keystore", "passphrase", dir, action] => {
                let store = PassphraseKeyStore::new(Path::new(dir));
                keystore(&store, action, Some(&store))
            }
            ["verify", dir] => verify(Path::new(dir)),
            ["listeners", port] => match port.parse::<u16>() {
                Ok(port) => listeners(port),
                Err(_) => usage(),
            },
            ["autostart", label, program, action] => autostart(label, Path::new(program), action),
            ["ipc-serve", dir, name, secs] => match secs.parse() {
                Ok(secs) => ipc_serve(Path::new(dir), name, Duration::from_secs(secs)).await,
                Err(_) => usage(),
            },
            ["ipc-connect", dir, name] => ipc_connect(Path::new(dir), name).await,
            _ => usage(),
        }
    }

    fn usage() -> i32 {
        eprintln!("{USAGE}");
        2
    }

    fn state(label: &str) {
        let session = aftersight_platform::session_state();
        let power = aftersight_platform::power_source();
        println!(
            "{} {label}: locked={} remote={} switched_away={} on_battery={:?} battery_pct={:?} \
             low_power={} thermal={:?}",
            now(),
            session.is_locked(),
            session.is_remote_session(),
            session.is_fast_user_switched_away(),
            power.on_battery(),
            power.battery_pct(),
            power.low_power_mode(),
            power.thermal(),
        );
    }

    async fn watch(limit: Option<Duration>) -> i32 {
        let session = aftersight_platform::session_state();
        let power = aftersight_platform::power_source();
        state("state");
        let mut sessions = session.events();
        let mut sleeps = power.events();
        let started = Instant::now();
        println!("{} watching", now());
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
            let wait = limit.map_or(Duration::from_secs(30), |limit| {
                limit.saturating_sub(started.elapsed()).min(Duration::from_secs(1))
            });
            if limit.is_some_and(|limit| started.elapsed() >= limit) {
                state("final");
                return 0;
            }
            match tokio::time::timeout(wait, next).await {
                Ok(Some(event)) => {
                    println!("{} +{:.3}s event: {event}", now(), started.elapsed().as_secs_f64());
                    state("after");
                }
                Ok(None) => {
                    println!("{} an event stream ended", now());
                    return 1;
                }
                Err(_) if limit.is_none() => state("still"),
                Err(_) => {}
            }
        }
    }

    fn keystore(store: &dyn KeyStore, action: &str, unlock: Option<&PassphraseKeyStore>) -> i32 {
        let deadline = Instant::now() + DEADLINE;
        if let Some(passphrase_store) = unlock.filter(|_| action != "status") {
            let Some(passphrase) = std::env::var_os("AFTERSIGHT_PROBE_PASSPHRASE") else {
                eprintln!("set AFTERSIGHT_PROBE_PASSPHRASE");
                return 2;
            };
            let passphrase = SecretString::from(passphrase.to_string_lossy().into_owned());
            if let Err(err) = passphrase_store.unlock(&passphrase, deadline) {
                println!("unlock: {err}");
                return 3;
            }
            println!("unlock: ok");
        }
        let outcome = match action {
            "status" => {
                println!("kind={:?} available={:?}", store.kind(), store.is_available());
                return 0;
            }
            "create" => store.load_or_create_master(deadline).map(|key| key.expose_secret().len()),
            "load" => store.load_master(deadline).map(|key| key.expose_secret().len()),
            "delete" => store.delete_master().map(|()| 0),
            _ => return usage(),
        };
        match outcome {
            Ok(len) => {
                println!("{action}: ok ({len} bytes)");
                0
            }
            Err(err @ (KeyStoreError::Locked | KeyStoreError::Missing)) => {
                println!("{action}: {err:?}");
                3
            }
            Err(err) => {
                println!("{action}: {err:?}");
                1
            }
        }
    }

    fn verify(dir: &Path) -> i32 {
        match aftersight_platform::secure_perms().secure_dir(dir) {
            Ok(()) => {
                println!("accepted: {}", dir.display());
                0
            }
            Err(err) => {
                println!("refused: {err}");
                3
            }
        }
    }

    /// Serves `name` for `secs`: every accepted peer is printed with its
    /// uid, pid and executable and sent one line. Refused peers (another
    /// uid) are logged by the platform layer to stderr and never accepted.
    async fn ipc_serve(dir: &Path, name: &str, secs: Duration) -> i32 {
        let _ = tracing_subscriber::fmt().with_writer(std::io::stderr).try_init();
        let ipc = aftersight_platform::ipc(dir);
        let listener = match ipc.bind(name) {
            Ok(listener) => listener,
            Err(err) => {
                println!("bind: {err}");
                return 3;
            }
        };
        println!("{} listening on {}", now(), listener.endpoint());
        let until = tokio::time::Instant::now() + secs;
        loop {
            let Ok(accepted) = tokio::time::timeout_at(until, listener.accept()).await else {
                println!("{} done", now());
                return 0;
            };
            let Ok(mut stream) = accepted else { continue };
            match ipc.peer_identity(&stream) {
                Ok(peer) => println!(
                    "{} accepted peer user={:?} pid={:?} exe={:?} same_user={}",
                    now(),
                    peer.user,
                    peer.pid,
                    peer.exe_path,
                    peer.is_current_user()
                ),
                Err(err) => println!("{} accepted peer: {err}", now()),
            }
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, b"hello\n").await;
        }
    }

    async fn ipc_connect(dir: &Path, name: &str) -> i32 {
        let ipc = aftersight_platform::ipc(dir);
        let mut stream = match ipc.connect(name).await {
            Ok(stream) => stream,
            Err(err) => {
                println!("connect: {err}");
                return 3;
            }
        };
        let mut line = Vec::new();
        let read = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut line),
        )
        .await;
        match read {
            Ok(Ok(_)) if !line.is_empty() => {
                println!("server said: {}", String::from_utf8_lossy(&line).trim());
                0
            }
            Ok(_) => {
                println!("closed by the server with nothing sent (refused)");
                3
            }
            Err(_) => {
                println!("no answer in 5 s");
                1
            }
        }
    }

    fn listeners(port: u16) -> i32 {
        let identity = aftersight_platform::process_identity();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        match identity.tcp_listeners(addr) {
            Ok(pids) => {
                for pid in pids {
                    let path = identity.exe_path(pid).ok();
                    println!(
                        "pid={pid} exe={path:?} root_controlled={} package={:?}",
                        path.as_deref().is_some_and(|path| identity.root_controlled(path)),
                        path.as_deref().and_then(|path| identity.package_owner(path)),
                    );
                }
            }
            Err(err) => {
                println!("listeners: {err}");
                return 1;
            }
        }
        match identity.tcp_listener_accounts(addr) {
            Ok(accounts) => {
                println!("other accounts: {accounts:?}");
                0
            }
            Err(err) => {
                println!("accounts: {err}");
                1
            }
        }
    }

    fn autostart(label: &str, program: &Path, action: &str) -> i32 {
        let unit = match SystemdUnit::new(label, program) {
            Ok(unit) => unit,
            Err(err) => {
                println!("unit: {err}");
                return 1;
            }
        };
        let result = match action {
            "unit" => {
                println!("# {}\n{}", unit.unit_path().display(), unit.unit());
                return 0;
            }
            "install" => unit.install(),
            "uninstall" => unit.uninstall(),
            "status" => {
                println!("installed={}", unit.is_installed());
                return 0;
            }
            _ => return usage(),
        };
        match result {
            Ok(()) => {
                println!("{action}: ok");
                0
            }
            Err(err) => {
                println!("{action}: {err}");
                1
            }
        }
    }
}
