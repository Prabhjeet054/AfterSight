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
| Batched writer throughput | above 2,000 frames/s in the unit load | prompt 12 | — |
| Accessibility walk | deadline 300 ms; median across common apps recorded | prompt 19 | not measured |
| ScreenCaptureKit shot | hard timeout 2 s; 2,000-shot soak RSS growth under 20 MB | prompt 17 | — |
| OCR | deadline 3 s, off the capture callback | prompt 20 | — |
| Capture `try_send` under a full writer | under 1 ms, then a counted drop | prompt 15 | — |

Criterion `asm1/encrypt_write_400kb` on this Apple Silicon machine measured `encrypt_to_file` for 400 KB at 10.2 ms median (30 samples, 10.0–10.4 ms). That call encrypts and then fsyncs the temporary file and the parent directory. Sealing the same buffer in memory takes 0.92 ms. The flush is what puts the call over the 3 ms stage target. The fsync stays so a crash cannot leave a torn screenshot.

Single-term search was measured in the release unit test on this Apple Silicon machine: 50,000 frames over 30 days and 20 apps, 100 queries after one warmup (50 terms matching 1,000 frames and 50 matching 50). p95 was 1.10 ms, median 0.55 ms, max 1.15 ms.

The 50 ms p99 is enforced by `just perf-budget` (a release build with `AFTERSIGHT_PERF_BUDGET=1`), on a quiet machine. Every test run, including CI, enforces the mechanism behind the budget instead: at least 90% of delete batches have a live insert completed between them, p99 is under 250 ms, and no insert waits 2 s. Wall-clock fsync time on a shared runner or a loaded laptop is not stable enough to gate on: on 2026-12-10 the same release test on this machine measured p99 45 to 61 ms with a VM running, with 787 inserts for 782 batches every time.

`InsertFrame` during retention was measured in the release unit test on this Apple Silicon machine: 100,000 frames in one segment older than 30 days, then 787 live inserts submitted one at a time while that retention ran. p99 was 27.1 ms, median 20.0 ms, max 252.6 ms. The max is a single sample from before the retention job was the active writer work. The same test in a debug build was 39.5 ms p99. Deletes run 128 rows at a time, and while that job is active the writer flushes a frame batch after 5 ms instead of 250 ms, so a capture insert waits for at most one of those transactions.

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
