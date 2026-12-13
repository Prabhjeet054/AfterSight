# macOS system audio capture

Tests for system audio in `aftersight-audio-macos` (Phase 1, Prompt 07; design in [ADR 0030](../adr/0030-system-audio-via-process-taps.md)). The supervisor rules, the scope plan, the denial heuristic, the old-macOS path, and the link and prompt checks are automated. Everything that creates a process tap is `#[ignore]`, because starting a tap shows the system-audio permission prompt the first time, and those tests play tones.

Automated:

```text
cargo test -p aftersight-audio -p aftersight-audio-macos
```

Live (macOS 14.2+, speakers or headphones on, moderate volume, nothing else playing):

```text
cargo test -p aftersight-audio-macos --test system_live -- --ignored --nocapture --test-threads=1
```

`--test-threads=1` matters: the tests play tones and would hear each other.

## Before the live tests

- **System audio permission.** The tests run as your terminal (or IDE), so macOS asks on its behalf the first time a tap starts. Allow it. If you denied it earlier: System Settings → Privacy & Security → Screen & System Audio Recording → "System Audio Recording Only" → add or turn on your terminal, then restart the terminal. A denied tap is not documented to fail; it delivers silence, and the capture helper then stops with this same instruction ("the tap delivered only silence").
- **Usage string.** The app declares `NSAudioCaptureUsageDescription` in its `Info.plist`. A test binary has no bundle, so the prompt and the usage string come from the terminal app. How a terminal without that key behaves is not documented. If the tap fails or stays silent with the permission on, try Terminal.app and record which terminal worked in the run log.
- **Automation (item 2 only).** The exclusion test drives Music with AppleScript, so the first run asks to let your terminal control Music. It adds the generated tone file to the Music library, plays it on repeat, and deletes the track afterwards. If Music copies imports into its media folder, the copied file stays there; delete `tone-1k` from it by hand.
- **Microphone (item 1, mic half).** Needs Microphone permission for the terminal (see [macos-audio-mic.md](macos-audio-mic.md)) and headphones in a quiet room.

## How "contains the tone" is decided

The captured stream goes through the pipeline's 16 kHz resampler, then a Goertzel detector looks at each 1 s window. It computes the power at the tone's frequency divided by the median power on a 10 Hz grid from 200 Hz to 4 kHz.

- **Present:** at least 80% of windows score 10× or more.
- **Absent:** at most 10% of windows reach 10×. A frequency with no tone is a noise bin, which often scores 3–4× and reaches 10× in about one window in a thousand.

A played tone scores in the thousands. `the_detector_tells_a_present_tone_from_an_absent_one` checks both rules on synthetic audio, including that a 1 kHz leak 30 dB under a 2 kHz tone is *not* counted as absent. The first 2 s of each capture are dropped (tap start, players starting).

## Automated results (2026-12-13, macOS 27.2.1)

