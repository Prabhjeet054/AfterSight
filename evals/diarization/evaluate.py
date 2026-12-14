#!/usr/bin/env python3
"""Diarization error rate (DER) on the synthetic clips.

    python3 -I evals/diarization/fetch_models.py
    python3 -I evals/diarization/fixtures.py
    cargo build --profile eval -p aftersight-audio --example diarize_eval
    python3 -I evals/diarization/evaluate.py [two four dev] [-- extra diarize_eval flags]

For each set, runs target/eval/examples/diarize_eval on every clip (30 s
chunks with the pipeline's 500 ms overlap, the cross-chunk tracker on), then
scores its RTTM against the reference:

    DER = (missed speech + false alarm + speaker confusion) / reference speech

on a 10 ms grid, overlapped speech counted once per speaker (as NIST md-eval
does), with the hypothesis speakers mapped one-to-one to the reference ones
to minimize the error (best assignment by exhaustive search: at most a few
speakers). Reported twice: with no forgiveness collar, and with a 0.25 s
collar around each reference boundary (the usual setting; timing at the
edge of a word is not counted). Prints a table and writes results.json in
the cache.
"""

import itertools
import json
import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HERE = os.path.join(ROOT, "evals", "diarization")
FIXTURES = os.path.join(HERE, ".cache", "fixtures")
BINARY = os.path.join(ROOT, "target", "eval", "examples", "diarize_eval")
STEP = 0.01


def read_rttm(path):
    turns = []
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            fields = line.split()
            if len(fields) >= 8 and fields[0] == "SPEAKER":
                turns.append((fields[7], float(fields[3]), float(fields[3]) + float(fields[4])))
    return turns


def grid(turns, frames):
    """Per frame, the set of active speakers."""
    out = [set() for _ in range(frames)]
    for speaker, start, end in turns:
        for frame in range(int(round(start / STEP)), min(frames, int(round(end / STEP)))):
            out[frame].add(speaker)
    return out


def scored_frames(reference, frames, collar):
    """Frames outside the collar around every reference boundary."""
    keep = [True] * frames
    if collar > 0:
        width = int(round(collar / STEP))
        for _, start, end in reference:
            for edge in (start, end):
                centre = int(round(edge / STEP))
                for frame in range(max(0, centre - width), min(frames, centre + width)):
                    keep[frame] = False
    return keep


def der(reference, hypothesis, collar):
    end = max([turn[2] for turn in reference + hypothesis] + [0.0])
    frames = int(end / STEP) + 2
    ref = grid(reference, frames)
    hyp = grid(hypothesis, frames)
    keep = scored_frames(reference, frames, collar)
    ref_speakers = sorted({turn[0] for turn in reference})
    hyp_speakers = sorted({turn[0] for turn in hypothesis})
    # Overlap counts per (reference, hypothesis) speaker pair.
    overlap = {(r, h): 0 for r in ref_speakers for h in hyp_speakers}
    total = missed = false_alarm = 0
    for frame in range(frames):
        if not keep[frame]:
            continue
        n_ref, n_hyp = len(ref[frame]), len(hyp[frame])
        total += n_ref
        missed += max(0, n_ref - n_hyp)
        false_alarm += max(0, n_hyp - n_ref)
        for r in ref[frame]:
            for h in hyp[frame]:
                overlap[(r, h)] += 1
    # Best one-to-one mapping.
    best = 0
    if ref_speakers and hyp_speakers:
        small, large = (ref_speakers, hyp_speakers)
        if len(small) <= len(large):
            for chosen in itertools.permutations(large, len(small)):
                best = max(best, sum(overlap[(r, h)] for r, h in zip(small, chosen)))
        else:
            for chosen in itertools.permutations(small, len(large)):
                best = max(best, sum(overlap[(r, h)] for r, h in zip(chosen, large)))
    correct_pairs = sum(min(len(ref[f]), len(hyp[f])) for f in range(frames) if keep[f])
    confusion = correct_pairs - best
    return {
        "reference_s": total * STEP,
        "missed_s": missed * STEP,
        "false_alarm_s": false_alarm * STEP,
        "confusion_s": confusion * STEP,
        "der": (missed + false_alarm + confusion) / total if total else 0.0,
        "ref_speakers": len(ref_speakers),
        "hyp_speakers": len(hyp_speakers),
    }


