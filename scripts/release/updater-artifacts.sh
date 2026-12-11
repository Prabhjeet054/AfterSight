#!/usr/bin/env bash
# Builds the updater package and manifest from the signed, notarized,
# stapled app:
#
#   <out>/Aftersight.app.tar.gz       the app, as the updater installs it
#   <out>/Aftersight.app.tar.gz.sig   minisign (Ed25519) signature, bound to the version
#   <out>/latest.json                 the manifest the app fetches over HTTPS
#
#   scripts/release/updater-artifacts.sh --app <Aftersight.app> --out <dir> --version X.Y.Z [--notes-file F]
#
# The private key is never a file in the repo or an argument:
#   TAURI_SIGNING_PRIVATE_KEY            the key (GitHub Actions secret)
#   TAURI_SIGNING_PRIVATE_KEY_PASSWORD   its password (GitHub Actions secret)
#
# After signing, `verify-update` checks the package against the public key in
# tauri.conf.json, exactly as the app will. A key mismatch fails the release
# here instead of breaking every tester's updates.

set -euo pipefail
umask 077

if [[ $- == *x* ]]; then
  echo "refusing to run with xtrace on: it would print the signing key" >&2
  exit 2
fi

die() { echo "updater-artifacts: $*" >&2; exit 1; }

APP=""
OUT=""
VERSION=""
NOTES_FILE=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --app) APP="${2:?}"; shift 2 ;;
    --out) OUT="${2:?}"; shift 2 ;;
    --version) VERSION="${2:?}"; shift 2 ;;
    --notes-file) NOTES_FILE="${2:?}"; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done
[[ -d "$APP" ]] || die "--app must name an existing .app"
[[ -n "$OUT" && -n "$VERSION" ]] || die "--out and --version are required"
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || die "the version is not semver: $VERSION"
[[ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ]] || die "TAURI_SIGNING_PRIVATE_KEY is not set"
mkdir -p "$OUT"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
REPO_URL="https://github.com/Prabhjeet054/AfterSight"
BUNDLE_VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP/Contents/Info.plist")"
[[ "$BUNDLE_VERSION" == "$VERSION" ]] || die "the app is $BUNDLE_VERSION, not $VERSION"
if [[ "$(uname -s)" == "Darwin" ]]; then
  xcrun stapler validate "$APP" >/dev/null || die "the app is not stapled; notarize it first"
fi

PACKAGE="$OUT/Aftersight.app.tar.gz"
rm -f "$PACKAGE" "$PACKAGE.sig"
# No AppleDouble files; a fixed owner so the archive does not name the builder.
COPYFILE_DISABLE=1 tar --uid 0 --gid 0 --uname root --gname wheel \
  -czf "$PACKAGE" -C "$(dirname "$APP")" "$(basename "$APP")"

(cd "$ROOT/apps/desktop" && bunx tauri signer sign --app-version "$VERSION" "$PACKAGE" >/dev/null)
[[ -s "$PACKAGE.sig" ]] || die "no signature was written"

(cd "$ROOT/apps/desktop/src-tauri" \
  && cargo run --quiet --locked --example verify-update -- "$PACKAGE" "$PACKAGE.sig" "$VERSION")

NOTES="Aftersight $VERSION. See CHANGELOG.md."
if [[ -n "$NOTES_FILE" ]]; then
  NOTES="$(head -c 4000 "$NOTES_FILE")"
fi
PUB_DATE="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
if [[ -n "${SOURCE_DATE_EPOCH:-}" ]]; then
  PUB_DATE="$(date -u -r "$SOURCE_DATE_EPOCH" +%Y-%m-%dT%H:%M:%SZ)"
fi

python3 - "$OUT/latest.json" "$VERSION" "$NOTES" "$PUB_DATE" "$(cat "$PACKAGE.sig")" \
  "$REPO_URL/releases/download/v$VERSION/Aftersight.app.tar.gz" <<'PY'
import json, sys
out, version, notes, date, signature, url = sys.argv[1:]
manifest = {
    "version": version,
    "notes": notes,
    "pub_date": date,
    "platforms": {"darwin-aarch64": {"signature": signature, "url": url}},
}
with open(out, "w") as handle:
    json.dump(manifest, handle, indent=2)
    handle.write("\n")
PY

echo "updater artifacts for $VERSION:"
ls -l "$PACKAGE" "$PACKAGE.sig" "$OUT/latest.json"
