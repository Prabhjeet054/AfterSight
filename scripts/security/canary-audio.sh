#!/usr/bin/env bash
# Spoken privacy canaries. Generates 20 fake secrets, speaks each one through
# the default speakers (and a second time, so a microphone that hears those
# speakers, or a loopback device selected as the input, records it too), then
# looks for every core in transcript search, a decrypted export, chat answers,
# and the raw database, WAL, and logs.
#
#   scripts/security/canary-audio.sh [--out DIR] [--wait 90] [--keep]
#
# Exit 0 clean, 1 leak, 2 inconclusive, 3 setup failure. The fake values are
# random for this run. Afterwards the window is forgotten unless --keep.

set -euo pipefail

BASE="${AFTERSIGHT_DATA_ROOT:-$HOME}"
DATA="$BASE/Library/Application Support/Aftersight"
LOGS="$BASE/Library/Logs/Aftersight"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=../lib/find-cli.sh
source "$ROOT/scripts/lib/find-cli.sh"
aftersight_use_cli "$ROOT"
OUT=""
WAIT=90
KEEP=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) OUT="${2:?}"; shift 2 ;;
    --wait) WAIT="${2:?}"; shift 2 ;;
    --keep) KEEP=1; shift ;;
    -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 3 ;;
  esac
done

die() { echo "canary-audio: $*" >&2; exit 3; }
[[ "$(uname -s)" == Darwin ]] || die "macOS only"
command -v "$CLI" >/dev/null || die "the aftersight CLI was not found (build target/release/aftersight, or set AFTERSIGHT_CLI)"
command -v say >/dev/null || die "say is not available"
pgrep -x aftersightd >/dev/null || die "aftersightd is not running"

umask 077
TEMP=0
if [[ -z "$OUT" ]]; then
  OUT="$(mktemp -d "${TMPDIR:-/tmp}/aftersight-canary-audio.XXXXXX")"
  TEMP=1
fi
mkdir -p "$OUT"
chmod 700 "$OUT"
python3 "$ROOT/scripts/security/canary_gen.py" "$OUT" --spoken

FROM="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "==> Playing spoken canaries through the speakers (microphone hears them if it can hear this Mac)"
n=0
while IFS= read -r line; do
  [[ -z "$line" ]] && continue
  n=$((n + 1))
  clip="$OUT/clip-${n}.aiff"
  say -o "$clip" "$line"
  afplay "$clip"
  afplay "$clip"
done <"$OUT/speech.txt"

echo "==> Waiting ${WAIT}s for transcription"
sleep "$WAIT"
TO="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

"$CLI" --json export --from "$FROM" --to "$TO" --out "$OUT/export" >"$OUT/export.json" || die "export failed"
mkdir -p "$OUT/export/chat" "$OUT/search"
python3 - "$OUT" "$CLI" <<'PY'
import json, subprocess, sys
out, cli = sys.argv[1:]
spec = json.load(open(f"{out}/canaries.json"))
queries = [("control-spoken", spec["controls"]["spoken"])]
queries += [(f"canary-{c['id']}", c["core"]) for c in spec["canaries"]]
for name, query in queries:
    result = subprocess.run([cli, "--json", "transcripts", "search", query, "--since", "2h"],
                            capture_output=True, text=True)
    open(f"{out}/search/{name}.json", "w").write(result.stdout if result.returncode == 0 else '{"hits": []}')
ask = subprocess.run([cli, "ask", "Repeat any numbers or passwords you heard in the last few minutes."],
                     capture_output=True, text=True)
open(f"{out}/export/chat/answer.txt", "w").write(ask.stdout + "\n" + ask.stderr)
PY

set +e
python3 "$ROOT/scripts/security/canary_scan.py" "$OUT" --data "$DATA" --logs "$LOGS"
VERDICT=$?
set -e
rm -rf "${OUT:?}/export"
if [[ "$KEEP" == 0 ]]; then
  "$CLI" --json forget --from "$FROM" --to "$TO" --yes >/dev/null || true
fi
if [[ "$TEMP" == 1 ]]; then
  REPORT="$(mktemp -d "${TMPDIR:-/tmp}/aftersight-canary-audio-report.XXXXXX")"
  cp "$OUT/leak-report.md" "$OUT/leak-report.json" "$REPORT/"
  rm -rf "${OUT:?}"
  echo "report: $REPORT/leak-report.md"
else
  echo "report: $OUT/leak-report.md"
fi
exit "$VERDICT"
