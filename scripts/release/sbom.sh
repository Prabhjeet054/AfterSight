#!/usr/bin/env bash
# CycloneDX 1.5 SBOMs for everything a release ships:
#
#   aftersightd.cdx.json                the daemon (bundled in the app)
#   aftersight-cli.cdx.json             the CLI
#   aftersight-desktop.cdx.json         the Tauri app binary
#   aftersight-desktop-frontend.cdx.json the bundled JavaScript (production dependencies)
#   aftersight-models.cdx.json          manifest id, version, hash, and licence
#
#   scripts/release/sbom.sh <out dir>
#
# Needs cargo-cyclonedx (`cargo install --locked cargo-cyclonedx`) and an
# installed apps/desktop/node_modules. Build dependencies are left out: they
# run at build time and are covered by cargo-deny, cargo-audit, and cargo-vet.

set -euo pipefail

OUT="${1:?usage: $0 <out dir>}"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
TARGET="aarch64-apple-darwin"
NAME="aftersight-release-sbom"

cleanup() {
  find "$ROOT/crates" "$ROOT/apps/desktop/src-tauri" -maxdepth 2 -name "$NAME.json" -delete 2>/dev/null || true
}
trap cleanup EXIT

sbom() {
  cargo cyclonedx --manifest-path "$1" --format json --spec-version 1.5 \
    --target "$TARGET" --no-build-deps --override-filename "$NAME" --quiet
}

sbom "$ROOT/Cargo.toml"
cp "$ROOT/crates/aftersight-daemon/$NAME.json" "$OUT/aftersightd.cdx.json"
cp "$ROOT/crates/aftersight-cli/$NAME.json" "$OUT/aftersight-cli.cdx.json"

sbom "$ROOT/apps/desktop/src-tauri/Cargo.toml"
cp "$ROOT/apps/desktop/src-tauri/$NAME.json" "$OUT/aftersight-desktop.cdx.json"

python3 "$ROOT/scripts/release/js_sbom.py" "$ROOT/apps/desktop" "$OUT/aftersight-desktop-frontend.cdx.json"
python3 "$ROOT/scripts/release/models_sbom.py" "$ROOT/models/manifest.json" "$OUT/aftersight-models.cdx.json"

for file in "$OUT"/*.cdx.json; do
  python3 - "$file" <<'PY'
import json, sys
bom = json.load(open(sys.argv[1]))
assert bom["bomFormat"] == "CycloneDX", sys.argv[1]
print(f"  {sys.argv[1].rsplit('/', 1)[-1]}: {len(bom.get('components', []))} components")
PY
done
