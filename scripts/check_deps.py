#!/usr/bin/env python3
"""Dependency-direction check for docs/ARCHITECTURE.md ("Dependency direction").

    python3 scripts/check_deps.py

Reads `cargo metadata` for the root workspace and for apps/desktop/src-tauri,
and fails when a workspace crate depends on another workspace crate it may not:

- an edge to a crate of the same or a higher rank (siblings included);
- one of the named bans below, even when the rank would allow it;
- `aftersight-cli` or the desktop crate depending on anything outside
  {aftersight-core, aftersight-api};
- a workspace crate that has no rank (add it to RANKS and the doc together).

Normal, dev, and build dependencies all count.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# Arrow points at the dependency:
# core <- config <- fs <- crypto <- secrets/scrub <- models <- db <- governor
#   <- capture/audio/embed <- capture-macos/audio-macos <- llm <- api <- daemon
RANKS = {
    "aftersight-core": 0,
    "aftersight-config": 1,
    "aftersight-fs": 2,
    "aftersight-crypto": 3,
    "aftersight-secrets": 4,
    "aftersight-scrub": 4,
    "aftersight-models": 5,
    "aftersight-db": 6,
    "aftersight-governor": 7,
    "aftersight-capture": 8,
    "aftersight-audio": 8,
    "aftersight-embed": 8,
    "aftersight-capture-macos": 9,
    "aftersight-audio-macos": 9,
    "aftersight-llm": 10,
    "aftersight-api": 11,
    "aftersight-daemon": 12,
    # Test-only: the local HTTPS model host. Above models so it can use it;
    # TEST_ONLY below keeps it out of every normal and build dependency.
    "aftersight-models-testkit": 6,
}

# Crates that may only ever be dev-dependencies.
TEST_ONLY = {"aftersight-models-testkit"}

# Clients of the daemon: API client types and core only.
CLIENTS = {"aftersight-cli", "aftersight-desktop"}
CLIENT_ALLOWED = {"aftersight-core", "aftersight-api"}

# Edges the rank rule would allow and the architecture still forbids.
BANNED = {
    # The daemon is the only composition root that names a macOS backend.
    ("aftersight-api", "aftersight-capture-macos"),
    ("aftersight-api", "aftersight-audio-macos"),
    # The capture database and the credential database stay apart.
    ("aftersight-db", "aftersight-secrets"),
    # Core defines the Redactor trait; scrub implements it.
    ("aftersight-core", "aftersight-scrub"),
    # The model runtime reads stored text and embeddings, never live capture.
    ("aftersight-llm", "aftersight-capture"),
    ("aftersight-llm", "aftersight-audio"),
    ("aftersight-llm", "aftersight-capture-macos"),
    ("aftersight-llm", "aftersight-audio-macos"),
    # Ollama models are pinned by digest, not by the model manifest (ADR 0027).
    ("aftersight-llm", "aftersight-models"),
    # Phase 1 crates never open the credential store.
    ("aftersight-models", "aftersight-secrets"),
    ("aftersight-audio", "aftersight-secrets"),
    ("aftersight-embed", "aftersight-secrets"),
    ("aftersight-llm", "aftersight-secrets"),
}


def edges(metadata: dict) -> list[tuple[str, str, str]]:
    """(crate, dependency, kind) for every aftersight-* dependency of a workspace member."""
    members = set(metadata["workspace_members"])
    out = []
    for package in metadata["packages"]:
        if package["id"] not in members:
            continue
        for dep in package["dependencies"]:
            if dep["name"].startswith("aftersight-"):
                out.append((package["name"], dep["name"], dep.get("kind") or "normal"))
    return out


def members(metadata: dict) -> list[str]:
    ids = set(metadata["workspace_members"])
    return [p["name"] for p in metadata["packages"] if p["id"] in ids]


def violations(names: list[str], deps: list[tuple[str, str, str]]) -> list[str]:
    problems = []
    for name in names:
        if name not in RANKS and name not in CLIENTS:
            problems.append(f"{name}: no rank; add it to RANKS in scripts/check_deps.py and to docs/ARCHITECTURE.md")
    for crate, dep, kind in deps:
        where = f"{crate} -> {dep} ({kind})"
        if crate in CLIENTS:
            if dep not in CLIENT_ALLOWED:
                problems.append(f"{where}: clients may depend only on aftersight-core and aftersight-api")
            continue
        if dep in TEST_ONLY and kind != "dev":
            problems.append(f"{where}: test-only crate outside [dev-dependencies]")
            continue
        if (crate, dep) in BANNED:
            problems.append(f"{where}: banned edge")
            continue
        if crate in RANKS and dep in RANKS and RANKS[dep] >= RANKS[crate]:
            problems.append(f"{where}: rank {RANKS[dep]} is not below rank {RANKS[crate]}")
    return problems


def metadata(manifest: Path) -> dict:
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--manifest-path", str(manifest)],
        capture_output=True, text=True, check=True,
    )
    return json.loads(result.stdout)


def main() -> int:
    problems = []
    checked = 0
    for manifest in (ROOT / "Cargo.toml", ROOT / "apps" / "desktop" / "src-tauri" / "Cargo.toml"):
        data = metadata(manifest)
        deps = edges(data)
        checked += len(deps)
        problems += violations(members(data), deps)
    for line in problems:
        print(f"FAIL {line}", file=sys.stderr)
    if problems:
        return 1
    print(f"dependency direction ok ({checked} workspace edges)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
