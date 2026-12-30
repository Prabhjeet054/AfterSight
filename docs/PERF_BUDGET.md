# Performance budget

Phase 0 targets for an M1 or M2 MacBook Air on power, default settings, release build of `aftersightd`. The top line has not been measured yet: the 60-minute bench below exists but has not been run on reference hardware. Stage numbers come from the prompts that own each stage.

## Defaults the storage number assumes

- Idle capture every 30 seconds, and only while the user has been active in the last 60 seconds.
- At least 1500 ms between captures of the same monitor.
- Triggers inside 300 ms collapse to one capture.
- Unchanged frames are skipped (dHash Hamming distance at most 4, and the accessibility text hash is unchanged).
- JPEG quality 70, longest side at most 2560, metadata stripped.
- Encryption on (SQLCipher and ASM1). The budget includes that cost.

Retention (`keep_days` 30, `max_storage_gb` 20) is a cap, not a substitute for the daily growth number. A day that writes 1.5 GB has already missed the budget, even if a later cleanup deletes it.

## Top line

| Budget | Target | Measured |
| --- | --- | --- |
| CPU, idle (user away, no triggers) | average under 3% for `aftersightd` | — |
| CPU, active use (switch apps, scroll, type) | average under 8% for `aftersightd` | — |
| Resident memory of `aftersightd` | under 300 MB during the workload | — |
| Capture to searchable, p95 | under 5 seconds from trigger accepted to the frame returned by search | — |
| New storage per 8-hour day | under 1.5 GB at the defaults above | — |
| Silent frame loss | zero. Every skipped or dropped frame increments a metric with a reason | — |

The desktop app is not part of the 300 MB figure. The daemon is the process that runs all day. UI memory is recorded separately when the window is open and is not allowed to push the daemon over its own cap.

Capture-to-searchable includes the accessibility walk or one OCR pass, scrubbing, JPEG encode, ASM1 encryption, the atomic write, and the writer batch (at most 250 ms). OCR's own deadline is 3 seconds, so a single OCR frame still fits inside 5 seconds.

## Silent loss

After coalescing, for a scenario with a known trigger count:

```
persisted + skipped + dropped = triggers
```

Each term is split by reason (`unchanged`, `paused`, `locked`, `excluded`, `private_window`, `secure_field`, `backpressure`, `stage_timeout`, `disk`, and the rest of the gate). A frame that vanishes without a reason is a bug, not a performance tradeoff. The pipeline test in prompt 15 is the first proof. The 60-minute bench prints the same counters.

## Stage budgets

These exist so a stage can be rejected before the full-day bench exists. They are necessary for the top line, not a second product promise.

| Stage | Target | Where it is measured | Measured |
| --- | --- | --- | --- |
| Scrub 10 KB of mixed text | under 2 ms | prompt 10, criterion | 0.617 ms median |
| Encrypt and write a 400 KB JPEG (ASM1) | under 3 ms on Apple Silicon | prompt 08, criterion | 10.2 ms median encrypt+fsync; cipher alone 0.92 ms |
| Single-term search, 50,000 frames | p95 under 150 ms | prompt 13 | 1.10 ms p95 |
| `InsertFrame` while retention is running | p99 under 50 ms | prompt 14 | 27.1 ms p99 |
| `InsertFrame` during a 100,000-chunk semantic-index backfill | p99 under 50 ms | Testing 16 | 10.1 ms p99 |
| Batched writer throughput | above 2,000 frames/s in the unit load | prompt 12 | — |
| Accessibility walk | deadline 300 ms; median across common apps recorded | prompt 19 | not measured |
| ScreenCaptureKit shot | hard timeout 2 s; 2,000-shot soak RSS growth under 20 MB | prompt 17 | — |
| OCR | deadline 3 s, off the capture callback | prompt 20 | — |
| Capture `try_send` under a full writer | under 1 ms, then a counted drop | prompt 15 | — |

Criterion `asm1/encrypt_write_400kb` on this Apple Silicon machine measured `encrypt_to_file` for 400 KB at 10.2 ms median (30 samples, 10.0–10.4 ms). That call encrypts and then fsyncs the temporary file and the parent directory. Sealing the same buffer in memory takes 0.92 ms. The flush is what puts the call over the 3 ms stage target. The fsync stays so a crash cannot leave a torn screenshot.

