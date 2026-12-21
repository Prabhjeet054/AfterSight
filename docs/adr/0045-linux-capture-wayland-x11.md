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
