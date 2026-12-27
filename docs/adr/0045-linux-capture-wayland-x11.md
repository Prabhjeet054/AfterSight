# ADR 0045: Linux capture: xdg-desktop-portal + PipeWire on Wayland, X11 fallback

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0023". Implemented by P2-09 (screen, AT-SPI, OCR, triggers) and P2-10 (audio). P2-09 records the verified portal and PipeWire API versions and the per-compositor results in an "As built" section.

## Context

Linux has two display systems with opposite security models:

- **Wayland** isolates clients: an app cannot read another app's pixels or input. Screen capture goes through `org.freedesktop.portal.ScreenCast`, which shows the user a dialog, then hands back a PipeWire stream of a monitor or a window. With `persist_mode` the portal can return a **restore token** so later sessions skip the dialog. The portal cannot exclude windows from a monitor stream, and on GNOME an app cannot list which other windows are visible.
- **X11** has no isolation. Any client can read any window's pixels (`XGetImage`, XComposite) and observe keyboard input (`XQueryKeymap`, XInput2 raw events). Exclusion is possible to compute (we can see every mapped window) but nothing stops other X clients from doing what we refuse to do.

Text comes from AT-SPI2 (the accessibility bus), which toolkits enable only when accessibility is on. There is no built-in OCR service; Tesseract is the practical local engine.

## Decision

1. `platform.linux.capture_backend = "auto"` picks **portal** on a Wayland session and **x11** on an X11 session; the choice is recorded in `platform_info` and shown in the UI.
2. **Wayland:** ScreenCast portal (via `ashpd`), `SourceType` monitor, cursor hidden, `persist_mode = persistent`. The restore token is stored in `aftersight-secrets` (encrypted), not in settings. One PipeWire stream, paused between grabs; a frame is pulled on each trigger. Portal denial or revocation is `Faulted(PermissionRevoked)` and needs user action to resume.
3. **Exclusion on Wayland:** because the stream cannot exclude windows, skip the capture (`FrameSkipped{ExcludedVisible}`) when the focused app is excluded, and (setting, default on) whenever an excluded app is running with a visible window according to AT-SPI or the compositor's foreign-toplevel info where exposed (KDE). Never capture-then-mask.
4. **X11:** x11rb with XComposite + XShm for the focused window (`_NET_ACTIVE_WINDOW`) by default; root-window capture only in monitor mode with the same skip rule. A one-time notice states that X11 offers no isolation between apps.
5. **Text:** AT-SPI2 over D-Bus (`atspi` on zbus) within the deadline; **never read text of `ROLE_PASSWORD_TEXT`**; browser URLs via the address-bar accessible; private windows detected by markers. Accessibility off → `Degraded(NoAx)` with the gsettings hint; OCR only.
6. **OCR:** Tesseract, with `traineddata` files in the signed model manifest as kind `ocr`, loaded through `VerifiedModelPath`, run on the OCR pool under the governor.
7. **Triggers:** X11 `PropertyNotify` on `_NET_ACTIVE_WINDOW` and `WM_NAME`; on Wayland, AT-SPI focus and activate events; idle via `org.freedesktop.ScreenSaver.GetSessionIdleTime` or the idle-notify protocol. **No `/dev/input`, no evdev or uinput, never the `input` group** ([ADR 0012](0012-no-keystroke-logging.md)).
8. **Audio (P2-10):** PipeWire only (pipewire-pulse is the supported path; PulseAudio-only systems get `Unavailable`). System audio links individual application output nodes instead of the sink monitor: in `always` mode every app except excluded ones and our own; in `meetings_only` only the meeting app.

## Consequences

- On GNOME Wayland we cannot see non-focused visible windows, so the excluded-app rule leans on AT-SPI's view of running apps and errs toward skipping frames.
- Focus tracking on Wayland depends on AT-SPI events; apps without accessibility support produce fewer triggers (PLATFORM_SUPPORT.md).
- X11 users get the same product with a weaker platform: any other X client can already read their screen and keystrokes (T56).
- A stolen restore token lets same-user code start our portal session without a dialog; it is encrypted at rest but same-user code can already capture by other means on X11, and on Wayland would need the token plus the key (T55).

