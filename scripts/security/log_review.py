#!/usr/bin/env python3
"""Reviews daemon and app logs for captured content, for the dogfood check in
docs/SECURITY_REVIEW_PHASE0.md.

    python3 scripts/security/log_review.py [--logs ~/Library/Logs/Aftersight] [--out report.md]

Logs are JSON lines rendered through the redacting layer. A line is flagged when:
  secret    the scrubber (aftersight-scrub example scrub-lines) would change it
  field     it has a field whose name means captured content (text, ocr, title,
            window_title, url, snippet, query, clipboard, keystroke, body) with a
            value that is not the redaction marker
  long      a string value is over 200 characters (log messages are short and fixed)
  token     it contains an API token prefix (as_read_, as_admin_, as_)

Prints counts per rule and up to 20 flagged locations (file:line, rule, field
name); never the flagged values. Exit 1 when anything is flagged.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CONTENT_FIELDS = {"text", "ocr", "ocr_text", "title", "window_title", "url", "snippet", "query",
                  "clipboard", "keystroke", "keys", "body", "content", "ax_text"}
REDACTED = {"[REDACTED]", "<redacted>", "", None}
TOKEN = re.compile(r"\bas_(read|admin|write)?_?[A-Za-z0-9]{16,}")
LONG = 200


def walk(value, path=""):
    if isinstance(value, dict):
        for key, item in value.items():
            yield from walk(item, f"{path}.{key}" if path else key)
    elif isinstance(value, list):
        for item in value:
            yield from walk(item, path)
    else:
        yield path, value


def scrub_changes(lines: list[str]) -> list[bool]:
    if not lines:
        return []
    result = subprocess.run(
        ["cargo", "run", "-q", "--release", "--manifest-path", str(ROOT / "Cargo.toml"),
         "-p", "aftersight-scrub", "--example", "scrub-lines"],
        input="\n".join(line.replace("\n", " ") for line in lines) + "\n",
        capture_output=True, text=True, check=True)
    out = result.stdout.splitlines()
    return [before != after for before, after in zip(lines, out)]


def review(logs: Path) -> dict:
    entries = []
    for path in sorted(logs.rglob("*")):
        if not path.is_file():
            continue
        try:
            text = path.read_text(errors="replace")
        except OSError:
            continue
        for number, line in enumerate(text.splitlines(), 1):
            if line.strip():
                entries.append((f"{path.name}:{number}", line))
    flags = []
    changed = scrub_changes([line for _, line in entries])
    for (where, line), secret in zip(entries, changed):
        if secret:
            flags.append((where, "secret", ""))
        if TOKEN.search(line):
            flags.append((where, "token", ""))
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        for field, value in walk(record):
            name = field.rsplit(".", 1)[-1].lower()
            if name in CONTENT_FIELDS and value not in REDACTED:
                flags.append((where, "field", field))
            if isinstance(value, str) and len(value) > LONG:
                flags.append((where, "long", field))
    counts = {}
    for _, rule, _ in flags:
        counts[rule] = counts.get(rule, 0) + 1
    return {"lines": len(entries), "flags": flags, "counts": counts}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--logs", type=Path, default=Path.home() / "Library" / "Logs" / "Aftersight")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if not args.logs.is_dir():
        print(f"no log folder at {args.logs}", file=sys.stderr)
        return 2
    result = review(args.logs)
    lines = [f"# Log review: {args.logs}", "", f"{result['lines']} lines reviewed.", ""]
    if result["flags"]:
        lines += ["| Rule | Count |", "| --- | --- |"] + [f"| {k} | {v} |" for k, v in sorted(result["counts"].items())]
        lines += ["", "First flagged lines (values not shown):", ""]
        lines += [f"- {where} {rule} {field}".rstrip() for where, rule, field in result["flags"][:20]]
    else:
        lines.append("Nothing flagged: no secret-shaped text, content fields, long values, or tokens.")
    text = "\n".join(lines) + "\n"
    if args.out:
        args.out.write_text(text)
    print(text)
    return 1 if result["flags"] else 0


if __name__ == "__main__":
    sys.exit(main())
