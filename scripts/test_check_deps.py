"""python3 -m unittest scripts/test_check_deps.py"""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_deps as c  # noqa: E402


def check(*edges):
    names = sorted({e[0] for e in edges} | {e[1] for e in edges})
    return c.violations(names, [(a, b, "normal") for a, b in edges])


class Direction(unittest.TestCase):
    def test_the_documented_chain_is_allowed(self):
        self.assertEqual(check(
            ("aftersight-models", "aftersight-scrub"),
            ("aftersight-db", "aftersight-models"),
            ("aftersight-governor", "aftersight-db"),
            ("aftersight-audio", "aftersight-governor"),
            ("aftersight-audio-macos", "aftersight-audio"),
            ("aftersight-llm", "aftersight-db"),
            ("aftersight-llm", "aftersight-embed"),
            ("aftersight-api", "aftersight-llm"),
            ("aftersight-daemon", "aftersight-audio-macos"),
            ("aftersight-cli", "aftersight-api"),
        ), [])

    def test_upward_and_sibling_edges_fail(self):
        self.assertTrue(check(("aftersight-db", "aftersight-governor")))
        self.assertTrue(check(("aftersight-models", "aftersight-db")))
        self.assertTrue(check(("aftersight-embed", "aftersight-audio")))
        self.assertTrue(check(("aftersight-audio-macos", "aftersight-capture-macos")))

    def test_llm_never_reaches_capture_or_audio(self):
        for dep in ("aftersight-audio", "aftersight-capture", "aftersight-audio-macos", "aftersight-capture-macos"):
            self.assertTrue(check(("aftersight-llm", dep)), dep)

    def test_named_bans_hold_even_when_rank_allows(self):
        self.assertTrue(check(("aftersight-api", "aftersight-audio-macos")))
        self.assertTrue(check(("aftersight-api", "aftersight-capture-macos")))
        self.assertTrue(check(("aftersight-db", "aftersight-secrets")))

    def test_clients_get_core_and_api_only(self):
        self.assertTrue(check(("aftersight-cli", "aftersight-db")))
        self.assertTrue(check(("aftersight-desktop", "aftersight-llm")))
        self.assertEqual(check(("aftersight-desktop", "aftersight-core")), [])

    def test_an_unranked_crate_fails(self):
        self.assertTrue(c.violations(["aftersight-new"], []))


if __name__ == "__main__":
    unittest.main()
