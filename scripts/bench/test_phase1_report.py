#!/usr/bin/env python3
"""The Phase 1 bench report passes a quiet run and fails a regression over 15%."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import phase1_report  # noqa: E402


def write_run(root: Path) -> None:
    (root / "meta.json").write_text(json.dumps({"minutes": 60, "end_ms": 70_000, "machine": "test"}))
    (root / "samples.csv").write_text(
        "1000,idle,0:00.00,100000\n"
        "3000,idle,0:00.02,110000\n"
        "5000,meeting,0:00.04,200000\n"
        "7000,meeting,0:00.06,210000\n"
        "9000,meeting,0:00.08,220000\n"
    )
    (root / "disk-split.csv").write_text("1000,0,0\n61000,100,200\n")
    (root / "transcript-lag.csv").write_text("1,token,2.0\n2,token,4.0\n")
    (root / "hybrid.csv").write_text("1,0.12\n2,0.20\n")
    (root / "chat.csv").write_text("1,1.5\n")
    (root / "index-rebuild-ms").write_text("60000\n")
    (root / "index-end.json").write_text('{"sources_waiting": 0}\n')
    (root / "energy.txt").write_text("unavailable\n")
    (root / "meetings.csv").write_text("1,start,1,t\n2,end,1,t,2.0\n")


class Phase1Report(unittest.TestCase):
    def test_a_quiet_run_meets_the_budgets(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            write_run(run)
            results = phase1_report.analyze(run)
            budget = json.loads(phase1_report.BUDGET.read_text())
            self.assertEqual(phase1_report.check(results, budget, None), [])
            self.assertIsNone(results["energy_impact"])
            self.assertLess(results["transcript_lag_p95_s"], 20)
            self.assertLess(results["chat_first_token_s"], 3)

    def test_a_regression_over_15_percent_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            write_run(run)
            results = phase1_report.analyze(run)
            budget = json.loads(phase1_report.BUDGET.read_text())
            baseline = {"cpu_avg_pct": 0.2, "chat_first_token_s": 0.1}
            failures = phase1_report.check(results, budget, baseline)
            self.assertTrue(any(line.startswith("cpu_avg_pct") for line in failures), failures)
            self.assertTrue(any(line.startswith("chat_first_token_s") for line in failures), failures)


if __name__ == "__main__":
    unittest.main()