Single-term search was measured in the release unit test on this Apple Silicon machine: 50,000 frames over 30 days and 20 apps, 100 queries after one warmup (50 terms matching 1,000 frames and 50 matching 50). p95 was 1.10 ms, median 0.55 ms, max 1.15 ms.

The 50 ms p99 is enforced by `just perf-budget` (the `eval` profile, release optimisation with debug assertions because the database tests use the test keystore, with `AFTERSIGHT_PERF_BUDGET=1`), on a quiet machine. Every test run, including CI, enforces the mechanism behind the budget instead: at least 90% of delete batches have a live insert completed between them, p99 is under 250 ms, and no insert waits 2 s. Wall-clock fsync time on a shared runner or a loaded laptop is not stable enough to gate on: on 2026-12-10 the same release test on this machine measured p99 45 to 61 ms with a VM running, with 787 inserts for 782 batches every time.

`InsertFrame` during retention was measured in the release unit test on this Apple Silicon machine: 100,000 frames in one segment older than 30 days, then 787 live inserts submitted one at a time while that retention ran. p99 was 27.1 ms, median 20.0 ms, max 252.6 ms. The max is a single sample from before the retention job was the active writer work. The same test in a debug build was 39.5 ms p99. Deletes run 128 rows at a time, and while that job is active the writer flushes a frame batch after 5 ms instead of 250 ms, so a capture insert waits for at most one of those transactions.

`InsertFrame` during a semantic-index backfill was measured in the `eval` unit test `aftersight-embed` `testing16::item7` on this Apple Silicon machine (M3 Pro), 2026-12-15. It seeded 100,000 frames, then ran the indexer over them with an unpaced test engine, so index writes reached the writer back to back. Meanwhile it submitted live inserts one at a time, one every 10 ms or slower. Over 28,113 inserts p99 was 10.1 ms, median 7.8 ms, max 89.9 ms. Before the writer used the 5 ms frame wait while the indexer is writing, the same test measured p99 255.5 ms and median 185.3 ms: every insert waited out the 250 ms batch timer.

The accessibility median across 10 common apps was not recorded. On this Apple Silicon machine the debug test binary could not change the front app: it stayed the editor (`com.todesktop.230313mzl4w4u92`) on a fullscreen space, and the other apps' windows were off that space, so their `AXWindows` lists were empty. Walking the editor's application element (it has no document window in the accessibility tree while the agent is attached) reached the caller deadline with 0 text nodes. Finder's desktop scroll area, visible to accessibility while Finder is not front, returned 14 text nodes and stopped at a 2 s probe deadline with `truncated` set. The 300 ms deadline is unchanged.

## The 60-minute bench

`scripts/bench/phase0.sh` (`just bench-phase0`) drives the desktop with AppleScript for 60 minutes in blocks of 8 active and 4 idle minutes. Active minutes switch between TextEdit, Safari (local pages), Terminal, and Finder every 15–40 seconds, page through each, and type now and then. Every 3 minutes a probe types a fresh word into TextEdit, switches away and back, and times how long until `aftersight search` finds it. Idle minutes send no input.

It records `aftersightd` CPU time and RSS every 2 seconds, the data folder's size every minute, the probe latencies, and `aftersight status --json` at the start and end, whose `pipeline` object gives triggers, persisted, skipped and dropped by reason, and `unresolved`. `scripts/bench/phase0_report.py` turns that into `report.md` and `results.json` and fails when:

- a top-line row misses its target here (the numbers are mirrored in `scripts/bench/budget.json`; change both together);
- any frame is left without an outcome at the end, a probe is never searchable within 30 s, or the database reports a write error;
- a metric is more than 15% worse than `docs/perf/phase0-baseline.json` **and** worse by more than its noise floor (0.5 CPU points, 10 MB, 0.25 s, 0.05 GB), so a 0.4% → 0.5% idle CPU change is not a regression.

CPU is CPU-time delta over wall time, as a percentage of one core, split by phase. Storage per day extrapolates the run's growth to 8 hours. Run it on a quiet machine with a release daemon (the script refuses a debug build and warns above a load average of half the core count, and the report records load). Record a baseline with `--update-baseline` once a run passes; it is refused for a failing run.

