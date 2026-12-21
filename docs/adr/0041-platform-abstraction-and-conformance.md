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