## Alternatives

- **Compositor-specific protocols (wlr-screencopy, KDE's KWin APIs).** Rejected as the default: not available on GNOME and bypass the user-consent dialog the portal provides. May be revisited per compositor.
- **Sink-monitor system audio.** Rejected: mixes every app, including excluded ones.
- **Masking excluded windows on X11, where geometry is known.** Rejected: S2.
- **Requiring X11 for full features.** Rejected: X11 is the less safe platform and is being phased out by major distributions.

## As built (P2-09)

Code: `crates/aftersight-capture-linux` (portable decisions in `backend`, `exclusion`, `atspi_walk`, `browsers`, `text_logic`, `pixels`, `jpeg`; OS calls in `sys/`; the `aftersight-capture` adapters behind the `capture` feature), wired into the daemon by `crates/aftersight-daemon/src/os_linux.rs`. Verified 2026-12-23: unit and conformance tests in Debian containers (aarch64, Rust 1.100); live probes on Fedora 45 (GNOME 51, KDE Plasma 6.8, Sway 1.12) and Xvfb + openbox; the real daemon end to end on Plasma (portal) and on X11 under the unit's sandbox. Live tests (`tests/live_linux.rs`, items 1 to 8 of the run sheet) passed on 2026-12-25 on GNOME 51 and Plasma 6.6 (Wayland, portal) and Xvfb + openbox (X11), including 30-minute soaks. Results: [testing/linux-capture.md](../testing/linux-capture.md).

### APIs checked against their documentation

- **`org.freedesktop.portal.ScreenCast` version 5/6** (flatpak.github.io/xdg-desktop-portal): `SelectSources` with `types` = MONITOR (1), `multiple` = true, `cursor_mode` = Hidden (1), `persist_mode` = 2 (persistent until revoked), `restore_token` from the last `Start`. A restore token is **single-use**: every `Start` returns a new one, stored at once. `Start` answers through a `Request` whose `Response` 1 means the user cancelled; the `Session::Closed` signal means the portal or the desktop ended it. Each stream carries a PipeWire node id and, on version 6, `pipewire-serial`, which we prefer as `target.object`. `OpenPipeWireRemote` gives the fd. Desktops may return no token (xdg-desktop-portal-wlr 0.9 does not), so those ask again each start (`portal_asks_each_start` notice).
- **PipeWire 1.6** (docs.pipewire.org, `pw_stream`): one stream per shared monitor, flags `AUTOCONNECT | MAP_BUFFERS | INACTIVE | DONT_RECONNECT`, EnumFormat offering BGRx (preferred), BGRA, RGBx, RGBA, xRGB and xBGR, any size. The stream stays **inactive** (paused) between grabs; a grab activates it, takes the first non-empty buffer and deactivates it. A chunk flagged `CORRUPTED` or empty is skipped, and up to two all-zero buffers right after activation (wlroots sends one) are skipped while the stream stays active.
- **AT-SPI2** (`org.a11y.Bus`, `org.a11y.atspi.*`): the registry's applications, `Accessible.GetState` (`Active`, `Showing`, `Iconified`, `Focused`), roles, `Text.GetText`, `Component.GetExtents`, events `window:activate`, `window:deactivate`, `object:state-changed:focused` and `:active`. No keyboard listener of any kind (ADR 0012).
- **Idle:** `org.gnome.Mutter.IdleMonitor.GetIdletime`, then `org.freedesktop.ScreenSaver.GetSessionIdleTime`, then the Wayland `ext-idle-notify-v1` protocol (staging), then X11 `MIT-SCREEN-SAVER` on X11. KDE answers `GetSessionIdleTime` with "not supported" on Wayland, so KDE uses ext-idle-notify (60 s threshold: away or present, never key events).
- **Compositor window lists:** `zwlr_foreign_toplevel_manager_v1` (v3, wlroots: app id, title, activated, minimized; no pids) and `org_kde_plasma_window_management` (v16, KDE: pid, app id, title, active, minimized; offered to ordinary clients by Plasma 6.8). GNOME offers neither.

### Crates

| Purpose | Crate | Version | Note |
| --- | --- | --- | --- |
| Portal | `ashpd` | 0.14.3 | zbus 6 |
| Accessibility | `atspi` (+ `-proxies`, `-connection`) | 0.30.0 / 0.14.0 | zbus 5. The tree carries **two zbus versions** (5.19 for atspi and our own AT-SPI calls via the `zbus5` alias, 6.8 for ashpd and oo7) until atspi moves to zbus 6. |
| Stream | `pipewire`, `libspa` | 0.10.1 | links `libpipewire-0.3` |
| X11 | `x11rb` | 0.14.0 | pure Rust (`composite`, `shm`, `randr`, `screensaver`) |
| OCR | `tesseract-plumbing` | 0.11.1 | links `libtesseract` 5 and `libleptonica`; `TessBaseAPIInit1` from bytes (`tesseract_5_2`) |
| Wayland | `wayland-client` 0.31.15, `wayland-protocols` 0.32.13, `-plasma`/`-wlr` 0.3.12 | | pure Rust |
| Backfill JPEG | `zune-jpeg` | 0.5.17 | default features off: no SIMD, `forbid(unsafe_code)` |

`leptess` and `tesseract-rs` were the named options: `tesseract-plumbing` is the maintained layer both build on, and it is the only one that initialises from a byte buffer, so the language data comes from the verified file and nothing else (no `TESSDATA_PREFIX`, no search path).

### Decisions made while building

- **Backend selection** (`backend::select`): `XDG_SESSION_TYPE` first, then `WAYLAND_DISPLAY`, then `DISPLAY`. A Wayland socket always wins over `DISPLAY` (Xwayland), because X11 calls there would see only Xwayland clients. `x11` chosen in a Wayland session is refused (`x11_on_wayland` notice), not run with gaps. No session at all is `no_graphical_session` with the `systemctl --user import-environment` hint. The backend is recorded in `platform_info` (a new row only when the OS, its version, the backend or the key store changed) and shown in health (`platform`), `aftersight status` and the app's Status screen.
- **Portal lifecycle** (`sys/portal.rs`): one process-wide session shared by the pipeline and the onboarding test capture. It starts when capture is on, or when the user asks for the screen grant in onboarding; never on its own otherwise. The restore token lives in `secrets.db` as `portal.screencast.restore_token`. Cancel, `Closed`, the node's `global_remove` in the registry, or a stream error is **Denied**: sticky, `Faulted(PermissionRevoked)` in health until the user asks again (onboarding's Allow, or "Share the screen again" on the Status screen) and resumes. A missing or broken portal is **Failed** and is retried with backoff (5 s doubling to 5 min). Found live: a paused stream whose node is removed just stays paused, so the registry listener, not the stream state, is the reliable revocation signal; and the portal frontend caches its backends' properties, so after a backend restart it reports no source types until the frontend restarts (the backoff recovers without the user).
- **Wayland exclusion** (`exclusion::wayland_refusal`), with `AppsView{focused, maybe_focused, visible, coverage, running, private_visible}`:
  1. the focused app (or any of several apps that each claim focus) is excluded → skip (`excluded`);
  2. an excluded app is running (`/proc`) where the coverage cannot see its windows, and focus is unknown → skip, whatever the setting;
  3. with `platform.linux.skip_while_excluded_visible` (default on): a private browser window is visible, or an excluded app has a visible window, or an excluded app runs unseen → skip (`excluded_visible`).
  Coverage is `All` with a compositor window list (KDE, wlroots) and `Observed` (the apps registered on the accessibility bus) otherwise. **On GNOME we cannot see non-focused visible windows of apps without accessibility support**: with the default, a running excluded app that AT-SPI cannot see blocks capture (`wayland_limited_visibility` notice); with the setting off only the focused app is checked. Never capture-then-mask.
