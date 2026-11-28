# ADR 0007: macOS first

## Status

Accepted.

## Context

Phase 0 has to ship a working capture path. The pieces that make the product real on a laptop are macOS-only APIs: ScreenCaptureKit, the Accessibility API, Vision, NSWorkspace, and the Keychain. A portable abstraction that also covers Windows and Linux in the same release would delay the security properties that have to be true on day one: timeouts, password-field refusal, encryption, and a fail-closed permission model.

Later phases are expected to add Windows and Linux. If the pipeline calls ScreenCaptureKit directly, those ports will fork the pipeline and the privacy gate will drift.

## Decision

Phase 0 runs on macOS only. The capture pipeline and its traits live in `aftersight-capture`. Every ScreenCaptureKit, Accessibility, Vision, and NSWorkspace call lives in `aftersight-capture-macos`. The daemon is the only crate that constructs those macOS types and passes them in as trait objects.

The screen-capture backend targets `SCScreenshotManager` on macOS 14 and newer. If a macOS 13 fallback is required, that choice is its own ADR written with the backend. Until that ADR, the supported OS is macOS 14+.

`unsafe` is allowed only in `aftersight-capture-macos` and `aftersight-crypto`. Each block has a `// SAFETY:` comment and a test. Every other crate forbids `unsafe`.

Windows and Linux, when they come, are new backend crates behind the same traits. They do not edit the pipeline, the scrubber, the database, or the API transport.

## Consequences

- CI builds `aftersight-capture-macos` on macOS. On other hosts the crate compiles without the platform backend so the rest of the workspace still builds.
- Permission prompts are a macOS onboarding flow. The daemon never prompts at startup.
- Key storage is the macOS Keychain. Another OS will need its own `KeyStore` implementation behind the same trait. The on-disk formats (SQLCipher and ASM1) stay.
- A bug in timeout or password-field handling is fixed once, in the macOS crate or in the shared gate, not in a copy of the pipeline.

## Alternatives

- A cross-platform capture library from the first commit. The security-sensitive behavior (secure fields, private windows, TCC, Keychain class) is OS-specific anyway. Hiding it behind a premature portable layer makes those checks harder to test.
- Linux first, or Windows first. The deployment target for Phase 0 is a Mac. The APIs above are why.
- `cfg` blocks scattered through `aftersight-capture`. That puts platform code in the pipeline crate and breaks the rank rule. Platform code stays in `aftersight-capture-macos`.
