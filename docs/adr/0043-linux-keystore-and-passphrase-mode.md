# ADR 0043: Linux keystore: Secret Service, with an explicit passphrase mode

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0021". Implemented by P2-08 (`aftersight-platform::linux`); the crate, its version, the Argon2id parameters and the rest of the Linux platform layer are recorded in [As built (P2-08)](#as-built-p2-08).

## Context

Linux desktops store secrets through the freedesktop Secret Service API over D-Bus (gnome-keyring on GNOME, KWallet on KDE Plasma, KeePassXC and others elsewhere). The default collection is unlocked at login with the user's password. Once unlocked, **any process of the same user on the session bus can read any item**: there is no per-application access control in gnome-keyring or KWallet. Sandboxed apps (Flatpak) go through the Secret portal instead, which gives each app its own secret.

Some sessions have no Secret Service at all: headless machines, minimal window managers (bare Sway, i3) and containers. A plaintext key file would be the easy fallback and is forbidden (S1).

## Decision

1. **Default:** one Secret Service item, label "Aftersight master key", attributes `{app: aftersight, v: 1}`, holding the 32-byte master key. Prefer a maintained, pure-Rust client that also supports the Secret portal for sandboxed installs.
2. **Locked collection** → `Availability::Locked`. The daemon asks the service to unlock (the service shows its own prompt) and keeps capture stopped until it is unlocked. It never creates a new key because the old one is unreachable.
3. **No Secret Service** → `Availability::Missing`. The desktop app offers an explicit **passphrase mode**: Argon2id (at least 256 MiB memory; parameters recorded here by P2-08) derives a key that wraps the master key; the wrapped blob lives in the data directory with `0600`. The passphrase is asked by the desktop app at login, passed to the daemon over the local socket, held only in a `secrecy` box, and the unwrapped key lives in `mlock`ed memory. There is **no "remember passphrase"** option. The daemon disables core dumps (`PR_SET_DUMPABLE 0`).
4. `KeyStore::kind()` reports `SecretService` or `Passphrase`; health and `doctor` show it. Switching modes is an explicit re-wrap in settings (`platform.linux.keystore`), never automatic.
5. Delete-all removes the Secret Service item or the passphrase-wrapped blob (P2-29).

## Consequences

- With Secret Service, every same-user process can read the master key while the session is unlocked (T54). This is weaker than macOS, where Keychain items carry an access list, and is stated plainly in THREAT_MODEL.md and PLATFORM_SUPPORT.md.
- Passphrase mode is stronger against other same-user processes reading a stored key, but a same-user process can still read daemon memory via `ptrace` unless Yama `ptrace_scope` restricts it, and forgetting the passphrase loses all data.
- Passphrase mode means the daemon cannot start capturing until the user types the passphrase after each login.

## Alternatives

- **Plaintext or obfuscated key file.** Rejected: S1.
- **libsecret via C bindings.** Acceptable but not preferred: adds a C dependency and `unsafe` FFI for something pure-Rust clients do.
- **TPM 2.0 via tpm2-tss.** Rejected for Phase 2: many Linux desktops lack access to `/dev/tpmrm0` without group changes, and requiring the `tss` group conflicts with "no system changes". Revisit later.
- **KWallet-specific API.** Rejected: KWallet implements the Secret Service API in current Plasma versions; one code path is enough.

## As built (P2-08)

All of it is in `crates/aftersight-platform/src/linux/`. Verified on 2026-12-23 in a headless Debian 12 container (aarch64, Rust 1.100) as a non-root user: unit tests, the conformance suite, and the Secret Service tests against a real gnome-keyring in a throwaway D-Bus session. Not yet run on a Linux desktop; [the run sheet](../testing/linux-platform.md) lists what is left.

### Keystore

