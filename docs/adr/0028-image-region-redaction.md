# ADR 0028: Image regions with redacted text are painted solid, never blurred

## Status

Accepted (Phase 1). Plan number: "ADR 0018". Closes the Phase 0 gap in threat T12 for secrets the text scrubber detects.

## Context

Phase 0 scrubs text before storage but keeps the screenshot, so an API key, card number, or one-time code removed from the text column is still visible in the encrypted JPEG ([T12](../THREAT_MODEL.md#t12-screenshot-keeps-a-secret-the-text-scrubber-removed)). Private keys and seed phrases drop the whole image, which is too costly for every other label. Phase 1 stores OCR bounding boxes and can cover the regions that contained redacted text.

Common "redaction" techniques are reversible. Gaussian blur and pixelation of text have been reversed by deconvolution and by brute-forcing candidate strings through the same filter and comparing; this works especially well for short, constrained alphabets such as card numbers and OTPs. Low-opacity overlays leave the pixels recoverable. JPEG artifacts from the original can also survive around a box that is too tight.

## Decision

1. `RegionRedactor` in `aftersight-scrub` paints **fully opaque, single-colour rectangles** over every box that contained a redacted span, with 4 px padding, on the raw image buffer **before** JPEG encoding and encryption. The original pixels never reach the encoder or the disk.
2. No blur, pixelation, mosaic, or partial-opacity code exists in the crate. A test greps for them.
3. No label is drawn in the image, so the redaction does not reveal the type of secret.
4. Boxes come from Vision OCR blocks, or for accessibility-sourced frames from `AXFrame` of text nodes that held a hit (max 200 nodes within the AX deadline), mapped to screenshot pixels with Retina scale, monitor offset, and window offset.
5. If a frame has redaction hits but no usable box mapping, the Phase 0 rule applies: store text only, `media_path` NULL, and count `frames_image_dropped_unmapped`. When in doubt, drop the image.
6. Boxes are stored in `ocr_boxes` (normalized coordinates, scrubbed text, `redacted` flag).
7. An optional, off-by-default, audited backfill re-processes Phase 0 images under governor permits.

## Consequences

- Secrets the scrubber detects in text no longer appear in stored images. The canary run OCRs stored images to prove it.
- Secrets the scrubber does not detect, and secrets that are only pixels (an image of a card, a QR code, a key in a background window that the focused-app text does not include), remain visible. That is the new residual in T12.
- Solid boxes are visually blunt. This is a privacy tool, not a presentation tool.
- Box mapping failures drop images, which costs some history on unusual layouts.

## Alternatives

- Blur or pixelate. Rejected: reversible for short strings.
- Drop the image whenever any hit exists. Rejected: too much loss; most frames with a redacted email still have useful content.
- Inpainting (content-aware fill). Rejected: complex, slow, and it can hallucinate plausible but fake text.
- OCR the whole stored JPEG before sealing and redact everything detected there. Complementary; it is the fix for background-window secrets and is tracked as a follow-up, budget permitting.
