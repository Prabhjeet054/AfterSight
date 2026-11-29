# ADR 0011: ScreenCaptureKit single-shot grabs on macOS 14

## Status

Accepted.

## Context

Frames have to come from ScreenCaptureKit. The pipeline already defines `ScreenSource` and a pooled RGBA buffer. The grab has to exclude configured bundle ids before those pixels enter the process, scale on the GPU, and survive a hung system call.

Two bindings are license-compatible. `objc2-screen-capture-kit` 0.3.2 is `Zlib OR Apache-2.0 OR MIT` and matches the objc2 0.6 bindings this crate already uses for permissions. `screencapturekit` 12.0.0 is `MIT OR Apache-2.0` and is maintained, and it would be a second ScreenCaptureKit stack next to objc2.

[ADR 0007](0007-macos-first.md) already set the capture floor at `SCScreenshotManager` on macOS 14, and left a macOS 13 `SCStream` fallback for a later ADR.

## Decision

Use `objc2-screen-capture-kit` 0.3.2, without its default feature set. The features we enable are `SCScreenshotManager`, `SCShareableContent`, `SCStream` (the content filter and stream configuration live in that module), `block2`, `libc`, and the Core Graphics / Core Foundation features those APIs need. The code does not start an `SCStream`.

The supported OS is macOS 14 and newer. There is no macOS 13 fallback.

Each grab is `SCScreenshotManager` `captureImageWithFilter`. The filter is `initWithDisplay:excludingApplications:exceptingWindows:` with an empty exception list. The application list is `privacy.excluded_bundle_ids`, the caller's own bundle ids, the running bundle id, and any shareable application whose process id is ours. `exceptingWindows` stays empty so an excluded app is not painted back in.

`SCStreamConfiguration` width and height are the display's pixel size scaled so the longest edge is `max_frame_dimension`. The pixel format is BGRA. Audio and the cursor are off. The image is swizzled into the pooled RGBA buffer. A frame whose edge exceeds the cap is dropped.

The call runs on a thread named `aftersight-sck`. The default bound is 2 seconds, and it is also clipped to the pipeline's grab deadline. On timeout the thread is detached, the backend is marked wedged, and the next grab starts a new attempt. Three abandoned grabs in a row make `degrade_reason` return `Degraded(CaptureWedge)`. A successful grab clears that streak. A missing Screen Recording grant returns before any ScreenCaptureKit call, so a grab does not prompt.

Idle triggers select every allowed display when `ScreenOptions::idle_captures_all` is set, which is the default. Other triggers select the displays that intersect the frontmost active window. `AllowedMonitors` restricts both.

## Consequences

- macOS 13 machines are outside Phase 0. CI on macOS 14 can compile the backend.
- A hung ScreenCaptureKit call can leave one thread blocked until the call returns or the process exits. The pipeline does not wait for it.
- Excluded apps are omitted by the capture filter. A window that ScreenCaptureKit does not attribute to one of those applications can still appear.
- The daemon still has to construct `MacScreenSource` and pass it to the pipeline. This ADR does not start capture at process launch.

## Alternatives

- `screencapturekit` 12. License-compatible and current, and a second binding for the same framework. Rejected in favor of the objc2 line already used here.
- A short-lived `SCStream` on macOS 13. More code paths around the same privacy filter, for an OS ADR 0007 already declined. Rejected.
- CPU downscale after a full-resolution grab. The full frame would enter the process. Rejected.
