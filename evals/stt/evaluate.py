#!/usr/bin/env python3
"""Word error rate and real-time factor per speech-to-text engine and model.

    cargo build --profile eval -p aftersight-audio --example stt_eval
    python3 -I evals/stt/evaluate.py                          # every fetched model
    python3 -I evals/stt/evaluate.py whisper-small parakeet-tdt-0.6b-v3
    python3 -I evals/stt/evaluate.py --cpu whisper-small      # Whisper without Metal

On Windows, scripts/bench/windows-stt-rtf.ps1 runs it once per backend build:
AFTERSIGHT_STT_EVAL names that build's stt_eval binary and
AFTERSIGHT_STT_BACKEND labels the rows (CPU, Vulkan, CUDA); results go to
.cache/results-<backend>.json.

Needs fetch_models.py and fixtures.py first. For each model and fixture set
(LibriSpeech subset, synthetic meetings) it runs the stt_eval example, which
installs the model through the real model store and transcribes each clip as
one pipeline chunk (the guards and scrubber are not applied: this measures the
engine). Hypotheses and references are normalized the same way (lowercase,
punctuation removed, digits spelled out, a few abbreviations expanded) and
WER is total word edits over total reference words. RTF is processing time
over audio time, after one warm-up clip. Prints a table and writes
.cache/results.json.
"""

import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HERE = os.path.join(ROOT, "evals", "stt")
CACHE = os.path.join(HERE, ".cache")
BINARY = os.environ.get("AFTERSIGHT_STT_EVAL") or os.path.join(
    ROOT, "target", "eval", "examples", "stt_eval" + (".exe" if os.name == "nt" else "")
)
# The GPU backend the binary was built with, for the table (Metal on macOS).
BACKEND = os.environ.get("AFTERSIGHT_STT_BACKEND", "Metal")

ONES = "zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen".split()
TENS = "_ _ twenty thirty forty fifty sixty seventy eighty ninety".split()
ABBREVIATIONS = {"mr": "mister", "mrs": "missus", "dr": "doctor", "st": "saint", "ok": "okay"}


def spell(number):
    if number < 20:
        return ONES[number]
    if number < 100:
        return TENS[number // 10] + ("" if number % 10 == 0 else " " + ONES[number % 10])
    if number < 1000:
        rest = number % 100
        return ONES[number // 100] + " hundred" + ("" if rest == 0 else " " + spell(rest))
    if number < 1_000_000:
        rest = number % 1000
        return spell(number // 1000) + " thousand" + ("" if rest == 0 else " " + spell(rest))
    return " ".join(ONES[int(digit)] for digit in str(number))


def normalize(text):
    text = text.lower().replace("’", "'")
    text = re.sub(r"(\d),(\d)", r"\1\2", text)
    text = re.sub(r"\d+", lambda match: " " + spell(int(match.group())) + " ", text)
    text = re.sub(r"[^a-z0-9' ]+", " ", text)
    words = []
    for word in text.split():
        word = word.strip("'")
        if word:
            words.extend(ABBREVIATIONS.get(word, word).split())
    return words


def edits(reference, hypothesis):
    previous = list(range(len(hypothesis) + 1))
    for i, ref in enumerate(reference, 1):
        current = [i] + [0] * len(hypothesis)
        for j, hyp in enumerate(hypothesis, 1):
            current[j] = min(previous[j] + 1, current[j - 1] + 1, previous[j - 1] + (ref != hyp))
        previous = current
    return previous[-1]


def references():
    sets = {}
    with open(os.path.join(HERE, "librispeech_subset.json"), encoding="utf-8") as handle:
        subset = json.load(handle)
    sets["librispeech"] = {item["id"]: item["text"] for item in subset["utterances"]}
    with open(os.path.join(HERE, "meetings.json"), encoding="utf-8") as handle:
        meetings = json.load(handle)
    sets["meetings"] = {item["id"]: " ".join(item["turns"]) for item in meetings["dialogues"]}
    return sets


def stt_models():
    with open(os.path.join(ROOT, "models", "manifest.json"), encoding="utf-8") as handle:
        manifest = json.load(handle)
    return [model["id"] for model in manifest["models"] if model["kind"] == "stt"]


def fetched(model):
    return os.path.isdir(os.path.join(CACHE, "models", model))


def run(model, clips, cpu):
    command = [BINARY, "--model", model] + (["--cpu"] if cpu else []) + clips
    if model.endswith(".en"):
        command += ["--language", "en"]
    result = subprocess.run(command, check=True, capture_output=True, text=True)
    return json.loads(result.stdout)


def main(argv):
    cpu = "--cpu" in argv
    models = [arg for arg in argv if not arg.startswith("--")] or [m for m in stt_models() if fetched(m)]
    if not os.path.exists(BINARY):
        raise SystemExit("build it first: cargo build --profile eval -p aftersight-audio --example stt_eval")
    sets = references()
    results = []
    for model in models:
        row = {"model": model, "engine": "parakeet" if model.startswith("parakeet") else "whisper"}
        busy = audio = 0.0
        for name, refs in sets.items():
            folder = os.path.join(CACHE, "fixtures", name)
            clips = [os.path.join(folder, key + ".wav") for key in sorted(refs)]
            missing = [clip for clip in clips if not os.path.exists(clip)]
            if missing:
                raise SystemExit(f"{name}: run python3 -I evals/stt/fixtures.py ({len(missing)} clips missing)")
            report = run(model, clips, cpu)
            errors = words = 0
            for key, ref in refs.items():
                reference = normalize(ref)
                hypothesis = normalize(report["clips"][key]["hyp"])
                errors += edits(reference, hypothesis)
                words += len(reference)
            # A clip the engine failed on scores as an empty hypothesis.
            row[name + "_failed"] = len(report.get("failed", []))
            row[name + "_wer"] = errors / words
            row[name + "_words"] = words
            busy += report["busy_ms"]
            audio += report["audio_ms"]
            row["load_ms"] = report["load_ms"]
            row["gpu"] = report["gpu"]
        row["rtf"] = busy / audio
        row["backend"] = BACKEND if row["gpu"] else "CPU"
        results.append(row)
        print(
            f"{model:28} {BACKEND if row['gpu'] else 'CPU':6}  "
            f"LibriSpeech WER {row['librispeech_wer'] * 100:5.2f}%  "
            f"meetings WER {row['meetings_wer'] * 100:5.2f}%  RTF {row['rtf']:.3f}  load {row['load_ms']} ms"
            f"  failed {row['librispeech_failed'] + row['meetings_failed']}",
            flush=True,
        )
    suffix = "" if "AFTERSIGHT_STT_BACKEND" not in os.environ else "-" + BACKEND.lower()
    with open(os.path.join(CACHE, f"results{suffix}.json"), "w", encoding="utf-8") as handle:
        json.dump(results, handle, indent=1)


if __name__ == "__main__":
    main(sys.argv[1:])