`--dry-run` checks the preconditions without driving anything. The report's unit tests run without a daemon: `python3 -m unittest scripts/bench/test_phase0_report.py`.

## How to read a miss

A miss of the CPU, memory, latency, or storage row blocks the release bench. A miss of a stage row blocks the prompt that owns that stage until the number is back inside the target or this file is updated with a new target and a reason. Raising a target to match a bad measurement, without writing down what the user feels, is not a fix.

## Phase 1

Phase 1 targets for an M1 or M2 MacBook Air with 16 GB of RAM, on power unless a row says otherwise, release build, default Phase 1 settings (`meetings_only`, `whisper-small` with Metal, the default embedding model). The Measured column is filled by the prompt that owns the row and by `scripts/bench/phase1.sh` (`just bench-phase1`). That script runs the Phase 0 workload plus two scripted meetings, background podcast audio, a chat question every 10 minutes, and one index backfill. It records CPU average and p95, powermetrics energy impact when the tool can run, RSS during a meeting and while idle, disk growth split into audio files and the rest, transcript lag p95, index lag, hybrid search p95, and chat first-token latency. `scripts/bench/phase1_report.py` fails a miss of the Phase 1 rows in `scripts/bench/budget.json` or a regression of more than 15% against `docs/perf/phase1-baseline.json`. The 60-minute run has not been recorded on reference hardware yet.

Every Phase 0 budget above still applies, and it must still be met **while Phase 1 ML work is running** (Prompts P1-14, P1-16, P1-29).

### Top line

