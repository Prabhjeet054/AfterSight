# evals/vad

Precision and recall of speech frames for the Silero VAD (`SileroVad` in
`aftersight-audio`), and where its defaults (`VadConfig::default()`) come from.

```sh
python3 -I evals/vad/fetch_model.py   # Silero model -> .cache/, SHA-256 checked against models/manifest.json
python3 -I evals/vad/fixtures.py      # fixtures -> .cache/fixtures/, writes labels.json
python3 -I evals/vad/evaluate.py      # report; exit 1 below the targets
python3 -I evals/vad/evaluate.py --sweep
```

`evaluate.py` runs the `vad_eval` example. It installs the model through the
real `ModelStore`: the repository's manifest entry, re-signed with the
throwaway test key and served by the test host. It then opens the model from
a `VerifiedModelPath` and feeds each fixture in 30 ms frames, exactly as the
pipeline does. Because it uses the test key, it builds only in the dev
profile; a release build refuses the test key.

## Fixtures

All fixtures are 16 kHz mono, labelled in 30 ms frames.

| Fixture | What | Length |
|---|---|---|
| `speech_clean` | Three readers, 30 s each, separated by 1.5 s of silence | 95 s |
| `speech_noise` | `speech_clean` + pink noise at 10 dB SNR | 95 s |
| `speech_music` | `speech_clean` + synthetic music at 10 dB SNR | 95 s |
| `music_only` | Synthetic piano chords, bass, melody, hi-hats | 40 s |
| `keyboard_only` | Synthetic key-down/key-up clicks at typing rhythm | 40 s |
| `noise_only` | Pink noise | 30 s |

**Licences.**
- Speech comes from three LibriVox readings in *Short Story Collection
  Vol. 050*, under the Public Domain Mark 1.0 (see `sources.json`). The
  readings are downloaded into `.cache/` (gitignored), kept only when their
  SHA-256 matches, and never committed.
- Noise, music and keyboard sounds are synthesised by `fixtures.py` from a
  fixed seed. They are this project's own work, under its licence.
- Nothing is recorded from a microphone.

**Why recorded speech.** Formant-synthesised "speech" was tried first.
Silero correctly scores it as non-speech (only a few windows above 0.5), so it
cannot measure recall.

**Labels** (`labels.json`, committed) come from the clean speech:
- A frame is speech when its energy is within 32 dB of the excerpt's loud
  (95th percentile) frames.
- Pauses up to 300 ms count as speech, and blips under 60 ms do not.
- The mixes keep the clean labels.

`fixtures.py --check` rebuilds the fixtures and fails if the labels change.

## Results

Run on 2026-12-13: Silero v6.2.3, ONNX Runtime 1.31.0 (pyke static build),
`CoreML` execution provider with CPU fallback, Apple Silicon. Inference took
0.3% of real time, with no inference failures.

Defaults: threshold 0.5, negative threshold 0.35, hangover 200 ms.

| Fixture | Precision | Recall | Speech frames |
|---|---|---|---|
| speech_clean | 0.894 | 0.980 | 81.4% |
| speech_noise | 0.898 | 0.966 | 79.9% |
| speech_music | 0.885 | 0.967 | 81.1% |
| music_only | – | – | 0.0% |
| keyboard_only | – | – | 0.0% |
| noise_only | – | – | 0.0% |
| **overall** | **0.892** | **0.971** | |

The targets are recall ≥ 0.95, precision ≥ 0.85, and under 5% speech frames
on music and keyboard.

**Choosing the defaults.** In the sweep (threshold 0.3–0.6, release gap
0.1–0.2, hangover 100–500 ms), no setting marked any music, keyboard or
noise frame as speech. The hangover alone trades precision against recall:

| Hangover | Precision | Recall | Result |
|---|---|---|---|
| 100 ms | 0.927 | 0.964 | Recall close to the floor, and word endings get clipped |
| 200 ms | 0.892 | 0.971 | Headroom on both targets: chosen |
| 300 ms | 0.863 | 0.976 | Precision close to the floor |
| 500 ms | 0.82 | – | Below the precision target |

The thresholds matter much less.

Precision here is measured against labels that end at the speech's own
energy. Frames the hangover keeps after a phrase therefore count as false
positives, although keeping them costs only a little silence in a chunk (the
chunker cuts at 600 ms of silence anyway).
