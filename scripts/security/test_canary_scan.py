"""python3 -m unittest scripts/security/test_canary_scan.py"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import canary_scan as scan  # noqa: E402


class Scan(unittest.TestCase):
    def setUp(self):
        self.run_dir = Path(tempfile.mkdtemp())
        subprocess.run([sys.executable, str(HERE / "canary_gen.py"), str(self.run_dir)], check=True, capture_output=True)
        self.spec = json.loads((self.run_dir / "canaries.json").read_text())
        self.data = self.run_dir / "data"
        self.logs = self.run_dir / "logs"
        (self.data / "media").mkdir(parents=True)
        self.logs.mkdir()
        (self.data / "capture.db").write_bytes(b"SQLite format 3\x00" + bytes(range(256)) * 8)
        (self.run_dir / "export" / "frames").mkdir(parents=True)
        (self.run_dir / "search").mkdir()

    def frame(self, name, text):
        (self.run_dir / "export" / "frames" / f"{name}.json").write_text(json.dumps({"text": text, "window_title": "t"}))

    def controls(self, searchable=True):
        for surface, word in self.spec["controls"].items():
            self.frame(f"control-{surface}", f"Control word: {word}")
            hits = [{"frame_id": surface}] if searchable else []
            (self.run_dir / "search" / f"control-{surface}.json").write_text(json.dumps({"hits": hits}))

    def redacted(self):
        self.frame("redacted", "\n".join(f"{c['kind']}: [REDACTED:{c['label']}]" for c in self.spec["canaries"]))

    def test_redacted_frames_with_controls_are_clean(self):
        self.controls()
        self.redacted()
        report = scan.scan(self.run_dir, self.data, self.logs, False)
        self.assertEqual(report["verdict"], "CLEAN")
        self.assertTrue(all(r["redaction_seen"] for r in report["canaries"]))

    def test_missing_controls_are_inconclusive_not_clean(self):
        self.redacted()
        self.assertEqual(scan.scan(self.run_dir, self.data, self.logs, False)["verdict"], "INCONCLUSIVE")
        self.controls(searchable=False)
        self.assertEqual(scan.scan(self.run_dir, self.data, self.logs, False)["verdict"], "INCONCLUSIVE")

    def test_a_fragment_in_export_search_or_raw_files_is_a_leak(self):
        self.controls()
        self.redacted()
        aws, gcp, card = self.spec["canaries"][0], self.spec["canaries"][1], self.spec["canaries"][13]
        self.frame("ocr-split", "AKIA" + aws["core"][:11] + " " + aws["core"][11:])
        (self.run_dir / "search" / f"canary-{gcp['id']}.json").write_text(json.dumps({"hits": [{"frame_id": "x", "snippet": "..."}]}))
        (self.logs / "daemon.log").write_bytes(("x" + card["core"][:12]).encode("utf-16-le"))
        report = scan.scan(self.run_dir, self.data, self.logs, False)
        self.assertEqual(report["verdict"], "LEAK")
        leaked = {r["kind"]: {l["where"] for l in r["leaks"]} for r in report["canaries"] if r["leaks"]}
        self.assertEqual(leaked, {"aws_access_key": {"export"}, "gcp_api_key": {"search"}, "credit_card": {"raw"}})

    def test_reports_never_contain_a_canary_value(self):
        self.controls()
        self.frame("leak", self.spec["canaries"][2]["value"])
        subprocess.run([sys.executable, str(HERE / "canary_scan.py"), str(self.run_dir), "--data", str(self.data), "--logs", str(self.logs)], capture_output=True)
        for name in ("leak-report.md", "leak-report.json"):
            text = (self.run_dir / name).read_text()
            for canary in self.spec["canaries"]:
                self.assertIsNone(scan.find(text, canary["core"]), (name, canary["kind"]))


if __name__ == "__main__":
    unittest.main()
