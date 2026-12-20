# ADR 0040: Hardened runtime needs the audio-input entitlement

## Status

Accepted. Supersedes [ADR 0039](0039-no-audio-entitlement.md).

## Context

ADR 0039 left `com.apple.security.device.audio-input` off the signed build.
It treated that key as an App Sandbox entitlement and said the hardened
runtime does not need it for an unsandboxed app.

That is wrong. Apple documents `com.apple.security.device.audio-input` as
the Hardened Runtime resource-access entitlement for recording the
microphone and for Core Audio input. On this Mac (macOS 27.2.1), TCC
refused to prompt for the bundled `aftersightd` signed with
`--options runtime` and an empty entitlement set:

```
Prompting policy for hardened runtime; service: kTCCServiceMicrophone
requires entitlement com.apple.security.device.audio-input but it is missing
```

Without the entitlement the Microphone prompt never appears, so audio
capture cannot start. The entitlement does not grant access by itself.
The user still has to allow Microphone, and system audio still needs
`NSAudioCaptureUsageDescription` plus the system-audio TCC grant.

## Decision

`apps/desktop/src-tauri/entitlements/Aftersight.entitlements` grants only
`com.apple.security.device.audio-input`. The hardened-runtime exception
keys stay denied: JIT, unsigned executable memory, disabled library
validation, dyld environment variables, executable page protection,
debugger, and get-task-allow.

`scripts/release/macos-sign.sh` signs every Mach-O with that file and
refuses any other entitlement on the signed binaries.

Audio stays off until the consent flow. The daemon still does not prompt
on its own.

## Consequences

A signed Aftersight build can show the Microphone prompt. Capture still
fails closed until the user grants Microphone, and system audio until
the user answers that prompt. A sandboxed build would also need the
sandbox microphone entitlement; that remains out of scope.
