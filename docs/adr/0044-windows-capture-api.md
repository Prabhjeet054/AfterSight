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