| # | Check | Result |
| --- | --- | --- |
| 5 | Without taps, system audio is Unavailable and the mic keeps running (`system_live::without_taps_system_audio_is_unavailable_and_the_mic_keeps_running`) | Pass. Uses `MacSystemAudio::simulating_macos(14, 1)`, the test flag, on this Mac: the real backend, with the tap functions left unresolved. System audio: `Stopped(Unavailable(OsTooOld { 14, 1 }))`, guidance "Recording system audio needs macOS 14.2 or later. Your microphone keeps recording." Mic supervisor on the same pipeline: `Running`, stream started. A direct start with a plan fails, 0 tap callbacks, and the process's tap count is unchanged. |
| 5 | Availability rule (`system::tests::taps_need_macos_14_2_and_the_tap_api`, `mac::tests::availability_follows_the_os_version_and_the_tap_symbols`) | Pass. 13.6 and 14.1 → `OsTooOld`; 14.2 without symbols → `TapApiMissing`; on this Mac (27.2.1) the symbols resolve and availability is `Ok`. |
| 5 | Binaries launch on 14.0 (`no_prompt::the_tap_functions_are_not_linked_so_the_app_launches_on_macos_14_0`) | Pass. `nm -u` on a binary holding the tap code lists Core Audio imports but neither `_AudioHardwareCreateProcessTap` nor `_AudioHardwareDestroyProcessTap`. A planted direct call was caught. |
| 2 | Scope plan (`system::tests`) | Pass. The global tap excludes our pid, `com.aftersight.app`, `com.aftersight.daemon`, and each excluded bundle id with its helpers (`com.google.Chrome.helper` yes, `com.google.ChromeCanary` no). An excluded app starting audio is cut out on the next tick, even inside the 10 s window. Its quitting waits for the window. |
| 3 | Our own process, real HAL (`system_live::our_own_playing_process_is_listed_and_excluded_from_every_plan`, ignored but makes no tap) | Pass, run explicitly. While this test process played a quiet tone through the default output, Core Audio listed it as one process object (`object 113, pid 70649, bundle_id None, running_output true`). The global plan excludes it. A test binary has no bundle id, so the pid match is what excludes it; the bundled app is also excluded by bundle id. |
| 4 | Every tap unmuted (`mac::tests::every_tap_is_unmuted_and_private`) | Pass (source check). `CATapMuteBehavior::Unmuted` is set explicitly; no `Muted`, `MutedWhenTapped`, or virtual driver reference. Hearing it is manual step 4. |
| 6 | Lock and pause destroy the tap (`system::tests::locking_or_pausing_destroys_the_tap`) | Pass (mock). The leak count on real taps is live step 6. |
| 6 | A tap rate unlike the output rate is retried at once (`system::tests::a_tap_rate_unlike_the_output_rate_is_retried_at_once_not_after_ten_seconds`, `an_unreadable_tap_format_is_still_retried_only_once_per_window`) | Pass. Added after live step 6 found the 10 s delay (see findings). A planted regression was caught. |
| — | No call that can prompt outside its allowed files (`no_prompt`) | Pass. Tap creation, aggregate creation, and `AudioDeviceStart` exist only in `src/mac/tap.rs`; `MacSystemAudio` is used only in the crate and the ignored live tests. |
| — | Mic and system audio never mixed (`aftersight-audio/tests/mic_and_system.rs`) | Pass. Simultaneous streams keep their own chunks and timings; segments carry `kind`, and `is_self` is true only for the mic. |

These automated tests show no prompt. Checked with `/usr/bin/log show --last 2d --predicate 'process == "tccd" AND eventMessage CONTAINS "AUTHREQ_PROMPTING"'`: the only prompt since the log begins (2026-12-11) is the approved live run below. In zsh, plain `log` is a shell builtin and prints nothing; use `/usr/bin/log`.

## Live checklist

Run on 2026-12-13 with the user's approval; results in the run log and findings below.

| # | Step | Test / action | Pass when |
| --- | --- | --- | --- |
| 1a | 1 kHz tone from `afplay` reaches the system stream | `the_system_stream_contains_a_played_tone` | 1 kHz present (≥ 80% of windows ≥ 10×), 0 overruns, blocks with sound > 0 |
| 1b | The mic stream does not contain it (headphones, quiet room) | `the_mic_stream_does_not_contain_the_tone_with_headphones` | 1 kHz absent from the mic (≤ 10% of windows ≥ 10×) |
| 2 | Music excluded: 1 kHz from Music, 2 kHz from `afplay` | `an_excluded_app_is_absent_while_other_sound_is_captured` (excludes `com.apple.Music`) | Music's processes are listed as playing and are outside the plan; 2 kHz present, 1 kHz absent |
| 3 | Our own sound never reaches the tap | `our_own_sound_never_reaches_the_tap`: 1 kHz from this process, 2 kHz from `afplay` | 2 kHz present, 1 kHz absent. With the app wired (Prompt 12), repeat by playing a sound from Aftersight while the daemon captures. |
| 4 | Non-muting | Manual: run 1a and listen | The tone is heard at the same volume throughout, and when the tap starts and stops there is no dropout or level change. Also play a video with sound during a capture: still audible. |
| 5 | Old macOS | Automated above (simulated 14.1). On a real 14.0/14.1 machine: launch the app | The app launches; system audio reports Unavailable with the 14.2 reason; the mic records |
| 6 | 20 lock/unlock + 20 pause/resume cycles, no leaks | `twenty_lock_and_pause_cycles_leave_no_tap_or_aggregate_behind` | Every release leaves the in-process (devices, taps) count at the baseline, and every resume brings back exactly one tap. After the run, both that count and the `system_profiler SPAudioDataType` device count equal the baseline. Each release takes < 2 s. |

