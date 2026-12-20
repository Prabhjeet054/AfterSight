#!/usr/bin/env bash
# Privacy canary suite. Puts 25 fresh fake secrets on screen in TextEdit, a
# local Safari form, and Terminal, waits for the daemon to capture them, then
# looks for each one through the API (search), in a decrypted export, in the
# raw database, WAL, SHM, media, and logs, and optionally in image OCR.
#
#   scripts/security/canary.sh [--out DIR] [--wait 90] [--ocr-images] [--keep-frames]
#   scripts/security/canary.sh --image-redaction [--hold 300] [--out DIR] [--keep-frames]
#
# --image-redaction (Testing P1-18): 10 canaries in TextEdit and Safari only,
# kept on screen for --hold seconds (switching between the two apps), then
# every stored image is OCR'd and any canary found in one is a leak. The
# report lists each with the app that was in front in that frame.
#
# Exit 0 clean, 1 leak, 2 inconclusive (a control word was not captured or not
# searchable), 3 setup failure. Reports: <out>/leak-report.md and .json.
#
# Needs a running daemon with capture on, the `aftersight` CLI (or
# AFTERSIGHT_CLI), and Accessibility permission for this terminal. The canaries
# are random for this run and not real credentials. Afterwards the run's frames
# are forgotten (`aftersight forget --from --to --yes`) unless --keep-frames,
# and the decrypted export is deleted with the rest of the work folder unless
# --out was given.

set -euo pipefail

# AFTERSIGHT_DATA_ROOT: the daemon's --data-root, for an isolated test daemon.
BASE="${AFTERSIGHT_DATA_ROOT:-$HOME}"
DATA="$BASE/Library/Application Support/Aftersight"
LOGS="$BASE/Library/Logs/Aftersight"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=../lib/find-cli.sh
source "$ROOT/scripts/lib/find-cli.sh"
aftersight_use_cli "$ROOT"
OUT=""
WAIT=90
# Stored images are OCR'd on every run (Phase 1, Prompt 18). --no-ocr skips it.
OCR="--ocr-images"
KEEP=0
IMAGES=0
HOLD=300
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) OUT="${2:?}"; shift 2 ;;
    --wait) WAIT="${2:?}"; shift 2 ;;
    --ocr-images) OCR="--ocr-images"; shift ;;
    --no-ocr) OCR=""; shift ;;
    --keep-frames) KEEP=1; shift ;;
    --image-redaction) IMAGES=1; OCR="--ocr-images"; shift ;;
    --hold) HOLD="${2:?}"; shift 2 ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 3 ;;
  esac
done
[[ "$WAIT" =~ ^[0-9]+$ ]] || { echo "--wait is seconds" >&2; exit 3; }
[[ "$HOLD" =~ ^[0-9]+$ ]] || { echo "--hold is seconds" >&2; exit 3; }
GEN_FLAGS=()
SCAN_FLAGS=()
if [[ "$IMAGES" == 1 ]]; then
  GEN_FLAGS=(--image-redaction)
  SCAN_FLAGS=(--images-are-leaks)
fi

die() { echo "canary: $*" >&2; exit 3; }
as() { osascript -e "$1" >/dev/null 2>&1 || true; }

[[ "$(uname -s)" == Darwin ]] || die "macOS only"
command -v "$CLI" >/dev/null || die "the aftersight CLI was not found (build target/release/aftersight, or set AFTERSIGHT_CLI)"
pgrep -x aftersightd >/dev/null || die "aftersightd is not running"
"$CLI" --json status | python3 -c 'import json,sys; s=json.load(sys.stdin); sys.exit(0 if s["state"]=="running" and not s.get("paused") else 1)' \
  || die "capture is not running (paused, stopped, or degraded)"
osascript -e 'tell application "System Events" to count processes' >/dev/null 2>&1 \
  || die "this terminal needs Accessibility permission to drive System Events"

umask 077
TEMP=0
if [[ -z "$OUT" ]]; then
  OUT="$(mktemp -d "${TMPDIR:-/tmp}/aftersight-canary.XXXXXX")"
  TEMP=1
fi
mkdir -p "$OUT"
chmod 700 "$OUT"

python3 "$ROOT/scripts/security/canary_gen.py" "$OUT" ${GEN_FLAGS[@]+"${GEN_FLAGS[@]}"}

