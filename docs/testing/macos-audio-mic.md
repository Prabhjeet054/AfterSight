# macOS microphone capture

Tests for `aftersight-audio-macos` (Phase 1, Prompt 06). The state machine, the control thread, logging, and the no-prompt rule are automated. Everything that needs a real microphone, a person, or System Settings is in the manual checklist below, run through the harness `mic_harness`.

Run the automated tests with:

```text
cargo nextest run -p aftersight-audio -p aftersight-audio-macos
```

Two tests stay `#[ignore]`: `request_microphone_access_is_manual` (shows the Microphone prompt) and `a_played_tone_is_heard_at_its_frequency_after_resampling` (needs permission and speakers).

## Before the manual steps: grant Microphone to your terminal

The harness and the tone test run as your terminal, so macOS asks on its behalf. They never open the microphone unless permission is already `Authorized`, because opening it while the status is undetermined would show the prompt.

- Status `NotDetermined`: run `cargo test -p aftersight-audio-macos request_microphone_access_is_manual -- --ignored` once and allow the prompt.
- Status `Denied` (the harness prints `permission now Denied`): System Settings → Privacy & Security → Microphone → turn your terminal on, then restart the terminal.

## Automated results (2026-12-12)

| # | Check | Result |
| --- | --- | --- |
| 1 | Device-change state machine, mock device list (`supervisor::tests`) | Pass. Plugging in a non-default device: 0 restarts. Unplugging the default: one stop and one start on the new default. Default switch: Stopped(old), Started(new). **20 changes in 2 s: 1 restart**, then the last default starts once when the 10 s window ends. Flapping every second for 60 s: restarts at least 10 s apart (6 in 60 s). |
| 1 | Transitions logged at info with the hash only (`tests/log_no_names.rs`) | Pass. Lines read `microphone state=Running reason=None device=Some(AudioDeviceId("5d8f…")) restarts=1`. A device named "Alex's AirPods Pro" and the raw UID never appear. |
| 2 | Tone detector through the resampler (`tests/mic_live.rs`, synthetic) | Pass. A 1 kHz tone at 48 kHz with noise, resampled to 16 kHz: every 1 s window peaks at 1000 Hz, more than 10× the median bin. |
| 6 | No prompt-capable call outside its one allowed file (`tests/no_prompt.rs`) | Pass. 100+ Rust files in `crates/` and the desktop app scanned. `requestAccessForMediaType` exists only in `mac/permission.rs`; `AudioOutputUnitStart` only in `mac/auhal.rs`; no `AVCaptureDeviceInput`, `AVAudioEngine`, `AVAudioRecorder`, or `requestRecordPermission`. |
| 6 | Undetermined permission never opens the microphone (`supervisor::tests`) | Pass. 30 ticks with `NotDetermined`: `Stopped(NeedsConsent)`, no device started. |
| 7 | Memory soak, mock device (`mic_harness --mock`, release) | Pass. 60 simulated minutes (4 s wall): 514 chunks, 0 overruns, RSS 18.5 → 18.9 MB (**+0.5 MB**). 600 simulated minutes (41 s): 5,143 chunks, 0 overruns, RSS 18.0 → 18.9 MB (+0.8 MB). This covers the pipeline and supervisor code; the real-device soak is step 7 below. |

## Manual checklist

Start the harness (release build) in a terminal that has Microphone permission:

```text
cargo run --release -p aftersight-audio-macos --example mic_harness -- --minutes 60
```

