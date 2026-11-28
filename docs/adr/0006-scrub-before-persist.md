# ADR 0006: Scrub before persistence

## Status

Accepted.

## Context

Text from the accessibility tree and from OCR contains secrets: API keys, session tokens, card numbers, seed phrases, one-time codes, and passwords that were not in a secure field. If that text is written first and scrubbed later, the secret is already in the database, the WAL, a backup, and any export a crash recovered.

Query-time redaction hides a secret from search results and leaves it on disk. Crypto-shredding destroys a segment key later; it does not help the copy that already left the machine.

Scrubbing has to be fast enough to sit on the inline path. The stage budget is under 2 ms for 10 KB of text. It also has to be deterministic and must not panic on hostile Unicode.

Screenshots are a separate problem. Redacting a string in the text column does not remove the same string from the JPEG.

## Decision

Window titles, URLs, and body text pass through `aftersight-scrub` before any other stage stores them and before they are logged. The configured level defaults to `strict`. The stored form replaces each span with `[REDACTED:<LABEL>]`. URLs lose userinfo and query values, except a small allowlist of harmless keys. Titles are truncated to 512 characters after scrubbing.

The same scrubber is attached to the tracing `Redactor` so log fields cannot keep a secret the database would have removed.

When a scrub hit is labeled `PrivateKeyBlock` or `SeedPhrase`, the screenshot is dropped. The row may keep the scrubbed text with `media_path` NULL. Other labels keep the JPEG in Phase 0 and record `redaction_count`. Painting over image regions is Phase 1. This residual is accepted and recorded in the [threat model](../THREAT_MODEL.md).

The privacy gate still runs first. Excluded apps, private windows, and a focused secure field never reach the scrubber, because the pixels are not captured.

## Consequences

- A secret that the detectors recognize is not present in `frame_text`, the FTS index, the WAL after a checkpoint, or the logs.
- Users can search for the literal label `[REDACTED:APIKEY]`. They cannot search for the secret value that was removed.
- False positives erase benign text. The strict default prefers that over keeping a secret. The corpus targets are recall at least 99% at strict and at least 97% at standard, with a false-positive rate at most 3% on the negative corpus at standard.
- Detectors will miss a secret that looks like ordinary prose. That text will be stored.
- JPEGs may still contain a card number, a one-time code, or an API key that the text scrubber removed. Private-key blocks and seed phrases are the exception: those frames have no image.

## Alternatives

- Scrub only when serving search results. The disk and the backups would hold the raw secret. Rejected.
- Scrub on a background queue after insert. A crash between insert and scrub leaves the secret in the WAL. The scrub runs before the insert is sent.
- Refuse to store any frame whose text had a scrub hit, including ordinary API keys. Safer images, and a much thinner history whenever a terminal or a dashboard is on screen. Phase 0 drops images only for private keys and seed phrases, and records the rest as residual risk.
