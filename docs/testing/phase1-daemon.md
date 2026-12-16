# The Phase 1 daemon (Phase 1 Testing 23)

What Testing prompt 23 asks for, the test that answers each item, and what it found. Items 1 to 6 are in `crates/aftersight-daemon/src/phase1_tests.rs`. They run the daemon's own Phase 1 orchestration (`phase1.rs`: the audio host, its supervisor, the indexer, the LLM probe, the crash log and the panic hook) over a real encrypted database and the real audio pipeline and store. The macOS parts sit behind the `AudioBackend` seam and are replaced by a mock microphone (`MockAudioSource` plus a fake device list), an energy VAD and a canned, held or panicking speech-to-text. Time is a `TestClock`, free disk is a number per tick, and the model store uses a test-signed manifest over a local HTTPS host. Item 7 is a live run you start yourself.

```sh
cargo nextest run -p aftersight-daemon --lib -E 'test(phase1_tests)'
scripts/bench/phase1-soak.sh --minutes 30   # item 7, live; see below
```

Run on an M3 Pro, macOS 27.2, 2026-12-16. Items 1 to 6 take about 3 s together.

| Item | Test | Result |
| --- | --- | --- |
| 1. Each Phase 1 component failing at start | `each_phase1_failure_at_start_degrades_only_its_component` | Pass. In every case screen capture stays `Running` with no screen reason, and only the failing section changes. No speech-to-text or VAD model (the store's manifest has none): audio `Degraded[models_unavailable]`. No microphone permission: audio `Degraded[no_permission]`; permission is read, never requested. Ollama down (a loopback port nothing listens on): `llm` `Unavailable(provider_down)`, audio still `Running`. Embedding model corrupt (installed, then one byte flipped): `index.running=false`, `reason=model_corrupt`. All four together: each section reports its own reason, and audio shows the first failed precondition (`no_permission`). Nothing failing: `components_healthy=true`. |
| 2. Audio device stall | `a_stalled_microphone_degrades_within_15_s_restarts_once_and_backs_off` | **Pass after two fixes** (see below). After the last buffer, audio is `Degraded[stalled]` at 10 s (limit 15 s). The device restarts once when the stall is seen, then after 30 s and 60 s more (the backoff doubles), and stays `stalled` between restarts. Buffers again: `Running`. |
| 3. STT backlog older than the threshold | `a_transcription_backlog_past_15_min_degrades_and_clears_when_drained` | Pass. A chunk held by speech-to-text is fine when fresh. 15 min and 1 s later audio is `Degraded[transcription_lag]`, `transcribe_lag_ms` is over 15 min and `components_healthy=false`. Released, the chunk is transcribed, the backlog drains to 0 and the reason clears. |
| 4. Disk pressure with a fake free-disk number | `disk_pressure_narrows_audio_pauses_the_indexer_and_faults_at_2_gb` | Pass. 100 GB: `always`, speech kept. Under 5 GB: mode `meetings_only`, `Degraded[disk_low]`, indexer paused, and speech outside a meeting is not kept. 5.5 GB: still narrowed, with no second pause call (hysteresis). 6 GB: back to `always`, indexer resumed, speech kept again. Under 2 GB: `Faulted[disk_full]`, indexer paused, microphone released. Freeing disk alone keeps the fault; the user's resume reopens the microphone and audio is `Running`. Screen is `Running` throughout. |
| 5. SIGTERM mid-speech | `shutdown_mid_speech_keeps_the_partial_chunk_and_transcribes_it_after_restart` | **Pass after a fix** (see below). 2 s of speech with no pause after it, speech-to-text busy. The `shutdown_plan()` audio steps release the device first, then flush the chunker, which stores the partial chunk (backlog 1, no transcript), then stop speech-to-text, then flush and checkpoint. No `*.tmp` file is left under the data or media directories and the `-wal` file is empty. On the next start the chunk is transcribed (pending to done), with the expected text. |
| 6. Crash loop inside a mock STT | `three_crashes_in_speech_to_text_disable_audio_and_screen_runs` | Pass. The test runs itself three times as a child process (`crash_child`), each with the panic hook installed and a speech-to-text that panics on the governor's `aftersight-ml-stt` thread. Each exits 101 with crash site `audio` and no captured text on stderr. The fourth start's screen gate is `Run`. Audio is `Disabled[crash_loop_audio]` and no device is built; six more ticks do not change that. The user's resume reopens the microphone and clears the audio crash history. |
| 7. Real run: 30 min, always mode, podcast playing | `scripts/bench/phase1-soak.sh` | **Not run here.** It needs the real microphone and a person's desktop, so you run it. See below. |

## What items 2 and 5 changed

**Item 2: a restart was lost (`aftersight-audio-macos`).** The first run saw one restart and then the microphone stayed closed, reported as `no_device`. A restart is off, then on, through the device's supervisor. `MicSupervisor::tick` and `SystemSupervisor::tick` read the wanted state before taking the state lock. A tick from the supervisor's own thread that read "off", then waited behind the restart's tick, applied that stale "off" after the restart had asked for "on". Both supervisors now read the wanted state under the state lock, so a tick that waited acts on the latest wish. The restart also ticks once after switching back on, so the next sample sees the new start.

**Item 2: a restart reset the backoff (`audio_supervisor.rs`).** A restarted device is in its start grace period, which looked like progress, so it returned to `Running` and the backoff started over. A stall restart now leaves the device `Stalled` until a buffer arrives, and keeps the backoff.

**Item 5: chunks left queued were never transcribed (`phase1.rs`).** `requeue_after_restart` existed but the daemon never called it. A chunk that was `queued` for speech-to-text when the daemon stopped stayed `queued` after the restart, where the backfill (which only claims `pending`) never sees it. Audio now calls `requeue_audio()` before its workers start. It calls the writer directly from async code: `DbAudioStore`'s blocking helpers refuse to run on a thread with a Tokio runtime context, which includes `spawn_blocking`.

## Other changes made for these tests

- **The orchestration moved to `phase1.rs`**, behind an `AudioBackend` trait (permission read, engines, devices), so the tests run the same code `boot_mac.rs` runs.
- **Enabled but blocked is `Degraded`.** Audio that is on but cannot start (no consent, no permission, no models, start failed) is `Degraded` with that reason. It was `Disabled`, which read as healthy.
- **`CrashLoop` is now `Disabled(crash_loop_audio)`** (`AudioReason::CrashLoopAudio`), not `Faulted`.
- **Crash-rule precedence.** Three fast audio crashes meet both the audio rule and the 10-minute screen rule. The audio rule applies first, once (marker `supervisor.audio-off`); a further crash stops capture.
- **Reasons for the index and the LLM.** `index.reason` and `llm.reason` are new in `/v1/health`, the OpenAPI file and `client-ts`. The LLM is probed at start and every 60 s: a loopback TCP check, then the model digest, with no prompt sent. The indexer uses the model store verified at start.
- **`aftersight status --json`** now includes `audio`, `llm` and `components_healthy`, which the soak script reads.

## Item 7: the live soak

```sh
scripts/bench/phase1-soak.sh --minutes 30
```

Before starting:

- a release `aftersightd` is running with capture on;
- audio is enabled through the app's consent flow, in mode `always`;
- the speech-to-text and VAD models are installed;
- a podcast is playing where the microphone hears it.

The script checks those first and stops if they don't hold. It never drives the keyboard or any app and never asks for a permission. It samples `aftersightd` CPU time and RSS every 5 s, and `aftersight status --json` every 15 s. It prints:

- CPU, as a % of one core: average and p95;
- RSS: average, p95 and max;
- transcript lag: p95 and max;
- how often audio was `Running`, and every audio reason seen;
- the final HealthReport.

Everything goes to `target/bench/phase1-soak-<time>/report.txt`. The samples hold states, counts and ages only, no transcript text.

Model downloads need a signed manifest. Until `models/manifest.pub` holds the release key, a real daemon verifies no model, and audio reports `models_unavailable`. That is the expected S14 behaviour, so item 7 can only run once the manifest key is in place.
