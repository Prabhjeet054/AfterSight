# Linux platform layer

This is the run sheet for `aftersight-platform` on Linux (P2-08). It covers the key store (Secret Service and passphrase mode), permissions and refused locations, the Unix socket, session state, power, process identity and autostart. The design and the exact API list are in [ADR 0043 "As built"](../adr/0043-linux-keystore-and-passphrase-mode.md#as-built-p2-08).

**Status: run headless in containers and on GNOME and KDE Plasma desktops in a VM on 2026-12-23.** Rows marked "container" ran in Debian containers (Rust 1.100, aarch64, as uid 1000) on a Mac: unit tests, the conformance suite, and the Secret Service tests against gnome-keyring in a throwaway D-Bus session. Rows marked "VM" ran in a Fedora 45 aarch64 VM with GNOME 51 and KDE Plasma 6.8, both on Wayland (see [Desktop VM run](#desktop-vm-run-2026-12-23)). Laptop hardware (battery, thermal trips, suspend), xrdp, user switching, Flatpak and Linux capture are still "Not run".

## Machines

- **Primary:** Ubuntu 24.04 LTS, GNOME on Wayland, on a laptop (battery, thermal trip points, suspend).
- **Secondary:** Fedora or Kubuntu with KDE Plasma on Wayland (KWallet as the Secret Service).
- **Best effort:** Sway or i3 with no Secret Service (passphrase mode), and KeePassXC with its Secret Service integration on.
- **A second local user** for item 3 (`sudo useradd -m aftersight-test2`), and the GNOME "Switch User" menu for item 5.
- **For item 2:** an NFS or SMB share, or `sshfs` (FUSE), mounted somewhere you can write.
- **Tools:** Rust 1.100, `cargo-nextest`, `secret-tool` (`libsecret-tools`), `busctl`, `systemd-analyze`.

## Headless run (what was run)

From a Mac with Podman (any Linux host works the same without the container):

```sh
# Unit tests and the conformance suite, as a non-root user.
cargo test -p aftersight-platform -p aftersight-fs
cargo test -p aftersight-platform --test conformance

# No Secret Service at all.
env -u DBUS_SESSION_BUS_ADDRESS cargo test -p aftersight-platform --test conformance -- \
  --ignored --exact no_secret_service_is_missing_and_creates_nothing

# A real gnome-keyring in a throwaway session (apt install dbus gnome-keyring libsecret-tools).
export XDG_RUNTIME_DIR=$(mktemp -d)
dbus-run-session -- sh -c '
  printf testpass | gnome-keyring-daemon --unlock --components=secrets >/dev/null; sleep 1
  cargo test -p aftersight-platform --test conformance -- --ignored --exact \
    the_secret_service_meets_the_contract_and_survives_a_restart
  cargo test -p aftersight-platform --test conformance -- --ignored --exact \
    a_locked_secret_service_collection_never_gets_a_new_key'
```

`testpass` unlocks only the throwaway keyring that this session creates.

## Checks

| # | Check | How | Expected | Result |
|---|---|---|---|---|
| 1a | Secret Service contract | the `the_secret_service_…` ignored test (above) | create once, load, rotation (begin, abort, commit), delete, same key across 5 processes; no items left (`secret-tool search --all v 1` is empty) | **Pass**, container, gnome-keyring 42 |
| 1b | The item | create a key, then `secret-tool search --all app aftersight` | label `Aftersight master key`, attributes exactly `app = aftersight`, `v = 1` | **Pass**, container (conformance app name) |
| 1c | Locked collection | the `a_locked_…` ignored test | `Locked` from every call, no new item, unlock prompt requested | **Pass**, container: prompt dismissed (no display), stays `Locked` |
| 1d | Unlock prompt on a desktop | lock the default collection (`busctl --user call org.freedesktop.secrets /org/freedesktop/secrets org.freedesktop.Secret.Service Lock ao 1 <collection>`, or Seahorse → Lock), then start the daemon | the keyring's own password dialog appears once; the daemon waits (`keychain` recorded) and continues after it is answered; no new item | **Pass**, VM: GNOME (oo7-daemon) and KDE (KWallet); see D2 |
| 1e | No Secret Service | ignored test with no session bus | `Missing`, `load_or_create` refuses, nothing created | **Pass**, container |
| 1f | KWallet / KeePassXC | 1a on KDE (KWallet) and with KeePassXC's integration | as 1a | KWallet **Pass**, VM (KF6 KWallet 6.33, `ksecretd`); KeePassXC Not run |
| 1g | Flatpak (Secret portal) | run 1a inside the Flatpak build (P2-30) | key in the app's portal keyring, not in the login collection | Not run |
| 1h | Passphrase mode | `the_passphrase_keystore_…` (CI) | contract once unlocked, `Locked` while locked, same key across 5 processes | **Pass**, container |
| 1i | Passphrase blob | unit tests in `linux/passphrase.rs` | `0600` in `0700`, 256 MiB recorded, no key bytes on disk, wrong passphrase stays locked, a downgraded or tampered blob refused, symlink not followed | **Pass**, container |
| 1j | Locked memory, no core dump | unit tests (`VmLck`), and `/proc/<daemon pid>/status` and `smaps` after unlock | `VmLck` 4 kB: one page with VmFlags `lo` and `dd`; `/proc/<pid>` owned by root; `kill -SEGV` stores no core | **Pass**, VM; see D3 |
| 2a | Data dir layout | `linux_layout_follows_xdg` (aftersight-fs) | `$XDG_DATA_HOME/aftersight` or `~/.local/share/aftersight`; runtime `$XDG_RUNTIME_DIR/aftersight` | **Pass**, container |
| 2b | World-writable parent | conformance `linux_refuses_world_writable_…` | `PermError::Location`, nothing created; sticky parent allowed | **Pass**, container |
| 2c | Network / FUSE mount | `AFTERSIGHT_CONFORMANCE_NETWORK_DIR=/mnt/nfs cargo test … linux_refuses_world_writable_and_network_locations`; repeat with an `sshfs` mount | refused with "network or FUSE file system" | sshfs **Pass**, VM (D5); NFS Not run (the loopback mount hung in the VM) |
| 3a | Socket modes | conformance `this_os_ipc_meets_the_contract` | dir `0700`, socket `0600` | **Pass**, container |
| 3b | Another user cannot connect | as a second user: `linux_probe ipc-connect /run/user/<uid>/aftersight probe.sock`; then again with the directory and socket modes opened by root | permission denied; with modes opened, dropped by the accept loop and logged with the peer's uid and pid | **Pass**, VM; see D4 |
| 3c | Daemon socket path | start the daemon, `ls -l $XDG_RUNTIME_DIR/aftersight/` | `api.sock`, `srw-------` | Not run: the Linux daemon serves no API until Linux capture (ADR 0045); `unlock.sock` is `srw-------` (D3) |
| 4a | Lock and unlock | the probe below, then `loginctl lock-session` / `unlock-session` (or Super+L) | `locked` true within 2 s of locking, false after unlock; events `Locked` / `Unlocked` | **Pass**, VM: 1.04 s on GNOME and on KDE; see D7 |
| 4b | Screen saver fallback | a desktop that does not set `LockedHint` (`busctl get-property org.freedesktop.login1 /org/freedesktop/login1/session/auto org.freedesktop.login1.Session LockedHint` stays `false` while locked) | still `locked` (from `ActiveChanged`) | Not run |
| 4c | Remote session | log in over xrdp; and `ssh` in and run the probe | `remote` true | Not run |
| 5a | Fast user switch | Switch User to `aftersight-test2` and back | `switched_away` true while away; capture paused | Not run |
| 5b | Suspend | `systemctl suspend`, wake | `Suspending` then `Resumed` power events | Not run |
| 6a | Battery | unplug, read the probe; `upower -i /org/freedesktop/UPower/devices/DisplayDevice` | `on_battery` true, percent matches upower ±1 | Not run |
| 6b | Power saver | `powerprofilesctl set power-saver` | `low_power_mode` true | Not run |
| 6c | Thermal | `grep . /sys/class/thermal/thermal_zone*/trip_point_*` on the laptop, then a CPU stress run | Nominal at idle; Fair/Serious as the hottest zone nears its passive trip; `Unknown` on machines without trips | Unit tests **Pass**; hardware Not run |
| 7a | Own-user listeners | conformance `this_process_is_identified` | the test's own pid for its `127.0.0.1:0` listener | **Pass**, container |
| 7b | Package owner | unit test (`dpkg-query` owns itself); `/usr/bin/ollama` from the distribution package | `dpkg:dpkg`; `dpkg:ollama` (or `rpm:`/`pacman:`) | Unit part **Pass**; Ollama Not run |
| 7c | Ollama check | `ollama serve` as yourself from the package; then the `install.sh` copy; then the `ollama.service` system unit | package: accepted; `/usr/local/bin/ollama`: refused; system service: refused (listener of another user) | Not run |
| 8a | systemd unit file | conformance `a_systemd_unit_and_an_xdg_entry_…` | written, hardening present, uninstall leaves nothing | **Pass**, container (without `systemctl`) |
| 8b | Unit verifies | `systemd-analyze --user verify ~/.config/systemd/user/com.aftersight.daemon.service` | no errors | Not run |
| 8c | Unit starts and captures | install, log out and in; `systemctl --user status com.aftersight.daemon`; capture a window, record audio | active; capture and audio work under `ProtectSystem=strict` / `PrivateTmp` / `RestrictAddressFamilies`; with `MemoryDenyWriteExecute=yes` on a CPU build | Unit starts at login and opens its key under the sandbox, **Pass**, VM; capture and audio Not run (no Linux capture yet, ADR 0045) |
| 8d | Sandbox score | `systemd-analyze --user security com.aftersight.daemon` | record the score here | **4.3 OK**, container (systemd 257); **3.9 OK**, VM (systemd 262) |
| 8e | Tray autostart | install the XDG entry; log in to GNOME and to i3 | tray app starts in both | Not run |

### Probe for items 4–6

`crates/aftersight-platform/examples/linux_probe.rs`:

```sh
cargo run -p aftersight-platform --example linux_probe -- watch        # state, then every event, timestamped
cargo run -p aftersight-platform --example linux_probe -- once
cargo run -p aftersight-platform --example linux_probe -- keystore secret-service status
cargo run -p aftersight-platform --example linux_probe -- listeners 11434
cargo run -p aftersight-platform --example linux_probe -- autostart com.aftersight.daemon "$(command -v aftersightd)" unit
cargo run -p aftersight-platform --example linux_probe -- ipc-serve "$XDG_RUNTIME_DIR/aftersight" probe.sock 30   # prints each accepted peer
cargo run -p aftersight-platform --example linux_probe -- ipc-connect "$XDG_RUNTIME_DIR/aftersight" probe.sock    # as another user: refused
```

Creating the session or power source waits up to 1.5 s for the D-Bus watcher's first snapshot. Without one (no bus) it reads "locked / switched away" (fail closed).

### Mock-bus check (no desktop needed)

`scripts/linux/dbus-mock-check.sh` runs `linux_probe watch` against python-dbusmock's logind, UPower and power-profiles-daemon on a private system bus, and `scripts/linux/dbus-mock-drive.py` changes them every few seconds. It checks the D-Bus wiring of items 4a, 5a, 5b, 6a, 6b and 4c (logind `Remote`), not a real desktop's behaviour. Run it as root in a disposable container (it starts its own permissive `dbus-daemon`), never on a workstation. On an idle machine every change arrives within about 1 s. While the VM was saturated by a parallel build, D-Bus reads timed out, the snapshot went stale after 10 s, and the probe reported locked and switched away until reads recovered: the designed fail-closed behaviour, not a missed event.

### Daemon under systemd (no desktop needed)

A container booted with `podman run --systemd=always … /sbin/init` (packages `systemd`, `dbus-user-session`, `gnome-keyring`, `libsecret-tools`), `loginctl enable-linger tester`, then as `tester` with `XDG_RUNTIME_DIR=/run/user/1000`:

```sh
printf '<password>' | gnome-keyring-daemon --replace --unlock --components=secrets
linux_probe autostart com.aftersight.daemon /usr/local/bin/aftersightd install
systemctl --user start com.aftersight.daemon
systemd-analyze --user security com.aftersight.daemon
```

Passphrase mode: `[capture] enabled = false` and `[platform.linux] keystore = "passphrase"` in `settings.toml`, start the unit, then `aftersight doctor` and `aftersight unlock`.

## Desktop VM run (2026-12-23)

**Machine:** Fedora 45 Cloud (aarch64, kernel 7.2, systemd 262, SELinux enforcing) in QEMU with HVF on an Apple-silicon Mac: 4 vCPUs, 6 GiB, virtio-gpu (software rendering). GNOME 51.2 (Wayland) from GDM, with `oo7-daemon` 0.7.3 as Fedora's Secret Service. KDE Plasma 6.8.4 (Wayland) from `plasmalogin`, with KWallet 6.33's `ksecretd`: for KDE, oo7 and gnome-keyring were masked for the user and `org.freedesktop.secrets` pointed at `ksecretd`, as on a KDE install that ships neither. Users: `tester` (desktop) and `tester2` (the second local user). Binaries were built in the Debian 13 container (`aftersightd`, `aftersight`, `linux_probe`, the conformance test binary) and copied in.

**Recipe:**

```sh
# The VM (cloud-init seed adds the two users and an SSH key).
qemu-img create -f qcow2 -b Fedora-Cloud-Base-Generic-45-1.4.aarch64.qcow2 -F qcow2 disk.qcow2 40G
qemu-system-aarch64 -machine virt,accel=hvf -cpu host -smp 4 -m 6144 \
  -drive if=pflash,format=raw,readonly=on,file=edk2-aarch64-code.fd -drive if=pflash,format=raw,file=vars.fd \
  -drive if=virtio,file=disk.qcow2 -drive if=virtio,format=raw,file=seed.iso \
  -device virtio-gpu-pci -device qemu-xhci -device usb-kbd -device usb-tablet \
  -nic user,hostfwd=tcp:127.0.0.1:2222-:22 -vnc 127.0.0.1:5 -monitor unix:monitor.sock,server,nowait
sudo dnf install @gnome-desktop @kde-desktop gdm sway nfs-utils fuse-sshfs
# GNOME: GDM is the display manager; log in with the password so pam_oo7 unlocks the login keyring.
# KDE: systemctl enable --force plasmalogin; systemctl disable plasma-setup.

# Run session-bound commands under the user manager (not the SSH session),
# so the probe follows the graphical session:
systemd-run --user --wait --pipe --collect linux_probe once
```

Keystrokes and screenshots went through the QEMU monitor (`sendkey`, `screendump`).

| Item | Test | GNOME (Wayland) | KDE Plasma (Wayland) |
|---|---|---|---|
| D1 | Platform conformance with Secret Service | **Pass**: 19 tests plus `the_secret_service_meets_the_contract_and_survives_a_restart` against oo7-daemon | **Pass**: the same against `ksecretd` |
| D2 | Lock the keyring: `Locked`; daemon refuses until unlocked; no new key | **Pass** (after the fix below): `available=Locked`; the daemon records `keychain`, waits, the "Authentication required … keyring Login" prompt appears; after the password it logs "the keyring was unlocked", clears the failure; one item, created before the lock | **Pass**: the "KDE Wallet Service" prompt appears; same outcome |
| D3 | Passphrase mode, no Secret Service | **Pass** (as `tester2`, no desktop session, every Secret Service activation removed): default settings → `no_key_store` with guidance; passphrase mode: `aftersight restart`, doctor "waiting for the passphrase", too short → exit 2, set → 0, restart, wrong → 4 (in 0.4 s), right → 0; `VmLck` 4 kB, one mapping with VmFlags `lo dd`; `/proc/<pid>` owned by root (non-dumpable), core limit 0, `kill -SEGV` → `coredumpctl`: no dumps (with `fs.suid_dumpable=2`); `NoNewPrivs` 1, `Seccomp` 2, no capabilities | (desktop-independent) |
| D4 | A second user cannot connect; `SO_PEERCRED` recorded | **Pass**: `tester2` → `tester`'s socket and `tester` → `tester2`'s `unlock.sock`: permission denied (`/run/user/<uid>` is `0700`). With the directory opened to `0711` and the socket to `0666` by root, `tester2` is dropped before a byte is read and logged: `refused a connection from another user peer_uid=1001 peer_pid=…`. Accepted peers are logged with uid, pid and executable; the daemon's `unlock.sock` logs `unlock connection peer_user=Uid(1001) peer_pid=…` | (desktop-independent) |
| D5 | Data dir on NFS or sshfs | **sshfs Pass**: `linux_probe verify` refuses; `XDG_DATA_HOME=<sshfs> aftersightd` exits 1 with `AS-IO-001: data directory must not be on a FUSE file system (sshfs, rclone, a sync client); use ~/.local/share/aftersight on a local disk`, nothing created. NFS Not run: the server ran (v3, v4.1, v4.2) but a loopback mount hung in this VM | (desktop-independent) |
| D6 | `systemd-analyze --user security` | **3.9 OK** (systemd 262; 4.3 on systemd 257). The daemon ran under the hardened unit for D2 and D3 (D-Bus to the keyring, the unlock socket, the locked page). Capture under the hardening: Not run, no Linux capture yet (ADR 0045) | same unit |
| D7 | `loginctl lock-session` → Lock event within 2 s | **Pass**: Locked 1.04 s after the lock, Unlocked 1.04 s after `unlock-session`; `remote=false` | **Pass**: 1.04 s and 1.03 s |

**Found and fixed during this run:**

- **Locked keyring: no prompt, restart loop.** The daemon asked the Secret Service to unlock on a background thread and then exited with `keychain`, so the process died before the prompt could appear, and systemd restarted it into the same state every 30 s. It now records `keychain`, stays up, polls availability every 2 s (probes never prompt), and opens the key when the collection is unlocked by the prompt or any other way. A stop signal still ends it.
- **oo7-daemon 0.7.3 prompt reuse.** After its first prompt ends (answered, dismissed, or its client gone), oo7-daemon answers every later `Unlock` with `/org/freedesktop/secrets/prompt/p0` and then reports that object unknown, so no prompt appears for any client (`secret-tool`, a Python client, Aftersight) until `systemctl --user restart oo7-daemon`. The old exiting daemon triggered it on every start. Upstream issue to file; the waiting daemon still continues once the keyring is unlocked another way (Passwords and Keys, or a restart of oo7-daemon and any prompt).
- **No Secret Service read as a missing key.** With no keyring at all the record said "unlock the login keychain" (and, for a data directory with data, would have said the key was missing). There is now a `no_key_store` start failure with the two ways out (start a keyring, or passphrase mode), checked before any key is asked for.
- **Key page not held.** After unlock the daemon dropped the passphrase store, so `VmLck` was 0. The unlocked store (its key-encryption key in the `mlock`ed, `MADV_DONTDUMP` page) is now held for the daemon's life.
- **`aftersight start|stop|restart` on Linux** called launchd. They now drive `systemctl --user` on `com.aftersight.daemon.service`; "running" is the unit being active, since the Linux daemon serves no API yet.
- **Doctor and start-failure wording** named only the macOS keychain; the `keychain` texts now cover the Secret Service keyring, and the doctor's keychain fix names Passwords and Keys or KWallet Manager.

**Also seen:**

- On a system with gnome-keyring installed, D-Bus activation starts it for any session that asks for `org.freedesktop.secrets`, even with its units masked: a bare Sway session there does have a Secret Service. D3 removed the activation file for the test.
- The daemon's own `peer_exe` is empty: the unit's filesystem directives imply `PrivateUsers=yes`, and from inside that user namespace `/proc/<peer>/exe` cannot be read. Uid and pid (`SO_PEERCRED`) are recorded; the probe outside the unit records the executable too.
- Switching desktops changes the Secret Service. Logging in to Plasma started the unit, which created a key in KWallet because this data directory holds no encrypted data yet. A data directory with data refuses (`key_missing`) instead.
- `aftersight doctor` says "The daemon is not running: there is no socket" while the unit is active, because the Linux daemon has no API socket until ADR 0045.

## Results

| Date | Machine | Desktop | Items | Notes |
|---|---|---|---|---|
| 2026-12-23 | Podman VM on Apple silicon, Debian 12 container, aarch64 | none (headless) | 1a–1c, 1e, 1h, 1i, 1j (unit), 2a, 2b, 3a, 6c (unit), 7a, 7b (unit), 8a | All pass. Not a substitute for the desktop items. |
| 2026-12-23 | same VM, Debian 13 containers | none; python-dbusmock services | 4a, 4b, 4c (logind `Remote`), 5a, 5b, 6a, 6b against mock services | Every change reached the probe as an event within about 1.1 s (lock, unlock, switch away and back, remote, suspend, resume); battery 42 % on battery and power-saver read correctly; `org.gnome.ScreenSaver` alone locks and unlocks; no bus: locked and switched away. Mock services, not a desktop: the real lock screens, user switching and laptop hardware are still open. |
| 2026-12-23 | same VM, Debian 13 container booted with systemd 257 | none; gnome-keyring 48 in the user session | 8b (the unit loads), 8c without capture, 8d, 1d (locked keyring via `Lock`), passphrase mode | The real daemon runs under the unit: no capabilities, `NoNewPrivs` 1, seccomp, non-dumpable, core limit 0; key item created with the exact label and attributes. Exposure 4.3 "OK" (8.6 before the added directives). Locked keyring: `keychain` failure, no new item. Item deleted while `capture.db` exists: `key_missing`, no new item. Passphrase: too short exit 2, wrong exit 4, right exit 0, blob `0600`, `unlock.sock` `0600` and gone after unlock, stop while waiting is not a crash. Capture under the sandbox waits for Linux capture (ADR 0045). |
| 2026-12-23 | Fedora 45 aarch64 VM (QEMU/HVF), systemd 262 | GNOME 51.2 Wayland (oo7-daemon 0.7.3) | D1, D2, D3, D4, D5 (sshfs), D6, D7; 1d, 1f (KWallet), 1j, 2c (sshfs), 3b, 4a, 8c (unit only), 8d | All pass after the fixes above. NFS, capture under the unit, KeePassXC, laptop hardware, xrdp and user switching Not run. |
| 2026-12-23 | same VM | KDE Plasma 6.8.4 Wayland (KWallet 6.33 `ksecretd`) | D1, D2, D7 | All pass. |
