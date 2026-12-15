# The ML governor (Phase 1 Prompt 14)

What Testing prompt 14 asks for, the test that answers each item, and what it found. Items 1 to 5 use fake power, thermal, and latency inputs (`FixedInputs`, and `Metrics::record_capture_latency` for injected latency):

```sh
cargo test -p aftersight-governor --test fake_inputs -- --nocapture
cargo test -p aftersight-audio --lib stt_tests                       # mock engines
cargo test -p aftersight-audio --lib item2_real -- --ignored         # real models
cargo test --profile eval -p aftersight-daemon --lib ml_load_tests -- --ignored --nocapture
```

Items 2 (real) and 6 need the eval models (`python3 -I evals/stt/fetch_models.py`). Item 6 runs in the `eval` profile, release optimisation with debug assertions, because the test model key that opens the eval store does not compile in a release build.

| Item | Test | Result |
| --- | --- | --- |
| 1. Battery 25%: embeddings paused within one poll; STT continues in a meeting; backfill paused; 40% resumes; no flapping at 30% | `item1_battery_25_pauses_embeddings_within_one_poll_and_keeps_meeting_stt`, `item1_hovering_around_30_does_not_flap_and_40_resumes`; pipeline: `on_low_battery_live_chunks_wait_as_pending_outside_meetings_and_backfill_on_power` | Pass. The first poll after the change revokes the running embedding permit (checked exactly, with a manual poll); with the poller's own 300 ms timer it was revoked within that poll. Embeddings and backfill are refused; STT and diarization are granted only while a meeting is active; a live chunk outside a meeting is left `transcribe_pending`, not dropped. Readings of 29, 30, 31, … 34 never resume work (resume is at 35, five points above the threshold); 40 resumes, and 30 on the way down again is not "low". |
| 2. Thermal critical: STT on the smallest installed model; recovers later | `item2_thermal_critical_picks_the_smallest_model_and_recovers_after_cooling`; `thermal_pressure_transcribes_with_the_smallest_model_and_unloads_it_after`; `item2_real_models_critical_heat_uses_the_smallest_installed_model_then_recovers` | Pass. Real models: with `whisper-small` preferred, the store's smallest installed model (`whisper-base.en`, found smallest first, nothing downloaded) transcribed real speech while critical, and its transcripts carry that model id; after 60 s fair, `whisper-small` transcribed again. 59 s of cooling is not enough. Embeddings and backfill stay paused while hot. |
| 3. Injected capture-latency breach: background work yields within 2 s | `item3_background_work_yields_within_two_seconds_of_an_injected_breach` | Pass. Default settings (latency read every 1 s, budget 2.5 s p95): a running embedding worker stopped 0.52 s after a 4 s frame was recorded. Shed level 1 sheds background ML only; STT continues. |
| 4. `max_ml_cores = 1`: never more than one ML job | `item4_one_core_never_runs_two_ml_jobs_at_once` | Pass. 12 blocking workers over every class (some asking for 2 or 3 cores), a job on each pool thread, and 4 async acquirers ran 4,520 jobs in 2 s; the instrumented counter never saw two at once. |
| 5. Revocable permits: a long embedding batch yields within one batch of a revoke | `item5_a_long_embedding_batch_yields_within_one_batch_of_a_revoke` | Pass for all three causes (battery, heat, STT waiting for the only core): at most the batch in progress finished after the revoke, and the job stopped 55 to 63 ms after it with 100 ms batches. STT then got the core. |
| 6. Phase 0 capture budgets under full ML load | `ml_load_tests::item6_phase0_capture_budgets_hold_under_full_ml_load` plus `just perf-budget` in a second process during the held load | Pass, see below. |

## Item 6

The load: `whisper-small` transcribing a 30 s chunk of real speech back to back on the STT pool (Metal, one CPU thread), and CPU-bound 50 ms slices on the diarization and embedding pools on the other core of the `max_ml_cores = 2` budget, every job under a governor permit. All ML cores were held in 100% of samples. The governor was on mains at nominal temperature, so power did not shed anything. It still watched capture latency, and its shed level stayed 0: capture never breached.

The capture side is the real pipeline (scrubbing, JPEG, ASM1 encryption, the batched `DbWriter`, `SQLCipher`) with mock screen and text sources (1920×1080). A probe changes the text to a new word, pushes a trigger, and polls search until the frame is returned. Captures were 1.5 s apart.

Measured on this Apple Silicon machine (load average 5 to 13 during the runs, other work running):

- **Capture to searchable, p95 under 5 s:** 100 probes during a 155 s load (131 transcriptions, 1.18 s each): p50 589.8 ms, **p95 597.7 ms**, max 603.5 ms. Most of that is the writer's 250 ms batch and the 10 ms search poll. The governor's own capture p95 (trigger to persist) read 750 ms (its bucket bound).
- **`InsertFrame` p99 under 50 ms (while retention runs):** this is the Phase 0 test itself (`lifecycle_tests::insert_p99_during_a_hundred_thousand_row_retention`, `AFTERSIGHT_PERF_BUDGET=1`), run three times while the load above was held: **p99 18.96, 20.62, 33.71 ms** (787 inserts each, p50 about 14 ms). Without ML load, just before: p99 18.21 ms.

## Findings

- **Strict priority can starve the lowest class.** While diarization stand-ins re-asked for the free core back to back, the embedding pool ran one 50 ms slice in 155 s (diarization ran 3,064). This is the order the governor is built on (LLM, STT, diarization, backfill, embeddings), and in the daemon diarization runs only after a transcribed chunk, so it is not continuous. The indexer (Prompts 15 and 16) has to tolerate long waits; if it must make progress under sustained audio, that needs an aging rule, not a higher priority.
- **`just perf-budget` did not compile.** `aftersight-db`'s tests enable the crypto test keystore, which a release build refuses (a deliberate guard). The recipe now uses the `eval` profile (release optimisation, debug assertions), as the evals do. The guard is unchanged.
- **A lone insert outside retention waits out the 250 ms batch timer.** That is the writer's batching, not ML load: the first harness run measured 252 ms for every single insert. It is why the budget is defined during retention, when the writer flushes after 5 ms.
- **Not covered:** the 60-minute desktop bench (`scripts/bench/phase0.sh`) drives real apps with AppleScript and real capture permissions; it was not run here. Real diarization and embedding engines replace the stand-ins when the pipeline and indexer are attached (Prompts 16 and 23).
