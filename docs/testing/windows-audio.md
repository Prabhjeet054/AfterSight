# Windows audio

This is the run sheet for `aftersight-audio-windows` (P2-07). It covers:

- the WASAPI microphone;
- process-loopback system audio;
- the excluded-app pause;
- meeting detection;
- the Windows inference backends.

The design and the verified API list are in [ADR 0044 "As built (P2-07)"](../adr/0044-windows-capture-api.md#as-built-p2-07).

**Status: not run on Windows yet. There are no numbers.** The code and these tests were written on macOS, and no Windows machine was available. What has run:

- **The Windows type-check is clean.** `cargo check --target x86_64-pc-windows-msvc --all-targets -p aftersight-audio-windows`, through cargo-xwin, covers the WASAPI layer, the live tests in `tests/live_windows.rs`, and the tone fixture in `examples/tone_player.rs`. It runs nothing. A deliberately planted type error in each file was reported, so both are really compiled. Clippy for the Windows target does not run from macOS (cargo-xwin with clippy fails with E0461), so the first Windows CI run will be the first lint of this code.
- **The portable tests pass on macOS** (`cargo test -p aftersight-audio-windows`):
  - 13 rule tests;
  - 12 adapter tests against a fake OS, including the shared audio conformance suite for both streams;
  - 3 tests of the live tests' tone analysis (`aftersight-audio/tests/tone_analysis.rs`, shared with the Linux backend since P2-10). A 1 kHz tone in noise peaks at 1 kHz, and a 40 dB gap between two tones measures within 1.5 dB, so the analyser can be trusted to pass or fail a live run.
- **A gap found while writing item 6, now fixed.** Turning microphone privacy off while recording gave `Faulted(PermissionRevoked)`, not the specified `Faulted(PermissionDenied)`. The Windows adapter now reports `PermissionDenied` (`MicPlatform::lost_permission`), and the fake-OS test `turning_microphone_privacy_off_while_recording_faults_as_permission_denied` covers it.

## How the tests map to the request

| Item | Test or step | What it measures |
| --- | --- | --- |
| 1. Conformance suite | `t1_the_audio_conformance_suite_passes_on_real_devices` | The shared `AudioSource` contract on the real microphone and on process loopback, plus the locked-session contract on both. |
| 2. Mic tone, FFT peak | `t2_the_microphone_hears_a_1khz_tone_for_30_s` | 30 s from the default microphone while the fixture plays 1 kHz. Welch FFT (2^15 points, Hann window): the peak must be within 10 Hz of 1 kHz and at least 20 dB above the noise floor. |
| 3. Unplug/replug, Bluetooth, 10 times | `t3_capture_follows_the_default_device_with_one_restart_per_10_s` | The supervisor's own worker, woken by the device notifier, as in the daemon. For each change, the time until the stream runs on the new default, which must be within 12.5 s (the 10 s guard plus slack). Every stream open is recorded; no device may be reopened within 10 s. |
| 4. Include mode | `t4_include_mode_captures_only_the_meeting_apps_tone` | `aftersight-fake-meeting.exe` (on the test's meeting list) plays 1 kHz, and `aftersight-other-player.exe` plays 2 kHz. The plan must target the fake meeting's pid; the capture must peak at 1 kHz, with 2 kHz more than 40 dB lower. |
| 5. Exclude mode, excluded app | `t5_an_excluded_app_playing_keeps_no_system_audio_and_capture_resumes_after` | With the other player excluded and playing for 20 s (while a non-excluded tone also plays): zero system-audio chunks are kept from the pause on, and `audio_dropped_excluded_app_active` grows. After it stops: the time to `Running`, and that system chunks are kept again. |
| 6. Privacy toggle | `t6_privacy_off_while_recording_faults_as_permission_denied_within_10_s`, plus D2 for screen capture | The time from the switch reading "Deny" to `Faulted(PermissionDenied)` (at most 10 s), that the device is released, and that the microphone runs again after access returns and you press Resume. |
| 7. Win+L | `t7_locking_releases_the_microphone_within_2_s_and_keeps_nothing`, plus D3 for the indicator | The time from the lock to our capture session ending (at most 2 s) and to the consent store dropping its "in use" mark. Zero chunks of either kind may overlap the locked interval, and recording must resume after unlock. |
| 8. Teams or Zoom call | `t8_a_real_call_is_detected_within_15_s_and_ends_within_90_s` | Real meeting signals through the real state machine: from `JOIN NOW` to `Started` (at most 15 s), 3 minutes in the call, then from `LEAVE NOW` to `Ended` (at most 90 s). The times include your reaction time. |
| 9. STT RTF per backend | `scripts/bench/windows-stt-rtf.ps1`, then PERF_BUDGET.md | `whisper-small` RTF on the CPU, Vulkan and CUDA builds over the Phase 1 eval sets. It must be under 0.5 on the CPU, or the deviation goes in ADR 0044. |

## Machines

- **Primary:** Windows 11 23H2 or later, x64, in a signed-in desktop session (not RDP), with speakers that the microphone can hear.
- **CPU-only class (for item 9):** the Windows reference laptop, a Core i5 or Ryzen 5 of the current or previous generation with 16 GB. Use the same machine for the CPU row, on power.
- **Devices for item 3:** a USB microphone and Bluetooth headphones with a microphone.
- **Software for item 8:** Microsoft Teams (new, `ms-teams.exe`) or Zoom, and a second account or a test meeting to join.
- **Software for item 9:** Python 3, the Vulkan SDK (for the `vulkan` row), and the CUDA toolkit plus an NVIDIA GPU (for the `cuda` row).
- **Tools:** Rust 1.100 (MSVC), Git, and PowerShell 7.

## Running the tests

Run each test on its own. `--nocapture` shows the prompts (`>>>` lines) and the `RESULT` lines:

```powershell
cargo test -p aftersight-audio-windows --test live_windows -- --ignored --nocapture --test-threads 1 t1_
```

`cargo test` builds `examples/tone_player.rs` too. The tests copy it to `%TEMP%\aftersight-audio-live-<pid>\` under the two image names. For items 4 and 5, nothing else should be playing sound. Keep the volume at a normal level, since the loopback tests capture what is rendered, not what the speaker plays.

| Test | What you do while it runs |
| --- | --- |
| t1 | Speak now and then (the microphone half). The fixture provides sound for the loopback half. |
| t2 | Put the speaker within about 50 cm of the microphone. Stay quiet for 30 s. |
| t3 | At the prompt, make 10 changes, waiting for each `followed` line: unplug the USB microphone, plug it back, connect the Bluetooth headphones, disconnect them, and repeat. In Settings > System > Sound, check which input is the default after each change; the test follows the default, whatever it is. |
| t4, t5 | Nothing. |
| t6 | At the first prompt, turn off Settings > Privacy & security > Microphone > "Let desktop apps access your microphone". At the second, turn it back on. |
| t7 | At the prompt, press Win+L, wait about 20 s on the lock screen, then unlock. |
| t8 | At `JOIN NOW`, join the call with the microphone on. Stay until `LEAVE NOW` (3 minutes after detection), then leave. |

## Daemon checks (D1 to D4)

These run the daemon on Windows, because some items are judged on the whole product.

### D1. Unit tests on a real desktop

Run `cargo test -p aftersight-audio-windows`. On Windows it also runs the OS-layer tests in `src/win/*`: processes, the registry, endpoints and sessions.

### D2. Item 6: screen capture continues

With the daemon recording audio and capturing the screen, turn microphone privacy off.

- Within 10 s, `GET /v1/health` must show the microphone `no_permission`.
- Screen capture must stay `running`, and new frames must keep arriving in search during the next minute.
- Turn privacy back on and press Resume: the microphone must return to `running`.

### D3. Item 7: the taskbar indicator

The lock screen hides the taskbar, so t7 measures what drives the indicator: our capture session and the consent store. This check looks at the indicator itself.

- With the daemon recording, note the microphone icon in the notification area.
- Press Win+L and unlock again after 5 s. The icon must be gone at the moment you unlock, and must return within about 10 s as recording resumes.
- Record whether you saw it disappear, and how long it took to return.

### D4. Meeting signals through the daemon

Repeat item 8 with the daemon running.

- The meeting must appear in the app, and the meeting's audio must be kept.
- Repeat with a Google Meet tab in Edge. This exercises the browser URL from screen capture.
- With only Aftersight recording, no meeting may start.

## Results

### Live tests

| Item | Test | Machine and Windows build | Result | Numbers (from the `RESULT` line) |
| --- | --- | --- | --- | --- |
| 1 | t1 | — | Not run | — |
| 2 | t2 | — | Not run | peak_hz —, tone_above_floor_db — |
| 3 | t3 | — | Not run | follow_ms_max —, closest_reopen_same_device_s — |
| 4 | t4 | — | Not run | peak_hz —, db_1khz_minus_2khz — |
| 5 | t5 | — | Not run | system_chunks_kept_while_excluded —, gate_dropped_excluded_ms —, resume_after_ms — |
| 6 | t6 | — | Not run | faulted_after_ms — |
| 7 | t7 | — | Not run | capture_session_gone_ms —, consent_store_off_ms —, chunks_kept_while_locked — |
| 8 | t8 | — | Not run | detected_after_s —, ended_after_s — |
| 9 | windows-stt-rtf.ps1 | — | Not run | `whisper-small` CPU RTF —, Vulkan —, CUDA — (PERF_BUDGET.md) |

### Extra checks

| Test | What it records | Result |
| --- | --- | --- |
| x1 | Privacy off at start: the activation fails with `E_ACCESSDENIED`, which Microsoft does not document | Not run |
| x2 | The consent store's `LastUsedTimeStop == 0` marks an open microphone, which is undocumented | Not run |
| x3 | Build, process-loopback availability, endpoints | Not run |

### Daemon checks

| Check | Machine and build | Result | Notes |
| --- | --- | --- | --- |
| D1 | — | Not run | — |
| D2 | — | Not run | — |
| D3 | — | Not run | — |
| D4 | — | Not run | — |

## If a number misses

- **Item 3, a reopen under 10 s.** This is a restart-guard bug: file it against `aftersight-audio::engine::mic`.
- **Item 3, following takes longer than 12.5 s.** Check whether the notifier fired (t3 runs the real worker). The supervisor's 250 ms poll is the fallback.
- **Item 4, 2 kHz present.** If the plan named the right pid, Windows' include mode leaked another process. Record the build, and re-check the 20348 versus 20438 question in ADR 0044.
- **Item 7, release over 2 s.** Compare `capture_session_gone_ms` with the supervisor tick (250 ms) plus the close time. Windows can report the session as active for a moment after `Stop`; record both figures.
- **Item 9, CPU RTF of 0.5 or more.** This is not a test failure. Record the number and a decision in ADR 0044, "As built (P2-07)", as PERF_BUDGET.md says.