For step 6, the in-process count is the one that matters. The tap and its private aggregate are visible in-process (the count went from (4 devices, 0 taps) to (5, 1) while running). They are expected to be invisible to other processes such as `system_profiler`, so its count only shows that no public device leaked. After the test, also check Audio MIDI Setup: no "Aftersight system audio" device.

## Run log

| Date | Mac / macOS | Steps | Result | Notes |
| --- | --- | --- | --- | --- |
| 2026-12-13 | this dev Mac, 27.2.1 | automated, 3 (HAL half) | Pass | |
| 2026-12-13 | this dev Mac, 27.2.1, run from Cursor's terminal | 1a | Pass | 1 kHz in 11/11 windows, 15–292× the median. 1,291 blocks with sound, 1 silent, 0 overruns. The first attempt timed out while the prompt was open (finding 1). |
| 2026-12-13 | same | 1b | Not run | Microphone permission is `Denied` for the terminal; the test refuses to open the mic. Needs Microphone on plus headphones. |
| 2026-12-13 | same | 2 | Pass (first run) | Music (`com.apple.Music`, pid 74110, `running_output` true) was outside the plan `GlobalExcluding([113, 115])`. 1 kHz from Music: 0–1× in every window (absent). 2 kHz from `afplay`: 25–27× in every window (present). The track cleanup then timed out (finding 3). A second run stopped at its own guard because Music launched but was not yet playing; not retried. |
| 2026-12-13 | same | 3 | Pass | 1 kHz from this process: 0–1× in every window (absent). 2 kHz from `afplay`: 25–27× (present). This process was listed as playing and was outside the plan. |
| 2026-12-13 | same | 4 | Not done | Needs a person listening during 1a. |
| 2026-12-13 | same | 6 | Pass | Baseline (4 devices, 0 taps) in-process and 4 devices in `system_profiler`. Running: (5, 1). Across 20 lock and 20 pause cycles, every release returned to (4, 0) and every resume to (5, 1). Worst release 3.9 ms; Core Audio's lists caught up within 6.5 ms. After: (4, 0) and 4. 0 restarts after the finding 2 fix (1 before). |

## Findings from the live run

1. **The first tap start blocks while the prompt is open.** TCC logged `AUTHREQ_PROMPTING service=kTCCServiceAudioCapture` for the responsible app (Cursor, which ran the test), with a decision recorded about 4.5 s later. `AudioDeviceStart` waited for the answer, so the 2 s deadline expired. The control thread then closed the late open, as designed. In the daemon, the first enable reports `StartFailed`, and once the user answers, the next attempt (within 10 s) runs. Prompt 12 should show "approve the macOS prompt" while it is pending rather than an error, or give the first open a longer deadline.
2. **The tap's rate differs from the output device's nominal rate on this Mac.** The first open always failed on the format, and the retry waited out the 10 s window (the leak test hid the delay behind its fake clock: "restarts 1"). Fixed: when an open fails on the format and the next snapshot reports a different tap rate, the retry at that rate follows on the next tick. A format we cannot read is still retried at most once per 10 s. Live step 6 now shows 0 restarts.
3. **Driving Music by AppleScript is unreliable.** After the first run, Music stopped answering Apple Events (`-1712`, timed out), kept repeating the tone, and had to be quit. The helper now has a 10 s timeout on every call, no repeat mode, quits Music if the test launched it, and prints the track's persistent ID when it cannot delete it. Each run still adds a `tone-1k` track that may need deleting by hand.
4. **Releases are fast and clean.** Destroying the tap and aggregate takes a few ms, and Core Audio's object lists show the release within about 6.5 ms. The leak test waits up to 2 s for the lists before comparing.
