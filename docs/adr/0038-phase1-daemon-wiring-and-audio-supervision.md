# ADR 0038: Phase 1 in the daemon: start order, audio supervision, health v2

## Status

Accepted (Phase 1, Prompt 23). It extends the Phase 0 supervisor ([ADR 0013](0013-supervisor-progress.md) and the `aftersight-daemon` section of [ARCHITECTURE](../ARCHITECTURE.md)) and wires in the audio pipeline (Prompts 06–12), the governor (Prompt 14), the indexer (Prompt 16) and the LLM backend (Prompts 19–21).

## Context

Phase 0's daemon had one component that mattered: screen capture. Phase 1 adds seven, each able to fail on its own. A broken model, a missing microphone, an unanswered permission or a crash in the audio stack must not cost the user their screen history. Audio also records other people, so it has to stay off unless the user turned it on, acknowledged the notice, and macOS already granted the microphone.

## Decision

### Start order

`aftersightd` starts in `startup_plan()` order and logs each phase as `started`, `skipped` or `failed`:

keys → database (migrations) → model store verification → governor → screen → audio → meeting detector → indexer → LLM → API.

- Only keys, database, screen and API are required. A required phase that fails ends the start, as in Phase 0. A failure in any other phase degrades that component and the start goes on. Screen capture never waits on a Phase 1 component.
- The model store opens with the bundled signed manifest and hashes every installed model. If it does not verify, ML stays off; there is no unverified fallback (S14). Audio and the indexer both use this verified store; neither opens a second one. A model that is missing, or whose hash no longer matches, is reported by its component: the index section's `reason` is `model_missing`, `model_corrupt`, `manifest_unverified` or `load_failed`.
- **Audio starts only if every one of these holds**, read in this order:
  1. `audio.enabled`;
  2. the last three crashes were not in the audio or ML stack;
  3. an `audio_enable` acknowledgement exists for the current notice version and jurisdiction;
  4. microphone permission is already `Authorized`. This is read with `microphone_permission()`, which never prompts;
  5. the VAD and speech-to-text models verify.

  The first one that fails is the reason in `/v1/health`: `Disabled` for 1 (`off`) and 2 (`crash_loop_audio`), `Degraded` for the others (`no_consent`, `no_permission`, `models_unavailable`), because the user turned audio on and it is not running. The daemon looks again every 5 s, so audio starts once the user finishes the consent flow, with no restart.
- Before audio's workers start, chunks a previous run left `queued` for speech-to-text go back to `pending` (`requeue_audio`), so the backfill transcribes them. Without this, a chunk queued when the daemon stopped would wait forever.
- System audio starts only if:
  - `audio.system_audio` is on;
  - the mode is not `mic_only`;
  - process taps are available;
  - the user answered the system-audio prompt in the consent flow.

  The consent flow records that answer as an empty marker file, `system-audio.requested`, in the data directory. Starting a tap without it could show the macOS prompt unasked, for example when `system_audio` was set in `settings.toml` by hand. The prompt-capable constructors stay in `audio_consent.rs`, and capture lives in `audio_runtime.rs`.
- The meeting detector reads the screen pipeline's scrubbed browser URL through a sink wrapper. That URL stays in memory and is never logged.
- The LLM phase never fails the start. With `llm.enabled` and a pinned model and digest, the daemon probes the provider at start and then every 60 s: a TCP connect to the configured loopback URL (2 s), then the model's digest. It publishes `llm{state, model, reason}`, where `reason` is one of `no_governor`, `provider_down` (nothing listening, connect or timeout), `not_ollama`, `model_missing`, `model_changed` or `provider_error`. A non-loopback URL is refused by the provider, as it is for questions; the probe sends no prompt.

### Audio state machine

`AudioSupervisor` is separate from the screen `Supervisor` and is pure logic: a sample goes in, effects and a health section come out. The states are:

`Disabled → Starting → Running → (Paused | Muted | Degraded{reason} | Faulted{reason})`

The state is kept for audio overall and for each device (mic, system).

- `Faulted` (disk full, permission revoked) holds until the user resumes with `POST /v1/capture/resume`. The daemon sees the resume through `PauseGate::resumes()`; a fault clears only on explicit action, as on screen.
- Screen `Faulted` still clears only on a daemon restart. The two are not linked.

### Liveness is progress

Each tick reads, per device, `started_at`, `last_buffer_at` and `last_chunk_persisted_at`. Every 5 s it also reads the transcription backlog (the count and oldest start of chunks not `done`).

