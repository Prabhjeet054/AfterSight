#!/usr/bin/env python3
"""Phase 1 bench report. Reads a scripts/bench/phase1.sh directory, writes
results.json and report.md, and exits non-zero when a docs/PERF_BUDGET.md
row is missed or a metric is more than 15% worse than the baseline.

    python3 scripts/bench/phase1_report.py <run dir> [--baseline F] [--update-baseline]

Energy impact is recorded when powermetrics produced a sample. A machine
that cannot run it leaves the row unmeasured; that is not a budget miss.
"""

from __future__ import annotations

import argparse
import csv
import json
import re
import sys
from pathlib import Path

from phase0_report import cpu_intervals, load_samples, mean, percentile

ROOT = Path(__file__).resolve().parents[2]
BUDGET = ROOT / "scripts" / "bench" / "budget.json"
BASELINE = ROOT / "docs" / "perf" / "phase1-baseline.json"
REGRESSION = (
    "cpu_avg_pct",
    "cpu_p95_pct",
    "rss_models_loaded_mb",
    "rss_models_unloaded_mb",
    "audio_per_8h_gb",
    "screen_per_8h_gb",
    "transcript_lag_p95_s",
    "index_lag_s",
    "hybrid_search_p95_s",
    "chat_first_token_s",
)


def column(path: Path, index: int) -> list[float]:
    if not path.exists():
        return []
    values = []
    with path.open() as handle:
        rows = list(csv.reader(handle))
    for row in rows:
        if len(row) <= index or row[index] == "":
            continue
        try:
            values.append(float(row[index]))
        except ValueError:
            continue
    return values


def growth_gb(path: Path, index: int, minutes: float) -> float | None:
    values = column(path, index)
    if len(values) < 2 or minutes <= 0:
        return None
    delta_kb = max(0.0, values[-1] - values[0])
    per_hour = delta_kb / 1024 / (minutes / 60)
    return per_hour * 8 / 1024


def rss_for(samples: list[dict], phase: str) -> float | None:
    rows = [row["rss"] / 1024 for row in samples if row["phase"] == phase]
    return max(rows) if rows else None


def energy_impact(path: Path) -> float | None:
    if not path.exists():
        return None
    text = path.read_text(errors="replace")
    if "unavailable" in text.splitlines()[:1]:
        return None
    numbers = [float(n) for n in re.findall(r"(?:CPU|Combined) Power:\s+([0-9.]+)\s+mW", text)]
    if not numbers:
        numbers = [float(n) for n in re.findall(r"Energy Impact:\s+([0-9.]+)", text)]
    return mean(numbers)


def waiting(path: Path) -> float | None:
    if not path.exists():
        return None
    try:
        data = json.loads(path.read_text())
    except json.JSONDecodeError:
        return None
    for key in ("sources_waiting", "waiting", "chunks_waiting"):
        if isinstance(data.get(key), (int, float)):
            return float(data[key])
    return None