| Budget | Target | Owner | Measured |
| --- | --- | --- | --- |
| Audio capture overhead, STT idle | under 2% CPU (one core) for `aftersightd` above the Phase 0 baseline, with mic and system audio captured and no speech being transcribed | P1-06, P1-07, P1-23 | — |
| STT real-time factor | under 0.3 for `whisper-base` and `whisper-small` with Metal (30 s of speech transcribed in under 9 s) | P1-09 | 0.014–0.015 (`base.en`), 0.051–0.089 (`small`), M3 Pro; [eval](#stt-eval-results) |
| Transcript available after speech ends | p95 under 20 s from the end of a spoken phrase to its transcript being searchable | P1-09, P1-23 | — |
| Embedding backfill CPU | at most 1 core on average; paused when on battery below 30% | P1-14, P1-16 | — |
| Hybrid search | p95 under 300 ms on 1M chunks (keyword + semantic + fusion, warm cache) | P1-17 | **Not met at 1M:** database side p95 2.8–3.0 s (`vec0` scans 1.5 GB of vectors through SQLCipher; keyword alone 15–38 ms), plus about 120 ms of query embedding ([testing/hybrid-search.md](testing/hybrid-search.md#item-5-1000000-chunks)). On the 3,269-chunk retrieval eval: p95 139 ms ([evals/retrieval](../evals/retrieval/README.md)) |
| Chat first token | under 3 s with an 8B instruct model (4-bit quantized) in Ollama on 16 GB RAM, 8k-token context | P1-19, P1-20 | — |
| Audio storage | under 200 MB per 8-hour day of meetings (Opus 24 kbps mono, speech only) | P1-08 | — |
| Resident memory, models loaded | under 1.2 GB for `aftersightd` with VAD, STT, diarization, and embedding models loaded | P1-23, P1-30 | Not met by the embedder alone: about 1.56 GB resident with `multilingual-e5-small` loaded (tokenizer about 270 MB, fp32 weights 470 MB), 3.8 GB peak while `CoreML` compiles (P1-15, [ADR 0036](adr/0036-embedding-engine.md)) |
| Resident memory, models unloaded | under 350 MB for `aftersightd` with audio on and no model resident | P1-23, P1-30 | — |
| Silent audio loss | zero. Every dropped audio buffer or chunk increments a counter with a reason (`paused`, `locked`, `muted`, `no_meeting`, `excluded`, `overrun`, …) | P1-05, P1-08 | — |

Notes:

- **Memory and Ollama.** The two memory rows are `aftersightd` only. The chat model runs in Ollama's process and is not counted: an 8B model at 4-bit needs roughly 5 GB on its own. The bench records Ollama's RSS separately. The desktop app is also counted separately, as in Phase 0.
- **Storage arithmetic.** 24 kbps is 3 KB/s, so 8 hours of continuous speech is about 86 MB, plus Ogg and ASM1 overhead. 200 MB leaves room for two streams (mic and system) during meetings and for VBR peaks. One hour of continuous speech must be under 12 MB (Testing prompt P1-08).
- **Real-time factor** is processing time divided by audio duration, measured on the eval set (`evals/stt`) after model warm-up. `large-v3-turbo` is recorded but not held to 0.3.
- **Transcript latency** includes VAD hangover (600 ms), chunking (up to 30 s per chunk, so long monologues are cut), the STT queue, diarization, scrubbing, and the writer batch. It is measured end-of-speech to search hit, like Phase 0's capture-to-searchable.
- **Hybrid search on 1M chunks** depends on the sqlite-vec scan strategy ([ADR 0024](adr/0024-vector-index-in-sqlcipher.md)). If an exact scan cannot meet 300 ms, quantization or partitioning is the fix, and an ADR records it; the vectors stay in SQLCipher.
- **Battery.** Below 30% on battery, embeddings and backfill pause; STT continues only during an active meeting. The bench records energy impact with `powermetrics`.

### Stage budgets

| Stage | Target | Owner | Measured |
| --- | --- | --- | --- |
| Audio device callback | no allocation, no lock; p99 under 50 µs per callback | P1-05 | — |
| Ring buffer overruns on an idle machine | 0 over a 60-minute capture | P1-06 | — |
| 60-minute mic capture soak | RSS growth under 10 MB | P1-06 | — |
| Device change (AirPods, USB mic) | capture continues on the new default device within 3 s | P1-06 | — |
| Mute (⌥⌘M) | no chunk persisted later than 500 ms after the mute | P1-12 | — |
| Meeting detected / ended | start within 15 s of joining; end within 90 s of leaving | P1-11 | — |
| Embedding throughput | at least 200 passages/s at 128 tokens (CoreML) | P1-15 | M3 Pro (criterion, `cargo bench --profile eval -p aftersight-embed`): **282 to 291 passages/s** with `CoreML` (fixed 32×256 shapes, two runs); CPU 29.8/s at 2 threads, 49 to 50/s at 4. **M1/M2 not measured: deviation recorded in ADR 0036**, M1 run pending. [ADR 0036](adr/0036-embedding-engine.md) |
| New content indexed | within 60 s when the governor allows | P1-16 | — |
| Governor reaction | background ML yields within 2 s of a capture-latency breach; within one poll (10 s) of a battery threshold | P1-14 | 0.52 s after an injected breach; a battery threshold revokes in the same poll ([governor tests](testing/governor.md)) |
| `InsertFrame` and `InsertAudioChunk` under ML load or retention | p99 under 50 ms | P1-14, P1-16, P1-29 | `InsertFrame` during retention under ML load: 19.0, 20.6, 33.7 ms p99 (P1-14); `InsertAudioChunk` not yet |
| Phase 0 capture-to-searchable under full ML load | p95 under 5 s | P1-14 | 597.7 ms p95, in-process pipeline with mock sources under whisper-small plus stand-ins ([governor tests](testing/governor.md)) |
| Chat total | answer complete within 60 s (1,024 answer tokens max) | P1-20 | — |
| STT idle unload | model unloaded after 10 minutes without speech | P1-09 | 10 min (`WarmSlot`, unit-tested) |

ML quality numbers (WER, DER, VAD precision and recall, retrieval nDCG, injection-follow rate) are evals, not performance budgets. They are recorded by their prompts in `evals/` and summarized in the Phase 1 security review.

### STT eval results

Measured by `evals/stt` ([README](../evals/stt/README.md)) on 2026-12-13, on an Apple M3 Pro (6 performance and 6 efficiency cores, 18 GB) running macOS 27.2.1. The binary was built with `--profile eval` and `GGML_NATIVE=OFF`, as a release is.

- **Sets.** LibriSpeech test-clean subset: 100 utterances from 40 speakers, 14.9 min, 2,317 words. Synthetic meetings: 20 two-speaker dialogues, 4.4 min.
- **RTF** is engine time over audio time across both sets, after one warm-up clip. It is shown as the range over 2 or 3 runs (Parakeet: one run). It varied with background GPU work from macOS (`mediaanalysisd`) and a running VM. The word error rates were identical in every run.
- **Load** is the time to load the model once its hashes have been verified.
- **Engine only.** Each clip is one chunk, with no guards and no scrubbing.

| Model | Engine | Backend | LibriSpeech WER | Meetings WER | RTF | Load |
|---|---|---|---|---|---|---|
| `whisper-base.en` | Whisper | Metal | 4.19% | 0.94% | 0.014–0.015 | 93–97 ms |
| `whisper-small` (default) | Whisper | Metal | 3.67% | 0.81% | 0.051–0.089 | 177–183 ms |
| `whisper-small.en` | Whisper | Metal | 3.15% | 0.67% | 0.035–0.087 | 179–842 ms |
| `whisper-large-v3-turbo-q5` | Whisper | Metal | 2.50% | 0.67% | 0.169–0.341 | 200–203 ms |
| `parakeet-tdt-0.6b-v3` | Parakeet | CPU (int8) | 2.59% | 0.94% | 0.056 | 4,997 ms |

- **Targets.** `whisper-small` is within its targets: WER at most 8% (3.67%) and RTF under 0.3 (0.089 at worst). `large-v3-turbo` is recorded but not held to 0.3; one of its runs was above it.
- **Meetings WER is a floor.** The synthetic voices are clean and evenly paced. Real meetings, with crosstalk, accents and laptop microphones, will be worse.
- **Parakeet load time.** It is mostly ONNX Runtime optimising three int8 graphs on the CPU. It happens once per warm-up, not per chunk.
- **The M1 and M2 Air have not been measured yet.** The budget is set for them (P1-30 bench); an M3 Pro has more GPU cores, so expect a higher RTF there.
- **Real-engine tests** (`stt_real_tests`, Testing prompt P1-09) run real Silero, real `whisper-small`, and the encrypted store:
  - 60 s of silence and 60 s of synthetic typing store no segments. On raw silence, past the VAD, Whisper produced one segment per 30 s, which the low-confidence guard dropped.
  - A clause spoken across the 30 s cut is stored once.
  - The spoken card number and code are stored redacted.
  - A missing Parakeet model falls back to Whisper with `stt_fallback`.
  - All of them also pass under `sandbox-exec` with the network denied.

### Diarization eval results

Measured by `evals/diarization` ([README](../evals/diarization/README.md)) on 2026-12-14, on the same M3 Pro, built with `--profile eval`. Pipeline-shaped: 30 s chunks with 500 ms overlap, then `LocalDiarizer` and `SpeakerTracker` with their defaults ([ADR 0033](adr/0033-local-diarization-and-speakers.md)).

| Set | Clips | Audio | DER, no collar | DER, 0.25 s collar | Miss / false alarm / confusion (no collar) | Speakers found |
|---|---|---|---|---|---|---|
| Two speakers | 10 | 15.4 min | **14.7%** | 6.9% | 0.3% / 7.8% / 6.5% | exactly 2 in 5 of 10 clips |
| Four speakers | 6 | 12.8 min | **17.4%** | 8.2% | 0.7% / 7.1% / 9.7% | 4 in 1 clip, 5 in 5 |

- **Target.** DER at most 20% on the two-speaker set: met (14.7%). The four-speaker DER is recorded, not held to a target.
- **Tuning.** Thresholds were tuned on 4 separate dev clips only (14.0% / 5.2% there). The test sets were scored once, with the settings frozen.
- **What is left.** The false alarm is almost all at turn edges (the collar removes it). The confusion is concentrated in pairs of similar voices: the two male voices (Fred and Rishi, 30–36% on their clips) and the two US/AU female voices (Karen and Samantha, 26%). Mixed pairs score 4–8%.
- **Speed.** 0.027× real time for diarization of a chunk (slowest chunk 0.032×), against a deadline of 2×. The models load in about 200 ms.
- **Synthetic voices are a floor.** Real meetings, with crosstalk, accents and laptop microphones, will be worse.
- **Real-model test** (`diarize_real_tests`, ignored by default) runs both models through the pipeline and the encrypted store on a two-speaker clip. It checks:
  - speakers and turns are stored;
  - no stored voiceprint's bytes appear in any file under the data directory;
  - no log line at TRACE, and no `Debug` output, holds a float array longer than 32 values;
  - the scope's voiceprints are gone once it ends.

## Phase 2

Phase 2 targets, release build, default Phase 2 settings (Offline mode on, entities and episodes on, suggestions off, visual search on once its model is installed, the three first-party lenses installed). Reference machines: the Phase 1 Mac for macOS; for Windows and Linux, an Intel Core i5 or AMD Ryzen 5 laptop of the current or previous generation with 16 GB of RAM, on power unless a row says otherwise. The Measured column is filled by the prompt that owns the row and by `scripts/bench/phase2.sh` / `scripts/bench/phase2.ps1` (P2-30), which run the Phase 1 workload plus live adapters, entities and episodes, a vision backfill, the first-party lenses on their triggers, and 10 cloud chat requests against a mock provider. P2-30 fails a miss, or a regression of more than 15% against the recorded baseline. Nothing has been measured yet.

Every Phase 0 and Phase 1 budget above still applies on macOS, and must still be met while Phase 2 background work runs. Capture always wins: InsertFrame p99 stays under 50 ms during retention, lens runs and the red-team harness (P2-19, P2-29).

### Top line per OS

| Budget | Target | Owner | Measured |
| --- | --- | --- | --- |
| Windows 11: screen capture overhead | under 3% CPU average for `aftersightd` (Phase 0 workload) | P2-06, P2-25, P2-30 | — |
| Windows 11: resident memory, models unloaded | under 450 MB for `aftersightd` | P2-25, P2-30 | — |
| Windows 11: capture to searchable | p95 under 5 s, trigger accepted to search hit | P2-06, P2-30 | — |
| Linux, GNOME on Wayland: the same three rows | same targets as Windows (3% CPU, 450 MB, p95 5 s) | P2-09, P2-25, P2-30 | — |
| Linux on X11 | within 20% of the Wayland targets (CPU ≤ 3.6%, RSS ≤ 540 MB, p95 ≤ 6 s) | P2-09, P2-30 | — |
| macOS | the Phase 0 and Phase 1 rows above, unchanged, with Phase 2 work running | P2-25, P2-30 | — |

The Windows and Linux memory figure is higher than macOS's 300 MB (Phase 0) and 350 MB (Phase 1, models unloaded) because the capture stacks (Direct3D for WGC; PipeWire, D-Bus and Tesseract on Linux) are heavier in-process. Like Phase 1, it excludes Ollama and the desktop app.

### Phase 2 components

| Budget | Target | Owner | Measured |
| --- | --- | --- | --- |
| Egress broker overhead | under 5 ms per request, excluding network time (allowlist, ledger row, hashing) | P2-11 | — |
| Lens cold start | under 150 ms from invocation to `handle` running, compiled-component cache warm on disk | P2-15 | p95 0.48 ms on the Phase 1 Mac and 1.15 ms on the Fedora aarch64 VM: cache warm on disk, 3 KB Rust guest, release (TP2-15, [testing/lens-host.md](testing/lens-host.md)); P2-18 re-measures with an SDK lens |
| Lens warm invocation | under 10 ms host overhead per invocation | P2-15 | p95 36 µs (Mac) and 46 µs (Linux VM) end to end, including the governor permit, the pool-thread hop, a fresh store and the run record (TP2-15) |
| Lens memory cap | 64 MB per lens by default (`lenses.default_memory_mb`) | P2-03, P2-15 | enforced: growth past the cap traps with outcome `memory` (macOS and Linux tests) |
| Entity extraction | at most 0.5 core average in the background | P2-21 | — |
| Episode availability | within 2 minutes of an episode ending | P2-22 | — |
| Image embedding backfill | at most 1 core average; paused on battery below 30% (unless `vision.index_on_battery`) | P2-23 | — |
| Visual search | p95 under 400 ms over 500,000 image vectors | P2-23 | — |
| Cloud chat first token | p95 under 2.5 s when a standing grant skips the preview, network permitting (mock provider in the bench; real providers recorded, not gated) | P2-13 | — |
| Preview render | under 200 ms from request to the preview dialog showing the payload | P2-12, P2-27 | — |
| Adapters | p99 under 2 ms per frame; overruns skip adaptation and are counted | P2-20 | — |

Notes:

- **Same class of hardware.** "Same class" for Linux means the Windows reference laptop, dual-booted or an equivalent model, so the OS is the only variable that matters.
- **X11 headroom.** X11 capture copies whole windows through XShm and has no compositor-provided downscale, hence the 20% allowance.
- **Lens numbers** are host overhead only; the lens's own work counts against its fuel and wall-clock limits (5 s default, 30 s max).
- **Cloud first token** depends on the provider and the network; the gate is the mock-provider number, which measures our own pipeline (payload build, scrub, pseudonymize, broker, ledger).
- **Windows and Linux STT/embedding backends** (Vulkan/CUDA/DirectML/CPU) record their real-time factor in the table below (Windows, P2-07) and when P2-10 measures Linux.

### Windows inference backends

Real-time factor is processing time ÷ audio duration; lower is better. It is measured after one warm-up clip, over the Phase 1 STT eval sets: the LibriSpeech test-clean subset (100 utterances, 14.9 min) and the synthetic meetings (20 dialogues, 4.4 min), each clip one chunk ([evals/stt](../evals/stt/README.md)). The reference machine is the Windows laptop (Core i5 or Ryzen 5, current or previous generation, 16 GB), on power, with the `eval` profile.

**Rule (P2-07 testing, item 9):** the default model, `whisper-small`, must run at RTF under 0.5 on the CPU on that class of hardware. A miss is recorded, with the measured number and the decision taken, in [ADR 0044, "As built (P2-07)"](adr/0044-windows-capture-api.md#as-built-p2-07). Possible decisions: a smaller default on Windows, or a GPU build required.

Each GPU build falls back to the CPU at run time without its hardware.

**Nothing has been measured: no Windows machine has run these builds.** P2-07 was written and type-checked on macOS. The DirectML build type-checks for Windows; the Vulkan and CUDA builds have not been compiled, because their SDKs are not on the build Mac.

| Stage | Backend | Daemon feature | Target RTF | Measured RTF |
| --- | --- | --- | --- | --- |
| STT, `whisper-small` (default) | CPU | none (default) | under 0.5 (the rule above) | Not measured |
| STT, `whisper-small` (default) | Vulkan (integrated or discrete GPU) | `vulkan` | under 0.5 | Not measured |
| STT, `whisper-small` (default) | CUDA (NVIDIA) | `cuda` | under 0.5 | Not measured |
| STT, `parakeet-tdt-0.6b-v3` (int8) | CPU | none (DirectML builds also use the CPU) | under 0.5 | Not measured |
| Diarization (segmentation + CAM++) | CPU | none | under 0.2 | Not measured |
| Diarization (segmentation + CAM++) | DirectML, then CPU | `directml` | under 0.2 | Not measured |
| VAD, Silero | CPU (every build) | none | under 0.02 | Not measured |
| Embeddings (`embed_128_token_passages`) | CPU (2 threads) | none | chunks/s recorded, not gated | Not measured |
| Embeddings (`embed_128_token_passages`) | DirectML, then CPU | `directml` | chunks/s recorded, not gated | Not measured |

**Measure.** The STT rows come from one script, which builds `stt_eval` per backend and prints the rows:

```powershell
python -I evals/stt/fetch_models.py whisper-small parakeet-tdt-0.6b-v3
# copy evals/stt/.cache/fixtures/ from a Mac (fixtures.py needs macOS)
pwsh scripts/bench/windows-stt-rtf.ps1                                   # whisper-small: cpu, vulkan, cuda
pwsh scripts/bench/windows-stt-rtf.ps1 -Model parakeet-tdt-0.6b-v3 -Backends cpu
```

The other rows come from these commands:

```powershell
# Diarization RTF, without and with directml
cargo run --profile eval -p aftersight-audio --example diarize_eval -- --out out clip.wav ...
cargo run --profile eval -p aftersight-audio --features directml --example diarize_eval -- --out out clip.wav ...
# Embeddings: the bench's cpu and directml rows
cargo bench -p aftersight-embed --features directml
```

Record the CPU, the GPU model, the driver version and the Windows build next to each number; the script prints them.

### Linux inference backends

Same method and eval sets as the Windows table: RTF is processing time ÷ audio duration, after one warm-up clip, with the `eval` profile. Linux builds use whisper.cpp on the CPU by default, with optional `vulkan` and `cuda` daemon features, and ONNX Runtime on the CPU for Parakeet, diarization and embeddings. The CUDA execution provider is optional and off by default (`onnx-cuda`), and it falls back to the CPU without an NVIDIA device. The same rule holds: `whisper-small` under 0.5 on the CPU on the reference class of hardware, or the miss goes in [ADR 0045, "As built (P2-10)"](adr/0045-linux-capture-wayland-x11.md#as-built-p2-10).

**Measured on the Fedora 45 test VM only (P2-10, 2026-12-25), not on reference hardware.** QEMU/HVF on an Apple M-series Mac, aarch64, 4 virtual CPUs, kernel 7.2.11. The VM has no GPU: Vulkan ran on llvmpipe (Mesa's CPU rasterizer), which shows the Vulkan build works and falls back cleanly, not what a GPU gives. Shipped builds pin `GGML_NATIVE=OFF` (`.cargo/config.toml`, ADR 0032), so whisper.cpp targets the baseline CPU of the target triple. On aarch64 that means no dot-product or FP16 kernels. On x86_64, ggml still enables AVX2, FMA and F16C by default. The CPU row is that shipped configuration; the native row shows what the same CPU gives with the VM's own instructions.

| Stage | Backend | Daemon feature | Target RTF | Measured RTF (VM, aarch64, 4 vCPU) |
| --- | --- | --- | --- | --- |
| STT, `whisper-small` (default) | CPU, baseline build (shipped) | none (default) | under 0.5 | **1.354, over the target**; LibriSpeech WER 3.67%, meetings WER 0.81%, load 255 ms |
| STT, `whisper-small` (default) | CPU, `GGML_NATIVE=ON` (comparison, not shipped) | none | under 0.5 | 0.765, over the target; WER 3.67% / 0.81% |
| STT, `whisper-small` (default) | Vulkan on llvmpipe (no GPU in the VM) | `vulkan` | under 0.5 | 0.989 (meetings set, 263.8 s of audio); `gpu: true`, load 403 ms |
| STT, `whisper-small` (default) | CUDA (NVIDIA) | `cuda` | under 0.5 | Not measured: the VM has no NVIDIA device |
| STT, `parakeet-tdt-0.6b-v3` (int8) | ONNX Runtime CPU | none | under 0.5 | 0.026; LibriSpeech WER 2.50%, meetings WER 0.94%, load 1583 ms |
| STT, `parakeet-tdt-0.6b-v3` (int8) | ONNX Runtime CUDA EP, then CPU | `onnx-cuda` | under 0.5 | Not measured (no NVIDIA device). The feature compiles and lints clean on Linux aarch64 |
| Diarization, VAD, embeddings | CPU | none | as in the Windows table | Not measured on Linux |

The CPU miss is on a 4-vCPU virtual machine, not on the reference class (a current x86_64 laptop CPU with AVX2). It is recorded in ADR 0045. The decision waits for a run on reference hardware. Parakeet on ONNX Runtime runs about 38 times faster than real time on the same VM.

**Measure.** One script builds `stt_eval` per backend into `target/stt-rtf-<backend>` and prints the rows:

```sh
python3 -I evals/stt/fetch_models.py whisper-small parakeet-tdt-0.6b-v3
# copy evals/stt/.cache/fixtures/ from a Mac (fixtures.py needs macOS)
scripts/bench/linux-stt-rtf.sh cpu vulkan onnx-cpu        # add cuda and onnx-cuda on an NVIDIA machine
```

The script prints the CPU, the Vulkan device and the kernel; record them next to each number. For the native comparison row, build with `GGML_NATIVE=ON` in the environment (it overrides the config) and run `evals/stt/evaluate.py --cpu whisper-small` with `AFTERSIGHT_STT_EVAL` pointing at that binary.
