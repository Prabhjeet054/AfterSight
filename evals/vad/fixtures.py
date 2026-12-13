#!/usr/bin/env python3
"""Build the VAD fixtures into evals/vad/.cache/fixtures and their frame labels.

    python3 -I evals/vad/fixtures.py           # build; write labels.json
    python3 -I evals/vad/fixtures.py --check   # build; fail if labels.json differs

Speech comes from the public-domain LibriVox readings in sources.json
(downloaded and SHA-256 checked, decoded with macOS `afconvert`). Noise,
music and keyboard sounds are synthesised here from a fixed seed, so they are
this project's own work under its licence. Nothing is recorded from a
microphone.

Labels are 30 ms frames (480 samples at 16 kHz). Speech frames come from the
clean speech: frame energy within 32 dB of the excerpt's loud frames, with
pauses up to 300 ms filled and blips under 60 ms dropped. Mixes keep the clean
speech's labels.
"""

import hashlib
import json
import math
import os
import random
import struct
import subprocess
import sys
import tempfile
import urllib.request
import wave

HERE = os.path.dirname(os.path.abspath(__file__))
CACHE = os.path.join(HERE, ".cache")
OUT = os.path.join(CACHE, "fixtures")
SR = 16_000
FRAME = 480
SEED = 20261213


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 16), b""):
            digest.update(block)
    return digest.hexdigest()


def fetch(source):
    folder = os.path.join(CACHE, "sources")
    os.makedirs(folder, mode=0o700, exist_ok=True)
    dest = os.path.join(folder, os.path.basename(source["url"]))
    if os.path.exists(dest) and sha256(dest) == source["sha256"]:
        return dest
    if not source["url"].startswith("https://"):
        raise SystemExit("refusing a non-https source url")
    request = urllib.request.Request(source["url"], headers={"User-Agent": "fixture-fetch"})
    fd, partial = tempfile.mkstemp(dir=folder, suffix=".partial")
    try:
        with os.fdopen(fd, "wb") as out, urllib.request.urlopen(request, timeout=120) as response:
            size = 0
            while True:
                block = response.read(1 << 16)
                if not block:
                    break
                size += len(block)
                if size > source["size_bytes"]:
                    raise SystemExit(f"{source['id']}: larger than expected")
                out.write(block)
        if sha256(partial) != source["sha256"]:
            raise SystemExit(f"{source['id']}: SHA-256 mismatch")
        os.replace(partial, dest)
    finally:
        if os.path.exists(partial):
            os.unlink(partial)
    return dest


def decode(path):
    """MP3 -> 16 kHz mono floats, via afconvert (no permissions needed)."""
    with tempfile.TemporaryDirectory(dir=CACHE) as tmp:
        wav_path = os.path.join(tmp, "decoded.wav")
        subprocess.run(
            ["/usr/bin/afconvert", "-f", "WAVE", "-d", "LEI16@16000", "-c", "1", path, wav_path],
            check=True,
        )
        return read_wav(wav_path)


def read_wav(path):
    with wave.open(path, "rb") as handle:
        if handle.getframerate() != SR or handle.getnchannels() != 1 or handle.getsampwidth() != 2:
            raise SystemExit(f"{path}: expected 16 kHz mono 16-bit")
        raw = handle.readframes(handle.getnframes())
    return [value / 32768.0 for (value,) in struct.iter_unpack("<h", raw)]


def write_wav(path, samples):
    peak = max(1e-9, max(abs(v) for v in samples))
    scale = min(1.0, 0.95 / peak)
    data = b"".join(struct.pack("<h", int(round(v * scale * 32767))) for v in samples)
    with wave.open(path, "wb") as handle:
        handle.setnchannels(1)
        handle.setsampwidth(2)
        handle.setframerate(SR)
        handle.writeframes(data)


def frame_db(samples):
    out = []
    for start in range(0, len(samples) - FRAME + 1, FRAME):
        frame = samples[start:start + FRAME]
        rms = math.sqrt(sum(v * v for v in frame) / FRAME)
        out.append(20 * math.log10(max(rms, 1e-7)))
    return out


def speech_labels(samples):
    levels = frame_db(samples)
    loud = sorted(levels)[int(0.95 * (len(levels) - 1))]
    labels = [1 if level > loud - 32 else 0 for level in levels]
    fill(labels, value=0, longest=10)  # pauses up to 300 ms are speech
    fill(labels, value=1, longest=1)  # blips up to 30 ms are not
    return labels


def fill(labels, value, longest):
    """Flips runs of `value` no longer than `longest` frames, inside the track."""
    index = 0
    while index < len(labels):
        if labels[index] != value:
            index += 1
            continue
        end = index
        while end < len(labels) and labels[end] == value:
            end += 1
        inside = index > 0 and end < len(labels)
        if inside and end - index <= longest:
            for at in range(index, end):
                labels[at] = 1 - value
        index = end


def silence(seconds):
    return [0.0] * int(seconds * SR)