- **Host app registration:** before the first portal call the daemon calls `org.freedesktop.host.portal.Registry.Register("com.aftersight.app")` (version 1, once per connection; ashpd's `register_host_app`), so the portal names us in its dialog ("Aftersight wants to share your screen" on GNOME, "Choose screens to share with Aftersight" on KDE; checked on GNOME 51 and Plasma 6.6) and keys the restore token by our id. It needs a `com.aftersight.app.desktop` file in an XDG applications folder; without one the portal falls back to the unnamed wording. Because the token is keyed by app id, a token issued before registration (P2-09 builds) does not match: the dialog shows once more after this upgrade. A failed or slow (> 800 ms) registration is logged and capture goes on unnamed.
- **Focus on KDE:** Plasma's on-screen keyboard frame always claims `Active`, so several frames can be active at once. The compositor's focused pid settles it; without one, every claimant counts as focused for rule 1. When no frame on the accessibility bus has focus (an X11 window, an app without accessibility) the compositor's focused window (app id, title, pid) names the app and the title, and OCR reads the text; private-window title markers are checked on that title too.
- **GNOME's `mutter-x11-frames`:** Mutter draws Xwayland title bars in a helper process that registers on AT-SPI and claims `Active` for every X11 window. It is not an app (`model::FRAME_HELPERS`): its frames never count as focus or as visible. With no compositor window list on GNOME, an X11 window there is stored as "Unknown app" (id `unknown`, no title) with OCR text: a frame needs an app id to be stored, and none is known.
- **X11** (`sys/x11.rs`): `platform.linux.capture_mode = "window"` (default) grabs `_NET_ACTIVE_WINDOW` by id through XComposite (redirect automatic, so covered windows read correctly) + XShm; `monitor` grabs the root per RandR monitor and is refused while an excluded, private or own window intersects it. Triggers: `PropertyNotify` on the root's `_NET_ACTIVE_WINDOW` and the active window's `_NET_WM_NAME`/`WM_NAME`; idle: `MIT-SCREEN-SAVER`. Nothing from XInput, XRecord or `QueryKeymap`. The systemd unit binds `/tmp/.X11-unix` read-only into its private `/tmp` (`BindReadOnlyPaths=-`), because not every X server also listens on the abstract socket. The `x11_no_isolation` notice is in health whenever X11 runs; the app shows it once as a banner on the first start on X11 (`new_backend`) and always on the Status screen.
- **Accessibility detection:** at-spi2-core 2.62 does not mirror GNOME's `toolkit-accessibility` key into `org.a11y.Status.IsEnabled`, so accessibility counts as on when `IsEnabled` is true or the portal `Settings.ReadOne("org.gnome.desktop.interface", "toolkit-accessibility")` is true. Off → `Degraded(NoAx)` with the gsettings / KDE guidance; OCR only. GTK 4 apps register on the bus either way.
- **Text** (`sys/atspi.rs`, `atspi_walk`): breadth-first walk of the focused frame within the deadline, text only from roles that hold user text, never from `PASSWORD_TEXT` (the fetcher never asks such a node for text; its label may be read); a focused password field leaves the read with no text and no URL and the frame is skipped (`secure_field`). Browser URL from the address-bar accessible per `data/browsers.json`; private windows from title markers and accessible names. Extents are used only on X11 (Wayland gives window-relative or no coordinates). Accessibility off is not an error: the read returns no text and OCR runs. A read that runs out of time returns what it has, marked truncated, rather than failing the frame; the daemon's accessibility budget is 800 ms on Linux (300 ms elsewhere), because AT-SPI costs a D-Bus round trip per property and a browser window takes about 500 ms. Firefox 162's address bar is a combo box whose text is the URL; it is matched by its name ("Search with Google or enter address", "Search or enter address") or the `urlbar-input` id, and only from showing nodes, so a background tab's document never supplies the URL.
- **OCR** (`sys/tesseract.rs`): model `tesseract-eng` (kind `ocr`, `eng.traineddata` from `tessdata_fast`, pinned commit, Apache-2.0) in the signed manifest; the daemon opens it with `ModelStore::open` (a `VerifiedModelPath`, kind checked) and loads the bytes (at most 64 MiB) with OEM LSTM-only, page segmentation auto, 96 dpi; a pool of two engines; word boxes from TSV. Loaded lazily and looked for again each minute while missing, so a later install needs no restart. Missing → `Degraded(NoOcrLanguage)`. Runs through the pipeline's OCR stage under the governor.
- **App identity** (`sys/procs.rs`): ids are the cgroup scope's desktop id, the executable's file name, `comm`, then the accessibility or window-list name; the first is the key stored with each frame. Found in the live pass (2026-12-25): inside the daemon's unit (a user namespace, from `PrivateTmp`) `readlink /proc/<pid>/exe` is denied, so the daemon never had executable names, only `comm` (cut to 15 bytes: `gnome-text-edit`). The first word of `/proc/<pid>/cmdline` stands in when `exe` cannot be read. An interpreter (`python3`, `java`, `node`, `gjs`, ...) is no app: when there is no scope id its name goes after the app's own name, otherwise every Python app started from a terminal is stored as one app. An identity lookup that times out is not cached, so it is asked again instead of staying "Unknown app".
- **Switch events** (`sys/atspi.rs`, `text_logic`): one switch should be one trigger. KDE sends `window:activate` for both windows of a switch in either order, so an activation counts only if the frame still holds `active`. The key of an activation is the pid where known, the same key the compositor's window list and X11 use. Same-app activation, focus and title events within 400 ms of a switch belong to it (`SWITCH_SETTLE_MS`). GNOME's shell stage (`gnome-shell`, the Alt+Tab popup and the overview; `model::DESKTOP_SHELLS`) holds `active` for about 10 ms on every switch: it clears focus without a trigger and is left out of the scan. Focus-change events count only from the focused app. Measured live: 10 triggers for 10 switches on KDE, GNOME and X11.
- **X11 focus hint:** on X11 the focused window (`_NET_ACTIVE_WINDOW`: app, title, pid) is the hub's compositor hint (`sys::x11::focus_hint`), so with accessibility off the app is still named and several `active` frames are settled.
- **Refused before any grab:** a portal session that was refused or closed while no grab ran made the listing fail before `Denied` was seen, so health stayed without a fault. `ScreenOs::denied()` is checked first in listing and grabbing; it is the same sticky `Faulted(PermissionRevoked)`.
- **One portal session per process:** `ashpd` keeps one process-wide D-Bus connection bound to the runtime of the first session, so a second `PortalScreen` in the same process hangs. The daemon keeps one for its life. The live restore test runs each phase as a child process.
- **Governor sources** (`sys/governor.rs`): `CLOCK_PROCESS_CPUTIME_ID` for CPU time; `setpriority` on the calling thread (nice 10 utility, 19 background).
- **Linux libraries:** the daemon links `libpipewire-0.3`, `libtesseract` 5 and `libleptonica`, so packages are built per distribution and depend on them. The soname differs (`libtesseract.so.5` on Debian/Ubuntu, `libtesseract.so.5.5` on Fedora): a binary built on one does not start on the other.
- **Settings (schema 4):** `platform.linux.capture_mode` and `platform.linux.skip_while_excluded_visible`; the 3→4 migration adds Linux default exclusions (password managers, keyring and pinentry prompts, polkit agent, settings apps) before the banking placeholder.

### Open

- Packaging must install `/usr/share/applications/com.aftersight.app.desktop` (P2-27); the registration above names us only when that file exists. Tauri's Linux bundles are not configured yet (macOS `app`/`dmg` only).
- `target-lexicon` (Apache-2.0 WITH LLVM-exception), a build-time dependency of `system-deps` for `libspa`/`pipewire`, is allowed by a scoped exception in `deny.toml`.
- The new Linux crates are exempted, not audited, in `supply-chain/` (`cargo vet regenerate exemptions`, 2026-12-24; see `docs/SUPPLY_CHAIN.md`); audits replace the exemptions over time.
- The model manifest with `tesseract-eng` must be re-signed by the maintainer (`sign-models` workflow) before any model installs again.
- Linux audio is built; see "As built (P2-10)" below. The desktop app on Linux (tray, passphrase prompt) is not built yet.

## As built (P2-10)

`aftersight-audio-linux` implements the shared engine's `MicPlatform`, `SystemPlatform` and `MeetingPlatform` on PipeWire. It has no unsafe code and adds no new crate: `pipewire` 0.10 was already in the tree for screen capture. The run sheet and results are in [docs/testing/linux-audio.md](../testing/linux-audio.md).

### Layout

- `model.rs`: the plain graph model (nodes, ports, links, clients, metadata) and the `AudioOs` trait between the adapters and PipeWire, so the rules and adapters run in tests against a fake graph.
- `rules.rs`: every decision as pure functions over a graph snapshot: the default source, device ids, app ids, which nodes to link, the system plan, meeting signals and server availability.
- `mix.rs`: the pre-allocated downmixer.
- `adapters.rs`: `LinuxMicrophone`, `LinuxSystemAudio`, `LinuxMeetingPlatform`.
- `sys/`: the one PipeWire thread (`graph.rs`: registry, metadata, streams, links, reconnect) and the `/proc` scan (`procs.rs`).

### PipeWire use (docs.pipewire.org, PipeWire 1.6)

- **One connection, one thread.** It holds a registry listener and keeps the whole graph: nodes with their `info` (for the running state), ports, links, clients, devices (for `device.serial`), and the `default` and `settings` metadata objects. The thread reports ready only after two core sync round trips, so the first snapshot already holds every global. When the connection is lost (EPIPE), it reconnects with a backoff that starts at 1 s and doubles up to 30 s.
- **Microphone:** a `pw_stream` with `AUTOCONNECT | MAP_BUFFERS | RT_PROCESS | DONT_RECONNECT`, `target.object` set to the source's `node.name`, and `node.dont-fallback`, so it never moves to another device without us knowing. Format: F32LE mono at 48 kHz (PipeWire converts). The RT callback copies into the SPSC ring only. The default source comes from `default.audio.source` in the `default` metadata object (a JSON `{"name": …}`), or from the only `Audio/Source` when no default is set. A metadata change wakes the supervisor, and its single-fire guard does the restart. `uid_hash` is SHA-256 of `node.name` + U+001F + `device.serial` when the device has one.
- **System audio, per app.** We never link the sink monitor. A capture stream with `node.autoconnect = false` (F32LE stereo, FL/FR, at the graph rate from the `settings` metadata) is linked port by port to each chosen `Stream/Output/Audio` node. A mono app is linked to both channels. PipeWire's port mixer sums the links on each input port inside our process. The RT callback downmixes to mono into a pre-allocated buffer (8192 frames), turns NaN into 0, clamps to ±1 and pushes to the ring. No allocation, lock or log happens on the RT thread.
- **App identity:** `pipewire.access.portal.app_id`, then `application.process.binary`, then `application.name`, then the client's same properties, then the desktop id from the process's cgroup (`app-<id>-<n>.scope`, the same parser as screen capture). Ids are compared lowercased. Our own nodes are skipped by pid, by the `aftersight` node-name prefix, and by `OWN_APP_IDS`.
- **Live linking.** `SystemPlatform::plan()` pushes a `LinkPolicy` to the PipeWire thread: `Only(ids)` for `meetings_only`, `GlobalExcluding(ids)` for `always`. The thread reconciles links on every registry event: new app nodes are linked and removed ones unlinked, with no stream restart. Plans are stable per scope, so the supervisor's "plan changed" restart fires only when the scope changes. A `meetings_only` plan is `None` (no capture) while no meeting app has a process or a stream.
- **Close order:** our links are destroyed, then the stream is disconnected and dropped, then a core sync. The close replies only when the sync's `done` arrives, so the node is gone from the graph before `stop` returns. The deadline is 2 s; a stream not closed within 5 s is reported as abandoned.

### Decisions made while building

- **Lock and pause destroy both streams** (the engine's `must_pause` is false). The live test checks with `pw-cli ls Node` that the nodes are gone. On GNOME 51.2 (Fedora 45) the top-bar microphone indicator was on while our microphone stream ran and went off within one screenshot interval of `stop`. The system-audio capture stream is also a `Stream/Input/Audio` node, so **GNOME shows the microphone indicator while system audio is captured, even with no microphone in use.** That is GNOME's own behaviour and errs toward telling the user. We keep it and document it; there is no way to opt out of it from a client. The lock screen shows the indicator too: in the P2-10 testing run it was off 2 s after the lock, while a control recorder kept it on. Our nodes left the graph 467 ms after `LockedHint`. GNOME Shell locks only in a GDM session.
- **PulseAudio-only systems:** connecting fails, and `$XDG_RUNTIME_DIR/pulse/native` exists, so the server is `PulseAudioOnly`. Both streams are `Unavailable(NoPipeWire { pulseaudio: true })`, with guidance to install pipewire-pulse and WirePlumber. With no server at all the guidance is different. The daemon maps both to `Degraded(no_audio_server)`, and the doctor's check names the fix. The PipeWire thread keeps retrying, so audio recovers without a restart once PipeWire runs.
- **Microphone permission:** Linux has no per-app microphone permission outside Flatpak, so `MicPermission` is `Authorized` and `detects_denial` is false. A refused link or stream inside Flatpak gives `Faulted(PermissionDenied)`.
- **Meeting signals:** known apps come from `meeting_apps.txt`, by process binary or Flatpak app id, from running processes and from audio nodes. The data file now lists Zoom, Teams for Linux, Slack, Discord and the Linux browser binaries and Flatpak ids. Browser hosts come from the AT-SPI URL reader (P2-09). "Mic in use by others" means another client's `Stream/Input/Audio` node is running and linked to the default source; our own nodes don't count. Wayland gives no frontmost app and no window list, so those signals are empty.
- **Logs** never contain node names, device names or app ids; counters and states only.

### Flatpak

There is no audio portal. Inside Flatpak (detected by `/.flatpak-info`) access goes through the PipeWire socket that the sandbox permits, and WirePlumber's access rules decide what the client sees. Limits:

- the manifest must grant `--filesystem=xdg-run/pipewire-0` (`--socket=pulseaudio` alone gives only the pulse protocol);
- WirePlumber may hide other apps' nodes from a sandboxed client, so per-app capture may see nothing;
- a refused link is detected only when one is attempted (EPERM or EACCES). It sets a sticky flag, and system audio becomes `Unavailable(AppAudioRefused)` with guidance, while the microphone keeps running;
- the Flatpak build has not been made or run yet (P2-30).

### Inference backends (item 5)

- whisper.cpp: CPU by default, with `vulkan` and `cuda` daemon features; each falls back to the CPU at run time.
- ONNX Runtime: CPU. `onnx-cuda` (off by default) adds the CUDA execution provider before the CPU for Parakeet, diarization and embeddings (`aftersight_models::gpu_then_cpu`, `has_cuda`).
- RTF on the Fedora VM (aarch64, 4 vCPU, no GPU; full table in [PERF_BUDGET](../PERF_BUDGET.md#linux-inference-backends)):

| Backend | `whisper-small` RTF |
| --- | --- |
| CPU, shipped baseline build | 1.354 |
| CPU, `GGML_NATIVE=ON` | 0.765 |
| Vulkan on llvmpipe | 0.989 |
| `parakeet-tdt-0.6b-v3` (ONNX CPU) | 0.026 |

- **Deviation from the CPU rule (RTF under 0.5): recorded, decision open.** The miss is on a virtual machine, which is not the reference class. Decide after a run on an x86_64 reference laptop. The options:
  - keep `whisper-small`, if x86_64 with AVX2 meets 0.5;
  - pick Parakeet as the default on Linux, since it met the rule here with lower WER;
  - for aarch64 packages, raise the baseline with `GGML_CPU_ARM_ARCH`, at the cost of older ARM boards.

### Open

- No real PulseAudio-only machine was tested. The probe was run with `PIPEWIRE_REMOTE` pointed at a missing socket, with and without a pulse socket.
- No real microphone, Bluetooth device or USB hot-plug was tested. The P2-10 testing run simulated them: an `snd-aloop` kernel card was unbound and rebound as a USB unplug, and a `pw-loopback` source sat at headset priority. Over 12 changes, at most one restart per device per 10 s held.
- A real Google Meet call (testing item 7) was not run. The test, `aftersight-daemon/tests/live_linux_meeting.rs`, needs a Google account and a second participant.
- The full daemon audio path with real models was not run on Linux; the daemon's Linux wiring is covered by unit tests and lints.
- CUDA (whisper.cpp and ONNX Runtime) was not run: no NVIDIA machine.
- Flatpak build and in-sandbox conformance: P2-30.
