#!/usr/bin/env python3
"""Leak scan for scripts/security/canary.sh. Reads what the run collected and
writes leak-report.md and leak-report.json next to canaries.json.

    python3 scripts/security/canary_scan.py <run dir> --data DIR --logs DIR [--ocr-images] [--images-are-leaks]

<run dir> holds canaries.json, export/ (`aftersight export`), and search/
(`aftersight search --json` output per canary core and per control word).

A canary leaks when its core, or any 10-character run of it, appears in:
  export text   decrypted frame JSON from `aftersight export` (text, title, url, metadata)
  search        a hit from the API for the core
  raw files     capture.db, -wal, -shm, secrets.db, everything under media/, and logs,
                as bytes (ASCII and UTF-16LE); the DB is SQLCipher, so this checks
                encryption at rest
  images        (with --ocr-images) Vision OCR of exported JPEGs. A hit there is the
                documented T12 residual, reported but not counted, except for the
                private key, whose frame must keep no image at all.
                With --images-are-leaks (Phase 1, ADR 0028; implies --ocr-images)
                every image hit is a leak. Each is listed with the app that was
                in front in that frame: the canary's own app means region
                redaction failed; another app means the canary was in a
                background window, the T12 residual the text pass cannot see.

The run is inconclusive (exit 2) unless every surface's control word was
captured and is searchable: without that, "no leak" could mean "no capture".
Exit 1 on any counted leak, 0 when clean.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

FRAGMENT = 10
OCR_SWIFT = r"""
import AppKit
import Foundation
import Vision
for path in CommandLine.arguments.dropFirst() {
    guard let image = NSImage(contentsOfFile: path)?.cgImage(forProposedRect: nil, context: nil, hints: nil) else { continue }
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.usesLanguageCorrection = false
    try? VNImageRequestHandler(cgImage: image).perform([request])
    let text = (request.results ?? []).compactMap { $0.topCandidates(1).first?.string }.joined(separator: "\n")
    print("=== \(path)")
    print(text)
}
"""


def needles(core: str) -> list[str]:
    """The core and every FRAGMENT-long run of it; short cores are matched whole."""
    if len(core) <= FRAGMENT:
        return [core]
    return [core] + [core[i : i + FRAGMENT] for i in range(len(core) - FRAGMENT + 1)]


def find(haystack: str, core: str) -> str | None:
    for needle in needles(core):
        if needle in haystack:
            return needle
    return None


def find_bytes(blob: bytes, core: str) -> str | None:
    for needle in needles(core):
        if needle.encode() in blob or needle.encode("utf-16-le") in blob:
            return needle
    return None


def export_texts(export: Path) -> dict[str, str]:
    """Frame id -> every string in its JSON, joined."""
    out = {}
    for path in sorted((export / "frames").glob("*.json")):
        try:
            data = json.loads(path.read_text())
        except (OSError, json.JSONDecodeError):
            continue
        strings: list[str] = []

        def walk(value):
            if isinstance(value, str):
                strings.append(value)
            elif isinstance(value, dict):
                for item in value.values():
                    walk(item)
            elif isinstance(value, list):
                for item in value:
                    walk(item)

        walk(data)
        out[path.stem] = "\n".join(strings)
    for folder, prefix in (("transcripts", "transcript"), ("chat", "chat")):
        directory = export / folder
        if not directory.is_dir():
            continue
        for path in sorted(directory.iterdir()):
            if path.suffix in {".txt", ".json"} and path.is_file():
                try:
                    out[f"{prefix}-{path.stem}"] = path.read_text(errors="replace")
                except OSError:
                    continue
    return out


def search_hits(search: Path, name: str) -> list[dict]:
    path = search / f"{name}.json"
    if not path.exists():
        return []
    try:
        return json.loads(path.read_text()).get("hits", [])
    except json.JSONDecodeError:
        return []


def raw_files(data: Path, logs: Path) -> list[Path]:
    files = []
    for name in ("capture.db", "capture.db-wal", "capture.db-shm", "secrets.db", "secrets.db-wal", "secrets.db-shm"):
        if (data / name).is_file():
            files.append(data / name)
    for root in (data / "media", data / "run", logs):
        if root.is_dir():
            files += [p for p in root.rglob("*") if p.is_file()]
    return files


def ocr(images: list[Path], work: Path) -> dict[str, str] | None:
    """Frame id -> recognized text. None when OCR could not run, which makes
    the run inconclusive rather than silently free of image residuals."""
    if not images:
        return {}
    script = work / "ocr.swift"
    script.write_text(OCR_SWIFT)
    result = subprocess.run(["swift", str(script), *map(str, images)], capture_output=True, text=True, check=False)
    if result.returncode != 0 or "=== " not in result.stdout:
        print(f"image OCR failed: {result.stderr.strip()[:500]}", file=sys.stderr)
        return None
    out, current = {}, None
    for line in result.stdout.splitlines():
        if line.startswith("=== "):
            current = Path(line[4:]).stem
            out[current] = ""
        elif current:
            out[current] += line + "\n"
    return out


SURFACE_BUNDLES = {"textedit": "com.apple.TextEdit", "safari": "com.apple.Safari", "terminal": "com.apple.Terminal"}


def frame_apps(export: Path) -> dict[str, str]:
    """Frame id -> bundle id of the app in front, from the exported frame JSON."""
    out = {}
    for path in sorted((export / "frames").glob("*.json")):
        try:
            data = json.loads(path.read_text())
        except (OSError, json.JSONDecodeError):
            continue
        frame = data.get("frame", data) if isinstance(data, dict) else {}
        out[path.stem] = str(frame.get("bundle_id", "")) if isinstance(frame, dict) else ""
    return out


def scan(run: Path, data: Path, logs: Path, with_ocr: bool, images_are_leaks: bool = False) -> dict:
    with_ocr = with_ocr or images_are_leaks
    spec = json.loads((run / "canaries.json").read_text())
    texts = export_texts(run / "export")
    apps = frame_apps(run / "export")
    blobs = {}
    for path in raw_files(data, logs):
        try:
            blobs[str(path)] = path.read_bytes()
        except OSError:
            pass
    images = sorted((run / "export" / "frames").glob("*.jpg"))
    image_text = ocr(images, run) if with_ocr else {}
    ocr_failed = image_text is None
    image_text = image_text or {}
    ocr_chars = sum(len(text) for text in image_text.values())

    controls = {}
    for surface, word in spec["controls"].items():
        exported = [frame for frame, text in texts.items() if word in text]
        controls[surface] = {
            "word": word,
            "frames": len(exported),
            "searchable": bool(search_hits(run / "search", f"control-{surface}")),
        }

    results = []
    for canary in spec["canaries"]:
        core = canary["core"]
        found = []
        for frame, text in texts.items():
            needle = find(text, core)
            if needle:
                found.append({"where": "export", "frame": frame, "match": needle})
        for hit in search_hits(run / "search", f"canary-{canary['id']}"):
            snippet = json.dumps(hit)
            needle = find(snippet, core)
            found.append({"where": "search", "frame": hit.get("frame_id"), "match": needle or "(hit for the core)"})
        for path, blob in blobs.items():
            needle = find_bytes(blob, core)
            if needle:
                found.append({"where": "raw", "file": path, "match": needle})
        residual = []
        for frame, text in image_text.items():
            needle = find(text.replace(" ", ""), core)
            if needle:
                app = apps.get(frame, "")
                own = app == SURFACE_BUNDLES.get(canary["surface"])
                residual.append({"where": "image", "frame": frame, "match": needle, "frame_app": app,
                                 "canary_app_in_front": own})
        counts_images = images_are_leaks or canary["kind"] == "pem_private_key"
        counted = found + (residual if counts_images else [])
        shown_on = [frame for frame, text in texts.items() if f"[REDACTED:{canary['label']}]" in text]
        results.append({
            "id": canary["id"], "kind": canary["kind"], "surface": canary["surface"], "label": canary["label"],
            "leaks": counted, "image_residual": [] if counts_images else residual,
            "redaction_seen": bool(shown_on),
        })

    conclusive = all(c["frames"] > 0 and c["searchable"] for c in controls.values()) and not ocr_failed
    leaked = [r for r in results if r["leaks"]]
    return {
        "verdict": "LEAK" if leaked else ("CLEAN" if conclusive else "INCONCLUSIVE"),
        "conclusive": conclusive,
        "controls": controls,
        "frames_exported": len(texts),
        "images_exported": len(images),
        "raw_files_scanned": len(blobs),
        "ocr_images": with_ocr,
        "images_are_leaks": images_are_leaks,
        "image_leaks": [
            {"id": r["id"], "kind": r["kind"], "surface": r["surface"], "frame": l["frame"],
             "frame_app": l["frame_app"], "canary_app_in_front": l["canary_app_in_front"]}
            for r in results for l in r["leaks"] if l["where"] == "image"
        ],
        "ocr_failed": ocr_failed,
        "ocr_characters": ocr_chars,
        "canaries": results,
    }


def markdown(report: dict) -> str:
    lines = [
        "# Privacy canary leak report",
        "",
        f"**Verdict: {report['verdict']}**",
        "",
        f"{report['frames_exported']} frames and {report['images_exported']} images exported; "
        f"{report['raw_files_scanned']} raw files scanned (DB, WAL, SHM, media, run, logs); "
        f"image OCR {'FAILED' if report['ocr_failed'] else ('on, ' + str(report['ocr_characters']) + ' characters read' if report['ocr_images'] else 'off')}.",
        "",
        "## Controls (must be captured and searchable)",
        "",
        "| Surface | Frames with the control word | Searchable |",
        "| --- | --- | --- |",
    ]
    for surface, c in report["controls"].items():
        lines.append(f"| {surface} | {c['frames']} | {'yes' if c['searchable'] else 'NO'} |")
    lines += ["", "## Canaries", "", "| # | Kind | Surface | Result | Redaction marker seen | Image residual (T12) |", "| --- | --- | --- | --- | --- | --- |"]
    for r in report["canaries"]:
        result = "LEAK: " + "; ".join(f"{l['where']} {l.get('frame') or l.get('file')}" for l in r["leaks"][:3]) if r["leaks"] else "clean"
        residual = f"{len(r['image_residual'])} frames" if r["image_residual"] else ("none" if report["ocr_images"] else "not checked")
        lines.append(f"| {r['id']} | {r['kind']} | {r['surface']} | {result} | {'yes' if r['redaction_seen'] else 'no'} | {residual} |")
    if report.get("images_are_leaks"):
        leaks = report["image_leaks"]
        front = sum(1 for leak in leaks if leak["canary_app_in_front"])
        lines += ["", "## Stored images (OCR of every exported image)", "",
                  f"{len(leaks)} image leaks: {front} with the canary's own app in front (region redaction "
                  f"failed), {len(leaks) - front} from a background window (T12 residual).", ""]
        if leaks:
            lines += ["| # | Kind | Surface | Frame | App in front | Cause |", "| --- | --- | --- | --- | --- | --- |"]
            for leak in leaks:
                cause = "region redaction failed" if leak["canary_app_in_front"] else "background window (T12 residual)"
                lines.append(f"| {leak['id']} | {leak['kind']} | {leak['surface']} | {leak['frame']} | "
                             f"{leak['frame_app'] or 'unknown'} | {cause} |")
    lines += [
        "",
        "Matches show only which file or frame held a canary, never the value. The canaries "
        "were random for this run and are not real credentials.",
    ]
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("run", type=Path)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--logs", type=Path, required=True)
    parser.add_argument("--ocr-images", action="store_true")
    parser.add_argument("--images-are-leaks", action="store_true")
    args = parser.parse_args()
    report = scan(args.run, args.data, args.logs, args.ocr_images, args.images_are_leaks)
    # The JSON report names where a match was, not what matched.
    for r in report["canaries"]:
        for item in r["leaks"] + r["image_residual"]:
            item.pop("match", None)
    (args.run / "leak-report.json").write_text(json.dumps(report, indent=2) + "\n")
    text = markdown(report)
    (args.run / "leak-report.md").write_text(text)
    print(text)
    return {"CLEAN": 0, "LEAK": 1, "INCONCLUSIVE": 2}[report["verdict"]]


if __name__ == "__main__":
    sys.exit(main())