def pooled(rows, key):
    reference = sum(row[key]["reference_s"] for row in rows)
    errors = sum(
        row[key]["missed_s"] + row[key]["false_alarm_s"] + row[key]["confusion_s"] for row in rows
    )
    parts = {
        part: sum(row[key][part + "_s"] for row in rows) / reference
        for part in ("missed", "false_alarm", "confusion")
    }
    return errors / reference, parts


def main(argv):
    extra = []
    if "--" in argv:
        index = argv.index("--")
        argv, extra = argv[:index], argv[index + 1:]
    sets = argv or ["two", "four"]
    if not os.path.exists(BINARY):
        raise SystemExit(
            "build it first: cargo build --profile eval -p aftersight-audio --example diarize_eval"
        )
    results = {"flags": extra, "sets": {}}
    for set_name in sets:
        folder = os.path.join(FIXTURES, set_name)
        clips = sorted(
            os.path.join(folder, name) for name in os.listdir(folder) if name.endswith(".wav")
        )
        if not clips:
            raise SystemExit(f"no clips in {folder}: run python3 -I evals/diarization/fixtures.py")
        with tempfile.TemporaryDirectory() as out:
            run = subprocess.run(
                [BINARY, "--out", out, *extra, *clips], check=True, capture_output=True, text=True
            )
            timing = json.loads(run.stdout)
            rows = []
            for clip in clips:
                stem = os.path.basename(clip)[:-4]
                reference = read_rttm(clip[:-4] + ".rttm")
                hypothesis = read_rttm(os.path.join(out, stem + ".rttm"))
                rows.append({
                    "clip": stem,
                    "no_collar": der(reference, hypothesis, 0.0),
                    "collar_0.25": der(reference, hypothesis, 0.25),
                })
        strict, strict_parts = pooled(rows, "no_collar")
        forgiving, forgiving_parts = pooled(rows, "collar_0.25")
        results["sets"][set_name] = {
            "clips": rows,
            "der_no_collar": strict,
            "parts_no_collar": strict_parts,
            "der_collar_0.25": forgiving,
            "parts_collar_0.25": forgiving_parts,
            "rtf": timing["rtf"],
            "slowest_chunk_rtf": timing["slowest_chunk_rtf"],
            "load_ms": timing["load_ms"],
        }
        print(f"\n{set_name}: {len(rows)} clips, {timing['audio_s']:.0f} s of audio")
        print(f"  {'clip':<14} {'spk ref/hyp':>11} {'DER':>7} {'DER@0.25':>9}")
        for row in rows:
            print(
                f"  {row['clip']:<14} {row['no_collar']['ref_speakers']:>5}/"
                f"{row['no_collar']['hyp_speakers']:<5} {row['no_collar']['der']:>7.1%} "
                f"{row['collar_0.25']['der']:>9.1%}"
            )
        print(
            f"  pooled DER {strict:.1%} (miss {strict_parts['missed']:.1%}, "
            f"false alarm {strict_parts['false_alarm']:.1%}, "
            f"confusion {strict_parts['confusion']:.1%}); "
            f"collar 0.25 s {forgiving:.1%}; RTF {timing['rtf']:.3f}, "
            f"slowest chunk {timing['slowest_chunk_rtf']:.3f}"
        )
    path = os.path.join(HERE, ".cache", "results.json")
    with open(path, "w", encoding="utf-8") as handle:
        json.dump(results, handle, indent=2)
    print(f"\n{path}")


if __name__ == "__main__":
    main(sys.argv[1:])
