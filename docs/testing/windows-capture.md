# Windows capture

This is the run sheet for `aftersight-capture-windows` (P2-06): Windows.Graphics.Capture, UI Automation, Windows OCR and the `WinEvent` triggers. The design and the verified API list are in [ADR 0044 "As built"](../adr/0044-windows-capture-api.md#as-built-p2-06).

**Status: not run on Windows yet. There are no numbers.** The code and these tests were written on macOS, and no Windows machine was available. What has run:

- `cargo check --target x86_64-pc-windows-msvc --all-targets --features capture -p aftersight-capture-windows`, through cargo-xwin, is clean. It type-checks the OS layer, the live tests, the fixture window and the probe, but runs nothing. Clippy for the Windows target does not run from macOS (cargo-xwin plus clippy fails with E0461), so the first Windows CI run is the first lint of the Windows-only code.
- On macOS, `cargo test -p aftersight-capture-windows` runs the portable logic (exclusion, the UI Automation walk with the password rule, browser rules, pixels, OCR boxes, idle ticks), the four adapters against a fake OS through the capture conformance suite, and `tests/no_input_hooks.rs` (item 7, code inspection).
- The `rust (windows-2022)` CI job runs the OS layer's unit tests (`--lib`). Those tests accept the answers a desktop-less runner gives, so they show that the calls are wired up, not that capture works.

The sheet has three parts:

- **Live tests, items 1 to 8.** Automated `#[ignore]` tests in `tests/live_windows.rs`, one per item. Each test prints a `RESULT` line with the numbers that go in the results table.
- **Probe checks, P1 to P9.** Manual checks through `examples/capture_probe.rs`, for what a test cannot judge: the yellow border, Settings pages, other browsers, timings, and the daemon end to end.
- **Results.** One table for each part. Every cell says "Not run" until someone runs this sheet on a real machine.

## Machines

- **For item 6:** a display set to 150 % (Settings > System > Display > Scale).
- **For item 8:** the Graphics Tools optional feature.
- **Primary:** Windows 11 23H2 or later, x64, with a GPU driver. Use a signed-in desktop session, not RDP (RDP pauses capture by default).
- **Optional:** a Windows 10 22H2 VM. WGC also works on WARP (software rendering).
- **Installed:** Edge, Chrome, Brave, Firefox, KeePassXC (or 1Password or Bitwarden), Notepad.
- **For P5:** a second monitor, or a VM with two displays.
- **Tools:** Rust 1.100 (MSVC), Git, and [Accessibility Insights for Windows](https://accessibilityinsights.io/docs/windows/overview/) or `inspect.exe` from the Windows SDK.

## The daemon on Windows

The daemon now builds for Windows and runs the same boot as on macOS, with the Windows parts in `crates/aftersight-daemon/src/os_win.rs` (ADR 0044, "Daemon wiring"). It has been type-checked from macOS, never run. The live tests and P1 to P8 check the OS layer; P9 checks the whole pipeline through the daemon. The rules that combine the OS layer's answers are also checked by `tests/conformance.rs` on every CI leg.

## Live tests (items 1 to 8)

Run them in a signed-in desktop session, as the user and not elevated. Keep the screen still: close or minimize other windows, and close every Notepad window (item 2 opens its own, and kills it afterwards). Run one test at a time, because several tests steal the foreground:

```powershell
cargo test -p aftersight-capture-windows --test live_windows -- --ignored --test-threads=1 --nocapture
# one item:
cargo test -p aftersight-capture-windows --test live_windows t6_ -- --ignored --nocapture
```

`cargo test` also builds `examples/capture_fixture.rs`, the window most tests drive: a per-monitor-DPI-aware Win32 window with a solid-colour client area. It can add a plain edit control (`--text`) and an `ES_PASSWORD` edit (`--password`). With `--affinity` it sets `WDA_EXCLUDEFROMCAPTURE`, as the desktop app does. Each test runs the real adapters and the real pipeline, and stores into a real encrypted database in a temp folder. Item 6 decrypts and decodes a stored image the way the API does.

| # | Test | Setup | Pass |
|---|---|---|---|
| 1 | `t1_capture_conformance_suite` | A display; an OCR language | The `aftersight-capture` conformance suite passes against the real OS. It runs `screen_source` in window mode and in monitor mode, `text_source`, `text_source_secure_field` with a focused `ES_PASSWORD` canary, `ocr_engine`, `trigger_source` and `privacy_gate`. |
| 2 | `t2_excluded_apps_yield_no_frame` | A primary display of 1600x700 or more | (a) Window mode, the excluded fixture focused: no frame, and an exclusion skip. (b) Window mode, Notepad excluded as `notepad.exe` and focused: no frame. (c) Monitor mode, nothing excluded: control frame stored, more than 10,000 px of the fixture colour `#13579B` in the decrypted image. (d) Monitor mode, the fixture excluded and visible behind Notepad: 0 frames from 5 triggers, and 5 `ExcludedVisible` skips. |
| 3 | `t3_own_windows_are_absent_from_monitor_captures` | As item 2 | Over 5 monitor grabs, fewer than 500 px of the `WDA_EXCLUDEFROMCAPTURE` window's magenta (the window is more than 300,000 px). The control window's green covers more than half of its area every time. |
| 4 | `t4_password_canary_never_stored` | An OCR language | Password box focused: 0 frames from 3 triggers, 3 `SecureField` skips. User name box focused: a frame is stored with the UIA text. A random canary (`hunter2-canary-…`) appears nowhere: not in `frame_text`, not in OCR of the stored image. A raw-byte grep (UTF-8 and UTF-16LE) of every file under the data folder (database, `-wal`, `-shm`, media) and of the test's TRACE-level log file finds no hits. |
| 5 | `t5_private_browser_windows_are_skipped` | Edge and Chrome installed; network access to example.org | Each browser runs with a fresh profile. InPrivate and Incognito: no frame, and a `PrivateWindow` skip. A normal window: one frame with `url` starting `https://example.org`. |
| 6 | `t6_redaction_boxes_at_150_percent` | The primary display at **150 %** (144 DPI), the others at 100 % if there are any | The fixture shows a random `sk_live_…` key in 40 px Consolas. The frame has at least one redaction and its text omits the key. In the decrypted image, more than 95 % of the key's edit area (inset 6 px) is the black fill. The background band above it is more than 90 % background colour, so the box is not offset. Windows OCR of the stored image does not return the key or its last 10 characters. |
| 7 | `t7_ten_app_switches_about_ten_triggers` | — | 10 foreground switches between two fixture processes give 8 to 12 `AppSwitch` triggers and no `Idle` triggers. That keyboard and mouse hooks are absent is checked from the source by `tests/no_input_hooks.rs`, which runs on every leg: no `SetWindowsHookEx`, `WH_KEYBOARD(_LL)`, `WH_MOUSE(_LL)`, raw input or key-state reads in the crate or in the daemon's `os_win.rs`. The triggers use out-of-context `SetWinEventHook`. |
| 8 | `t8_soak_two_thousand_captures` | **Graphics Tools** optional feature (Settings > System > Optional features), for the D3D11 debug layer; 30 minutes | 2,000 captures (after a 100-capture warm-up), one about every 0.9 s. Working set grows less than 20 MB. Handles grow by 64 or fewer and GDI objects by 16 or fewer. The live D3D11 object count from `ReportLiveDeviceObjects` does not grow. Each new live object is printed. |

How the tests get the foreground: `SetForegroundWindow` is honoured only for the process that received the last input, so the test sends a lone Alt press first. If a test panics with "could not be brought to the foreground", click the test's console window and run it again.

Knobs: `AFTERSIGHT_FIXTURE_EXE` (path to the fixture, when the tests run from a copied binary), `AFTERSIGHT_SOAK_CAPTURES` and `AFTERSIGHT_SOAK_INTERVAL_MS` (item 8). The soak device is built with `WinScreen::with_debug_layer`, a test-only constructor, and `live_d3d_objects()` reads the report back through `ID3D11InfoQueue`.

Deviations from the original brief, and why:

- **Item 2.** Exclusions match an app id: the lowercase image name (`notepad.exe`). There is no AppUserModelID form, so packaged Notepad is excluded by its image name. Notepad cannot be painted one solid colour, so the colour sample uses the fixture window. It is excluded the same way, as `capture_fixture.exe`.
- **Item 4.** The fixture is plain Win32, not WinForms or WPF. Its `ES_PASSWORD` edit is the control that WinForms creates for `TextBox.UseSystemPasswordChar`. UI Automation reports `IsPassword = true` for it, as it does for a WPF `PasswordBox`, and that property is all the walk checks. Item P6 adds a real browser password field. "Logs" here means the test process's own tracing at TRACE with no redaction layer; the daemon's log folder is checked in P9.
- **Item 7.** No public API lists the hooks installed in a session, so the absence of a keyboard hook is proven by code inspection. As an optional extra on the live machine, run a hook viewer from the Sysinternals family while the daemon runs, and record what it shows.

## Probe checks (P1 to P9)

Every probe command below is:

```powershell
cargo run -q -p aftersight-capture-windows --example capture_probe -- <command>
```

### P1. Unit tests on a real desktop

```powershell
cargo test -p aftersight-capture-windows --lib -- --nocapture --test-threads=1
```

Pass: every test passes. `a_monitor_grab_is_capped_or_reports_why_not` must print nothing; on a desktop it grabs. `a_blank_image_reads_nothing_or_reports_a_missing_language` must not print "no OCR language" unless P7 is being tested.

### P2. Access and the privacy pages

1. Run `access`. Expect `programmatic: Allowed` or `Unknown`, never `Denied`. Record the `borderless` answer.
2. Run `settings programmatic`, then `settings borderless`. Each opens the matching Settings page on Windows 11. On Windows 10, expect Settings' home page or nothing; record which.
3. Turn off screen capture for desktop apps on that page, if it offers the toggle. Run `access` and `grab window` again. Expect `Denied` and `failed AccessDenied`. Turn it back on.

### P3. Window grab, border and timing

1. Run `grab window 2560 front.ppm` and bring Notepad to the front within 3 s.
2. Expect `ok WxH` with the longest edge at most 2560 and `shown` equal to Notepad's bounds from `windows`. Open `front.ppm`: only Notepad, no overlapping window, no cursor.
3. Watch the screen during the grab and record whether the yellow border flashed. If `borderless=true` was printed, there must be no border.
4. Run `grab window 640`. The longest edge is 640. Record the time; budget: 150 ms p95 for a 4K window on a GPU.
5. Repeat on WARP (the Windows 10 VM without a GPU) and record the time.

### P4. Our own windows are never captured

1. Start the desktop app (`apps/desktop`, `bun run tauri dev`), which calls `set_content_protected(true)`.
2. Run `grab monitor <id> 2560 mon.ppm` with the app window on that monitor. The app window is black or missing in `mon.ppm`.
3. Take a Snipping Tool screenshot too: the window is excluded from other apps' captures as well.

### P5. Monitor mode exclusion (the decision inputs)

1. Open KeePassXC on monitor 1, partly covered by Notepad. Run `windows`. Expect a `keepassxc.exe` row with `on_screen=true` and a rect that intersects monitor 1's rect.
2. Move KeePassXC to another virtual desktop (Win+Ctrl+D). Run `windows`. The row shows `cloaked=true`.
3. Minimize it. The row shows `minimized=true`.
4. Drag it across the monitor edge. Its rect intersects both monitors.

Pass: every row matches what is on screen. Together with `monitor_mode_refuses_any_monitor_with_an_excluded_window_before_and_after_the_grab`, this proves a monitor holding an excluded window is refused before anything is grabbed.

### P6. UI Automation: text, passwords, URLs, private windows

Run `uia 60` and switch between the windows below. The probe prints counts, never text.

| Window | Expect |
|---|---|
| Notepad with a few lines | `entries` > 0, `url=None`, `secure=false` |
| Edge, Chrome, Brave, Firefox on `https://example.org` | `url=Some("https://example.org/")` in each. Record the browser versions. |
| Edge InPrivate, Chrome Incognito, Brave Private, Firefox Private Browsing | `private=true` in each |
| A sign-in page with the cursor in the password box (type `hunter2-canary`) | `secure=true`, `entries=0`, `url=None` |
| The same page with the cursor in the user name box | `secure=false`, `entries` > 0. The password box's value is still never read: the walk skips the value of every password element (`a_password_value_is_never_read_and_a_focused_one_empties_the_snapshot`). |
| A large page (a long Wikipedia article) | `took` below 250 ms. Record `truncated`. |

When a URL or private marker is missed, find the address bar or the badge in Accessibility Insights. Record its ControlType, Name and AutomationId, fix `data/browsers.json`, and add the browser version to that file's comment.

### P7. OCR

1. Run `grab window 2560 text.ppm` on a window with clear text, then `ocr text.ppm`. Expect the lines, each with words.
2. Remove the OCR feature of every display language (Settings > Time & language > Language & region > the language > Language options), or sign in as a user whose only language has no OCR pack. Run `ocr text.ppm` again. Expect `failed NoLanguage`. The adapter turns this into `Degraded(NoOcrLanguage)`.

### P8. Triggers

Run `hooks 60` and:

| Action | Expect |
|---|---|
| Alt+Tab between Notepad and Edge | `Foreground { pid }` with a different pid each switch |
| Switch Edge tabs | `ForegroundTitle` (the window's name changed) |
| Type in Notepad | nothing (no keystrokes, no per-control name changes) |
| Minimize Notepad and restore it | `Restored` |
| Stop touching the keyboard and mouse | `input_age_ms` grows by about 5,000 each line; any input resets it |

At the end, `dropped=0`. The hooks are out of context (`WINEVENT_OUTOFCONTEXT`), so no DLL is loaded into other processes, and the probe's own events are skipped.

### P9. The daemon end to end

As the signed-in user, not elevated, in a fresh data folder:

```powershell
cargo build -p aftersight-daemon -p aftersight-cli
$env:AFTERSIGHT_LOG = "info"
.\target\debug\aftersightd.exe     # leave running; Ctrl+C stops it
```

In a second window:

| Step | Expect |
|---|---|
| `aftersight status` | Answers over the named pipe; stopped (disabled) on a first run (capture starts off) |
| Set `enabled = true` under `[capture]` in `%LOCALAPPDATA%\Aftersight\settings.toml`, then restart the daemon | `aftersight status` running; `last_frame_persisted_at` set within a few seconds of switching windows |
| Alt+Tab to KeePassXC (excluded) for 10 s, then back | `aftersight status --json`: `pipeline.skipped.excluded` rises; no frame of it in `aftersight search` |
| `capture_mode = "monitor"` under `[platform.windows]`, KeePassXC visible on the same monitor | `pipeline.skipped.excluded_visible` rises; no frame while it is visible |
| Settings > Privacy & security, turn off screen capture for apps | health `permission_revoked` within a few seconds |
| Turn it back on | `running` again within about 70 s, with no restart |
| Lock the PC (Win+L) for 30 s | `locked` rises; nothing stored while locked |
| Connect over Remote Desktop | `paused` rises (default `pause_on_remote_session = true`); off, frames are stored |
| Sleep and wake | `sleeping` rises around the sleep; frames resume after wake |
| Remove every OCR language (or use a user whose display language has none) | health `no_ocr_language`; frames still stored with UIA text |
| Ctrl+C in the daemon window | clean exit; the next start shows no crash count |
| Sign out with the daemon running | record whether the next start counts an unclean exit (expected: one) |
| The desktop app's onboarding (`pnpm tauri dev`) | Windows wording; "Open Settings" opens the privacy page; the test capture stores a frame |

## Results

### Live tests

Fill in each row's Numbers column with the test's `RESULT` line.

| # | Check | Windows 11 | Numbers | Notes |
|---|---|---|---|---|
| 1 | Conformance suite on the real OS | Not run | — | |
| 2 | Exclusion: window mode no frame; monitor mode `ExcludedVisible` | Not run | — | |
| 3 | Own windows absent from monitor captures | Not run | — | |
| 4 | Password canary never in text, DB, WAL, logs | Not run | — | |
| 5 | InPrivate / Incognito skipped; normal stored with URL | Not run | — | |
| 6 | Redaction boxes at 150 % land on the key | Not run | — | |
| 7 | 10 app switches → about 10 triggers; no input hooks | Not run (source check passes on macOS) | — | |
| 8 | Soak: 2,000 captures, RSS < 20 MB, no D3D leaks | Not run | — | |

### Probe checks

| # | Check | Windows 11 | Windows 10 22H2 | Notes |
|---|---|---|---|---|
| P1 | Unit tests on a desktop | Not run | Not run | |
| P2 | Access, privacy pages, denial | Not run | Not run | |
| P3 | Window grab, border, timing | Not run | Not run | |
| P4 | Own windows excluded (desktop app, Snipping Tool) | Not run | Not run | |
| P5 | Monitor-mode exclusion inputs | Not run | Not run | |
| P6 | UIA text, passwords, URLs, private | Not run | Not run | |
| P7 | OCR and a missing language | Not run | Not run | |
| P8 | Triggers and idle | Not run | Not run | |
| P9 | Daemon end to end | Not run | Not run | |
