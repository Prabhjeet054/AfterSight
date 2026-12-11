#!/usr/bin/env python3
"""Turns a scripts/bench/phase0.sh run into results.json and report.md, checks
them against scripts/bench/budget.json and a baseline, and exits non-zero on a
budget miss or a regression of more than 15%.

    python3 scripts/bench/phase0_report.py <run dir> [--baseline F] [--update-baseline]

The run directory holds what phase0.sh recorded:
    samples.csv     epoch_ms,phase,cpu_seconds,rss_kb   (every 2 s, aftersightd)
    disk.csv        epoch_ms,kilobytes                  (every 60 s, data folder)
    latency.csv     epoch_ms,token,seconds              (seconds empty on timeout)
    status-start.json, status-end.json                  (`aftersight status --json`)
    meta.json       start/end, minutes, machine, load average
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BUDGET = ROOT / "scripts" / "bench" / "budget.json"
BASELINE = ROOT / "docs" / "perf" / "phase0-baseline.json"
REGRESSION_KEYS = (
    "cpu_idle_avg_pct",
    "cpu_active_avg_pct",
    "cpu_p95_pct",
    "rss_max_mb",
    "latency_p95_s",
    "storage_per_8h_gb",
)


def percentile(values: list[float], pct: float) -> float | None:
    """Nearest-rank percentile; None for no values."""
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, math.ceil(pct / 100 * len(ordered)))
    return ordered[rank - 1]


def mean(values: list[float]) -> float | None:
    return sum(values) / len(values) if values else None


def cpu_intervals(samples: list[dict]) -> list[tuple[str, float]]:
    """(phase, percent of one core) for each pair of consecutive samples.
    A sample whose CPU time went down (daemon restarted) starts a new series."""
    out = []
    for before, after in zip(samples, samples[1:]):
        wall = (after["ms"] - before["ms"]) / 1000
        used = after["cpu"] - before["cpu"]
        if wall <= 0 or used < 0:
            continue
        out.append((after["phase"], 100 * used / wall))
    return out


def parse_cpu_time(text: str) -> float:
    """`ps -o time=`: [[D-]H:]MM:SS[.ss]."""
    text = text.strip()
    days = 0
    if "-" in text:
        day, text = text.split("-", 1)
        days = int(day)
    parts = [float(part) for part in text.split(":")]
    seconds = 0.0
    for part in parts:
        seconds = seconds * 60 + part
    return days * 86400 + seconds


def load_samples(path: Path) -> list[dict]:
    rows = []
    with path.open() as handle:
        for row in csv.reader(handle):
            if len(row) != 4 or not row[0].isdigit():
                continue
            rows.append(
                {"ms": int(row[0]), "phase": row[1], "cpu": parse_cpu_time(row[2]), "rss": int(row[3])}
            )
    return rows


def counters(status: dict) -> dict:
    pipeline = status.get("pipeline", {})
    metrics = status.get("metrics", {})
    return {
        "triggers": pipeline.get("triggers", 0),
        "coalesced_away": pipeline.get("coalesced_away", 0),
        "fanout": pipeline.get("fanout", 0),
        "persisted": pipeline.get("persisted", 0),
        "skipped": dict(pipeline.get("skipped", {})),
        "dropped": dict(pipeline.get("dropped", {})),
        "unresolved": pipeline.get("unresolved", 0),
        "restarts": pipeline.get("restarts", 0),
        "ocr_runs": metrics.get("ocr_runs", 0),
        "scrub_hits": metrics.get("scrub_hits", 0),
        "db_write_errors": metrics.get("db_write_errors", 0),
    }


def delta(start: dict, end: dict) -> dict:
    out = {}
    for key, value in end.items():
        if isinstance(value, dict):
            out[key] = {name: count - start.get(key, {}).get(name, 0) for name, count in value.items()}
        elif key == "unresolved":
            out[key] = value
        else:
            out[key] = value - start.get(key, 0)
    return out


def analyze(run: Path) -> dict:
    meta = json.loads((run / "meta.json").read_text())
    samples = load_samples(run / "samples.csv")
    intervals = cpu_intervals(samples)
    active = [pct for phase, pct in intervals if phase == "active"]
    idle = [pct for phase, pct in intervals if phase == "idle"]
    every = [pct for _, pct in intervals]
    rss_mb = [row["rss"] / 1024 for row in samples]

    disk = []
    disk_path = run / "disk.csv"
    if disk_path.exists():
        for row in csv.reader(disk_path.read_text().splitlines()):
            if len(row) == 2 and row[0].isdigit():
                disk.append((int(row[0]), int(row[1])))
    growth_mb = None
    per_8h_gb = None
    if len(disk) >= 2 and disk[-1][0] > disk[0][0]:
        growth_kb = disk[-1][1] - disk[0][1]
        hours = (disk[-1][0] - disk[0][0]) / 3_600_000
        growth_mb = growth_kb / 1024
        per_8h_gb = growth_kb / hours * 8 / 1_000_000 if hours > 0 else None

    latencies, timeouts = [], 0
    latency_path = run / "latency.csv"
    if latency_path.exists():
        for row in csv.reader(latency_path.read_text().splitlines()):
            if len(row) != 3 or not row[0].isdigit():
                continue
            if row[2]:
                latencies.append(float(row[2]))
            else:
                timeouts += 1

    start = counters(json.loads((run / "status-start.json").read_text()))
    end = counters(json.loads((run / "status-end.json").read_text()))
    frames = delta(start, end)

    results = {
        "meta": meta,
        "cpu_avg_pct": mean(every),
        "cpu_p95_pct": percentile(every, 95),
        "cpu_active_avg_pct": mean(active),
        "cpu_active_p95_pct": percentile(active, 95),
        "cpu_idle_avg_pct": mean(idle),
        "cpu_idle_p95_pct": percentile(idle, 95),
        "rss_max_mb": max(rss_mb) if rss_mb else None,
        "rss_avg_mb": mean(rss_mb),
        "disk_growth_mb": growth_mb,
        "storage_per_8h_gb": per_8h_gb,
        "latency_p50_s": percentile(latencies, 50),
        "latency_p95_s": percentile(latencies, 95),
        "latency_probes": len(latencies) + timeouts,
        "latency_timeouts": timeouts,
        "frames": frames,
        "unresolved_at_end": end["unresolved"],
        "samples": len(samples),
    }
    return results


def check(results: dict, budget: dict, baseline: dict | None) -> list[str]:
    """Failures, one line each. Empty means pass."""
    failures = []
    limits = budget["budgets"]
    for key in ("cpu_idle_avg_pct", "cpu_active_avg_pct", "rss_max_mb", "latency_p95_s", "storage_per_8h_gb"):
        value = results.get(key)
        if value is None:
            failures.append(f"{key}: not measured")
        elif value > limits[key]:
            failures.append(f"{key}: {value:.3g} is over the budget of {limits[key]}")
    if results.get("unresolved_at_end", 0) > limits["unresolved_at_end"]:
        failures.append(f"unresolved_at_end: {results['unresolved_at_end']} frames have no outcome")
    if results.get("latency_timeouts", 0) > 0:
        failures.append(f"latency: {results['latency_timeouts']} probes were never searchable within 30 s")
    frames = results.get("frames", {})
    if frames.get("db_write_errors", 0) > 0:
        failures.append(f"db_write_errors: {frames['db_write_errors']}")
    if baseline:
        tolerance = budget["regression"]["tolerance"]
        floors = budget["regression"]["noise_floor"]
        for key in REGRESSION_KEYS:
            now, before = results.get(key), baseline.get(key)
            if now is None or before is None:
                continue
            if now > before * (1 + tolerance) and now - before > floors[key]:
                failures.append(
                    f"{key}: {now:.3g} regressed {100 * (now / before - 1) if before else 0:.0f}% from the baseline {before:.3g}"
                )
    return failures


def fmt(value, unit="") -> str:
    if value is None:
        return "—"
    if isinstance(value, float):
        return f"{value:.2f}{unit}"
    return f"{value}{unit}"


def report(results: dict, budget: dict, baseline: dict | None, failures: list[str]) -> str:
    limits = budget["budgets"]
    meta = results["meta"]
    lines = [
        "# Phase 0 bench",
        "",
        f"{meta.get('minutes')} minutes on {meta.get('machine', 'unknown')}, macOS {meta.get('macos', '?')}, "
        f"daemon `{meta.get('daemon', '?')}`. Load average at start {meta.get('load_start', '?')}, at end {meta.get('load_end', '?')}.",
        "",
        "| Metric | Measured | Budget | Baseline |",
        "| --- | --- | --- | --- |",
    ]
    rows = [
        ("CPU idle, average (% of one core)", "cpu_idle_avg_pct", "%"),
        ("CPU idle, p95", "cpu_idle_p95_pct", "%"),
        ("CPU active, average", "cpu_active_avg_pct", "%"),
        ("CPU active, p95", "cpu_active_p95_pct", "%"),
        ("CPU overall, p95", "cpu_p95_pct", "%"),
        ("RSS, max", "rss_max_mb", " MB"),
        ("RSS, average", "rss_avg_mb", " MB"),
        ("Disk growth", "disk_growth_mb", " MB"),
        ("Storage per 8-hour day (extrapolated)", "storage_per_8h_gb", " GB"),
        ("Capture to searchable, p50", "latency_p50_s", " s"),
        ("Capture to searchable, p95", "latency_p95_s", " s"),
    ]
    for label, key, unit in rows:
        limit = limits.get(key)
        base = (baseline or {}).get(key)
        lines.append(f"| {label} | {fmt(results.get(key), unit)} | {fmt(limit, unit) if limit is not None else ''} | {fmt(base, unit) if base is not None else ''} |")
    frames = results["frames"]
    skipped = ", ".join(f"{k} {v}" for k, v in frames["skipped"].items() if v) or "none"
    dropped = ", ".join(f"{k} {v}" for k, v in frames["dropped"].items() if v) or "none"
    lines += [
        "",
        "## Frames during the run",
        "",
        f"- Triggers {frames['triggers']}, extra monitors {frames['fanout']}, coalesced {frames['coalesced_away']}.",
        f"- Persisted {frames['persisted']}.",
        f"- Skipped: {skipped}.",
        f"- Dropped: {dropped}.",
        f"- Without an outcome at the end (must be 0): {results['unresolved_at_end']}.",
        f"- Pipeline restarts {frames['restarts']}, OCR runs {frames['ocr_runs']}, scrubber hits {frames['scrub_hits']}, database write errors {frames['db_write_errors']}.",
        f"- Latency probes {results['latency_probes']}, timeouts {results['latency_timeouts']}.",
        "",
        "## Verdict",
        "",
    ]
    lines += [f"- FAIL {line}" for line in failures] or ["- PASS: every budget met and no regression over 15%."]
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("run", type=Path)
    parser.add_argument("--baseline", type=Path, default=BASELINE)
    parser.add_argument("--update-baseline", action="store_true")
    args = parser.parse_args()
    budget = json.loads(BUDGET.read_text())
    baseline = json.loads(args.baseline.read_text()) if args.baseline.exists() else None
    results = analyze(args.run)
    failures = check(results, budget, baseline)
    (args.run / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    text = report(results, budget, baseline, failures)
    (args.run / "report.md").write_text(text)
    print(text)
    if args.update_baseline:
        if failures:
            print("not updating the baseline: the run failed", file=sys.stderr)
        else:
            keep = {key: results[key] for key in REGRESSION_KEYS if results.get(key) is not None}
            keep["meta"] = results["meta"]
            args.baseline.parent.mkdir(parents=True, exist_ok=True)
            args.baseline.write_text(json.dumps(keep, indent=2) + "\n")
            print(f"baseline written to {args.baseline}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
