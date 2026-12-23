# ADR 0041: Platform abstraction and the conformance suite

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0019". Implemented by P2-04 (traits, macOS move, conformance suites), P2-05 (Windows), P2-08 (Linux). The scaffold is P2-01 (`aftersight-platform` with empty `macos`, `windows` and `linux` modules).

## Context

Phase 0 and Phase 1 were macOS-only ([ADR 0007](0007-macos-first.md)). OS specifics ended up in several crates: the Keychain in `aftersight-crypto`, Unix sockets and peer credentials in `aftersight-api`, `0700`/`0600` permissions in `aftersight-fs`, `aftersight-db` and `aftersight-secrets`, IOKit power and thermal readers and the libproc port-owner probe in `aftersight-capture-macos`. Phase 2 adds Windows and Linux. Copying each of those spots three times would spread `cfg(target_os)` through crates that should not know which OS they run on, and every security property (owner-only files, a keystore that fails closed, an IPC endpoint only the user can reach) would have to be re-proven per crate.

## Decision

1. One crate, `aftersight-platform`, owns every OS service the rest of the daemon needs, behind traits with no OS types in their signatures:
   - `KeyStore`: `load_or_create_master(deadline)`, `delete_master()`, `kind()`, `is_available() -> Availability { Ready | Locked | Missing | Unsupported{reason} }`.
   - `SecurePerms`: `secure_dir`, `secure_file`, `verify(path) -> PermReport` (owner-only, inherited entries, world-writable parent, network or synced mount).
   - `IpcTransport`: `bind(name)`, `connect(name)`, `peer_identity(&Stream)` (audit only; the bearer token stays the authentication, S3).
   - `SessionState`: lock, remote session, fast user switch, and an event stream.
   - `PowerSource`: battery, battery percent, low-power mode, thermal state (moves the Phase 1 governor inputs here).
   - `ProcessIdentity`: executable path and code signer of a pid (used by the Ollama listener check, [ADR 0027](0027-local-llm-via-ollama.md)).
   - `Autostart`: per-user login item install and uninstall.
2. Implementations live in `aftersight-platform::{macos, windows, linux}`, each compiled only on its OS. These three modules are the only place in the crate where `unsafe` is allowed (`#[allow(unsafe_code)]` on the module, `#![deny(unsafe_op_in_unsafe_fn)]` inside, `// SAFETY:` and a test per block). `scripts/check-headers.sh` enforces it.
3. Capture and audio backends stay in their own `*-macos`, `*-windows`, `*-linux` crates behind the Phase 0/1 `ScreenSource`, `TextSource`, `OcrEngine`, `TriggerSource` and `AudioSource` traits.
4. Platform-neutral crates (`capture`, `audio`, `embed`, `vision`, `adapters`, `memory`, `llm`, `lens`, `api`) contain no OS conditionals. `scripts/ci/no-cfg-os.sh` enforces it; four Phase 1 files are grandfathered with exact counts until P2-04 moves their lines.
5. Conformance suites decide whether an implementation is correct, not code review:
   - `aftersight-platform/tests/conformance.rs`: the master key survives a restart; `Locked` and `Missing` are reported and never replaced by a new key (that would orphan all data); `secure_*` gives owner-only access and `verify` catches a planted world-readable file and a group-writable parent; only the same user can connect to the IPC endpoint and a second listener on the same name fails; session lock and unlock events arrive.
   - `aftersight-capture/tests/conformance.rs` and `aftersight-audio/tests/conformance.rs`: deadlines respected, pooled buffers returned, excluded apps never captured, password fields never read, a locked session yields zero frames, stop releases the device.
   Every backend runs these on its OS in CI; tests that need a real session or permissions are `#[ignore]` and run on the target machine.
6. A missing keystore item on an existing data directory makes the daemon refuse to start with recovery guidance. It never creates a fresh key.

## Consequences

- P2-04 moves macOS code with no behaviour change; the Phase 1 golden key tests and the full Phase 0/1 suite must still pass.
- Until P2-04/05 land, the Phase 0/1 crates do not compile on Windows. The Windows CI leg builds the crates in `scripts/ci/windows-crates.txt` and grows with the port.
- A trait shaped by the strictest OS: for example `peer_identity` is advisory everywhere because Windows named-pipe client identity is weaker than `SO_PEERCRED`.
- The conformance suites become release gates on all three OSes (T1, T3).

## Alternatives

- Per-crate `cfg(target_os)` blocks. Rejected: OS knowledge spreads everywhere and each crate re-proves the same properties.
- A cross-platform keyring crate for all three keystores. Rejected for the master key: we need TPM wrapping on Windows, explicit `Locked`/`Missing` states, and fail-closed behaviour that generic crates do not guarantee. Such a crate may still be used inside one OS module if it meets the conformance suite.
- Separate platform crates per OS (`aftersight-platform-windows`, ...). Rejected: the traits and the conformance suite belong together, and three crates triple the dependency-rule surface for small modules.

## As built (P2-04)

