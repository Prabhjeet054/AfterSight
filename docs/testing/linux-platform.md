# Linux platform layer

This is the run sheet for `aftersight-platform` on Linux (P2-08). It covers the key store (Secret Service and passphrase mode), permissions and refused locations, the Unix socket, session state, power, process identity and autostart. The design and the exact API list are in [ADR 0043 "As built"](../adr/0043-linux-keystore-and-passphrase-mode.md#as-built-p2-08).

**Status: run headless in a container on 2026-12-23; not run on a Linux desktop yet.** Everything marked "Container" below ran in a Debian 12 container (Rust 1.100, aarch64, as uid 1000) on a Mac. That covers the unit tests, the conformance suite, and the Secret Service tests against a real gnome-keyring in a throwaway D-Bus session. The container has no logind, no UPower, no display, no thermal trip points and no systemd user manager. Every check that needs one of those is "Not run".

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
| 1d | Unlock prompt on a desktop | lock the login keyring (Seahorse → right-click Login → Lock), then start the daemon | the keyring's own password dialog appears once; capture stays stopped until it is answered; no new item | Not run |
| 1e | No Secret Service | ignored test with no session bus | `Missing`, `load_or_create` refuses, nothing created | **Pass**, container |
| 1f | KWallet / KeePassXC | 1a on KDE (KWallet) and with KeePassXC's integration | as 1a | Not run |
| 1g | Flatpak (Secret portal) | run 1a inside the Flatpak build (P2-30) | key in the app's portal keyring, not in the login collection | Not run |
| 1h | Passphrase mode | `the_passphrase_keystore_…` (CI) | contract once unlocked, `Locked` while locked, same key across 5 processes | **Pass**, container |
| 1i | Passphrase blob | unit tests in `linux/passphrase.rs` | `0600` in `0700`, 256 MiB recorded, no key bytes on disk, wrong passphrase stays locked, a downgraded or tampered blob refused, symlink not followed | **Pass**, container |
| 1j | Locked memory, no core dump | unit tests (`VmLck`), and `cat /proc/<daemon pid>/status` after unlock | `VmLck` ≥ 4 kB; after `unlock` the process is non-dumpable (`/proc/<pid>` owned by root; `gdb -p` refused for the same user) | Unit part **Pass**; `gdb` part Not run |
| 2a | Data dir layout | `linux_layout_follows_xdg` (aftersight-fs) | `$XDG_DATA_HOME/aftersight` or `~/.local/share/aftersight`; runtime `$XDG_RUNTIME_DIR/aftersight` | **Pass**, container |
| 2b | World-writable parent | conformance `linux_refuses_world_writable_…` | `PermError::Location`, nothing created; sticky parent allowed | **Pass**, container |
| 2c | Network / FUSE mount | `AFTERSIGHT_CONFORMANCE_NETWORK_DIR=/mnt/nfs cargo test … linux_refuses_world_writable_and_network_locations`; repeat with an `sshfs` mount | refused with "network or FUSE file system" | Not run (no mount in the container) |
| 3a | Socket modes | conformance `this_os_ipc_meets_the_contract` | dir `0700`, socket `0600` | **Pass**, container |
| 3b | Another user cannot connect | as `aftersight-test2`: `nc -U $XDG_RUNTIME_DIR/aftersight/api.sock` (of the first user) | permission denied (and the accept loop drops other uids) | Not run |
| 3c | Daemon socket path | start the daemon (once it boots on Linux), `ls -l $XDG_RUNTIME_DIR/aftersight/` | `api.sock`, `srw-------` | Not run (no Linux daemon boot yet) |
| 4a | Lock and unlock | the probe below, then Super+L, wait, unlock | `locked` true within 2 s of locking, false after unlock; events `Locked` / `Unlocked` | Not run |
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
| 8c | Unit starts and captures | install, log out and in; `systemctl --user status com.aftersight.daemon`; capture a window, record audio | active; capture and audio work under `ProtectSystem=strict` / `PrivateTmp` / `RestrictAddressFamilies`; with `MemoryDenyWriteExecute=yes` on a CPU build | Not run |
| 8d | Sandbox score | `systemd-analyze --user security com.aftersight.daemon` | record the score here | **4.3 OK**, container (systemd 257) |
| 8e | Tray autostart | install the XDG entry; log in to GNOME and to i3 | tray app starts in both | Not run |

### Probe for items 4–6

`crates/aftersight-platform/examples/linux_probe.rs`:

```sh
cargo run -p aftersight-platform --example linux_probe -- watch        # state, then every event, timestamped
cargo run -p aftersight-platform --example linux_probe -- once
cargo run -p aftersight-platform --example linux_probe -- keystore secret-service status
cargo run -p aftersight-platform --example linux_probe -- listeners 11434
cargo run -p aftersight-platform --example linux_probe -- autostart com.aftersight.daemon "$(command -v aftersightd)" unit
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

## Results

| Date | Machine | Desktop | Items | Notes |
|---|---|---|---|---|
| 2026-12-23 | Podman VM on Apple silicon, Debian 12 container, aarch64 | none (headless) | 1a–1c, 1e, 1h, 1i, 1j (unit), 2a, 2b, 3a, 6c (unit), 7a, 7b (unit), 8a | All pass. Not a substitute for the desktop items. |
| 2026-12-23 | same VM, Debian 13 containers | none; python-dbusmock services | 4a, 4b, 4c (logind `Remote`), 5a, 5b, 6a, 6b against mock services | Every change reached the probe as an event within about 1.1 s (lock, unlock, switch away and back, remote, suspend, resume); battery 42 % on battery and power-saver read correctly; `org.gnome.ScreenSaver` alone locks and unlocks; no bus: locked and switched away. Mock services, not a desktop: the real lock screens, user switching and laptop hardware are still open. |
| 2026-12-23 | same VM, Debian 13 container booted with systemd 257 | none; gnome-keyring 48 in the user session | 8b (the unit loads), 8c without capture, 8d, 1d (locked keyring via `Lock`), passphrase mode | The real daemon runs under the unit: no capabilities, `NoNewPrivs` 1, seccomp, non-dumpable, core limit 0; key item created with the exact label and attributes. Exposure 4.3 "OK" (8.6 before the added directives). Locked keyring: `keychain` failure, no new item. Item deleted while `capture.db` exists: `key_missing`, no new item. Passphrase: too short exit 2, wrong exit 4, right exit 0, blob `0600`, `unlock.sock` `0600` and gone after unlock, stop while waiting is not a crash. Capture under the sandbox waits for Linux capture (ADR 0045). |
