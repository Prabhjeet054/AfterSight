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


class ImageRedactionMode(unittest.TestCase):
    """canary.sh --image-redaction: 10 canaries, TextEdit and Safari, images are leaks."""

    def setUp(self):
        self.run_dir = Path(tempfile.mkdtemp())
        subprocess.run([sys.executable, str(HERE / "canary_gen.py"), str(self.run_dir), "--image-redaction"],
                       check=True, capture_output=True)
        self.spec = json.loads((self.run_dir / "canaries.json").read_text())
        self.data = self.run_dir / "data"
        self.logs = self.run_dir / "logs"
        (self.data / "media").mkdir(parents=True)
        self.logs.mkdir()
        self.frames = self.run_dir / "export" / "frames"
        self.frames.mkdir(parents=True)
        (self.run_dir / "search").mkdir()
        for surface, word in self.spec["controls"].items():
            self.frame(f"control-{surface}", f"Control word: {word}", "com.apple.TextEdit")
            (self.run_dir / "search" / f"control-{surface}.json").write_text(json.dumps({"hits": [{"frame_id": 1}]}))
        self.ocr_text = {}
        self.real_ocr = scan.ocr
        scan.ocr = lambda images, work: {path.stem: self.ocr_text.get(path.stem, "") for path in images}

    def tearDown(self):
        scan.ocr = self.real_ocr

    def frame(self, name, text, bundle):
        (self.frames / f"{name}.json").write_text(json.dumps({"untrusted": True, "frame": {"text": text, "bundle_id": bundle}}))
        (self.frames / f"{name}.jpg").write_bytes(b"\xff\xd8 not decoded: OCR is stubbed")

    def test_ten_canaries_on_textedit_and_safari_only(self):
        self.assertEqual(len(self.spec["canaries"]), 10)
        self.assertEqual([c["id"] for c in self.spec["canaries"]], list(range(1, 11)))
        self.assertEqual({c["surface"] for c in self.spec["canaries"]}, {"textedit", "safari"})
        self.assertEqual(set(self.spec["controls"]), {"textedit", "safari"})
        self.assertFalse((self.run_dir / "terminal.txt").exists())

    def test_clean_images_are_clean(self):
        self.frame("1001", "notes: [REDACTED:AWSKEY]", "com.apple.TextEdit")
        self.ocr_text["1001"] = "Aftersight canary run"
        report = scan.scan(self.run_dir, self.data, self.logs, False, images_are_leaks=True)
        self.assertEqual(report["verdict"], "CLEAN")
        self.assertTrue(report["ocr_images"])
        self.assertEqual(report["image_leaks"], [])

    def test_every_image_hit_is_a_leak_and_names_the_app_in_front(self):
        textedit = next(c for c in self.spec["canaries"] if c["surface"] == "textedit")
        safari = next(c for c in self.spec["canaries"] if c["surface"] == "safari")
        self.frame("2001", "x", "com.apple.TextEdit")
        self.frame("2002", "y", "com.apple.TextEdit")
        self.ocr_text["2001"] = textedit["core"][:12]
        self.ocr_text["2002"] = safari["core"]
        report = scan.scan(self.run_dir, self.data, self.logs, False, images_are_leaks=True)
        self.assertEqual(report["verdict"], "LEAK")
        leaks = {(leak["id"], leak["frame"]): leak["canary_app_in_front"] for leak in report["image_leaks"]}
        self.assertEqual(leaks, {(textedit["id"], "2001"): True, (safari["id"], "2002"): False})
        text = scan.markdown(report)
        self.assertIn("region redaction failed", text)
        self.assertIn("background window (T12 residual)", text)
        for canary in self.spec["canaries"]:
            self.assertIsNone(scan.find(text, canary["core"]), canary["kind"])


if __name__ == "__main__":
    unittest.main()