- **Traits** (`crates/aftersight-platform/src/{keystore,perms,ipc,session,power,process,autostart}.rs`):
  - `KeyStore` adds `load_master(deadline)`, which never creates. The daemon uses it when the data directory already holds keyed files. It also adds defaulted `begin_rotation` / `commit_rotation` / `abort_rotation` so the Phase 0 two-slot rotation (current + pending item) moved without change.
  - `KeyStoreError` separates `Locked`, `Missing`, `RotationPending`, `NoRotation`, `Corrupt`, `TimedOut`, `Unsupported` and `Backend`. Keystore calls run on a helper thread and return `TimedOut` at the deadline (`keystore_call`).
  - `PowerSource::on_battery()` returns `Option<bool>`, because "no battery information" is a real answer. `ProcessIdentity` adds `tcp_listeners(addr)` for the Ollama port-owner check.
  - `Autostart::install/uninstall/is_installed` take no arguments: the label and the program are given to the constructor (`aftersight_platform::autostart(label, program)`).
  - `IpcTransport::connect` is async (`BoxFuture`). `IpcListener::accept` drops a peer whose uid differs before the API sees it. `peer_identity` defaults to the identity captured at accept or connect.
  - `ThermalState` and `SignerId` are defined in this crate, not in `aftersight-core`, because the Windows leg builds platform without core.
- **Constructors.** There is no `current() -> Platform`. Each trait has a free constructor (`keystore()`, `secure_perms()`, `ipc(dir)`, `session_state()`, `power_source()`, `process_identity()`, `autostart(..)`) returning `Arc<dyn Trait>` for this OS.
  - Windows and Linux return `Unsupported` stand-ins until P2-05 / P2-08. The stand-ins fail closed: `KeyStore` reports `Unsupported`, `SessionState` reports locked and switched away, so capture stays off.
- **POSIX sharing.** `posix::{PosixPerms, UnixIpc}` serves macOS and Linux. It is built on the Phase 0 `aftersight-fs` primitives (`ensure_private_dir`), O_NOFOLLOW + fstat + fchmod, and the Phase 0 socket rules: stale-socket check, umask 0177 (since P2-08: `chmod 0600` after the bind; the umask is process-wide), mode check, and removal on drop only if dev/ino still match.
  - `PermReport::inherited_entries` is `None` on POSIX. macOS ACLs are not inspected yet.
- **macOS moves**, with no behaviour change:
  - Keychain: from `aftersight-crypto/src/keychain.rs` to `macos/keychain.rs`.
  - Screen-lock notify check: from `capture-macos/trigger_mac.rs` to `macos/session.rs`.
  - IOKit power and NSProcessInfo thermal: from `capture-macos/governor_mac.rs` to `macos/power.rs`.
  - libproc port owner and code signer: from `capture-macos/port_owner.rs` to `macos/process.rs`.
  - Unix socket listener: from `api/listen.rs` to `posix/ipc.rs`.
  - LaunchAgent: new; it writes the same plist as the bundled agent.
  - `db`, `secrets` and the DB lock file tighten files through `secure_perms().secure_file()`.
  - `aftersight-llm::PlatformProbe` adapts `ProcessIdentity` to the Phase 1 `PortOwnerProbe`.
  - Golden key and upgrade tests pass unchanged.
- **Not moved, and why:**
  - `aftersight-config` save permissions: config is ranked below platform.
  - Read-only model files (0444/0500) in `aftersight-models`: these are not owner-only secrets, so the trait does not cover them.
  - The CLI's doctor/export permission checks: clients may depend only on core and api.
  - `aftersight-fs` primitives: they are the POSIX implementation underneath `PosixPerms`.
- **Conformance suites:**
  - `aftersight-platform/tests/conformance.rs` holds generic contract functions. They run against the `testing` doubles (`MemoryKeyStore`, `FileKeyStore`, `ScriptedProbe`, `FixedPower`), the `Unsupported` stand-ins and this OS's real perms, IPC, session, power and process.
  - Restart is proven by re-executing the test binary as a child process.
  - The real-Keychain contract is `#[ignore]` (it writes a login-keychain item under a per-pid service and deletes it): `cargo test -p aftersight-platform --test conformance -- --ignored`.
  - The capture and audio suites are library modules behind a `conformance` feature (`aftersight_capture::conformance`, `aftersight_audio::conformance`), so OS backend crates call the same checks from their own tests. Each crate's `tests/conformance.rs` runs them against the mocks, plus should-panic cases proving the checks catch a backend that overruns a deadline, reads a password field, hides a secure field, or keeps the device after stop.
  - macOS backends (Testing 04): `aftersight-capture-macos/tests/conformance.rs` runs Vision OCR and the trigger observers in every pass. Accessibility and ScreenCaptureKit (on the main thread, through the `sck_live` binary's `conformance` phase) are `#[ignore]`.
    `aftersight-audio-macos/tests/conformance.rs` runs the microphone the way the daemon wires it: `MacMicrophone` behind `SplitSource`, feeding an `AudioPipeline` started by `MicSupervisor`. It checks the source contract, that a locked session keeps nothing, and that lock, pause and disable stop the stream. When the input started idle, it also checks that Core Audio reports the input no longer running, so the mic indicator is off. These need Microphone permission and are `#[ignore]`; nothing is played.
    The audio contract counts callbacks only after `stop` returns, waits up to 3 s for a device's first buffer, and uses a VAD that keeps every frame, so results never depend on room sound. `local_api::tests::audio_sees_the_screen_lock_and_the_user_pause` covers the daemon's lock path into audio.
  - The crates enable their own test feature through a self dev-dependency. `scripts/check_deps.py` ignores a self edge only when it is a dev-dependency.
- **Missing key:** with `capture.db` or the secrets file present, `boot::master_key` uses `load_master`. `Missing` stops boot with `StartFailureKind::KeyMissing`, whose fix text says nothing was deleted and how to restore the key item or move the data aside. No key is created.
