# ADR 0030: System audio uses Core Audio process taps, resolved at run time

## Status

Accepted (Phase 1, Prompt 07). Not yet run on hardware: starting a tap shows the system-audio permission prompt, so live capture waits for the consent flow (Prompt 12) and a manual test.

## Context

Aftersight should transcribe what the user hears (the other side of a call, a video) as well as the microphone. Options:

1. **A virtual audio driver** (an `AudioServerPlugIn` such as BlackHole). It needs an installer with admin rights, changes the user's output routing, and stays in the system after uninstall. Ruled out by the Phase 1 plan.
2. **ScreenCaptureKit audio.** It carries the screen-recording permission and the screen pipeline's lifecycle, and the screen backend is a sibling crate that `aftersight-audio-macos` may not depend on.
3. **Core Audio process taps** (`AudioHardwareCreateProcessTap` and a private aggregate device). Made for this case, with no driver and its own narrower permission.

## Verified API surface

Checked on 2026-12-13 against Apple's documentation pages (`developer.apple.com/documentation/coreaudio/...`, read through their JSON form under `developer.apple.com/tutorials/data/documentation/coreaudio/`) and against the `objc2-core-audio` 0.3.2 bindings generated from the macOS SDK headers:

| Item | Availability | Note |
| --- | --- | --- |
| `AudioHardwareCreateProcessTap`, `AudioHardwareDestroyProcessTap` | macOS 14.2 | `OSStatus (CATapDescription *, AudioObjectID *)` and `OSStatus (AudioObjectID)` |
| `CATapDescription` | macOS 12.0 (class), usable with the functions above | `initMonoGlobalTapButExcludeProcesses:` and `initMonoMixdownOfProcesses:` take an array of process **object ids** (`AudioObjectID`), not PIDs |
| `CATapMuteBehavior` | macOS 13.0 | `CATapUnmuted` (default): "Audio is captured by the tap and also sent to the audio hardware". Others: `Muted`, `MutedWhenTapped` |
| `CATapDescription.bundleIDs`, `isProcessRestoreEnabled` | macOS 26.0 | not used (see Consequences) |
| `NSAudioCaptureUsageDescription` | macOS 14.2 | "A message that tells people why your app is requesting access to capture system audio on macOS." The tap article: "To capture audio with a tap, you need to include the NSAudioCaptureUsageDescription key in your Info.plist file" |
| Prompt timing | | "The first time you start recording from an aggregate device that contains a tap, the system prompts you to grant the app system audio recording permission." |
| Process objects | macOS 14.2 headers | `kAudioHardwarePropertyProcessObjectList`, `kAudioProcessPropertyPID`, `kAudioProcessPropertyBundleID`, `kAudioProcessPropertyIsRunningOutput`, `kAudioTapPropertyUID`, `kAudioTapPropertyFormat` |

Not documented, and so treated as unknown: an API to read the system-audio permission status, and how a denied tap behaves. Unconfirmed in Apple's prose (present in the headers): `kAudioHardwarePropertyTranslatePIDToProcessObject`; we do not use it and match our own process by PID from the process list instead. The System Settings location named in the guidance (Privacy & Security > Screen & System Audio Recording, "System Audio Recording Only") is what macOS 14.4 and later show; it is not in the API documentation.

## Decision

Option 3, in `crates/aftersight-audio-macos/src/mac/tap.rs`, under a portable `SystemSupervisor` (`src/system.rs`).

- **Minimum OS.** The app's minimum stays macOS 14.0 (the microphone works there). System audio needs 14.2: on older systems, or if the tap functions are missing, `availability()` returns `Unavailable { OsTooOld | TapApiMissing }`, the supervisor reports `Stopped(Unavailable)` with "Recording system audio needs macOS 14.2 or later. Your microphone keeps recording.", and the microphone supervisor is untouched.
- **Run-time resolution.** `AudioHardwareCreateProcessTap` and `AudioHardwareDestroyProcessTap` are looked up with `dlsym(RTLD_DEFAULT, …)`, never linked by name: a strong import of a symbol missing on 14.0 or 14.1 would stop the binary from launching. `tests/no_prompt.rs` reads the test binary's undefined symbols with `nm -u` and fails if either is imported (a planted strong import is caught).
- **Tap scope.** One mono tap per stream:
  - *Global* (default): `initMonoGlobalTapButExcludeProcesses` with the process objects of our own PID, of `com.aftersight.app` and `com.aftersight.daemon`, and of every bundle id in `audio.excluded_bundle_ids_audio`. A bundle id covers its helpers (`com.google.Chrome` covers `com.google.Chrome.helper.renderer`, not `com.google.ChromeCanary`).
  - *Apps* (`meetings_only` with a detected meeting app, Prompt 11): `initMonoMixdownOfProcesses` with only that app's processes, still minus excluded and our own. No process yet is `Paused(NoMatchingProcess)`.
  - The process list is re-read on `kAudioHardwarePropertyProcessObjectList` and `kAudioHardwarePropertyDefaultOutputDevice` notifications and every 250 ms. A change that captures **less** (an excluded app started audio, the scope narrowed) is applied at once, even inside the restart window; any other change (output device, format, an excluded app quitting) restarts the tap at most once per 10 s.
