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

## Implementation (Prompt P1-18)

- **Painter.** `aftersight_scrub::RegionRedactor::paint` checks every box first (finite, non-empty, overlapping the image), then fills each one, rounded outward to whole pixels, padded by `REDACTION_PADDING_PX` (4), widened outward to the 16 px JPEG block grid (`REDACTION_ALIGN_PX`) and clipped, with `REDACTION_FILL` (opaque black). The grid step makes every 4:2:0 block that touches a box pure fill; a uniform block decodes to exactly the fill, so the stored image shows one flat value over the box instead of ringing from the pixels around it (Testing P1-18 measured 2–6 distinct values over the box before, 1 after). A refusal paints nothing. `tests/no_reversible_redaction.rs` fails on `blur`, `gauss`, `pixelat`, `mosaic`, `opacity`, `alpha_blend`, `box_filter`, `convolv` or `downsampl` anywhere in the crate's source.
- **Mapping.** Text reaches the scrubber as one string joined from units (OCR blocks or accessibility text entries); `aftersight_capture::join_with_ranges` keeps each unit's byte range. `plan` maps every scrubber span to the units it overlaps. A hit unit with a box is painted; one that lies wholly off the captured area needs nothing; one with no usable box makes the frame unmapped. If `replace_spans(text, spans)` differs from the scrubber's text, its repeated pass redacted something without a span: the frame is unmapped and no boxes are stored. A hit in the window title or URL is unmapped too, because the title and address bars are not boxed.
- **Accessibility geometry.** `TextSource::located_text` returns the snapshot plus `NodeFrame`s. On macOS the walk records which element produced each text entry, the scrubber picks hit entries (`hit_nodes`), and `AXPosition`/`AXSize` are read for at most 200 such elements while the walk deadline lasts. A walk with a hit is never served from or stored in the tree cache. Each grab records the display's `SCDisplay.frame` (global points) on the pooled buffer (`RgbaBuffer::shown`); `place_rect` normalizes an element frame to it, so the backing scale and the encoder's downscale cancel out.
- **Storage.** `ocr_boxes` rows are written in the frame's insert transaction (`DbWriter::try_insert_frame_with_boxes`): every OCR block, or only the painted accessibility boxes, in reading order, at most 1,000 per frame with redacted rows kept first. Box text is the unit's text with its spans replaced by `[REDACTED:<LABEL>]`, so a secret split across two boxes leaks neither half. Migration 0008 adds `frames.image_redaction` (0 for Phase 0 images, 1 for every frame written since).
- **Counters.** `frames_image_redacted` and `frames_image_dropped_unmapped` are in the health report's metrics.
- **Backfill.** `privacy.redact_existing_images` (default `false`) starts a daemon task at the lowest governor class that yields between frames. Per frame it decrypts the ASM1 file, decodes the JPEG with Core Graphics, runs Vision OCR, paints and encodes. A replacement then takes three steps: the boxes are stored and the row is marked staged (`image_redaction = 2`), the file is re-encrypted for the same frame id and key and replaced atomically, and the row is marked done. A run stopped or killed between them resumes a staged row by repainting its stored boxes on whatever file is there, without OCR: painting a box twice gives the same pixels, while OCR of an already painted image would find fewer secrets than the row recorded and drop a safe image. An image is dropped (file deleted, `media_path` NULL) when a hit cannot be placed, or when OCR places fewer spans than the row's `redaction_count`: the stored text proved a secret OCR cannot find. A frame forgotten mid-way has the new file removed. A run appends `image_redaction_backfill.start` and `.end` audit rows with counts only; the per-row flag makes it resumable.
- **Debug view.** `GET /v1/frames/{id}/boxes` (read scope) returns the stored boxes. The desktop frame viewer's "Show boxes" outline exists only when `import.meta.env.DEV` is set, and the `get_frame_boxes` command refuses in a release build.
- **Tests.** Unit: `region.rs` in scrub and capture (padding, clipping, Retina 2×, negative-origin second display, window offset, cross-box secrets, second-pass spans, box cap). Pipeline: the sealed JPEG equals an independently painted and encoded frame; unmapped cases store `media_path` NULL and count. Real Vision: `aftersight-capture-macos/tests/region_redaction.rs` renders a fake Stripe key, paints the hit blocks, checks that every padded pixel is the fill, and that a second Vision pass reads no 8-character piece of the key. Backfill: `aftersight-daemon` against the Phase 0 fixture and 1,000 generated Phase 0 frames with real JPEGs, stopped at 500, killed at 750 and resumed, plus both sides of the staged crash window (`--features test-keystore`). Stored images: `aftersight-capture-macos/tests/stored_redaction.rs` runs the pipeline into a real database and sealer, decrypts and decodes the stored file, and checks the pixels and Vision for OCR text, accessibility text on 1× and 2× displays and on offset second displays, and three injected mapping failures. Live: `scripts/security/canary.sh --image-redaction`.

## Alternatives

- Blur or pixelate. Rejected: reversible for short strings.
- Drop the image whenever any hit exists. Rejected: too much loss; most frames with a redacted email still have useful content.
- Inpainting (content-aware fill). Rejected: complex, slow, and it can hallucinate plausible but fake text.
- OCR the whole stored JPEG before sealing and redact everything detected there. Complementary; it is the fix for background-window secrets and is tracked as a follow-up, budget permitting.