- **Stalled device.** A started device with no buffer for 10 s is `Degraded(Stalled)` and is restarted once. While it stays stalled, the next restart waits 30 s, doubling to 5 minutes, as screen does. A restart alone is not progress: the device stays `Stalled` through the new start's grace period, and the backoff is kept, until a buffer arrives. Only buffers again reset the backoff.
- The restart is done in place, through the device's supervisor: off, one tick, on, one tick. A supervisor tick reads the wanted state under its state lock, so a tick that waited behind another acts on the latest wish (before, a concurrent off-then-on could leave the microphone off).
- **Transcription lag.** If the oldest pending chunk is more than 15 minutes old, audio is `Degraded(TranscriptionLag)`.
- **Indexer lag.** If the oldest unembedded item is more than 1 hour old, the index section is `lagging`.
- `components_healthy` is false while either kind of lag holds, so lag is never reported as healthy.

### Disk pressure

The thresholds are the screen supervisor's:

| Free disk | Audio | Indexer |
| --- | --- | --- |
| Below 5 GB | The gate narrows to `meetings_only` (devices stay open; nothing outside a meeting is kept) | Pauses |
| Back above 6 GB | Returns to the configured mode | Resumes |
| Below 2 GB | `Faulted(DiskFull)`, along with screen | Paused |

A resume while the disk is still full faults audio again at the next tick, without a second notice.

### Shutdown

`shutdown_plan()`:

1. Stop audio sources, which releases the devices.
2. Flush the chunker, which persists a partial speech chunk.
3. Stop speech-to-text after the current chunk; the rest stay `pending` for the next start.
4. Stop triggers.
5. Drain the screen pipeline (5 s).
6. Stop the indexer and backfill.
7. Flush the writer.
8. Checkpoint the WAL.
9. End the session row.

### Health v2

`/v1/health` keeps every Phase 0 field at the top level, so old clients still parse it. It adds:

- `version: 2`;
- `audio{state, reasons, mode, devices[{kind, state, reason, last_chunk_age_ms, last_buffer_age_ms}], transcribe_backlog, transcribe_lag_ms}`;
- `index{…, lag_ms, paused, lagging}`;
- `llm{state, model, reason}`;
- `index.reason` (why the indexer is not running: `disabled`, `no_governor`, `manifest_unverified`, `model_missing`, `model_corrupt`, `load_failed`);
- `components_healthy`.

`governor` is unchanged. Devices are listed by kind only. No device name, uid or uid hash appears in health or at info level. The only device identifiers the API returns are the uid hashes of `audio.devices`, in the admin-scoped settings route; no route returns a device name. Nothing captured appears.

### Crash-site classes

The panic hook records the class of each crash site in `supervisor.crash-site`, with the timestamp. The class comes from the panicking thread's name, then from the source file:

| Class | Threads | Source files |
| --- | --- | --- |
| `audio` | `aftersight-audio*`, `aftersight-mic`, `aftersight-system-audio`, `aftersight-tap-ctl`, `aftersight-meetings`, `aftersight-ml-stt`, `aftersight-ml-diarize` | the audio, Whisper and Parakeet crates |
| `ml` | other `aftersight-ml-*` pools, `aftersight-governor` | the embed, LLM, governor and ONNX Runtime crates |
| `other` | anything else | anything else |

- If the last three crashes in 24 hours were all `audio` or `ml`, the next start leaves audio `Disabled(crash_loop_audio)`. Screen capture runs. Time alone does not bring audio back.
- The user's resume clears the audio crash history and starts audio.
- The Phase 0 rule (three crashes in 10 minutes start in `Stopped(CrashLoop)`) still reads the same log, with one precedence rule. Three fast audio crashes meet both rules; the audio rule is applied first, once: screen runs with audio off, and the daemon writes `supervisor.audio-off`. If the process crashes again while that marker exists, the crash is not the audio stack's to excuse, and the Phase 0 rule stops capture. A run that clears the audio rule removes the marker. Crashes of mixed classes, or any `other` crash, are never excused.

## Testing

The Testing 23 integration tests (`crates/aftersight-daemon/src/phase1_tests.rs`, notes in [docs/testing/phase1-daemon.md](../testing/phase1-daemon.md)) run this orchestration (`phase1.rs`, behind the `AudioBackend` seam) with mock devices, a test clock and fake free disk; the macOS backend supplies only Core Audio, permission reads and the model loader. `scripts/bench/phase1-soak.sh` is the 30-minute live run.

## Consequences

- A broken audio stack costs audio, not screen history. The cost is a second state machine, and a health document clients must read section by section.
- **Native crashes are not classified.** A crash inside native code that never reaches the Rust panic hook (a signal in Core Audio, whisper.cpp or ONNX Runtime) is recorded as `unknown`. It counts toward the Phase 0 loop but not the audio one, so a native audio crash loop is caught only by the 10-minute screen rule. A signal handler that classifies the faulting frame would need async-signal-safe unwinding; it is left for later.
- Narrowing to `meetings_only` under disk pressure keeps devices open, so recording resumes at once when a meeting starts. The microphone indicator stays on in that time, which matches what the user enabled.
- `microphone_permission()` is the only permission read at start, and it never prompts. Requesting permission stays in the consent flow (`audio_consent.rs`).