- **Never muting.** Every tap sets `CATapMuteBehavior::Unmuted` explicitly and is private (`setPrivate(true)`); the aggregate device is private (`kAudioAggregateDeviceIsPrivateKey`), clocked by the default output device, with the tap in `kAudioAggregateDeviceTapListKey` and drift compensation on. A test reads `tap.rs` and fails on any muting behaviour or driver reference.
- **Lifecycle.** As the microphone ([ADR 0029](0029-microphone-capture-via-auhal.md)): every create, destroy, and query runs on its own control thread, `aftersight-tap-ctl`, with a 2 s deadline, the same late-open rule, and stops that always run. Lock and pause **destroy** the tap and aggregate (not mute them). Teardown is stop IOProc, destroy IOProc, destroy aggregate, destroy tap, free the context.
- **Real-time path.** An `AudioDeviceIOProc` on the aggregate mixes the tap's buffers to mono into a buffer allocated at open, counts blocks with and without a non-zero sample, and pushes into the ring. No allocation, lock, log, panic path, or system call of ours (checked by a source test).
- **Separate streams.** System audio is its own pipeline device (`kind = System`, a fixed synthetic id); `SplitSource` routes it to the tap backend and everything else to the microphone. Chunks are never mixed. Each `ScrubbedSegment` carries `kind` and `is_self` (true for microphone, false for system audio), so diarization (Prompt 10) can treat system audio as remote participants and the microphone as the user.
- **Denial.** With no status API, a tap that has delivered **no non-zero sample since it started**, while a process it captures reports `IsRunningOutput` for 30 s in total, is taken as denied: the tap is destroyed and the supervisor is `Faulted(PermissionDenied)` until resume, with: "System audio recording is off for Aftersight. Turn it on in System Settings > Privacy & Security > Screen & System Audio Recording (System Audio Recording Only), then resume system audio. Your microphone keeps recording." One non-zero sample disarms the check for that tap. Output from excluded processes does not count.
- **Usage string.** `NSAudioCaptureUsageDescription` is in `apps/desktop/src-tauri/Info.plist`, which Tauri merges into the bundle the daemon runs from; `tests/info_plist.rs` checks it is present, specific, and honest.

## Consequences

- 19 `unsafe` blocks in `mac/tap.rs` (about 400 lines), each with `// SAFETY:`. The supervisor, scope rules, and denial rule are plain Rust tested with mocks on every platform (21 tests, three planted regressions caught).
- `MacSystemAudio::simulating_macos(major, minor)` runs the real backend as if on an older macOS. It can only take taps away: below 14.2 the tap functions are not resolved. Tests use it for the no-tap path ([docs/testing/macos-audio-system.md](../testing/macos-audio-system.md)).
- **Untested on hardware.** No test creates a tap or starts an aggregate device, because that shows the prompt. Manual checks before release: prompt appears once on enable, capture follows a played tone, excluded app is silent in the tap, the user still hears everything, lock releases the tap.
- **Denial heuristic limits.** A false positive needs a captured app to report output for 30 s while the tap hears pure digital zeros (an app "playing" silence). A false negative is possible if a denied tap delivers non-zero noise; macOS is not documented to do either. Resume clears the fault.
- **Exclusion gap on launch.** An excluded app's first buffers after it starts audio can reach the tap before the next process-list read rebuilds it (a notification plus up to one 250 ms tick, plus the tap rebuild). Those samples go through VAD and STT like the rest; they are not dropped retroactively. `CATapDescription.bundleIDs` with process restore (macOS 26) can close this gap later, behind an availability check.
- **Format change.** If the tap's format rate differs from the output device's nominal rate, the first open fails, the tap's rate is remembered, and the next attempt (after the 10 s window) uses it.
- No new crates: only more features of `objc2-core-audio` (`objc2`, `objc2-foundation`), `objc2-core-foundation` (`CFArray`, `CFDictionary`, `CFNumber`), and `objc2-foundation` (`NSArray`, `NSProcessInfo`, `NSValue`).
