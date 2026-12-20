# ADR 0039: No audio entitlement

## Status

Superseded by [ADR 0040](0040-hardened-runtime-audio-input.md). The
hardened runtime does require `com.apple.security.device.audio-input`
before TCC will prompt for the microphone.

## Context

Phase 1 records the microphone and, after consent, system audio. macOS shows
`NSMicrophoneUsageDescription` and `NSAudioCaptureUsageDescription` from
`apps/desktop/src-tauri/Info.plist`. The hardened runtime can also carry
`com.apple.security.device.audio-input`. That key is an App Sandbox entitlement.
Aftersight is not sandboxed.

Screen Recording, Accessibility, Microphone, and system-audio recording are
TCC grants the user makes in System Settings. ADR 0020 left the entitlements
file empty for the same reason: a TCC prompt is not an entitlement, and an
entitlement that disables a hardened-runtime check is a privilege we do not
need.

## Decision

The entitlements file stays empty.

- `com.apple.security.device.audio-input` is not added. The hardened runtime
  does not require it for an unsandboxed app. Microphone access is the usage
  string plus the user's TCC grant.
- System audio uses a Core Audio process tap. That needs
  `NSAudioCaptureUsageDescription` and the system-audio TCC grant. It does not
  need an entitlement.
- `scripts/release/macos-sign.sh` refuses to sign a build that adds
  `com.apple.security.device.audio-input`, alongside the existing hardened-runtime
  denylist (JIT, unsigned executable memory, disabled library validation,
  dyld environment variables, executable page protection, debugger,
  get-task-allow). Adding any of them requires a new ADR and a reviewed change
  to that denylist.

## Consequences

A sandboxed build, if one is ever made, would need this decision reopened:
the sandbox does require the audio-input entitlement to reach the microphone.
Until then, signing fails if the key appears.

The usage strings stay the only audio-related text in the bundle, and
`aftersight-audio-macos/tests/info_plist.rs` checks their wording.
