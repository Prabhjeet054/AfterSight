#!/usr/bin/env python3
"""Build the synthetic diarization clips in evals/diarization/.cache/fixtures.

    python3 -I evals/diarization/fixtures.py

Each clip is a conversation spoken by macOS system voices (`say`), sentence
by sentence from evals/stt/meetings.json (written for these evals; no
captured text), with a reference RTTM file of who spoke when.

- two/: 10 test clips of 2 speakers, about 1.5 minutes each.
- four/: 6 test clips of 4 speakers, about 2 minutes each.
- dev/: 4 clips (2 of each kind) with other seeds, for tuning thresholds.
  Results are reported on two/ and four/ only.

Realism, all seeded: the next speaker is a random other voice (not strict
alternation), speaking rates vary per sentence (165-215 words a minute),
pauses are 0.15-1.2 s, about 1 in 8 turns starts 0.3-0.8 s before the last
one ends (overlap), and low noise (about -50 dBFS) runs under everything.
The audio stays in the gitignored cache and is not redistributed.
"""

import json
import os
import random
import subprocess
import sys
import tempfile
import wave
from array import array

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HERE = os.path.join(ROOT, "evals", "diarization")
OUT = os.path.join(HERE, ".cache", "fixtures")
RATE = 16_000

VOICES = ["Samantha", "Daniel", "Karen", "Rishi", "Moira", "Tessa", "Fred"]

# (set, clip count, speakers per clip, sentences per clip, first seed)
SETS = [
    ("two", 10, 2, 28, 1_000),
    ("four", 6, 4, 40, 2_000),
    ("dev", 2, 2, 28, 9_000),
    ("dev", 2, 4, 40, 9_500),
]


def sentences():
    with open(os.path.join(ROOT, "evals", "stt", "meetings.json"), encoding="utf-8") as handle:
        spec = json.load(handle)
    return [turn for dialogue in spec["dialogues"] for turn in dialogue["turns"]]


def speak(voice, rate, text, tmp):
    path = os.path.join(tmp, "s.wav")
    subprocess.run(
        ["say", "-v", voice, "-r", str(rate), "--file-format=WAVE",
         "--data-format=LEI16@16000", "-o", path, text],
        check=True,
    )
    with wave.open(path) as part:
        assert part.getframerate() == RATE and part.getnchannels() == 1
        samples = array("h", part.readframes(part.getnframes()))
    # Trim the synthesizer's leading and trailing silence, so the reference
    # times are speech times.
    threshold = 300
    start = next((i for i, v in enumerate(samples) if abs(v) > threshold), 0)
    end = len(samples) - next(
        (i for i, v in enumerate(reversed(samples)) if abs(v) > threshold), 0
    )
    return samples[start:end]


def build(name, voices, count, seed, pool, tmp):
    rng = random.Random(seed)
    texts = rng.sample(pool, count)
    mix = array("i")
    rttm = []
    cursor = int(0.5 * RATE)
    last = None
    for text in texts:
        speaker = rng.choice([v for v in voices if v != last])
        audio = speak(speaker, rng.randint(165, 215), text, tmp)
        if last is not None and rng.random() < 0.125:
            start = max(0, cursor - int(rng.uniform(0.3, 0.8) * RATE))
        else:
            start = cursor + int(rng.uniform(0.15, 1.2) * RATE)
        end = start + len(audio)
        if len(mix) < end:
            mix.extend([0] * (end - len(mix)))
        for i, value in enumerate(audio):
            mix[start + i] += value
        rttm.append((speaker, start / RATE, len(audio) / RATE))
        cursor = max(cursor, end)
        last = speaker
    mix.extend([0] * int(0.5 * RATE))
    noise = random.Random(seed + 1)
    pcm = array("h", (
        max(-32_768, min(32_767, value + int(noise.gauss(0, 100)))) for value in mix
    ))
    with wave.open(name + ".wav", "wb") as handle:
        handle.setnchannels(1)
        handle.setsampwidth(2)
        handle.setframerate(RATE)
        handle.writeframes(pcm.tobytes())
    clip = os.path.basename(name)
    with open(name + ".rttm", "w", encoding="utf-8") as handle:
        for speaker, start, duration in sorted(rttm, key=lambda row: row[1]):
            handle.write(
                f"SPEAKER {clip} 1 {start:.3f} {duration:.3f} <NA> <NA> {speaker} <NA> <NA>\n"
            )
    return len(pcm) / RATE


def main():
    pool = sentences()
    os.makedirs(OUT, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        for set_name, count, speakers, length, first_seed in SETS:
            folder = os.path.join(OUT, set_name)
            os.makedirs(folder, exist_ok=True)
            for index in range(count):
                seed = first_seed + index
                voices = random.Random(seed).sample(VOICES, speakers)
                name = os.path.join(folder, f"{speakers}spk_{seed}")
                if os.path.exists(name + ".wav") and os.path.exists(name + ".rttm"):
                    continue
                seconds = build(name, voices, length, seed, pool, tmp)
                print(f"{set_name}/{os.path.basename(name)}: {seconds:.0f} s, {voices}")


if __name__ == "__main__":
    if len(sys.argv) > 1:
        raise SystemExit(__doc__)
    main()