- **Crate: `oo7` 0.7.3** (MIT; `linux-credentials/oo7`, maintained by the GNOME keyring maintainers), features `tokio` + `native_crypto`. Pure Rust: `zbus` 6.8 for D-Bus, RustCrypto for the encrypted Secret Service session, and the Secret **portal** for sandboxed installs (`ashpd`). `secret-service` 6.0 was the alternative: also pure Rust on `zbus`, but it has no portal support, so a Flatpak build would need a second code path. No C library and no `unsafe` of ours.
- **Item** (`SecretServiceStore`): default collection (alias `default`), label `Aftersight master key`, attributes exactly `{app: aftersight, v: 1}`, secret = the 32 key bytes (`application/octet-stream`). Checked with `secret-tool search`. Items are never created with `replace`, and every read checks that all matching items agree (two different keys: `Corrupt`).
- **Rotation**: the pending key is a second item, `{app: aftersight.rotation-pending, v: 1}`. Its own `app` value, not an extra attribute, because Secret Service searches (and `oo7`'s portal keyring deletes) match attributes as a subset: `{app: aftersight, v: 1}` must never reach the pending key. Commit deletes the old item, stores the new key as current, then deletes the pending item. A crash at any step leaves the pending item, so startup reports `RotationPending` and committing again finishes the job.
- **Locked** collection: `Availability::Locked`. `load_master` / `load_or_create_master` / `delete_master` return `Locked` and start one background unlock request (`Collection.Unlock`, so the service shows its own password prompt). Nothing is created until the user unlocks. Tested: a headless gnome-keyring's prompter cannot open a display, so the request is dismissed and the store stays `Locked`.
- **No Secret Service** (no session bus, or no service that owns `org.freedesktop.secrets`): `Availability::Missing` as decided. `load_master` reports `Missing`, and `load_or_create_master` refuses with `Unsupported("no Secret Service on this session; choose passphrase mode")`, because there is nowhere to put a key. `SecretServiceStore::service_present()` tells this case from an empty store for the desktop app's choice. `is_available` never prompts and never creates the default collection (`with_alias`); only `load_or_create_master` may create it (the service's "new keyring" prompt).
- **Sandboxed** (`ashpd::is_sandboxed`): `oo7::Keyring::sandboxed()`, an app-private keyring file encrypted with the secret the portal hands out, with the same attributes. If no portal answers it falls back to the host service, as `oo7` does.
- Every call runs on its own thread with a current-thread Tokio runtime (`keystore_call`, deadline). `is_available` waits at most 5 s; a timeout is `Unavailable`, never `Missing`.

### Passphrase mode

- `PassphraseKeyStore`, blob `<data_dir>/keys/master.passphrase`: `0600` in a `0700` directory, written with `aftersight_fs::atomic_write`, read with `secure_open_read` (a symlink is refused).
- **KDF: Argon2id** (RustCrypto `argon2` 0.6, v1.3), **m = 262 144 KiB (256 MiB), t = 3, p = 1**, 16-byte random salt, 32-byte output. The parameters and salt are stored in the blob header. A blob whose parameters are below these (a downgrade) or above 4 GiB / t = 16 / p = 8 (a planted memory bomb) is `Corrupt`. The passphrase must be at least 12 characters when it is first set. Speed: about 0.4 s per derivation (measured: 9 derivations, 5 of them in child processes, in 3.4 s) on a 6-core Apple-silicon Linux VM with optimizations; `[profile.dev.package.argon2] opt-level = 3` keeps debug builds usable.
- **Wrap: XChaCha20-Poly1305** (`chacha20poly1305` 0.10), random 24-byte nonce per slot. The AEAD associated data is the header (magic `ASPW`, version 1, parameters, salt) plus the slot byte. Slots: current, plus pending during a rotation. Format in the module docs.
- **Lifecycle:** the store starts locked. `unlock(&SecretString)` (the desktop app passes what the user typed, over the local socket) first sets `PR_SET_DUMPABLE 0` and `RLIMIT_CORE 0`. It then derives the key-encryption key straight into one `mmap`ed page that is `mlock`ed and `MADV_DONTDUMP`, and that page is zeroed, unlocked and unmapped on drop. If mapping or locking fails, nothing is derived. With a blob, the passphrase must open it, and a wrong one stays locked. Without one, it sets the passphrase for the next `load_or_create_master`. The passphrase is never stored or kept: it is only borrowed from the caller's `secrecy` box, and the worker's copy is zeroized on drop. `lock()` forgets the key. `change_passphrase` re-wraps under a new salt.
- A locked passphrase store is `Availability::Locked` for every call (`delete_master` too), so the same conformance contract applies as for the Keychain.
- `disable_core_dumps()` is public; `aftersightd` calls it first thing on Linux, before parsing arguments, and refuses to start if it fails (checked under systemd: `/proc/<pid>` is root-owned, `Max core file size` 0). Being non-dumpable also refuses same-user `ptrace` and `/proc/<pid>/mem` without `CAP_SYS_PTRACE` (T54).
- **Selection:** `aftersight_platform::keystore(data_dir)` is the passphrase store when `keys/master.passphrase` exists, else the Secret Service (`LinuxKeyStoreMode::of`). The daemon uses `LinuxKeyStoreMode::for_data_dir(data_dir, platform.linux.keystore)`: an existing blob always wins (the data is keyed with it), else the setting. Switching stays an explicit re-wrap: load with one store, create with the other, delete the old.