def analyze(run: Path) -> dict:
    meta = json.loads((run / "meta.json").read_text()) if (run / "meta.json").exists() else {}
    minutes = float(meta.get("minutes") or 60)
    samples = load_samples(run / "samples.csv") if (run / "samples.csv").exists() else []
    intervals = [pct for _, pct in cpu_intervals(samples)]
    start_ms = None
    rebuild = run / "index-rebuild-ms"
    if rebuild.exists():
        try:
            start_ms = int(rebuild.read_text().strip())
        except ValueError:
            start_ms = None
    end_waiting = waiting(run / "index-end.json")
    index_lag = None
    if start_ms is not None and end_waiting == 0 and (run / "meta.json").exists():
        index_lag = max(0.0, (int(meta.get("end_ms", start_ms)) - start_ms) / 1000)
    elif start_ms is not None and end_waiting not in (None, 0):
        index_lag = max(0.0, (int(meta.get("end_ms", start_ms)) - start_ms) / 1000)
    return {
        "meta": meta,
        "cpu_avg_pct": mean(intervals),
        "cpu_p95_pct": percentile(intervals, 95),
        "rss_models_loaded_mb": rss_for(samples, "meeting"),
        "rss_models_unloaded_mb": rss_for(samples, "idle"),
        "audio_per_8h_gb": growth_gb(run / "disk-split.csv", 1, minutes),
        "screen_per_8h_gb": growth_gb(run / "disk-split.csv", 2, minutes),
        "transcript_lag_p95_s": percentile(column(run / "transcript-lag.csv", 2), 95),
        "index_lag_s": index_lag,
        "hybrid_search_p95_s": percentile(column(run / "hybrid.csv", 1), 95),
        "chat_first_token_s": percentile(column(run / "chat.csv", 1), 95),
        "energy_impact": energy_impact(run / "energy.txt"),
        "meetings": (sum(1 for _ in (run / "meetings.csv").read_text().splitlines()) // 2) if (run / "meetings.csv").exists() else 0,
    }


def check(results: dict, budget: dict, baseline: dict | None) -> list[str]:
    failures = []
    limits = budget["phase1"]
    for key, limit in limits.items():
        if key.startswith("_"):
            continue
        value = results.get(key)
        if value is None:
            failures.append(f"{key}: not measured")
        elif value > limit:
            failures.append(f"{key}: {value:.3g} is over the budget of {limit}")
    if baseline:
        tolerance = budget["regression"]["tolerance"]
        floors = budget["regression"]["phase1_noise_floor"]
        for key in REGRESSION:
            now, before = results.get(key), baseline.get(key)
            if not isinstance(now, (int, float)) or not isinstance(before, (int, float)):
                continue
            if now > before * (1 + tolerance) and now - before > floors[key]:
                failures.append(
                    f"{key}: {now:.3g} regressed more than 15% from the baseline {before:.3g}"
                )
    return failures


def report(results: dict, budget: dict, failures: list[str]) -> str:
    limits = budget["phase1"]
    rows = [
        ("CPU average (% of one core)", "cpu_avg_pct"),
        ("CPU p95", "cpu_p95_pct"),
        ("RSS with models in use (meeting)", "rss_models_loaded_mb"),
        ("RSS with models idle", "rss_models_unloaded_mb"),
        ("Audio storage per 8 h (GB)", "audio_per_8h_gb"),
        ("Screen and database per 8 h (GB)", "screen_per_8h_gb"),
        ("Transcript lag p95 (s)", "transcript_lag_p95_s"),
        ("Index lag (s)", "index_lag_s"),
        ("Hybrid search p95 (s)", "hybrid_search_p95_s"),
        ("Chat first token (s)", "chat_first_token_s"),
    ]
    lines = ["# Phase 1 bench", "", "| Metric | Measured | Budget |", "| --- | --- | --- |"]
    for label, key in rows:
        value = results.get(key)
        shown = "—" if value is None else f"{value:.3g}"
        lines.append(f"| {label} | {shown} | {limits[key]} |")
    energy = results.get("energy_impact")
    lines.append(
        f"| Energy impact (powermetrics) | {'—' if energy is None else f'{energy:.3g}'} | recorded, not gated |"
    )
    lines += ["", "## Verdict", ""]
    lines += [f"- FAIL {line}" for line in failures] or ["- PASS: every Phase 1 budget met and no regression over 15%."]
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("run", type=Path)
    parser.add_argument("--baseline", type=Path, default=BASELINE)
    parser.add_argument("--update-baseline", action="store_true")
    args = parser.parse_args()
    if str(ROOT / "scripts" / "bench") not in sys.path:
        sys.path.insert(0, str(ROOT / "scripts" / "bench"))
    budget = json.loads(BUDGET.read_text())
    baseline = json.loads(args.baseline.read_text()) if args.baseline.exists() else None
    results = analyze(args.run)
    failures = check(results, budget, baseline)
    (args.run / "phase1-results.json").write_text(json.dumps(results, indent=2) + "\n")
    text = report(results, budget, failures)
    (args.run / "phase1-report.md").write_text(text)
    print(text)
    if args.update_baseline:
        if failures:
            print("not updating the baseline: the run failed", file=sys.stderr)
        else:
            keep = {key: results[key] for key in REGRESSION}
            args.baseline.parent.mkdir(parents=True, exist_ok=True)
            args.baseline.write_text(json.dumps(keep, indent=2) + "\n")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
