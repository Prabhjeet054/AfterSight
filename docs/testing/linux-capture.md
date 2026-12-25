# Linux capture

This is the run sheet for `aftersight-capture-linux` (P2-09) and the Linux desktop daemon. It covers backend selection, the portal screen source, X11, exclusion, AT-SPI text, Tesseract OCR and triggers. The design, the checked API versions and the decisions are in [ADR 0045 "As built"](../adr/0045-linux-capture-wayland-x11.md#as-built-p2-09).

**Status: live tests (items 1 to 8) passed on 2026-12-25** on GNOME, KDE and X11; see "Live tests" below. **Earlier passes, 2026-12-23 and 24:** in Debian containers (unit tests, the conformance suite, clippy) and in a Fedora 45 aarch64 VM with GNOME 51, KDE Plasma 6.8 and Sway 1.12 on Wayland, plus Xvfb with openbox for X11. Each row says where it ran. "Probe" means `examples/capture_probe.rs` against the real desktop. "Daemon" means the real `aftersightd` under its systemd unit (or a transient unit with the same sandbox), driven with `aftersight` CLI commands. OCR inside the daemon, GNOME and Sway through the daemon, a laptop, and Ubuntu are still "Not run".

## Headless run

```sh
# Portable logic and the adapters against a fake OS layer (every CI leg, macOS and Windows too).
cargo test -p aftersight-capture-linux --features capture
# On Linux: also the governor sources and the OS layer's own tests.
cargo clippy -p aftersight-capture-linux -p aftersight-daemon --all-targets \
  --features aftersight-capture-linux/capture -- -D warnings
cargo test -p aftersight-daemon
```

Linux build dependencies: `libpipewire-0.3-dev`, `libtesseract-dev`, `libleptonica-dev`, `clang` (bindgen), `pkg-config`.

| Check | Where | Result |
| --- | --- | --- |
| Unit tests (backend choice, exclusion rules, AT-SPI walk, browser data, pixels, JPEG, Tesseract TSV, governor) | container | Pass: 23 |
| Capture conformance suite on both backends (portal and X11 fakes) | container, macOS | Pass: 11 |
| Daemon tests on Linux | container | Pass: 61 unit, plus integration |
| clippy `-D warnings` (pedantic) | container | Clean |

## Probe runs (VM)

Build `capture_probe` in the container, copy it to the VM, and run it inside the graphical session (`systemd-run --user --wait --pipe` with `WAYLAND_DISPLAY`/`DISPLAY` from `systemctl --user show-environment`). Commands: `backend`, `portal <grabs> <tokenfile> [out]`, `x11 window|monitor`, `apps`, `read`, `events [x11]`, `ocr <ppm> <traineddata>`.

| # | Check | Desktop | Result |
| --- | --- | --- | --- |
| 1 | `auto` picks the portal on Wayland and X11 on X11 | GNOME, KDE, Sway, Xvfb | Pass |
| 2 | Portal dialog shown once; with "Remember" a restore token is stored; the next start restores silently | GNOME (105 ms), KDE (100 ms) | Pass |
| 3 | Grabs: correct colours, cursor hidden, stream paused between grabs | GNOME (76–176 ms), KDE | Pass |
| 4 | wlroots portal: no restore token (asks each start); a blank buffer right after re-activation is skipped | Sway | Pass after fix: 8/8 valid grabs |
| 5 | Cancel the dialog → Denied, token cleared | GNOME | Pass |
| 6 | Portal backend restarted → Denied in about 20 ms; asking again while the frontend is stale → Failed, retried with backoff, recovered without a dialog after the frontend restarted | GNOME | Pass |
| 7 | AT-SPI off → `NoAx` with guidance; on → focused-window reads | GNOME (43–60 ms), KDE KWrite (152 ms) | Pass |
| 8 | Password fields: `secure = true`, no text read | GNOME (zenity), KDE (kdialog) | Pass |
| 9 | Compositor window list: coverage of every window, with pids | KDE (plasma window management), Sway (wlr, no pids) | Pass |
| 10 | Focus with the on-screen keyboard frame also claiming `active` | KDE | Pass after fix: settled by the compositor's focused pid |
| 11 | Triggers: AT-SPI activate and focus; X11 `_NET_ACTIVE_WINDOW` (Activated with pid) and title | GNOME, Xvfb | Pass |
| 12 | Idle: Mutter idle monitor (GNOME); ext-idle-notify (KDE, Sway; reaches 60000 ms = away); MIT-SCREEN-SAVER (X11) | all | Pass |
| 13 | X11 grabs: focused window by id (about 50 ms), root per monitor (75 ms) | Xvfb + openbox | Pass |
| 14 | X11: a window titled as a private browser window is flagged | Xvfb | Pass |
| 15 | Tesseract on a screen grab: text read exactly with boxes | Xvfb (39 ms) | Pass |

## Daemon run (VM, 2026-12-23)

Daemon and CLI built in the container (Debian), installed to `/usr/local/bin`; settings `capture.enabled = true`, `platform.linux.keystore = "passphrase"`, everything else default. The unit gained `BindReadOnlyPaths=-/tmp/.X11-unix` (now in the template). Test-only: Fedora names the library `libtesseract.so.5.5`, so a unit drop-in pointed `LD_LIBRARY_PATH` at a `libtesseract.so.5` link; a distribution build does not need it.

| # | Check | Where | Result |
| --- | --- | --- | --- |
| D1 | Start after `aftersight unlock --stdin`: keys, database, governor, screen (`capture backend backend=portal`), indexer, API | KDE | Pass |
| D2 | The daemon raises the portal dialog itself (capture on, no token); after Share, the token is in `secrets.db` | KDE | Pass |
| D3 | A frame with accessibility text is stored and found by `aftersight search` (app `kwrite`, title, text) | KDE | Pass |
| D4 | Focused excluded app (System Settings) → skipped `excluded` | KDE | Pass (2 skips) |
| D5 | KWrite focused, excluded System Settings visible behind it → skipped `excluded_visible` | KDE | Pass (2 skips, nothing stored) |
| D6 | Excluded window closed → capture resumes; the edited text is stored under the new title | KDE | Pass |
| D7 | Restart: no dialog, the stream is up about 60 ms after start; `platform.new_backend` false | KDE | Pass |
| D8 | Portal backend killed → "the shared screen was removed by the desktop"; health `faulted`, `permission_revoked`, `screen_recording: false`, held until the user acts | KDE | Pass |
| D9 | `aftersight status`: `capture: portal on linux`; JSON `platform{os, capture_backend, notices, new_backend}` | KDE | Pass |
| D10 | X11 backend under the unit's sandbox (`PrivateTmp` + the bind): `backend=x11`, notice `x11_no_isolation` with `new_backend: true`; KWrite on `:7` stored with text | Xvfb + openbox, transient unit | Pass |
| D11 | X11: focused excluded window refused | Xvfb | Pass |
| D12 | A window with no accessibility text and no OCR model (xterm, or the desktop) is dropped as `stage_timeout`, health `no_ocr_language` | KDE, Xvfb | Expected (see below) |

## Daemon run, second pass (VM, 2026-12-24)

Fedora 45, GNOME 51 and Plasma 6.6 on Wayland, Firefox 162. OCR rows used a test build whose model manifest is signed with a throwaway key (the repository's manifest still needs the maintainer's re-sign), with `com.aftersight.app.desktop` in `~/.local/share/applications`.

| # | Check | Desktop | Result |
|---|---|---|---|
| E1 | The portal registration is logged; the dialog names us ("Aftersight wants to share your screen"; KDE "Choose screens to share with Aftersight") | GNOME, KDE | Pass |
| E2 | The token issued under the registered id restores silently on restart | GNOME | Pass |
| E3 | `aftersight models install tesseract-eng` downloads and verifies; the daemon loads it without a restart | GNOME | Pass (3.6 s) |
| E4 | Text Editor (GTK 4) text stored and found | GNOME | Pass |
| E5 | xterm (Xwayland) on GNOME: stored as "Unknown app" with OCR text; Mutter's frame helper is not taken for the app | GNOME | Pass |
| E6 | xterm on KDE: stored as `xterm` with its title (from the compositor's window list) and OCR text | KDE | Pass |
| E7 | Firefox tab switches stored with the current tab's URL (`file:///home/tester/osprey.html`, then `heron.html`) and title | GNOME | Pass |
| E8 | Firefox private window → skipped `private_window`, its text not in search | GNOME | Pass |
| E9 | GNOME Settings focused and then behind Text Editor → `excluded_visible`; after closing it, capture resumes and the new text is found | GNOME | Pass |
| E10 | `aftersight status \| head -2` exits quietly (141), no panic | GNOME | Pass |

Found and fixed during this pass: the portal dialog's unnamed wording (no registration); Mutter's `mutter-x11-frames` claimed focus for every X11 window; a read with accessibility off failed the frame instead of falling to OCR; an X11 window with no app id was rejected at persist; Firefox 162's address bar is a combo box; a Firefox read (about 500 ms) overran the 300 ms accessibility budget, so every Firefox frame was rejected; the CLI panicked on a closed pipe.

Still not run through the daemon: Sway (the probe covered its portal), "Share the screen again" from the app (no Linux desktop app build yet; the probe covered asking again), the one-time X11 banner in the app (covered by the UI tests).

## Live tests (VM, 2026-12-25)

`crates/aftersight-capture-linux/tests/live_linux.rs` holds items 1 to 8 as `#[ignore]` tests that run against the real desktop. Each test prints `RESULT` lines; where a person is needed (approve or cancel the sharing dialog, switch windows) it prints `ACTION:` and waits. Fixture windows come from `tests/fixtures/live_fixture.py` (GTK 4: a solid colour, a password entry with a canary, text drawn as pixels only, a clock).

Fedora 45 aarch64 VM (4 CPUs, 6 GB): GNOME 51 and Plasma 6.6 on Wayland (portal backend), and Xvfb with openbox (X11 backend) on a D-Bus and accessibility bus of its own. Rust 1.100, built natively in the VM. Packages: `python3-gobject gtk4 tesseract-langpack-eng gnome-text-editor pipewire-utils strace xorg-x11-server-Xvfb openbox xdotool dbus-daemon at-spi2-core` plus the build dependencies above.

```sh
cargo test -p aftersight-capture-linux --features capture --test live_linux --no-run   # prints the binary
T=crates/aftersight-capture-linux/tests/live
$T/run-wayland.sh "$BIN" t3_excluded_app_never_stored      # inside the Wayland session (works over SSH)
$T/run-x11.sh     "$BIN" t3_excluded_app_never_stored      # Xvfb :7 + openbox, AFTERSIGHT_LIVE_BACKEND=x11
```

Tests: `t1_capture_conformance_suite`, `t2_portal_dialog_token_and_revocation` (portal only), `t3_excluded_app_never_stored`, `t4_password_canary_never_stored`, `t5_accessibility_off_ocr_only` (turns accessibility off and restores it), `t6_ocr_boxes_redact_a_key_in_the_stored_image`, `t7_app_switches_fire_triggers` (`AFTERSIGHT_LIVE_SWITCH_SECONDS`, default 75), `t8_soak` (`AFTERSIGHT_SOAK_MINUTES`, default 30). Item 7's `/dev/input` check on the daemon is done with strace (below).

| # | Check | GNOME (portal) | KDE (portal) | X11 |
|---|---|---|---|---|
| 1 | Capture conformance suite (`aftersight-capture::conformance`): screen source per mode, text source, secure field, OCR engine, trigger source, privacy gate | Pass (8 s) | Pass (8 s) | Pass, window and monitor modes (11 s) |
| 2 | First start shows the dialog; after approval a new process restores without a dialog; permission store reset (`PermissionStore.Delete`, table `screencast`) → dialog again → cancelled → `Faulted(PermissionRevoked)`, listing and grabbing refused | Pass: approved in 6.6 s; restored in 52 ms; 3 grants removed → `PermissionRevoked` | Pass: approved in 7.5 s; restored in 50 ms; 1 grant removed → `PermissionRevoked` | n/a (no portal) |
| 3 | Text Editor excluded, styled with a unique colour (#D21FC8). Control (not excluded) shows the colour; focused → 0 frames; running and visible behind another window → skipped `ExcludedVisible`; closed → resumed; every stored image decrypted and sampled | Pass: control 311,447 px; focused 0 frames (3 skips); behind 0 frames, 3× `ExcludedVisible`; 0 colour pixels | Pass: control 310,903 px; focused 0 frames; behind 0 frames, 3× `ExcludedVisible`; 0 colour pixels | Pass: focused 0 frames; monitor mode 3× `ExcludedVisible`; window mode grabs only the front window (1 frame, editor not in it); 2 stored images, 0 colour pixels |
| 4 | GTK 4 password entry holding a canary: focused → skipped `SecureField`; behind a notes window → frames stored; raw-byte grep (UTF-8 and UTF-16) of the database, WAL, media and a TRACE log | Pass: 3× `SecureField`; canary in 0 of 6 files | Pass: same | Pass: same |
| 5 | Accessibility off (`IsEnabled` and GNOME's `toolkit-accessibility`) → `Degraded(NoAx)`; an OCR-only frame still stored | Pass; app "unknown" (GNOME has no window list) | Pass; app `com.aftersight.ocronly` (window list) | Pass; app `com.aftersight.ocronly` (`_NET_ACTIVE_WINDOW`) |
| 6 | A fake API key drawn as pixels only (no accessible text): Tesseract boxes → region redaction; the key's box is solid in the stored image; Tesseract on the stored image finds no 8-character piece of the key, still reads the invoice line | Pass | Pass | Pass |
| 7 | 10 window switches → app-switch triggers; no `/dev/input` descriptor in the process | Pass: 10 triggers (Alt+Tab) | Pass: 10 triggers (Alt+Tab) | Pass: 10 triggers (`xdotool windowactivate`) |
| 7 | The daemon under strace (`open`, `openat`, `openat2`, all threads) for 5 minutes while switching apps every 10 s | Not run | Pass: 0 opens of `/dev/input/*` or `/dev/uinput` in two runs (10,029 and 42,626 traced calls; 67 triggers, 29 frames stored in the second) | Not run |
| 8 | 30-minute soak, a grab a second (clock window): RSS growth < 20 MiB, no fd growth, PipeWire nodes (`pw-cli ls Node`) back to the start count after teardown | Pass: RSS 154,428 → 164,680 KiB (+10.0 MiB; 156–160 MiB through minute 25, then the rise); fds 71 → 71; nodes 4 before, 6 while sharing, 4 after; 1,791 triggers, 1,341 stored (an unrelated test's windows opened on this desktop for part of the run) | Pass: RSS 145,736 → 139,632 KiB (−6.0 MiB, peak 147,824); fds 59 → 59; nodes 4 before, 6 while sharing, 4 after; 1,789 triggers, 1,721 stored | Pass: RSS 133,944 → 138,100 KiB (+4.1 MiB); fds 32 → 32; 1,789 stored (PipeWire not used) |

Rows 1 and 3–7 (all three desktops) and the GNOME soak ran on the final build. Row 2, the daemon strace and the KDE and X11 soaks ran on the build before the identity and switch fixes below; those fixes do not touch the portal session, input access or memory handling.

Found and fixed during these runs:

- **One switch, several triggers.** KDE sends `window:activate` for both windows of a switch in either order, AT-SPI and the compositor list keyed the same switch differently (bus name vs pid), and same-app focus and title events right after a switch counted again: 35 triggers for 10 switches. On GNOME the shell's Alt+Tab stage holds `active` for about 10 ms between the two apps, and its popup moves focus: 24 triggers. Now: an activation counts only if the frame still holds `active`; pid keys; a 400 ms settle after a switch; the shell's stage clears focus without a trigger and is left out of the scan; focus events count only from the focused app. 10 for 10 on all three.
- **The daemon could not read `/proc/<pid>/exe`.** In the unit's user namespace `readlink` is denied, so app ids fell back to `comm` (cut to 15 bytes). The command line's first word now stands in. Interpreters (`python3`, `java`, `node`, `gjs`) no longer become the app key: two Python apps had been stored as one app with one name. An identity lookup that timed out is no longer cached, so the app is not left as "Unknown app".
- **Accessibility off named no app** (stored as "unknown"). The compositor's focused window (KDE) and `_NET_ACTIVE_WINDOW` (X11) now name it; GNOME has no such list.
- **Refused before any grab left health without a fault**: the listing failed before the refusal was recorded. `ScreenOs::denied()` is checked first: `Faulted(PermissionRevoked)`.
- Not a bug, a limit: two portal sessions in one process hang (`ashpd` binds one D-Bus connection to the first session's runtime). The daemon keeps one for its life; the restore test runs each phase as a child process. KDE and GNOME return the same restore token for a persistent grant rather than rotating it.

Test environment notes: GNOME opens in the overview, where no window has focus (Super leaves it; keep one window open so it does not come back). Qt's accessibility tree, including KDE's portal dialog, needs `org.a11y.Status.IsEnabled` true. Keep the screen from blanking and locking during a soak. The X11 runner sets `GDK_BACKEND=x11`, otherwise GTK 4 finds the Wayland session's `wayland-0` socket and opens its windows there. Tesseract prints "ObjectCache ... LEAK!" when the process exits: the engine's static cache, not a failure.

## Not run

- Ubuntu 24.04 (the primary target), a laptop (battery, suspend during a grab), multiple monitors, HiDPI scaling.
- Chromium and other Chromium browsers on Linux (Firefox is covered by E7, E8).
- Flatpak (portals from inside the sandbox).
- A packaged install (the desktop file comes with P2-27 packaging; E1 used a hand-placed one).