### Daemon start on Linux

- `aftersightd` disables core dumps, then opens the master key through the same fail-closed `master_key` as macOS and Windows (never a new key for a data directory holding `capture.db` or `secrets.db`; nothing created while the store is locked) on a blocking thread, and records `start-failure.json` (`keychain`, `no_key_store`, `key_missing`, `key_unavailable`) for `aftersight doctor`. A successful open clears an old record.
- **No Secret Service** (none on the bus and none activatable) is checked first and recorded as `no_key_store`, with both ways out (start a keyring, or passphrase mode). It is never read as a missing key: the item may be fine in a keyring that is not running.
- **Locked keyring: wait, don't exit.** A locked collection records `keychain` and the daemon stays up: the store's unlock request needs a live process for the service's prompt to appear (an exiting daemon killed it, and systemd restarted it into the same state). It checks availability every 2 s (an availability probe never prompts) and opens the key once the collection is unlocked, by that prompt or any other way; a stop signal ends the wait. Nothing is created while it waits. Found on the desktop run, 2026-12-23.
- **The unlocked store is held for the daemon's life.** In passphrase mode that keeps the key-encryption key in its `mlock`ed, `MADV_DONTDUMP` page (`VmLck` 4 kB, VmFlags `lo dd`). The unwrapped master key itself (`aftersight_crypto::MasterKey`) is ordinary zeroize-on-drop memory on every OS; the Linux daemon drops it until the Linux runtime (ADR 0045) holds it, and putting it in a locked page then is an open item. Capture on Linux (ADR 0045) starts after this; until it lands, a daemon with `capture.enabled = true` stops with "capture runs on macOS and Windows".
- **Passphrase over the socket.** In passphrase mode the daemon cannot serve the API (its tokens derive from the master key) until the passphrase arrives, so it listens on `unlock.sock` beside `api.sock` while it waits, and only then. Same transport rules as the API socket: directory `0700`, socket `0600`, peer uid checked before a byte is read. Protocol (`aftersight_api::unlock`): the client writes the passphrase (UTF-8, at most 1 KiB) and shuts down its write half; the daemon answers `unlocked`, `wrong`, `too_short` or `failed`. One attempt at a time, and a wrong one waits 1 s on top of the Argon2id derivation. On success the socket is removed and the start continues. A stop signal while waiting is a clean stop, not a crash. A data directory with encrypted data but no blob is `key_missing` at once: a new passphrase would mean a new key.
- **Clients.** `aftersight unlock` reads the passphrase from the terminal with echo off (asked twice the first time), or one line of stdin with `--stdin` for scripted setups; never from arguments or the environment. `aftersight doctor` reports "The daemon is waiting for the passphrase" while `unlock.sock` exists. `aftersight start|stop|restart` drive `systemctl --user` on `com.aftersight.daemon.service`; on Linux "running" is the unit being active, since the daemon has no API socket before ADR 0045. Each `unlock.sock` connection is logged with the peer's uid and pid from `SO_PEERCRED` (the executable cannot be read from inside the unit's user namespace), and the socket layer logs every refused peer's uid and pid. The desktop app calls the same `aftersight_api::send_passphrase` once it runs on Linux; its prompt lands with the Linux desktop app (it is still launchd-only).

### Paths and permissions