# Every canary must be one the scrubber is meant to catch, or a "leak" would
# say nothing about the daemon.
if command -v cargo >/dev/null; then
  python3 -c "import json; [print(c['value'].replace(chr(10),' ')) for c in json.load(open('$OUT/canaries.json'))['canaries']]" \
    | cargo run -q --release --manifest-path "$ROOT/Cargo.toml" -p aftersight-scrub --example scrub-lines >"$OUT/prescrub.txt"
  python3 - "$OUT" <<'PY' || die "the scrubber misses a canary by itself; fix the generator or the scrubber first"
import json, sys
out = sys.argv[1]
spec = json.load(open(f"{out}/canaries.json"))
lines = open(f"{out}/prescrub.txt").read().splitlines()
missed = [c["kind"] for c, line in zip(spec["canaries"], lines) if c["core"] in line]
if missed:
    print("not caught by the scrubber:", ", ".join(missed), file=sys.stderr)
    sys.exit(1)
PY
  rm -f "$OUT/prescrub.txt"
fi

FROM="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
sleep 1

echo "==> Showing canaries (do not touch the keyboard or mouse)"
open -a TextEdit "$OUT/notes.txt"
sleep 3
open -a Safari "$OUT/form.html"
sleep 3
if [[ "$IMAGES" == 1 ]]; then
  # Hold both surfaces on screen for --hold seconds; each switch is a trigger.
  END=$(( $(date +%s) + HOLD ))
  while (( $(date +%s) < END )); do
    for app in TextEdit Safari; do
      as "tell application \"$app\" to activate"
      sleep 6
    done
  done
else
  as "tell application \"Terminal\" to do script \"clear; cat '$OUT/terminal.txt'\""
  sleep 3

  # Bring each surface forward a few times: every switch is a capture trigger.
  for _ in 1 2 3; do
    for app in TextEdit Safari Terminal; do
      as "tell application \"$app\" to activate"
      sleep 6
    done
  done
fi

echo "==> Waiting ${WAIT}s for OCR, scrubbing, and the writer"
sleep "$WAIT"
TO="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

echo "==> Collecting"
mkdir -p "$OUT/search"
"$CLI" --json export --from "$FROM" --to "$TO" --out "$OUT/export" >"$OUT/export.json" \
  || die "export failed"
python3 - "$OUT" "$CLI" <<'PY'
import json, subprocess, sys
out, cli = sys.argv[1:]
spec = json.load(open(f"{out}/canaries.json"))
queries = [(f"control-{s}", w) for s, w in spec["controls"].items()]
queries += [(f"canary-{c['id']}", c["core"]) for c in spec["canaries"]]
for name, query in queries:
    # Search treats punctuation as separators; the core is alphanumeric where it can be.
    result = subprocess.run([cli, "--json", "search", query, "--since", "1h", "--limit", "20"],
                            capture_output=True, text=True)
    open(f"{out}/search/{name}.json", "w").write(result.stdout if result.returncode == 0 else '{"hits": []}')
PY

set +e
python3 "$ROOT/scripts/security/canary_scan.py" "$OUT" --data "$DATA" --logs "$LOGS" $OCR ${SCAN_FLAGS[@]+"${SCAN_FLAGS[@]}"}
VERDICT=$?
set -e

# The decrypted export is plaintext of what was on screen; it never outlives the scan.
rm -rf "${OUT:?}/export"

if [[ "$KEEP" == 0 ]]; then
  "$CLI" --json forget --from "$FROM" --to "$TO" --yes >/dev/null && echo "==> Forgot the run's frames ($FROM to $TO)"
fi
osascript -e 'tell application "TextEdit" to close (every document whose name is "notes.txt") saving no' >/dev/null 2>&1 || true

if [[ "$TEMP" == 1 ]]; then
  REPORT="$(mktemp -d "${TMPDIR:-/tmp}/aftersight-canary-report.XXXXXX")"
  cp "$OUT/leak-report.md" "$OUT/leak-report.json" "$REPORT/"
  rm -rf "${OUT:?}"
  echo "report: $REPORT/leak-report.md"
else
  # canaries.json holds the values; keep it only as long as the report needs explaining.
  echo "report: $OUT/leak-report.md (canaries.json there holds this run's fake values)"
fi
exit "$VERDICT"
