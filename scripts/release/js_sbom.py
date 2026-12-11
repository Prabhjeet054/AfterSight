#!/usr/bin/env python3
"""CycloneDX 1.5 SBOM for the desktop app's bundled JavaScript.

    python3 scripts/release/js_sbom.py <apps/desktop> <out.json>

Walks the production dependency closure of apps/desktop/package.json through
the installed node_modules (`bun install --frozen-lockfile` first), so the
SBOM lists exactly what Vite can bundle: no devDependencies, no tools. Uses
only the standard library, so no extra package runs in the release job.
"""

import hashlib
import json
import sys
import uuid
from pathlib import Path


def read(path: Path) -> dict:
    with path.open(encoding="utf-8") as handle:
        return json.load(handle)


def locate(name: str, start: Path, root: Path) -> Path | None:
    """Node resolution: node_modules/<name> from `start` up to `root`."""
    current = start
    while True:
        candidate = current / "node_modules" / name / "package.json"
        if candidate.is_file():
            return candidate
        if current == root or current.parent == current:
            return None
        current = current.parent


def purl(name: str, version: str) -> str:
    if name.startswith("@"):
        scope, bare = name[1:].split("/", 1)
        return f"pkg:npm/%40{scope}/{bare}@{version}"
    return f"pkg:npm/{name}@{version}"


def license_of(meta: dict) -> list:
    value = meta.get("license")
    if isinstance(value, dict):
        value = value.get("type")
    if isinstance(value, str) and value:
        if " " in value or "(" in value:
            return [{"expression": value}]
        return [{"license": {"id": value}}]
    return []


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    app = Path(sys.argv[1]).resolve()
    out = Path(sys.argv[2])
    top = read(app / "package.json")
    components: dict[str, dict] = {}
    edges: dict[str, set[str]] = {}
    missing: list[str] = []
    queue = [(name, app) for name in sorted(top.get("dependencies", {}))]
    root_ref = purl(top["name"], top["version"])
    edges[root_ref] = set()
    while queue:
        name, base = queue.pop(0)
        manifest = locate(name, base, app)
        if manifest is None:
            if not top.get("optionalDependencies", {}).get(name):
                missing.append(name)
            continue
        meta = read(manifest)
        ref = purl(meta["name"], meta["version"])
        if base == app:
            edges[root_ref].add(ref)
        if ref in components:
            continue
        components[ref] = {
            "type": "library",
            "bom-ref": ref,
            "name": meta["name"],
            "version": meta["version"],
            "purl": ref,
            "licenses": license_of(meta),
            "hashes": [
                {
                    "alg": "SHA-256",
                    "content": hashlib.sha256(manifest.read_bytes()).hexdigest(),
                }
            ],
        }
        children = sorted(meta.get("dependencies", {}))
        edges[ref] = set()
        for child in children:
            child_manifest = locate(child, manifest.parent, app)
            if child_manifest is None:
                if child not in meta.get("optionalDependencies", {}):
                    missing.append(f"{child} (from {meta['name']})")
                continue
            child_meta = read(child_manifest)
            edges[ref].add(purl(child_meta["name"], child_meta["version"]))
            queue.append((child, manifest.parent))
    if missing:
        print("not installed: " + ", ".join(sorted(set(missing))), file=sys.stderr)
        print("run `bun install --frozen-lockfile` in apps/desktop first", file=sys.stderr)
        return 1
    bom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": f"urn:uuid:{uuid.uuid5(uuid.NAMESPACE_URL, root_ref + json.dumps(sorted(components)))}",
        "version": 1,
        "metadata": {
            "component": {
                "type": "application",
                "bom-ref": root_ref,
                "name": top["name"],
                "version": top["version"],
                "description": "Aftersight desktop app: bundled JavaScript (production dependencies only)",
            },
            "tools": {"components": [{"type": "application", "name": "scripts/release/js_sbom.py"}]},
        },
        "components": [components[key] for key in sorted(components)],
        "dependencies": [
            {"ref": ref, "dependsOn": sorted(deps)} for ref, deps in sorted(edges.items())
        ],
    }
    out.write_text(json.dumps(bom, indent=2) + "\n", encoding="utf-8")
    print(f"{out}: {len(components)} packages")
    return 0


if __name__ == "__main__":
    sys.exit(main())