- `aftersight_fs::AppPaths::system()` on Linux: data `$XDG_DATA_HOME/aftersight` (used only when it is absolute, as the XDG spec says), else `~/.local/share/aftersight`; logs `<data>/logs`; runtime `$XDG_RUNTIME_DIR/aftersight`, or `<data>/run` when there is no runtime directory. `from_root(home)` gives `<home>/.local/share/aftersight` with the runtime directory inside it (tests).
- **Refused locations** (`AppPaths` and `LinuxPerms::secure_dir`, `PermError::Location` with guidance): `statfs` magic NFS `0x6969`, SMB `0x517B`, CIFS `0xFF534D42`, SMB2 `0xFE534D42`, Coda, AFS, Ceph, 9P and FUSE `0x65735546` (sshfs, rclone, sync clients). Also refused: an existing ancestor that others can write without the sticky bit. Sticky `/tmp` is allowed, because the directory itself is still created `0700` and owner-checked.
- **Socket:** `$XDG_RUNTIME_DIR/aftersight/api.sock` (`aftersight_fs::API_SOCKET_NAME`, re-exported as `aftersight_api::SOCKET_NAME`; still `aftersight.sock` on macOS). The directory is `0700`, the socket `0600`, and `SO_PEERCRED` (tokio `peer_cred`) must report this uid or the connection is dropped before HTTP. The shared POSIX bind now uses `chmod 0600` right after `bind` instead of a `umask` around it. The umask is process-wide, and a directory another thread created during it had no search bit; the new Linux tests hit this race (ADR 0014 amended).

### Session

- `LinuxSessionProbe` under `PolledSession` (1 s). One background thread (`aftersight-dbus`, current-thread Tokio, `zbus` through `oo7::zbus`) keeps a snapshot. It reads logind's Session `LockedHint`, `Active`, `Remote`, `RemoteHost` and `Type` (system bus), plus `GetActive` from `org.freedesktop.ScreenSaver` (`/org/freedesktop/ScreenSaver`, then `/ScreenSaver`) or `org.gnome.ScreenSaver`. It re-reads on logind `Lock` / `Unlock` / `PropertiesChanged`, on the screen savers' `ActiveChanged`, and at least every 2 s. A snapshot older than 10 s counts as unread. A new probe waits up to 1.5 s for the first snapshot. The watcher reconnects and finds the session again when something was missing at connect time, or when logind has not answered for 30 s.
- Our session is `$XDG_SESSION_ID`, else `GetSessionByPID(self)`, else `User.Display` of `GetUser(uid)`. The last is what a `systemd --user` service gets.
- **Locked** if `LockedHint` or the screen saver says so; unlocked if either reads false; locked if neither can be read. **Switched away** if `Active` is false or unread. **Remote** if logind's `Remote` is true, `RemoteHost` is not empty, or `XRDP_SESSION` / `VNCDESKTOP` is set. A VNC/RDP server mirroring the local console is not detectable (PLATFORM_SUPPORT.md). Without logind, capture stays paused.

### Power

- `LinuxPower`, from the same snapshot: UPower `OnBattery`; the display device's `Percentage` when `IsPresent`; low power when power-profiles-daemon (`org.freedesktop.UPower.PowerProfiles`, then `net.hadess.PowerProfiles`) has `ActiveProfile == "power-saver"`; suspend and resume from logind `PrepareForSleep`. Without UPower these read as unknown.
- **Thermal, best effort:** `/sys/class/thermal/thermal_zone*`, from `temp` and the `passive` / `hot` / `critical` trip points (`active` fan trips are ignored). The worst zone wins. Critical: at or above `hot`, or within 5 °C of `critical`. Serious: at or above the lowest `passive` trip. Fair: within 10 °C below it (or below `hot`). Otherwise Nominal. Trip values ≤ 0 or > 200 °C are ignored. No usable trip point (every VM, many desktops) is `Unknown`.

### Process identity

