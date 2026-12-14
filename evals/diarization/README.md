# Diarization eval

Diarization error rate (DER) of the local diarizer and speaker tracker
([ADR 0033](../../docs/adr/0033-local-diarization-and-speakers.md)) on
synthetic conversations.

```sh
python3 -I evals/diarization/fetch_models.py   # both models, SHA-256 checked
python3 -I evals/diarization/fixtures.py       # about 8 minutes: `say` is slow
cargo build --profile eval -p aftersight-audio --example diarize_eval
python3 -I evals/diarization/evaluate.py       # two and four (test sets)
python3 -I evals/diarization/evaluate.py dev   # the tuning set
python3 -I evals/diarization/evaluate.py dev -- --threshold 0.6   # try a setting
```

## Clips

`fixtures.py` speaks sentences from `evals/stt/meetings.json` with seven macOS
voices (Samantha, Daniel, Karen, Rishi, Moira, Tessa, Fred) and writes a
reference RTTM for each clip. All randomness is seeded:
- the next speaker is a random other voice;
- speaking rates are 165–215 words a minute;
- pauses are 0.15–1.2 s;
- about 1 turn in 8 overlaps the last by 0.3–0.8 s;
- low noise runs under everything.

| Set | Clips | Speakers | Length | Use |
| --- | --- | --- | --- | --- |
| `two` | 10 | 2 | 15.4 min | report |
| `four` | 6 | 4 | 12.8 min | report |
| `dev` | 4 | 2 and 4 | 7.1 min | tuning only |

The audio stays in the gitignored `.cache`.

## Method

`diarize_eval` runs each clip the way the pipeline does:
- 30 s chunks with the 500 ms overlap, as one system-audio stream;
- `LocalDiarizer` (both models installed through the real model store) and then `SpeakerTracker`.

It writes one RTTM per clip. `evaluate.py` scores DER on a 10 ms grid:
- missed speech + false alarm + speaker confusion, over reference speech;
- overlapped speech counted once per speaker;
- the best one-to-one speaker mapping.

DER is reported with no collar and with a 0.25 s collar around reference boundaries. The reference trims each sentence's leading and trailing silence, so most of the false alarm with no collar is at turn edges.

`--probe` prints the cosine similarity between one voiceprint per clip, to check the embedding front end. `DIARIZE_EVAL_TRACE=1` prints each chunk's turns and labels. Neither prints a voiceprint.

## Results

See [PERF_BUDGET.md](../../docs/PERF_BUDGET.md#diarization-eval-results).