It prints health changes, `DeviceChanged` events (hashes only), screen lock and unlock, "lock -> microphone released in N ms" (read from Core Audio's `kAudioDevicePropertyDeviceIsRunningSomewhere`, the state behind the orange indicator), "capture on the new default in N ms", "permission revoked -> Faulted in N ms", RSS every minute, and a summary. It stores chunk times only, never audio or text. Pause it by creating the file it names at startup.

1. **Tone (item 2).** Speakers on at about half volume, built-in microphone as the default input, a quiet room. Run `cargo test -p aftersight-audio-macos --test mic_live -- --ignored --nocapture`. Expected: at least 80% of the 1 s windows peak at 1000 ± 15 Hz with at least 10× the median, more than 29 s captured, 0 overruns.
2. **AirPods (item 3).** With the harness running, connect AirPods (they become the default input), wait 15 s, disconnect them. Expected each time: `default input -> …`, then `DeviceChanged … Stopped` and `DeviceChanged … Started`, and `capture on the new default in N ms` with N < 3,000. No device name in the output. If you reconnect within 10 s of the last switch, the switch waits for the 10 s window (`RestartDeferred`); that is the restart guard.
3. **Lock (item 4).** Speak, then lock the screen (Ctrl-Cmd-Q) for 30 s, keep speaking, unlock. Expected: `health Paused Some(Locked)`, `lock -> microphone released in N ms` with N < 2,000, the orange indicator off while locked, capture resumes after unlock. The summary's `chunks with audio inside a lock` is 0. To watch the system's view as well: `log stream --predicate 'subsystem == "com.apple.coreaudio"' --style compact`.
4. **Revoke (item 5).** With the harness running, turn your terminal off in System Settings → Privacy & Security → Microphone. Expected within 10 s: `permission now Denied`, `health Faulted Some(PermissionRevoked)`, `permission revoked -> Faulted in N ms`, and the harness keeps running (no crash). Screen capture is a separate crate with separate health: `aftersight-audio-macos` does not depend on `aftersight-capture*` (`scripts/check_deps.py`). Recheck with `aftersightd` running once the daemon owns audio (Prompt 12).
5. **Daemon launch (item 6).** Once the daemon links audio (Prompt 12): `tccutil reset Microphone` for the app's bundle id, start `aftersightd`, and confirm no dialog appears and `/usr/bin/log show --last 2m --predicate 'process == "tccd" AND eventMessage CONTAINS "AUTHREQ_PROMPTING"'` is empty (in zsh, plain `log` is a shell builtin). Until then, see the evidence below.
6. **Soak (item 7).** Run the harness for 60 minutes on an idle machine. Expected in the summary: RSS growth from minute 1 to the end under 10 MB, overruns 0, render errors 0.

## Run on 2026-12-12

| Step | Result |
| --- | --- |
| 1. Tone at 1 kHz | Not run. Microphone permission for this session's terminal is `Denied`; the live test refuses to open the microphone without it. |
| 2. AirPods switch < 3 s | Not run (needs AirPods and a person). |
| 3. Lock releases the mic < 2 s, no chunks while locked | Not run (needs permission and a person). |
| 4. Revoke → `Faulted` < 10 s, no crash | Partly. With permission already `Denied`, the harness reported `Faulted(PermissionRevoked)` 0.1 s after start, opened nothing (0 callbacks), and ran its full minute. The live revoke-while-capturing case is not run. |
| 5. Daemon never prompts | Pass. See below. |
| 6. 60-minute real-device soak | Not run (needs permission). The mock soak above passed. |

### Daemon launch evidence

Binary: debug `aftersightd` built from this tree.

- `otool -L` links Vision, ApplicationServices, CoreServices, AppKit, ScreenCaptureKit, CoreGraphics, Foundation, Security and others. It does not link AVFoundation, AudioToolbox, or CoreAudio.
- `nm -u` has no `AVCaptureDevice`, `AVMediaTypeAudio`, `AudioComponent*`, `AudioOutputUnit*`, `AudioUnit*`, `AudioObject*`, or `requestAccess*` import.
- `tests/no_prompt.rs` fails if the daemon or the desktop app starts depending on `aftersight-audio-macos`, so this check is redone when Prompt 12 wires audio in.
- **Prompt 12 (2026-12-14): redo needed.** The daemon now links `aftersight-audio-macos` for the consent flow, only from `src/audio_consent.rs`, which prompts only on `POST /v1/audio/permissions/request` after "I understand". `tests/no_prompt.rs` allows that one file and checks `boot.rs` asks for nothing. The `otool`/`nm` lines above therefore no longer hold for new builds, and step 5 must be rerun by a person on a Mac (`tccutil reset Microphone`, start `aftersightd`, `/usr/bin/log show` empty). It was not run from this session, which must never trigger a permission prompt.
- The harness ran a full minute through `MacMicrophone` and `MicSupervisor` with permission `Denied`. Correction (2026-12-13): the original check ran `log show` in zsh, where `log` is a shell builtin, so it printed nothing and proved nothing. Rechecked with `/usr/bin/log show --last 2d --predicate 'process == "tccd" AND eventMessage CONTAINS "AUTHREQ_PROMPTING"'` (retained from 2026-12-11 13:59, covering this run): no prompt at all until the approved system-audio test on 2026-12-13. Use `/usr/bin/log` in zsh.
