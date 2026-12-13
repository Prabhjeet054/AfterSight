#!/usr/bin/env python3
"""Precision and recall of speech frames for Silero VAD on the evals/vad fixtures.

    python3 -I evals/vad/evaluate.py            # default VadConfig
    python3 -I evals/vad/evaluate.py --sweep    # threshold/hangover grid
    python3 -I evals/vad/evaluate.py --json     # machine-readable

Needs fetch_model.py and fixtures.py to have run. Runs the
`aftersight-audio` example `vad_eval`, which feeds the fixtures through
`SileroVad` in 30 ms frames exactly as the pipeline does.

Targets (Testing Prompt 08): recall >= 0.95 and precision >= 0.85 over the
speech fixtures; under 5% speech frames on music_only and keyboard_only.
"""

import json
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
FIXTURES = os.path.join(HERE, ".cache", "fixtures")
TARGETS = {"recall": 0.95, "precision": 0.85, "non_speech_max": 0.05}


def run(model_args, settings):
    cmd = ["cargo", "run", "-q", "-p", "aftersight-audio", "--example", "vad_eval", "--"]
    cmd += model_args
    for flag, value in settings.items():
        cmd += [flag, str(value)]
    with open(os.path.join(HERE, "labels.json"), encoding="utf-8") as handle:
        labels = json.load(handle)["fixtures"]
    cmd += [os.path.join(FIXTURES, f"{name}.wav") for name in sorted(labels)]
    output = subprocess.run(cmd, cwd=ROOT, check=True, capture_output=True, text=True).stdout
    return json.loads(output), labels


def score(report, labels):
    rows, tp, fp, fn = {}, 0, 0, 0
    for name, label in labels.items():
        frames = report["frames"][name]
        truth = [0] * label["frames"]
        for start, end in label["speech"]:
            for index in range(start, end):
                truth[index] = 1
        n = min(len(frames), len(truth))
        got = [frames[i] == "1" for i in range(n)]
        t_p = sum(1 for i in range(n) if got[i] and truth[i])
        f_p = sum(1 for i in range(n) if got[i] and not truth[i])
        f_n = sum(1 for i in range(n) if not got[i] and truth[i])
        row = {"frames": n, "speech_fraction": sum(got) / max(1, n)}
        if any(truth):
            row["precision"] = t_p / max(1, t_p + f_p)
            row["recall"] = t_p / max(1, t_p + f_n)
            tp, fp, fn = tp + t_p, fp + f_p, fn + f_n
        rows[name] = row
    overall = {"precision": tp / max(1, tp + fp), "recall": tp / max(1, tp + fn)}
    non_speech = {k: v["speech_fraction"] for k, v in rows.items() if "recall" not in v}
    passed = (
        overall["recall"] >= TARGETS["recall"]
        and overall["precision"] >= TARGETS["precision"]
        and all(non_speech.get(k, 0) < TARGETS["non_speech_max"] for k in ("music_only", "keyboard_only"))
    )
    return {"fixtures": rows, "overall": overall, "passed": passed}


def main():
    args = sys.argv[1:]
    model_args = []
    if "--model" in args:
        model_args = ["--model", args[args.index("--model") + 1]]
    if "--sweep" in args:
        print("threshold negative hangover_ms  precision recall  music  keyboard  noise  pass")
        for threshold in (0.3, 0.4, 0.5, 0.6):
            for gap in (0.1, 0.15, 0.2):
                for hangover in (100, 200, 300, 500):
                    settings = {"--threshold": threshold, "--negative": round(threshold - gap, 2), "--hangover-ms": hangover}
                    report, labels = run(model_args, settings)
                    result = score(report, labels)
                    rows = result["fixtures"]
                    print(
                        f"{threshold:9.2f} {threshold - gap:8.2f} {hangover:11d}  "
                        f"{result['overall']['precision']:9.3f} {result['overall']['recall']:6.3f}  "
                        f"{rows['music_only']['speech_fraction']:5.3f}  {rows['keyboard_only']['speech_fraction']:8.3f}  "
                        f"{rows['noise_only']['speech_fraction']:5.3f}  {'yes' if result['passed'] else 'no'}"
                    )
        return 0
    report, labels = run(model_args, {})
    result = score(report, labels)
    result["config"] = report["config"]
    result["realtime_factor"] = report["elapsed_ms"] / max(1, report["audio_ms"])
    result["failures"] = report["failures"]
    if "--json" in args:
        print(json.dumps(result, indent=1, sort_keys=True))
    else:
        print(f"config {report['config']}  inference failures {report['failures']}  "
              f"realtime factor {result['realtime_factor']:.4f}")
        print("fixture         precision  recall  speech_frac")
        for name, row in sorted(result["fixtures"].items()):
            precision = f"{row['precision']:.3f}" if "precision" in row else "  -  "
            recall = f"{row['recall']:.3f}" if "recall" in row else "  -  "
            print(f"{name:15s} {precision:>9s}  {recall:>6s}  {row['speech_fraction']:.3f}")
        overall = result["overall"]
        print(f"overall         {overall['precision']:9.3f}  {overall['recall']:6.3f}   "
              f"targets: recall>={TARGETS['recall']} precision>={TARGETS['precision']}  "
              f"{'PASS' if result['passed'] else 'FAIL'}")
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
