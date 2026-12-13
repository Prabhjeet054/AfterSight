# ADR 0029: Microphone capture uses AUHAL through the objc2 bindings

## Status

Accepted (Phase 1, Prompt 06). The first new ADR after the Phase 1 set ([ARCHITECTURE.md](../ARCHITECTURE.md#phase-1-adr-numbers)).

## Context

`aftersight-audio-macos` must capture the microphone into the lock-free ring from `aftersight-audio`. The callback runs on Core Audio's real-time I/O thread and must not allocate, lock, log, or make a system call of ours. Starts and stops must be bounded by a 2 s timeout, device changes (AirPods, USB mics) must be followed, and the device's Core Audio UID must be hashed, never kept. The Phase 1 plan allowed cpal's Core Audio backend if its callback does not allocate, or AUHAL via objc2 or `coreaudio-sys`.

Options considered:

1. **cpal** (0.15/0.16, Core Audio host). The input callback hands out a borrowed buffer and does not allocate in steady state. But cpal does not expose the device UID (so `uid_hash` would have to come from the name, which is neither stable nor unique), does not report default-device or device-list changes, has no bounded stop, and pulls in `coreaudio-rs` and `coreaudio-sys`, which runs bindgen and needs libclang at build time.
2. **AUHAL through `coreaudio-sys`.** Full control, same bindgen and libclang build dependency, and a second family of raw bindings next to the `objc2` crates the screen backend already uses.
3. **AUHAL through `objc2-audio-toolbox`, `objc2-core-audio`, `objc2-core-audio-types`, and `objc2-av-foundation`.** Generated from the SDK headers by the same project as `objc2-screen-capture-kit` and `objc2-vision`, which the workspace already ships; no build script and no libclang.
4. **`AVAudioEngine` input tap.** Simple, but the tap block receives a freshly allocated `AVAudioPCMBuffer` per call on a non-real-time queue, so it cannot meet the no-allocation rule, and it offers no device choice by UID.

## Decision

Option 3. The microphone is an AUHAL unit (`kAudioUnitSubType_HALOutput`) with input enabled on bus 1 and output disabled on bus 0, pointed at the chosen device with `kAudioOutputUnitProperty_CurrentDevice`. The client format is interleaved native-endian `f32` at the device's own rate and channel count (AUHAL does not resample input; `aftersight-audio` does that off the real-time thread). The input callback calls `AudioUnitRender` into a buffer allocated when the stream opens, pushes the samples into the ring, and counts render errors and oversize callbacks in atomics.

- **Control thread.** Every open, close, and HAL query runs on `aftersight-audio-ctl`. Callers wait until their deadline at most (2 s). A start that reaches the thread after its deadline is not opened; a start that finishes after its caller gave up is closed at once, decided by one compare-and-swap between caller and thread; a stop always runs. A wedged Core Audio call therefore costs a timeout, never a hung daemon, and never a microphone left open behind the user's back.
- **Permission.** `AVCaptureDevice authorizationStatusForMediaType:` (read only) is polled; `requestAccessForMediaType:` is exposed for the consent button and called nowhere else. No stream is opened unless the status is `Authorized`, because opening an input while it is undetermined makes macOS prompt on its own. A revoked microphone keeps delivering silence, which the pipeline counts as healthy, so revocation is detected by polling, not by the stream.
- **Devices.** The HAL device list and default input are read on the control thread; listeners on `kAudioHardwarePropertyDevices` and `kAudioHardwarePropertyDefaultInputDevice` wake the supervisor, which also re-reads every 250 ms, so a missed notification costs at most one tick. The UID is hashed with SHA-256 (`AudioDeviceId::from_uid`, the full 32-byte digest since Prompt 08, matching `audio_devices.uid_hash`) as soon as it is read.
- **Lifecycle.** A portable `MicSupervisor` decides which device runs. Lock and pause stop the stream (the mic indicator turns off); a device change stops the old stream and starts the new one, each within 2 s, and the microphone stream restarts for device changes at most once per 10 s (a burst of changes is one restart; the last state wins when the window ends); a missing device is `Degraded(NoDevice)`; revoked permission is `Faulted(PermissionRevoked)` until resume.

## Consequences

- 25 `unsafe` blocks, in about 800 lines under `crates/aftersight-audio-macos/src/mac/`, each with a `// SAFETY:` comment. The supervisor and the control thread are plain Rust and are tested with mocks on every platform, including a backend that wedges.
- Four new crates (`objc2-audio-toolbox`, `objc2-core-audio`, `objc2-core-audio-types`, `objc2-av-foundation`), all from the `objc2` project and exempted in `cargo vet` like its other crates.
- A sample-rate change on a running device is caught at the next restart (the open checks the format against the ring), not mid-stream. A per-device rate listener can be added if this shows up in practice.
- System audio (process taps, Prompt 07) is a separate source and is not affected by this choice.
