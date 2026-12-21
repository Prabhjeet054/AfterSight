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

    def test_the_phase2_chain_is_allowed(self):
        self.assertEqual(check(
            ("aftersight-platform", "aftersight-fs"),
            ("aftersight-crypto", "aftersight-platform"),
            ("aftersight-egress", "aftersight-secrets"),
            ("aftersight-models", "aftersight-egress"),
            ("aftersight-vision", "aftersight-governor"),
            ("aftersight-capture-windows", "aftersight-capture"),
            ("aftersight-audio-linux", "aftersight-audio"),
            ("aftersight-adapters", "aftersight-capture"),
            ("aftersight-memory", "aftersight-adapters"),
            ("aftersight-llm", "aftersight-memory"),
            ("aftersight-lens", "aftersight-llm"),
            ("aftersight-api", "aftersight-lens"),
            ("aftersight-daemon", "aftersight-capture-linux"),
        ), [])

    def test_memory_never_depends_on_llm(self):
        self.assertTrue(check(("aftersight-memory", "aftersight-llm")))

    def test_lens_never_reaches_capture_audio_or_platform(self):
        for dep in ("aftersight-capture", "aftersight-audio", "aftersight-platform",
                    "aftersight-capture-windows", "aftersight-audio-linux", "aftersight-capture-macos"):
            self.assertTrue(check(("aftersight-lens", dep)), dep)

    def test_neutral_crates_never_name_an_os_backend(self):
        for crate in ("aftersight-api", "aftersight-adapters", "aftersight-memory", "aftersight-llm"):
            for dep in ("aftersight-capture-windows", "aftersight-audio-linux"):
                self.assertTrue(check((crate, dep)), f"{crate} -> {dep}")

    def test_backends_of_different_oses_are_siblings(self):
        self.assertTrue(check(("aftersight-capture-windows", "aftersight-capture-linux")))
        self.assertTrue(check(("aftersight-vision", "aftersight-embed")))

    def test_egress_sits_below_models(self):
        self.assertTrue(check(("aftersight-egress", "aftersight-models")))
        self.assertTrue(check(("aftersight-platform", "aftersight-crypto")))

    def test_an_unranked_crate_fails(self):
        self.assertTrue(c.violations(["aftersight-new"], []))


if __name__ == "__main__":
    unittest.main()
