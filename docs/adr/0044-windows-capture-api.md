# ADR 0044: Windows capture: Windows.Graphics.Capture, per-window by default

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0022". Implemented by P2-06 (screen, UI Automation, OCR, triggers) and P2-07 (audio). P2-06 and P2-07 record the verified API names, the minimum Windows builds, and the measured behaviour in an "As built" section.

## Context

Windows offers several capture APIs: GDI `BitBlt`, the DXGI Desktop Duplication API, and Windows.Graphics.Capture (WGC). Only WGC can capture a single window by handle without capturing what overlaps it, is supported for packaged and unpackaged desktop apps, and is the API Microsoft recommends today. WGC shows a yellow border around the captured item unless the app requests borderless capture, which Windows 11 allows with a user-granted access request.

Exclusion is the hard part. On macOS, `SCContentFilter` removes excluded apps before pixels are copied ([ADR 0011](0011-screencapturekit.md)). WGC has no equivalent filter for a monitor capture. The only Windows mechanism that removes a window from captures is `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`, which a process can set only on its own windows.

## Decision

1. **Screen:** WGC with a single-frame grab per trigger (`Direct3D11CaptureFramePool`, take one frame, close the session), GPU downscale to `max_frame_dimension`, copy into the pooled RGBA buffers, a dedicated thread with a 2 s timeout, and the macOS wedge handling.
2. **Default `windows.capture_mode = "window"`:** capture only the foreground window (`GraphicsCaptureItem` for its HWND). Excluded apps are never captured because no capture item is ever created for their windows.
3. **`"monitor"` mode** (opt-in, and idle triggers in that mode): before each grab, enumerate visible top-level windows on that monitor (z-order, DWM cloaked check). If **any** excluded app's window intersects the monitor, **skip** the capture (`FrameSkipped{ExcludedVisible}`). Never capture and then mask (S2).
4. **Our own windows** set `WDA_EXCLUDEFROMCAPTURE`.
5. **Border:** request borderless capture where Windows allows it; otherwise the yellow border is expected behaviour, explained in onboarding.
6. **Text:** UI Automation with a `CacheRequest` (Name, Value, ControlType, IsPassword, BoundingRectangle) over the focused window within the accessibility deadline and node limits. **Never read Value or Text of an element with `IsPassword = true`.** Browser URLs come from the address-bar element via a per-browser data file; InPrivate and Incognito windows are detected and skipped. Per-monitor DPI awareness v2 so redaction boxes map to physical pixels.
7. **OCR:** `Windows.Media.Ocr` with the user's profile languages; a missing language pack is `Degraded(NoOcrLanguage)`.
8. **Triggers:** `SetWinEventHook` for foreground change, name change (debounced 500 ms, foreground only) and minimize end; idle via `GetLastInputInfo`. **No keyboard hook and no raw-input registration** ([ADR 0012](0012-no-keystroke-logging.md)).
9. **Audio (P2-07):** WASAPI shared-mode microphone; system audio via process loopback (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`): include mode for the meeting app's process tree in `meetings_only`, exclude mode for our own tree in `always`. Because exclude mode takes one process tree, per-app exclusions pause system-audio capture while an excluded app has an active render session. Builds without process loopback get system audio `Unavailable`; **never** fall back to endpoint loopback, which would include excluded apps.

## Consequences

- Window mode misses content outside the foreground window (a reference document beside the editor). Monitor mode captures more but skips every frame while an excluded app is visible.
- UI Automation can read other processes' UI by design. We read only the focused window and never password elements; other software on the machine is not bound by that (T53).
- Some Windows 10 builds lack process loopback or borderless capture; PLATFORM_SUPPORT.md lists the minimum builds P2-06/07 verify.

## Alternatives

- **DXGI Desktop Duplication.** Rejected as the default: whole-output only, so exclusion would require capture-then-mask, which S2 forbids. No per-window capture.
- **GDI `BitBlt`/`PrintWindow`.** Rejected: unreliable for GPU-composited windows and slow.
- **Monitor capture with masking of excluded windows.** Rejected: S2 (a mask bug or a race exposes the excluded window).
- **Endpoint loopback for system audio.** Rejected: it includes every app, including excluded ones.

## As built (P2-06)

Crate: `crates/aftersight-capture-windows`. **Status: code-complete and type-checked for `x86_64-pc-windows-msvc`; not yet run on Windows.** The live run sheet is [docs/testing/windows-capture.md](../testing/windows-capture.md).

### Layout

- **Portable logic** (every OS, unit-tested here): `model` (the OS traits `ScreenOs`, `TextOs`, `OcrOs`, `TriggerOs` and plain types), `exclusion`, `uia_walk` (the walk and the password rule over a node trait), `browsers` + `data/browsers.json`, `pixels` (mip choice, box filter, swizzle), `text_logic` (OCR line boxes, app-switch classification, tick-count idle age).
- **`win`** (Windows only): the OS calls. It depends only on the `windows` crate (0.101), so the Windows CI leg builds and tests it today.
- **`adapters`** (feature `capture`): `WindowsScreen`, `WindowsText`, `WindowsOcr`, `WindowsTriggers` implement the `aftersight-capture` traits over the OS traits. The adapters also run against a fake OS on every CI leg, Windows included: the capture conformance suite (`tests/conformance.rs`: screen contract in both modes, privacy gate, text and secure field, OCR, triggers). The `capture` feature also enables `win::governor_sources` (`GetProcessTimes`; thread priority plus EcoQoS through `SetThreadInformation(ThreadPowerThrottling)`). `win::decode_jpeg` (WIC through `BitmapDecoder`, in memory) is always available.
- The macOS screen and trigger engines moved to `aftersight-capture::engine` and are shared: the thread-per-grab timeout, the wedge count (`Degraded(CaptureWedge)` after three abandoned grabs), the 500 ms focus debounce and the idle rules are the same code on both OSes.

### Verified APIs (Microsoft Learn, checked December 2026; signatures, constants and property ids from the windows 0.101 metadata)

| Use | API | Minimum | Notes |
|---|---|---|---|
| Item for a window / monitor | `IGraphicsCaptureItemInterop::CreateForWindow(HWND, REFIID, void**)`, `CreateForMonitor(HMONITOR, …)` | 1903 | Via `windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()`. `E_ACCESSDENIED` is treated as a denied capture. |
| Frame pool | `Direct3D11CaptureFramePool::CreateFreeThreaded(device, B8G8R8A8UIntNormalized, 1, size)` | 1809 | Free-threaded: no dispatcher queue needed. `TryGetNextFrame` is polled every 4 ms for at most 1.5 s. |
| Session | `CreateCaptureSession`, `StartCapture`, `Close` | 1903 | Pool, session and frame are closed after every grab. |
| Cursor off | `GraphicsCaptureSession.IsCursorCaptureEnabled` | 2004 (19041) | Set to false; ignored where missing. |
| Border | `GraphicsCaptureSession.IsBorderRequired` | 20348 (UniversalApiContract 12) | Set to false only after `GraphicsCaptureAccess.RequestAccessAsync(Borderless)` returned `Allowed`. Microsoft documents the `graphicsCaptureWithoutBorder` capability for packaged apps; whether an unpackaged desktop app is granted is **unclear**, so the yellow border is the expected default and borderless is best effort. |
| Access | `GraphicsCaptureAccess.RequestAccessAsync(GraphicsCaptureAccessKind)` → `AppCapabilityAccessStatus` | 20348 | `DeniedByUser`/`DeniedBySystem` = denied, fail closed. Missing API or other answers = unknown; the grab's `E_ACCESSDENIED` then decides. |
| D3D | `D3D11CreateDevice` (hardware, else WARP, `BGRA_SUPPORT`), `CreateDirect3D11DeviceFromDXGIDevice`, `IDirect3DDxgiInterfaceAccess::GetInterface` | | The device is kept between grabs; a lost device is rebuilt. |
| Downscale | `D3D11_RESOURCE_MISC_GENERATE_MIPS`, `GenerateMips`, staging copy of one mip, `Map` | | The GPU halves to the deepest mip at or above the target; a CPU box filter (≤ 2x) gives the exact `max_frame_dimension` size and RGBA order. |
| Own windows | `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE = 0x11)` | 2004 | Own top-level windows only. The desktop shell sets it through Tauri's `set_content_protected(true)` (tao 0.38 calls exactly this). `win::exclude_own_windows` covers windows the daemon may create. |
| Windows | `EnumWindows` (z-order), `IsWindowVisible`, `IsIconic`, `DwmGetWindowAttribute(DWMWA_CLOAKED = 14)` and `DWMWA_EXTENDED_FRAME_BOUNDS`, `GetWindowThreadProcessId`, `QueryFullProcessImageNameW` | | Titles are read for the foreground window only. A window whose cloak state cannot be read counts as visible (fail closed). |
| Monitors | `EnumDisplayMonitors`, `GetMonitorInfoW(MONITORINFOEXW)` | | Id: FNV-1a of the device name; name `display-<n>`. |
| DPI | `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)` | 1703 | Done before any capture or UIA call; an earlier manifest setting is accepted. All rectangles are physical pixels. |
| UIA | `CoCreateInstance(CUIAutomation8)`, `IUIAutomation2` connection/transaction timeouts (400 ms), `CreateCacheRequest` + `AddProperty` (Name 30005, AutomationId 30011, ControlType 30003, IsPassword 30019, HasKeyboardFocus 30008, IsOffscreen 30022, BoundingRectangle 30001), `TreeScope_Subtree`, `ControlViewCondition`, `ElementFromHandleBuildCache`, `GetCachedChildren` | | One cross-process call per read. Value (`UIA_ValuePatternId` 10002, `CurrentValue`) is read live and **only** for elements whose cached IsPassword is false; a failed IsPassword read counts as a password. `GetFocusedElement().CurrentIsPassword` is checked before the walk. |
| OCR | `OcrEngine::TryCreateFromUserProfileLanguages`, `SoftwareBitmap::CreateCopyFromBuffer(Bgra8)`, `RecognizeAsync(..).join()`, `OcrLine.Words[].BoundingRect` | 10240 | Null engine → `Degraded(NoOcrLanguage)`. `OcrLine` has no box: the line box is the union of its word boxes. Images are capped at `MaxImageDimension` (and 2,600 px) before recognition. |
| Triggers | `SetWinEventHook(…, WINEVENT_OUTOFCONTEXT \| WINEVENT_SKIPOWNPROCESS)` for `EVENT_SYSTEM_FOREGROUND` (3), `EVENT_SYSTEM_MINIMIZEEND` (0x17), `EVENT_OBJECT_NAMECHANGE` (0x800C), a `GetMessageW` loop on its own thread, `PostThreadMessageW(WM_QUIT)` to stop | | Name changes count only for `OBJID_WINDOW`/`CHILDID_SELF` of the foreground window; the callback never reads text. Bounded channel (64); overflow is counted and dropped. |
| Idle | `GetLastInputInfo` + `GetTickCount` | | 32-bit ticks, wrapping subtraction; session-specific. No keyboard or mouse hook, no raw input. |
| Settings links | `ms-settings:privacy-graphicscaptureprogrammatic`, `ms-settings:privacy-graphicscapturewithoutborder` via `ShellExecuteW` | Windows 11 | Only these two URIs are accepted. The consent-store registry layout is undocumented and is never read. |

### Behaviour

- **Window mode (default):** the grab re-reads the foreground window, refuses it when its image name is excluded or it is our own process (`ExcludedVisible` skip, no capture item created), and grabs it by handle. `shown` is its extended frame bounds. Idle triggers capture the foreground window once, not every monitor.
- **Monitor mode:** `ScreenSource::excluded_visible` (checked by the pipeline before the grab) and the grabber itself (before **and after** the grab) refuse a monitor when any visible, uncloaked, non-minimized window of an excluded app intersects it, regardless of z-order. A frame taken while an excluded window appeared is dropped, never masked.
- **App identity:** until `AppIdentity` (P2-20) the Windows app id is the lowercase image file name (`1password.exe`). The default exclusion list gained `1password.exe`, `bitwarden.exe`, `keepassxc.exe`, `keepass.exe`, `credentialuibroker.exe` (the Windows Security credential prompt) and `systemsettings.exe`; the settings v2→v3 migration adds them to an upgraded file's list. Write entries in lowercase: the pipeline's gate compares them exactly.
- **Private windows:** `data/browsers.json` holds, per browser (Edge, Chrome, Brave, Firefox), the address-bar locator (control type plus AutomationId or Name, from a minimum major version read from the executable's version resource) and private-window markers (title substrings, window Name, and toolbar badges matched exactly outside any Document within six levels). **Unverified on real browsers**: each entry must be checked with Accessibility Insights or inspect.exe (run sheet).
- **Access denied:** a grab that Windows refuses sets `WindowsScreen::fault_reason() = PermissionRevoked`; nothing is captured until a later grab succeeds. A faulted pipeline grabs nothing, so the daemon re-arms one grab a minute (`WindowsScreen::clear_denial`) and reads `capture_access()` every 10 s on its own thread: turning capture back on in Settings recovers without a restart.
- **Onboarding:** `GET /v1/permissions` reports screen capture as allowed unless the privacy setting denies it (or Windows.Graphics.Capture is unsupported), and Accessibility as always allowed (UI Automation needs no grant). `POST /v1/permissions/request` for screen capture opens `ms-settings:privacy-graphicscaptureprogrammatic` when capture is denied, otherwise asks for borderless capture. The desktop app words both steps for Windows (`apps/desktop/src/lib/platform.ts`, the text of `win::ONBOARDING_EXPLANATION`), and its settings links open the `ms-settings:` privacy pages through `%SystemRoot%\explorer.exe`.

### Daemon wiring (after P2-06)

`aftersight-daemon` runs one desktop boot for macOS and Windows (`src/desktop.rs`, formerly `boot_mac.rs`); what differs is in `src/os_win.rs` (and `src/os_mac.rs`):

| Part | Windows |
|---|---|
| Keys | `aftersight_platform::keystore` (TPM, else DPAPI; ADR 0042) |
| API transport | `aftersight_platform::ipc` (named pipe), also for the CLI's install websocket |
| Screen | `WindowsScreen` over `WinScreen::new(request_borderless())`; mode from `platform.windows.capture_mode`; per-monitor-v2 DPI first; own app ids `aftersight-desktop.exe`, `aftersight.exe` excluded |
| Text | `WindowsText` over `UiaReader` (a failed start is `Degraded(NoAx)`) |
| OCR | `WindowsOcr` over `WinOcr`, limit `OcrEngine.MaxImageDimension`; no language pack is `Degraded(NoOcrLanguage)`, sampled by the supervisor (`Sample::ocr_language`) |
| Triggers | `WindowsTriggers` over `WinHooks` (if the hooks fail: idle captures only, logged) |
| Lock, RDP, user switch | `aftersight_platform::session_state()` (WTS): locked or switched away is `is_screen_locked`; Remote Desktop pauses while `platform.windows.pause_on_remote_session` (default on) |
| Sleep | `power_source().events()` (`PowerRegisterSuspendResumeNotification`) |
| Governor | `win::governor_sources` |
| Image backfill | `WindowsOcr` and `win::decode_jpeg` |
| Audio | none yet: `aftersight-audio-windows` is the scaffold, so audio reports no permission and no devices and stays off |
| Stop | Ctrl+C, Ctrl+Break, console close, logoff, shutdown. Windows does not send logoff or shutdown to a process with `user32.dll` loaded, so at logoff the daemon may end without the drain (one unclean exit; the WAL keeps the database consistent) |

### Open

- Run the run sheet on Windows 11 and Windows 10 22H2: grabs, the border, borderless access, UIA on each browser, OCR without a language pack, hook events, and the timings in PERF_BUDGET.
- Whether `RequestAccessAsync(Borderless)` is ever granted to an unpackaged app.
- The daemon wiring above is type-checked for `x86_64-pc-windows-msvc` (`cargo xwin check --all-targets`) and has never run. Its first run is the Windows CI leg (unit tests) and the run sheet (live capture).
- The live acceptance tests (`tests/live_windows.rs`, items 1 to 8 of the run sheet: conformance, exclusion, own windows, password canary, private browser windows, redaction at 150 %, triggers, a 2,000-capture soak with D3D11 live-object counts) are written and type-checked, all `#[ignore]`, and have never run. The soak's debug device is a test-only constructor, `WinScreen::with_debug_layer`.
- How the desktop app starts and stops the daemon on Windows (autostart is in `aftersight-platform`; the app's restart button still assumes launchd).
- Windows audio (`aftersight-audio-windows`).

## As built (P2-07)

Crate: `crates/aftersight-audio-windows`. **Status: code-complete and type-checked for `x86_64-pc-windows-msvc`; the portable rules and adapters pass their tests (and the audio conformance suite) against a fake OS on macOS; nothing has run on Windows yet.** The live run sheet is [docs/testing/windows-audio.md](../testing/windows-audio.md).

### Layout

- `aftersight-audio::engine` (new, OS-free, `forbid(unsafe_code)`): the control thread, the microphone and system-audio supervisors and the meeting-signal assembly, moved out of `aftersight-audio-macos` so both OS crates (which `scripts/check_deps.py` keeps apart, layer 11) share one copy. macOS behaviour is unchanged except one point under Behaviour.
- `aftersight-audio-windows`:
  - `model` (data types and the `AudioOs` trait);
  - `rules` (pure decisions: device ids, the loopback build check, process trees, plans, the excluded-app pause, the consent store);
  - `adapters` (`WindowsMicrophone`, `WindowsSystemAudio`, `WindowsMeetingPlatform` over any `AudioOs`);
  - `win/*` (the only unsafe code: COM, WASAPI, Toolhelp, the registry, `EnumWindows`).
- Daemon: `os_win.rs` `audio_backend()` builds the three adapters over `WinAudioOs`, registers a `DeviceNotifier`, and uses the shared `audio_boot::load_engines`; `audio_consent.rs` reads the Windows privacy switches and records the system-audio choice (Windows has no prompt for either).

### Verified APIs (Microsoft Learn, checked December 2026; names from the windows 0.101 metadata)

- **Process loopback minimum build: Windows 10 build 20348.** This is "Minimum supported client" on the `AUDIOCLIENT_ACTIVATION_PARAMS` and `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` pages, and Microsoft's ApplicationLoopback sample README says "requires Windows 10 build 20348 or later". The `ActivateAudioInterfaceAsync` page says "Starting with Windows 10 Build 20438" for process loopback; we take that for a typo, since 20348 appears on the two struct pages and the sample. Every Windows 11 build (22000 and later) qualifies. `rules::PROCESS_LOOPBACK_MIN_BUILD = 20_348`, compared against `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\CurrentBuildNumber`. If the live run finds builds 20348 to 20437 refuse activation, raise the constant to 20438.
- **Loopback activation** (per the sample's `LoopbackCapture.cpp`):
  - `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, IID_IAudioClient, PROPVARIANT{VT_BLOB → AUDIOCLIENT_ACTIVATION_PARAMS{PROCESS_LOOPBACK, {pid, INCLUDE|EXCLUDE_TARGET_PROCESS_TREE}}}, handler)`, then `GetActivateResult`.
  - The completion handler runs on an MTA worker thread. It implements `IAgileObject` (required only before Windows 10, and harmless after) and only signals a channel.
  - `Initialize(SHARED, LOOPBACK | EVENTCALLBACK | AUTOCONVERTPCM | SRC_DEFAULT_QUALITY, 0, 0, float32 48 kHz mono)`.
  - The sample builds its own PCM format rather than asking `GetMixFormat` (which the virtual device does not serve), as we do.
  - Microsoft says to call `ActivateAudioInterfaceAsync` from the UI thread for interfaces that may show a consent prompt. Process loopback shows none, so we call it from the stream thread. The live run (L4) verifies that no prompt appears.
- **Microphone:**
  - `IMMDeviceEnumerator::GetDefaultAudioEndpoint(eCapture, eCommunications)`, then `eConsole` when there is no communications default, then `IMMDevice::Activate(IAudioClient)`.
  - `Initialize(SHARED, EVENTCALLBACK | AUTOCONVERTPCM | SRC_DEFAULT_QUALITY, 200 ms, 0, float32 at the device's mix rate)`, then `SetEventHandle` and `GetService(IAudioCaptureClient)`.
  - The capture thread joins MMCSS (`AvSetMmThreadCharacteristicsW("Audio")`), waits on the buffer event or its stop event, and loops `GetNextPacketSize`/`GetBuffer`/`ReleaseBuffer`. `AUDCLNT_BUFFERFLAGS_SILENT` packets are pushed from a preallocated zero buffer. The loop does no allocation, locking or logging.
- **Device ids:** `uid_hash` = SHA-256 of the endpoint id string (`IMMDevice::GetId`), the same hashing as macOS's device UIDs.
- **Device changes:**
  - `IMMNotificationClient`: default device changed, added, removed and state changed wake the matching supervisor; property changes are ignored.
  - Microsoft requires these callbacks to be non-blocking, never to wait on a synchronization object, never to call `Register`/`Unregister`, and never to release the last reference to an `IMMDevice`. The callbacks only call `Wake::try_notify` (a `try_lock`; a missed wake is covered by the supervisor's 250 ms poll). The registration lives on its own thread, which also unregisters.
  - Restarts keep the supervisor's single-fire guard (one restart per device change, at most one per 10 s).
- **Audio sessions** (Windows 7 APIs):
  - `IAudioSessionManager2::GetSessionEnumerator` on every active render and capture endpoint;
  - `IAudioSessionControl2::GetProcessId`, `IsSystemSoundsSession` (skipped) and `GetState == AudioSessionStateActive`.
  - For a session shared across processes, `GetProcessId` returns `AUDCLNT_S_NO_SINGLE_PROCESS` together with the creator's pid; that pid is used.
- **Microphone privacy: not documented by Microsoft.**
  - Microsoft does not document that `IAudioClient` activation or `Initialize` fails with `E_ACCESSDENIED` when "Let desktop apps access your microphone" is off. It is the behaviour widely reported, and the one the code maps: `E_ACCESSDENIED` becomes `AudioError::PermissionDenied`, which faults the microphone (`Faulted(PermissionDenied)`).
  - The guidance links `ms-settings:privacy-microphone`, which is documented.
  - Before starting, the supervisor also reads the switches from `HKLM`/`HKCU\…\CapabilityAccessManager\ConsentStore\microphone[\NonPackaged]\Value` ("Deny" denies).
  - Both are verified in the live run (L2).
- **ConsentStore `LastUsedTimeStop == 0`: not documented by Microsoft.**
  - Under `ConsentStore\microphone\NonPackaged\<exe path with # for \>`, `LastUsedTimeStart > 0` with `LastUsedTimeStop == 0` is the widely used "this app is using the microphone now" pattern.
  - It is a cross-check only. The primary signal is an active capture session from another process. A consent-store user adds an "in use" entry only for a known meeting app or any process other than ours.
  - Verify it on current builds in the live run (L7).

### Behaviour

- **`always` mode:** exclude-mode loopback of our own process (`TapPlan::GlobalExcluding([own pid])`). While any excluded app's process (matched by image name) has an active render session, the supervisor releases the loopback, records the time as `audio_dropped_excluded_app_active`, and reports `Paused(ExcludedAppActive)`. The gate also refuses system-audio samples while that flag is set. Capture resumes when the excluded app's session goes inactive.
- **`meetings_only` mode:** include-mode loopback of the meeting app's root process: the topmost ancestor with the same image name, preferring a root that is playing now, so Zoom's or Chrome's whole tree is heard. An excluded meeting app gives no plan (`Paused(NoMatchingProcess)`).
- **Builds older than 20348:** system audio is `Unavailable(WindowsBuildTooOld)` with guidance, and no system device is listed. The code has no endpoint-loopback path at all.
- **Session lock and user switch:** the shared supervisors stop both streams. Closing joins the capture thread, which stops and releases the `IAudioClient`, so the taskbar microphone indicator turns off. This is verified in the live run (L5).
- **A silent loopback is not a denial:** process loopback hears zeros whenever nothing plays, so `detects_denial()` is false on Windows (macOS uses all-zero buffers to detect a refused tap).
- **Shared engine change (macOS too):** a microphone permission of `Denied` or `Restricted` that was never granted is now `Faulted(PermissionDenied)`; earlier it was `Revoked`. The daemon maps both to `no_permission`, so health and the UI are unchanged. A start the OS refuses (`AudioError::PermissionDenied`) faults the same way and is not retried.

### Inference backends (P2-07 item 6)

- **whisper.cpp:** the opt-in features `vulkan` and `cuda` (on `aftersight-audio` and the daemon) build whisper.cpp's GPU backends. They need the Vulkan SDK or the CUDA toolkit at build time. With `use_gpu` on (the default), whisper.cpp uses a GPU if one is present and the CPU otherwise. The CPU build is the default.
- **ONNX Runtime:** the opt-in `directml` feature (on aftersight-models, -audio, -embed and the daemon) selects pyke's DirectML build of ONNX Runtime 1.31.
  - Embeddings default to `Provider::DirectMl`: fixed shapes as with CoreML, memory patterns off and sequential execution, as the DirectML provider requires. They fall back to the CPU when DirectML cannot open the model.
  - Diarization uses DirectML, then the CPU.
  - Silero VAD stays on the CPU: it is a tiny streaming model, and the GPU round trip costs more than it saves.
  - Parakeet stays on the CPU: its int8 graphs are built for it.
- **Not built or measured:** the Vulkan and CUDA builds have not been compiled (no SDK on the build Mac), and no real-time factor has been measured on any backend. The DirectML feature type-checks for Windows. PERF_BUDGET.md lists the rows still to fill.

### Open

- Everything in [docs/testing/windows-audio.md](../testing/windows-audio.md): nothing has run on Windows.
- The 20348 versus 20438 discrepancy (above).
- Whether a packaged (MSIX) install reads `ConsentStore\microphone\Value` under its package name rather than `NonPackaged`. The current reader treats any "Deny" as denied.
- Per-backend RTF measurements, and the `whisper-small` CPU rule: RTF under 0.5 on the Windows reference laptop (PERF_BUDGET.md, "Windows inference backends"). **Deviation: none recorded yet, because nothing has been measured.** If the CPU run misses 0.5, record the number, the machine and the decision here: a smaller default model on Windows, or a GPU build required.
- Microphone privacy turned off mid-recording: the shared supervisor gives `Faulted(PermissionDenied)` on Windows (`MicPlatform::lost_permission`), and `PermissionRevoked` on macOS. Like any permission fault, it holds until the user resumes. Live test t6 measures the 10 s target.
