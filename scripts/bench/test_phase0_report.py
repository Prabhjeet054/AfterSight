"""Unit tests for phase0_report.py: python3 -m unittest scripts/bench/test_phase0_report.py"""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import phase0_report as r  # noqa: E402

BUDGET = json.loads(r.BUDGET.read_text())


def status(triggers=0, persisted=0, unchanged=0, backpressure=0, unresolved=0, errors=0):
    return {
        "metrics": {"ocr_runs": 0, "scrub_hits": 0, "db_write_errors": errors},
        "pipeline": {
            "triggers": triggers,
            "coalesced_away": 0,
            "fanout": 0,
            "persisted": persisted,
            "skipped": {"unchanged": unchanged, "paused": 0},
            "dropped": {"backpressure": backpressure},
            "unresolved": unresolved,
            "restarts": 0,
        },
    }


def write_run(directory: Path, cpu_per_2s: dict, rss_kb=150_000, latencies=(1.2, 2.0, 3.1), disk_kb=(1000, 61_000)):
    """`cpu_per_2s` maps phase to CPU seconds used per 2-second sample."""
    rows, cpu, ms = [], 0.0, 1_000_000
    for phase, used in cpu_per_2s.items():
        for _ in range(30):
            cpu += used
            ms += 2000
            minutes, seconds = divmod(cpu, 60)
            rows.append(f"{ms},{phase},{int(minutes)}:{seconds:05.2f},{rss_kb}")
    (directory / "samples.csv").write_text("\n".join(rows) + "\n")
    (directory / "disk.csv").write_text(f"0,{disk_kb[0]}\n3600000,{disk_kb[1]}\n")
    (directory / "latency.csv").write_text(
        "\n".join(f"{i},probe{i},{value}" for i, value in enumerate(latencies)) + "\n"
    )
    (directory / "meta.json").write_text(json.dumps({"minutes": 60}))
    (directory / "status-start.json").write_text(json.dumps(status()))
    (directory / "status-end.json").write_text(json.dumps(status(100, 70, 29, 1)))


class Report(unittest.TestCase):
    def run_dir(self, **kwargs) -> Path:
        directory = Path(tempfile.mkdtemp())
        write_run(directory, **kwargs)
        return directory

    def test_cpu_time_formats(self):
        self.assertEqual(r.parse_cpu_time("0:01.50"), 1.5)
        self.assertEqual(r.parse_cpu_time("1:02:03.00"), 3723)
        self.assertEqual(r.parse_cpu_time("2-00:00:01"), 172801)

    def test_percentile_is_nearest_rank(self):
        self.assertEqual(r.percentile(list(range(1, 101)), 95), 95)
        self.assertEqual(r.percentile([3.0], 95), 3.0)
        self.assertIsNone(r.percentile([], 95))

    def test_a_quiet_daemon_passes(self):
        # 0.02 s of CPU per 2 s idle = 1%, 0.1 s per 2 s active = 5%.
        results = r.analyze(self.run_dir(cpu_per_2s={"idle": 0.02, "active": 0.1}))
        self.assertAlmostEqual(results["cpu_idle_avg_pct"], 1.0, places=1)
        self.assertAlmostEqual(results["cpu_active_avg_pct"], 5.0, places=1)
        self.assertAlmostEqual(results["storage_per_8h_gb"], 60_000 * 8 / 1_000_000, places=3)
        self.assertEqual(results["frames"]["persisted"], 70)
        self.assertEqual(results["frames"]["dropped"], {"backpressure": 1})
        self.assertEqual(r.check(results, BUDGET, None), [])

    def test_budget_misses_fail(self):
        results = r.analyze(
            self.run_dir(cpu_per_2s={"idle": 0.1, "active": 0.1}, rss_kb=400 * 1024, latencies=(1, 9, 9))
        )
        failures = "\n".join(r.check(results, BUDGET, None))
        for key in ("cpu_idle_avg_pct", "rss_max_mb", "latency_p95_s"):
            self.assertIn(key, failures)

    def test_regressions_over_15_percent_and_the_noise_floor_fail(self):
        results = r.analyze(self.run_dir(cpu_per_2s={"idle": 0.02, "active": 0.1}))
        base = {key: results[key] for key in r.REGRESSION_KEYS}
        self.assertEqual(r.check(results, BUDGET, base), [])
        # 20% worse but under the 0.5-point floor: noise, not a regression.
        noisy = dict(base, cpu_idle_avg_pct=base["cpu_idle_avg_pct"] / 1.2)
        self.assertEqual(r.check(results, BUDGET, noisy), [])
        # Active CPU 5% against a 4% baseline: 25% and 1 point over.
        worse = dict(base, cpu_active_avg_pct=4.0)
        self.assertTrue(any("cpu_active_avg_pct" in line for line in r.check(results, BUDGET, worse)))

    def test_unresolved_frames_and_timeouts_fail(self):
        directory = self.run_dir(cpu_per_2s={"idle": 0.02, "active": 0.1})
        (directory / "status-end.json").write_text(json.dumps(status(100, 69, 29, 1, unresolved=1)))
        (directory / "latency.csv").write_text("1,probe,1.0\n2,probe2,\n")
        failures = "\n".join(r.check(r.analyze(directory), BUDGET, None))
        self.assertIn("unresolved_at_end", failures)
        self.assertIn("never searchable", failures)


if __name__ == "__main__":
    unittest.main()
