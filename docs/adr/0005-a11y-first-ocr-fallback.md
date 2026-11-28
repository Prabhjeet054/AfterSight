# ADR 0005: Accessibility text first, OCR as fallback

## Status

Accepted.

## Context

A frame is useful when we know the app, the window, and the text. Two sources exist on macOS: the accessibility tree, and Apple Vision OCR on the screenshot.

The accessibility tree has roles. A password field is `AXSecureTextField`, and we can refuse to read it. OCR has pixels. It will read the glyphs of a password, a card number, and a private key with the same effort it reads a paragraph. OCR is also slower and less stable across fonts and themes.

Walking the accessibility tree can hang if the target app is wedged. OCR can spend seconds on a large image. Neither is allowed to run on the capture callback.

## Decision

Text comes from the accessibility tree first. Vision OCR runs only when that text is empty, or when the app is on a short `ocr_preferred` list (remote desktop, games, canvas apps). OCR is on-device. No image is sent to a network service.

`AXValue` of an `AXSecureTextField`, or of an element with that subrole, is never read. If a secure field is focused, the snapshot sets `contains_secure_field` and the privacy gate drops the whole frame: no screenshot, no text.

Private and incognito windows are detected from window titles and accessibility attributes and are not captured. Browser URL values come from the address bar when the tree exposes it, and they are scrubbed before storage.

The accessibility walk is capped at depth 40, 5,000 nodes, 100,000 characters, and a 300 ms deadline. The messaging timeout is 0.25 s. OCR runs on a two-thread pool with a 3 s deadline, `fast` for ordinary triggers and `accurate` for idle triggers. A miss drops that frame from processing and increments a metric.

Frame diff runs before OCR. An unchanged screen (dHash Hamming distance at most 4, and an unchanged accessibility text hash) is skipped.

## Consequences

- Password fields that apps mark correctly are not read, and the frame around them is not stored.
- OCR cost is paid for windows with no accessibility text, not for every frame. That is part of meeting the CPU budget.
- A hung app costs at most the messaging timeout, then the pipeline continues.
- Recognition quality depends on apps exposing a real accessibility tree. Apps that do not will be OCR-only and less accurate.
- Heuristics for private windows are per browser and will miss a browser we have not described. That residual is in the [threat model](../THREAT_MODEL.md).

## Alternatives

- OCR for every frame, and ignore the accessibility tree. Simpler capture, and it reads secrets that are painted as ordinary pixels, including passwords. Rejected.
- Accessibility only, with no OCR. Terminal-like and canvas windows would be stored as images with no searchable text. OCR stays the fallback.
- A cloud OCR API. That uploads the screen. Rejected. Vision runs on the machine.
