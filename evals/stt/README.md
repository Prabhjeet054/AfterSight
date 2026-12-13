# evals/stt

Word error rate (WER) and real-time factor (RTF) for every speech-to-text model in
`models/manifest.json`: `WhisperEngine` and `ParakeetEngine` in `aftersight-audio`.
Results are recorded in [PERF_BUDGET.md](../../docs/PERF_BUDGET.md#stt-eval-results).

```sh
python3 -I evals/stt/fetch_models.py      # every STT model -> .cache/models/, size and SHA-256 checked (about 2.4 GB)
python3 -I evals/stt/fixtures.py          # LibriSpeech subset + synthetic meetings -> .cache/fixtures/ (macOS)
cargo build --profile eval -p aftersight-audio --example stt_eval
python3 -I evals/stt/evaluate.py          # every fetched model; or name models as arguments
python3 -I evals/stt/evaluate.py --cpu whisper-small
```

`stt_eval` installs each model through the real `ModelStore`: the repository's
manifest entry, re-signed with the throwaway test key and served by the test host.
It then opens the engine from a `VerifiedModelPath` and transcribes each clip as
one chunk. It measures the engine only: the hallucination guards, the scrubber and
the overlap dedupe are not applied. The test key refuses release builds, so the
`eval` profile is release with debug assertions on.

## Scoring

References and hypotheses are normalized the same way:
- lowercase;
- punctuation removed;
- numerals spelled out;
- `mr`, `mrs`, `dr`, `st` and `ok` expanded.

WER is total word edits (substitutions, insertions, deletions) over total
reference words for each set. A clip the engine fails on is scored as an empty
hypothesis and counted under `failed`. RTF is the engine time over audio time,
after one warm-up clip, across both sets.

`.en` models run with the language fixed to English. The multilingual Whisper
models detect the language, like the default setting. Parakeet always detects
the language.

## Fixtures

| Set | What | Clips | Audio |
|---|---|---|---|
| `librispeech` | LibriSpeech test-clean: 100 utterances of at most 29.5 s, round-robin over its 40 speakers | 100 | about 15 min |
| `meetings` | 20 two-speaker dialogues written for this eval (`meetings.json`), spoken by two macOS voices (Samantha, Daniel) with 400 ms between turns | 20 | 264 s |

- `librispeech_subset.json` pins the archive's MD5 (from OpenSLR's
  `md5sum.txt`) and SHA-256, and each chosen FLAC's SHA-256 and reference text.
  `fixtures.py` refuses anything that differs.
- FLAC is converted to 16 kHz mono WAV with `afconvert`.
- The meeting audio is generated on the machine that runs the eval and stays in
  the gitignored `.cache/`. It is not committed or redistributed. Synthetic
  voices are clean and evenly paced, so the meeting WER is a floor, not a
  prediction for real meetings.

## Licences

- **LibriSpeech** (CC BY 4.0). Vassil Panayotov, Guoguo Chen, Daniel Povey and
  Sanjeev Khudanpur, "LibriSpeech: an ASR corpus based on public domain audio
  books", ICASSP 2015. https://www.openslr.org/12/. The reference texts in
  `librispeech_subset.json` are from the corpus, unchanged.
- **Meeting dialogues** (`meetings.json`). Written for this repository and under
  the repository's licence.
- **Models.** Each model's licence is in `models/manifest.json`. Whisper is MIT.
  Parakeet TDT 0.6B v3 is CC BY 4.0, from NVIDIA through the sherpa-onnx export.
