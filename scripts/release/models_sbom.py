#!/usr/bin/env python3
"""CycloneDX components for the signed model manifest.

    python3 scripts/release/models_sbom.py <manifest.json> <out.cdx.json>

Each model is one component: id, version, sha256 of the primary file, and
SPDX licence. Extra files are hashes on the same component. The manifest
signature is not a component; release builds refuse the manifest when that
signature does not verify.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path


def main() -> int:
    manifest_path, out_path = sys.argv[1:]
    manifest = json.loads(Path(manifest_path).read_text())
    components = []
    for model in manifest["models"]:
        hashes = [{"alg": "SHA-256", "content": model["sha256"]}]
        for extra in model.get("files", []):
            hashes.append({"alg": "SHA-256", "content": extra["sha256"]})
        components.append(
            {
                "type": "data",
                "bom-ref": model["id"],
                "name": model["id"],
                "version": model["version"],
                "licenses": [{"license": {"id": model["licence"]}}],
                "hashes": hashes,
                "description": model.get("notes", ""),
            }
        )
    bom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {
            "component": {
                "type": "application",
                "name": "aftersight-models",
                "version": "0.2.0",
            }
        },
        "components": components,
    }
    Path(out_path).write_text(json.dumps(bom, indent=2) + "\n")
    print(f"  {Path(out_path).name}: {len(components)} models")
    return 0


if __name__ == "__main__":
    sys.exit(main())
