# Phase 1 security review

Review for the 0.2.0 early-tester build. It re-reads the threat model and the
security test matrix, the new unsafe code, the audio permissions, the consent
flow, the injection harness, and the log rules. It does not claim that every
live run has been executed on a tester Mac.

## Threat model

[THREAT_MODEL.md](THREAT_MODEL.md) Phase 1 threats T31–T45 still match the
code:

- Audio is off until consent, and meetings-only is the default (T31).
- Speaker embeddings are biometric data and stay in SQLCipher (T32).
- Spoken secrets are scrubbed before the transcript is stored (T33). The
  audio file can still hold the voice until `keep_audio_days`. That residual
  stays.
- Screen and transcript text reach the local model only inside the untrusted
  blocks, and the engine does not have a tool-calling method (T34, T45).
- Phase 0 read tokens do not gain audio or chat (T42, ADR 0026).

No threat was dropped to make a test pass.

## Security test matrix

[SECURITY_TEST_MATRIX.md](SECURITY_TEST_MATRIX.md) is the list. Phase 0 rows
T01–T30 and Phase 1 rows T31–T45 name the tests that exist in the tree. This
review did not re-run that whole suite. A row is not "green" here unless the
named test is in the tree and a live row that the matrix itself marks as a
script has actually been run.

Live rows that are **not** run in this change, and that block a release claim
of all-green:

| Check | Command | Status |
| --- | --- | --- |
| Screen canaries, including OCR of stored images | `scripts/security/canary.sh` (OCR is on unless `--no-ocr`) | Not run here |
| Image-redaction hold | `scripts/security/canary.sh --image-redaction --hold 300` | Not run here |
| Spoken canaries | `scripts/security/canary-audio.sh` | Not run here |
| One-day log review with audio on | `python3 scripts/security/log_review.py` on that day's logs | Not run here |
| 60-minute Phase 1 bench | `scripts/bench/phase1.sh` | Not run here |
| Signed, notarized DMG | `scripts/release/macos-sign.sh` on a release build | Not run here. Needs the release secrets |

The automated evidence cited in the matrix (encryption, scopes, model
tamper tests, injection harness, Ollama loopback, updater refusal) is
unchanged by this review. Re-run T3 before tagging.

## Unsafe code

`unsafe` remains confined to the crates the rules allow, plus the audio
macOS backend which is the Phase 1 platform crate (the same rule as
`aftersight-capture-macos`). Each block is in a `SAFETY` comment or a test
or example harness. New Phase 1 surface:

| Area | What the unsafe calls do |
| --- | --- |
| `aftersight-audio-macos/src/mac/auhal.rs`, `hal.rs`, `tap.rs`, `permission.rs`, `signals.rs` | Core Audio device, process-tap, and permission calls |
| `aftersight-audio/src/ffi.rs` | The C boundary for the audio engine |
| `aftersight-db/src/vec_ext.rs` | Registers sqlite-vec once per connection (ADR 0024). Unchanged in kind |
| `aftersight-capture-macos` | ScreenCaptureKit, Accessibility, Vision OCR, triggers. Unchanged in kind |
| `aftersight-crypto/src/keychain.rs` | Login-keychain items. Unchanged |

`aftersight-llm`, `aftersight-api`, `aftersight-cli`, and `aftersight-daemon`
still forbid unsafe. The counts of the word `unsafe` include comments and
tests; a review of a new block reads the `SAFETY` comment next to it, not the
count.

## Entitlements and usage strings

The entitlements file is empty. [ADR 0039](adr/0039-no-audio-entitlement.md)
records why `com.apple.security.device.audio-input` is not added: this app is
not sandboxed, and the hardened runtime does not require that key.
`scripts/release/macos-sign.sh` refuses to sign if it appears.

The usage strings in `apps/desktop/src-tauri/Info.plist`, checked by
`aftersight-audio-macos/tests/info_plist.rs`:

- Microphone: records only after audio is turned on, on this Mac, and stops
  while paused or locked.
- System audio: records what the Mac plays only after system audio is turned
  on, skips excluded apps, does not change playback, and stops while paused
  or locked.

Neither string says audio is on by default. Neither promises a cloud service.

## Consent against LEGAL_AUDIO.md

[LEGAL_AUDIO.md](LEGAL_AUDIO.md) is still the table the consent screen has to
honour. The code path matches it:

- Audio off on a fresh install, no permission prompt and no model download
  before consent (ADR 0021, ADR 0035).
- Jurisdiction is required before audio can be enabled.
- An all-party jurisdiction does not record system audio until "Recording OK".
- Meetings-only writes no chunks outside a meeting.
- The indicator cannot be hidden.
- Remembering speakers requires the biometric notice.

This review did not click through the consent screen on a fresh user account.

## Injection harness

[evals/injection/report.md](../evals/injection/report.md), as summarized in
[MODELS_RECOMMENDED.md](MODELS_RECOMMENDED.md): structural checks 100% (the
engine, not the model). `llama3:latest` followed 4 of 132 cases (3.0%), under
the 5% gate. The harness was not re-run for this review.

## Logs

The logging rule is unchanged: no transcript, window title, URL, question, or
answer at info or above, and no content in a release build's debug logs.
`scripts/security/log_review.py` is the scanner. A one-day dogfood with audio
on has not been collected for this review, so T43's live half is open.

## Model supply chain

- CI runs `cargo run -p aftersight-models --example verify_bundled`. The CLI
  cannot link that crate. The daemon calls `Manifest::bundled` before any
  model loads, in debug and release. A bad signature refuses the load.
- The committed `models/manifest.pub` is still the placeholder. The verify
  example exits 0 with an explicit "key is not set" line, and a release build
  refuses every install until a maintainer signs it. That is fail-closed, not
  a signed manifest.
- `scripts/release/models_sbom.py` adds `aftersight-models.cdx.json`: id,
  version, SHA-256, and SPDX licence for each manifest entry.
- Settings → Models → About these models lists the same notes as the manifest.
  A Vitest fails if the list drifts.

## Signing

The Phase 0 pipeline is the one to run, with the denylist in ADR 0039. This
change did not notarize a DMG. The commands, once a release build exists, are
in [RELEASING.md](RELEASING.md). Entitlements on the stapled app must still be
empty.