- `/proc/<pid>/exe`. `code_signer` is always `None`: Linux has no OS-verified signature for a running process.
- `tcp_listeners`: LISTEN sockets of this uid in `/proc/net/tcp` and `/proc/net/tcp6`, on the address, a wildcard or its IPv4-mapped form. They are matched to pids through the `socket:[inode]` links in `/proc/<pid>/fd`.
- New trait method `ProcessIdentity::package_owner(path)` (default `None`). On Linux it returns `dpkg:` / `rpm:` / `pacman:` plus the package, from `/usr/bin/dpkg-query -S`, `/usr/bin/rpm -qf`, `/usr/bin/pacman -Qoq`. These run by absolute path with a clean environment and a 5 s limit, and only when the executable and every directory above it are root-owned and not group/other-writable. `aftersight_core::ProcessIdentity` gained `package`.
- `ProcessIdentity::root_controlled(path)` (Linux: the file and every directory above it root-owned, not group/other-writable) and `tcp_listener_accounts(addr)`: the other users holding a LISTEN socket on the address, by name. Only a system account (uid below `UID_MIN` from `/etc/login.defs`, default 1000, and not root) is named, from `/etc/passwd`, and only if the uid is listed once; root, login accounts and unnamed uids are `uid:<n>`. `aftersight_core::ProcessIdentity` gained `package` and `root_controlled`, and `PortOwnerProbe` gained `listening_accounts`.
- **Ollama check** (`aftersight-llm`), Linux:
  - A process of this user on the port: its executable must be `/usr/bin/ollama` (distribution packages) or `/usr/local/bin/ollama` (Ollama's `install.sh`) and root-controlled, so no process of this user can have replaced it. If a package owns it, the package must be `ollama` or `ollama-*`.
  - No process of this user on the port: accepted only when exactly one other account listens and it is the system account `ollama`, which `install.sh` and the packages create for `ollama.service`. Only root can create that account or run a program as it. Root itself, a login account, any other system account, or two accounts: refused.
  - Package ownership alone adds nothing over root control (only root installs packages), so the `install.sh` copy is now accepted; a binary the user could write is still refused.

### Autostart

- **Daemon:** `SystemdUnit` writes `~/.config/systemd/user/<label>.service` (honours `$XDG_CONFIG_HOME`), then runs `/usr/bin/systemctl --user daemon-reload` and `enable`. It does not use `--now`, which would start a second daemon. `WantedBy=` / `PartOf=` / `After=graphical-session.target`, `Restart=on-failure`, `RestartSec=30`. Hardening, kept compatible with capture:
  - `NoNewPrivileges=yes`
  - `ProtectSystem=strict` with `ReadWritePaths=<data dir>`. Install creates the data dir, because `ReadWritePaths=` needs it to exist.
  - `RuntimeDirectory=aftersight` (`0700`) for the socket, with `RuntimeDirectoryPreserve=yes` so the start-failure record survives a failed start (systemd otherwise deletes the folder on stop, and `doctor` had nothing to read; found under systemd). The PipeWire, Wayland and D-Bus sockets stay reachable, since `connect` works on a read-only mount.
  - `PrivateTmp=yes`
  - `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK`
  - `LockPersonality=yes`
  - `UMask=0077`
  - Added after measuring: `RestrictSUIDSGID=yes`, `RestrictNamespaces=yes`, `SystemCallArchitectures=native`, `ProtectKernelModules=yes`, `ProtectKernelLogs=yes`, `ProtectClock=yes`, `KeyringMode=private`, `CapabilityBoundingSet=` (empty). `systemd-analyze --user security`: 8.6 "EXPOSED" with the directives above, 4.3 "OK" with these (systemd 257); 3.9 "OK" on systemd 262 (Fedora 45).
  - Left out on purpose: `PrivateDevices` (hides `/dev/dri`, the GPU), `RestrictRealtime` (PipeWire clients ask RTKit for real-time audio threads), `SystemCallFilter` (GPU drivers and ONNX Runtime use calls outside `@system-service`), `PrivateNetwork` (loopback Ollama), `ProtectHome` (adds nothing to `ProtectSystem=strict`). `ProtectKernelTunables`, `ProtectControlGroups` and `ProtectHostname` were tried: each alone made the user manager refuse to start the unit (status 226/NAMESPACE, remounting `/proc/kcore` or the cgroup tree) where those mounts are not allowed, and a daemon that never starts captures nothing.
  - `MemoryDenyWriteExecute=yes`, unless `allow_jit(true)`. That is required for GPU builds (`vulkan`): Mesa's software fallbacks (lavapipe, llvmpipe) JIT-compile CPU code and crash under it. CPU-only builds keep `yes`.
  - In a user manager these directives imply `PrivateUsers=yes`, which needs unprivileged user namespaces. Where the kernel disables them the unit fails and says so; this is documented.
  - `ExecStart` and `ReadWritePaths` are double-quoted with `\`, `"`, `%` and `$` escaped. Control characters are refused.
- **Tray app:** `XdgAutostart` writes `~/.config/autostart/<name>.desktop` (`Type=Application`, `NoDisplay=true`, `X-GNOME-Autostart-enabled=true`, `Exec` quoted per the Desktop Entry spec). Window managers that never reach `graphical-session.target` still run it.
- Both write through a temporary file (`O_EXCL`) and a rename, and create missing parents `0700` without changing existing ones. `AutostartMethod::LogonTask` is `Unsupported` on Linux.

### Conformance

The suite gained four Linux tests that run in CI: the passphrase keystore (contract, locked contract, five-process restart), world-writable location refusal, systemd unit plus XDG entry install and uninstall without `systemctl`, and own-user TCP listeners. It also gained three `#[ignore]` tests: the Secret Service contract with restart, a locked collection, and no Secret Service. All pass in the container (2026-12-23); the ignored ones ran against gnome-keyring 42 under `dbus-run-session`.

### Verified without a desktop (2026-12-23)

In Debian 13 containers on an Apple-silicon Podman VM (aarch64); see the [run sheet](../testing/linux-platform.md) for commands.

- **Session and power against real D-Bus services** (python-dbusmock's logind, UPower and power-profiles-daemon on a private system bus, `examples/linux_probe.rs` as uid 1000): lock, unlock, switch away, switch back, `Remote` and `PrepareForSleep` (both edges) each reached the probe as an event within about 1.1 s, and battery (on battery, 42 %) and power-saver read correctly. Without logind, `org.gnome.ScreenSaver`'s `ActiveChanged` locks and unlocks. With no bus at all: locked and switched away.
- **The real daemon under the generated unit** (systemd 257, `loginctl enable-linger`, gnome-keyring in the user session): it starts, creates the Secret Service item (label and attributes exact), runs with no capabilities, `NoNewPrivs` 1, seccomp on (15 filters) and non-dumpable. Locked keyring: exit with `keychain`, no new item. Item deleted while `capture.db` exists: `key_missing`, no new item. Passphrase mode: waits on `unlock.sock` (`0600`); too short, wrong and right passphrases answer as designed; the blob is `0600`; a stop while waiting is not counted as a crash.

### Verified on GNOME and KDE (2026-12-23)

Fedora 45 aarch64 VM, GNOME 51.2 and KDE Plasma 6.8.4, both on Wayland; see the [run sheet](../testing/linux-platform.md#desktop-vm-run-2026-12-23).

- Conformance plus the Secret Service contract pass against oo7-daemon 0.7.3 (Fedora's GNOME Secret Service) and KWallet 6.33's `ksecretd`.
- Locking the default collection: `Locked`; the daemon waits and the desktop's own prompt appears (GNOME "Authentication required", KDE "KDE Wallet Service"); after the password it opens the existing key; no new item.
- `loginctl lock-session` reaches the session watcher as `Locked` in 1.04 s on both, `Unlocked` likewise.
- Passphrase mode with no Secret Service, a second local user against the sockets, sshfs refusal, the locked page and no core dump: all as designed.
- oo7-daemon 0.7.3 answers every `Unlock` after its first prompt with a prompt object it then reports unknown, so no prompt appears for any client until oo7-daemon restarts. Upstream; the waiting daemon still continues when the keyring is unlocked another way.

### Open items

- The rest of the [Linux run sheet](../testing/linux-platform.md): fast user switch, suspend, UPower on a laptop, thermal on hardware with trip points, xrdp, KeePassXC as the Secret Service, the Flatpak portal, an NFS data directory (sshfs is verified).
- Put the master key in a locked page once the Linux runtime holds it (ADR 0045).
- Report the oo7-daemon prompt reuse upstream.
- Capture under the unit's sandbox (PipeWire portal, X11) lands with ADR 0045; the directives were chosen for it but cannot be checked before capture exists.
- The desktop app's passphrase prompt lands with the Linux desktop app.

