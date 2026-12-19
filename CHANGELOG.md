# Changelog

All notable changes to Aftersight. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/). The section for a version is used
verbatim as its GitHub release notes and as the notes shown by the in-app
updater.

## [0.2.0] - Unreleased

Phase 1 for early testers. macOS 14 or later on Apple silicon. Audio is off
until you finish the consent screen. Read [docs/TESTERS.md](docs/TESTERS.md)
and [docs/LEGAL_AUDIO.md](docs/LEGAL_AUDIO.md) before turning a microphone on.

### Audio and meetings

- Microphone and system audio, after consent. Meetings-only is the default.
  System audio in an all-party place waits for "Recording OK".
- Speech is transcribed on this Mac (Whisper small by default). Transcripts
  are searchable. Speaker names stay on this Mac.
- A meeting can be deleted on its own: the audio, the transcript, and chat
  citations of it go with it.

### Ask, search, and models

- Ask uses a local model through Ollama on this Mac. Nothing in a question or
  an answer is uploaded by Aftersight.
- Hybrid search covers the screen and transcripts.
- Every speech, diarization, and embedding model is checked against the signed
  manifest before it loads. Settings lists each model's licence and attribution.
- Recommended picks by RAM size are in [docs/MODELS_RECOMMENDED.md](docs/MODELS_RECOMMENDED.md).

### Privacy

- Audio older than 7 days is deleted while transcripts follow the 30-day
  history. Forget and delete-all cover audio, transcripts, vectors, and chat.
- Downloaded models stay when you delete all data, unless you tick the box.
- Spoken secrets are scrubbed before they are stored. `scripts/security/canary-audio.sh`
  is the check. Screen canaries are also read back out of stored images.

### Known limitations

- The 60-minute Phase 1 bench has not been recorded on reference hardware.
  `scripts/bench/phase1.sh` fails a miss of [docs/PERF_BUDGET.md](docs/PERF_BUDGET.md)
  or a regression over 15%.
- The model manifest key in this tree is still the placeholder. A release
  build refuses every model install until a maintainer signs the manifest.
- Chat quality depends on the Ollama model you select. The recommended default
  is in the models page.

## [0.1.0] - Unreleased

First release for early testers (Phase 0). macOS 14 or later on Apple silicon.
Read [docs/TESTERS.md](docs/TESTERS.md) before installing.

### Capture

- Background service (`aftersightd`) captures the screen when you switch apps
  or windows, and every 30 seconds while you are active, through
  ScreenCaptureKit. Unchanged screens are skipped.
- Text comes from the Accessibility tree first and on-device Vision OCR when
  that is not available. No keystrokes, audio, or camera.
- Never captured: password fields, private browser windows, apps you exclude,
  the lock screen. Capture pauses on lock and sleep.
- Secrets are removed from text **before** anything is stored: API keys and
  tokens for common providers, private keys, JWTs, card numbers, IBANs, seed
  phrases, and more. Frames whose captured text contains a private key or seed
  phrase keep no screenshot.

### Storage

- Database encrypted with SQLCipher; screenshots sealed individually; keys
  derived from a master key in your login Keychain.
- History kept 30 days and capped at 20 GB by default; the oldest hours go
  first.
- Forget the last minutes, a single minute, or any range; **Delete all data**
  destroys the key first, then the files.

### Apps and tools

- Desktop app: onboarding with a test capture, timeline, search, frame viewer,
  Privacy (exclusions, retention, storage, delete all), Status, and Settings.
- Menu bar: recording indicator, pause, forget.
- `aftersight` command line: status, pause, resume, search, timeline, forget,
  export, doctor, service control (built from source in 0.1).
- `aftersight mcp`: read-only bridge for AI assistants, with messaging apps
  excluded by default and every call audited.
- Local API over a Unix socket only, with scoped tokens; no network listener.

### Security and release

- Signed with a Developer ID certificate, hardened runtime, no entitlements,
  notarized and stapled.
- Updates only when you ask (Settings → Updates). Every update's signature is
  verified against a key built into the app, the version is part of the
  signature, and older versions are refused.
- CycloneDX SBOMs and SHA-256 checksums attached to the release; releases are
  gated on `cargo deny`, `cargo audit`, and `cargo vet`.
- Private vulnerability reporting through GitHub Security Advisories; see
  [docs/SECURITY.md](docs/SECURITY.md).

### Known limitations

- A screenshot can still show a secret whose text was removed, including a
  private key visible in a background window. Pixel redaction is planned.
- The command line is not bundled in the DMG.
- Performance budgets are targets until the 60-minute bench is recorded on
  tester hardware.

[0.2.0]: https://github.com/Prabhjeet054/AfterSight/releases/tag/v0.2.0
[0.1.0]: https://github.com/Prabhjeet054/AfterSight/releases/tag/v0.1.0