def pink_noise(rng, count):
    # Paul Kellet's filter over white noise.
    b0 = b1 = b2 = b3 = b4 = b5 = b6 = 0.0
    out = []
    for _ in range(count):
        white = rng.uniform(-1, 1)
        b0 = 0.99886 * b0 + white * 0.0555179
        b1 = 0.99332 * b1 + white * 0.0750759
        b2 = 0.96900 * b2 + white * 0.1538520
        b3 = 0.86650 * b3 + white * 0.3104856
        b4 = 0.55000 * b4 + white * 0.5329522
        b5 = -0.7616 * b5 - white * 0.0168980
        out.append((b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362) * 0.11)
        b6 = white * 0.115926
    return out


def music(rng, seconds):
    """Piano-like chords, a bass line, a melody and hi-hats at 100 bpm."""
    count = int(seconds * SR)
    out = [0.0] * count
    beat = int(0.6 * SR)
    chords = [(0, 4, 7), (9, 12, 16), (5, 9, 12), (7, 11, 14)]

    def note(semitone, start, length, gain, harmonics):
        freq = 220.0 * 2 ** (semitone / 12)
        for i in range(min(length, count - start)):
            t = i / SR
            env = math.exp(-3.0 * t) * min(1.0, i / 80)
            value = sum(math.sin(2 * math.pi * freq * k * t) / k ** 1.5 for k in range(1, harmonics + 1))
            out[start + i] += gain * env * value

    for bar in range(count // (4 * beat) + 1):
        chord = chords[bar % len(chords)]
        bar_start = bar * 4 * beat
        for b in range(4):
            start = bar_start + b * beat
            if start >= count:
                break
            for semitone in chord:
                note(semitone, start, beat, 0.12, 5)
            note(chord[0] - 12, start, beat, 0.2, 3)
            note(chord[rng.randrange(3)] + 12 + rng.choice((0, 2)), start + beat // 2, beat // 2, 0.1, 4)
            for k in range(min(400, count - start)):
                out[start + k] += 0.05 * rng.uniform(-1, 1) * math.exp(-k / 60)
    return out


def keyboard(rng, seconds):
    """Key-down and key-up clicks at typing rhythm, with pauses."""
    count = int(seconds * SR)
    out = [0.0] * count
    at = int(0.2 * SR)
    while at < count:
        for click_at, gain in ((at, 1.0), (at + int(rng.uniform(0.06, 0.12) * SR), 0.5)):
            freq = rng.uniform(1_800, 4_000)
            for i in range(min(160, count - click_at)):
                t = i / SR
                out[click_at + i] += gain * 0.5 * math.exp(-i / 25) * (
                    math.sin(2 * math.pi * freq * t) + 0.6 * rng.uniform(-1, 1)
                )
        at += int(rng.uniform(0.09, 0.3) * SR)
        if rng.random() < 0.08:
            at += int(rng.uniform(0.6, 1.5) * SR)
    return out


def mix(speech, noise, snr_db, labels):
    def power(samples, mask=None):
        frames = [samples[i * FRAME:(i + 1) * FRAME] for i in range(len(samples) // FRAME)]
        chosen = [f for i, f in enumerate(frames) if mask is None or mask[i]]
        total = sum(v * v for f in chosen for v in f)
        return total / max(1, sum(len(f) for f in chosen))

    gain = math.sqrt(power(speech, labels) / (power(noise) * 10 ** (snr_db / 10)))
    return [s + gain * n for s, n in zip(speech, noise)]


def build():
    with open(os.path.join(HERE, "sources.json"), encoding="utf-8") as handle:
        sources = json.load(handle)["sources"]
    rng = random.Random(SEED)
    os.makedirs(OUT, mode=0o700, exist_ok=True)

    speech, labels = silence(1.0), [0] * (SR // FRAME)
    for source in sources:
        samples = decode(fetch(source))
        start, end = source["excerpt_s"]
        excerpt = samples[start * SR:end * SR]
        excerpt = excerpt[: len(excerpt) // FRAME * FRAME]
        speech += excerpt
        labels += speech_labels(excerpt)
        gap = silence(1.5)
        speech += gap
        labels += [0] * (len(gap) // FRAME)

    fixtures = {
        "speech_clean": speech,
        "speech_noise": mix(speech, pink_noise(rng, len(speech)), 10, labels),
        "speech_music": mix(speech, music(rng, len(speech) / SR + 1)[: len(speech)], 10, labels),
        "music_only": music(rng, 40),
        "keyboard_only": keyboard(rng, 40),
        "noise_only": [0.3 * v for v in pink_noise(rng, 30 * SR)],
    }
    table = {}
    for name, samples in fixtures.items():
        write_wav(os.path.join(OUT, f"{name}.wav"), samples)
        frames = len(samples) // FRAME
        frame_labels = labels[:frames] if name.startswith("speech_") else [0] * frames
        runs, index = [], 0
        while index < frames:
            if frame_labels[index]:
                end = index
                while end < frames and frame_labels[end]:
                    end += 1
                runs.append([index, end])
                index = end
            else:
                index += 1
        table[name] = {"frames": frames, "speech": runs}
    return table


def main():
    table = build()
    text = json.dumps({"frame_ms": 30, "fixtures": table}, indent=1, sort_keys=True) + "\n"
    path = os.path.join(HERE, "labels.json")
    if "--check" in sys.argv:
        with open(path, encoding="utf-8") as handle:
            if handle.read() != text:
                raise SystemExit("labels.json differs from the rebuilt fixtures")
        print("labels.json matches")
    else:
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(text)
        print(f"wrote {len(table)} fixtures to {OUT} and labels.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
