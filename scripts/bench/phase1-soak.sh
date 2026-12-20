#!/usr/bin/env bash
# Phase 1 soak (Testing P1-23, item 7): the running daemon with audio in
# always mode for 30 minutes while you play a podcast, then a report.
#
#   scripts/bench/phase1-soak.sh [--minutes 30] [--out DIR]
#
# Before starting:
#   - a release aftersightd running with capture on, audio enabled (the
#     consent notice acknowledged in the app) and audio mode "always";
#   - the speech-to-text and VAD models installed (Settings > Models);
#   - start a podcast in any player, at a normal volume, near the microphone
#     (or through speakers the microphone hears), and leave it playing;
#   - the `aftersight` CLI on PATH (or AFTERSIGHT_CLI).
#
# It never drives the keyboard, mouse or any app, and never asks for a
# permission. It only reads:
#   - aftersightd CPU time and RSS every 5 s (ps);
#   - `aftersight status --json` every 15 s: the audio state, reasons,
#     transcription backlog and lag (states and counts only, no transcript
#     text);
#   - the final status, saved whole as final-status.json.
#
# Report: CPU % of one core (average and p95 over 5 s windows), RSS (MB,
# average, p95 and max), transcript lag p95 (the age of the oldest chunk
# waiting for speech to text, 0 when none waits), the share of samples with
# audio running, every audio reason seen, and the final HealthReport.

set -euo pipefail

MINUTES=30
OUT=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --minutes) MINUTES="${2:?}"; shift 2 ;;
    --out) OUT="${2:?}"; shift 2 ;;
    -h|--help) sed -n '2,26p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[[ "$MINUTES" =~ ^[0-9]+$ && "$MINUTES" -ge 1 ]] || { echo "--minutes is a whole number, at least 1" >&2; exit 2; }

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=../lib/find-cli.sh
source "$ROOT/scripts/lib/find-cli.sh"
aftersight_use_cli "$ROOT"
OUT="${OUT:-$ROOT/target/bench/phase1-soak-$(date +%Y%m%d-%H%M%S)}"

die() { echo "phase1-soak: $*" >&2; exit 1; }
now_ms() { python3 -I -c 'import time; print(int(time.time()*1000))'; }

[[ "$(uname -s)" == Darwin ]] || die "macOS only"
command -v "$CLI" >/dev/null || die "the aftersight CLI was not found (build target/release/aftersight, or set AFTERSIGHT_CLI)"
PID="$(pgrep -x aftersightd | head -1 || true)"
[[ -n "$PID" ]] || die "aftersightd is not running"
case "$(ps -o comm= -p "$PID")" in
  *target/debug/*) die "aftersightd is a debug build; soak a release build" ;;
esac
STATUS="$("$CLI" --json status)" || die "aftersight status failed"
python3 -I - "$STATUS" <<'PY' || die "audio must be on in always mode, and capture running (see the message above)"
import json, sys
s = json.loads(sys.argv[1])
audio = s.get("audio")
problems = []
if s.get("state") != "running" or s.get("paused"):
    problems.append(f"screen capture is {s.get('state')}{' (paused)' if s.get('paused') else ''}")
if audio is None:
    problems.append("this daemon reports no audio section (too old?)")
else:
    if audio["state"] != "running":
        problems.append(f"audio is {audio['state']} {audio['reasons']}")
    if audio["mode"] != "always":
        problems.append(f"audio mode is {audio['mode']}, not always")
for p in problems:
    print("  " + p, file=sys.stderr)
sys.exit(1 if problems else 0)
PY

mkdir -p "$OUT"
echo "ts_ms,cpu_time,rss_kb" >"$OUT/samples.csv"
echo "ts_ms,audio_state,reasons,backlog,lag_ms" >"$OUT/audio.csv"
echo "phase1-soak: $MINUTES min against pid $PID; writing $OUT"
echo "phase1-soak: keep the podcast playing; Ctrl-C stops early and still reports"

proc_sampler() {
  while :; do
    local line
    line="$(ps -o time=,rss= -p "$PID" 2>/dev/null || true)"
    [[ -n "$line" ]] && echo "$(now_ms),$(awk '{print $1","$2}' <<<"$line")" >>"$OUT/samples.csv"
    sleep 5
  done
}

audio_sampler() {
  while :; do
    local status
    if status="$("$CLI" --json status 2>/dev/null)"; then
      python3 -I - "$status" "$(now_ms)" >>"$OUT/audio.csv" <<'PY' || true
import json, sys
s = json.loads(sys.argv[1]); a = s.get("audio") or {}
lag = a.get("transcribe_lag_ms")
print(f"{sys.argv[2]},{a.get('state','none')},{'|'.join(a.get('reasons', []))},"
      f"{a.get('transcribe_backlog', 0)},{'' if lag is None else lag}")
PY
    fi
    sleep 15
  done
}

proc_sampler & P1=$!
audio_sampler & P2=$!
trap 'kill $P1 $P2 2>/dev/null || true' EXIT
END=$(( $(date +%s) + MINUTES * 60 ))
trap 'END=0' INT
while [[ $(date +%s) -lt $END ]]; do sleep 5; done
kill $P1 $P2 2>/dev/null || true
wait $P1 $P2 2>/dev/null || true

"$CLI" --json status >"$OUT/final-status.json" 2>/dev/null || echo '{}' >"$OUT/final-status.json"
python3 -I - "$OUT" "$PID" <<'PY' | tee "$OUT/report.txt"
import csv, json, math, pathlib, sys

out = pathlib.Path(sys.argv[1])

def seconds(t):
    # ps time: [[dd-]hh:]mm:ss.ss
    days = 0
    if "-" in t:
        d, t = t.split("-", 1); days = int(d)
    parts = [float(p) for p in t.split(":")]
    while len(parts) < 3:
        parts.insert(0, 0.0)
    h, m, s = parts
    return days * 86400 + h * 3600 + m * 60 + s

def p95(values):
    if not values:
        return None
    v = sorted(values)
    return v[min(len(v) - 1, math.ceil(0.95 * len(v)) - 1)]

def avg(values):
    return sum(values) / len(values) if values else None

def fmt(x, unit=""):
    return "n/a" if x is None else f"{x:.1f}{unit}"

rows = list(csv.DictReader(open(out / "samples.csv")))
cpu, rss = [], []
for a, b in zip(rows, rows[1:]):
    wall = (int(b["ts_ms"]) - int(a["ts_ms"])) / 1000
    if wall > 0:
        cpu.append(100 * (seconds(b["cpu_time"]) - seconds(a["cpu_time"])) / wall)
for r in rows:
    rss.append(int(r["rss_kb"]) / 1024)

audio = list(csv.DictReader(open(out / "audio.csv")))
lags = [int(r["lag_ms"]) if r["lag_ms"] else 0 for r in audio]
running = sum(1 for r in audio if r["audio_state"] == "running")
reasons = sorted({x for r in audio for x in r["reasons"].split("|") if x})
minutes = (int(rows[-1]["ts_ms"]) - int(rows[0]["ts_ms"])) / 60000 if len(rows) > 1 else 0

print(f"Phase 1 soak: {minutes:.1f} min, {len(rows)} process samples, {len(audio)} audio samples")
print(f"  CPU (% of one core): avg {fmt(avg(cpu))}, p95 {fmt(p95(cpu))}")
print(f"  RSS (MB):            avg {fmt(avg(rss))}, p95 {fmt(p95(rss))}, max {fmt(max(rss) if rss else None)}")
print(f"  transcript lag:      p95 {fmt(p95(lags) / 1000 if lags else None, ' s')}, "
      f"max {fmt(max(lags) / 1000 if lags else None, ' s')}")
print(f"  audio running:       {running}/{len(audio)} samples")
print(f"  audio reasons seen:  {', '.join(reasons) or 'none'}")
print("  final HealthReport:")
final = json.loads((out / "final-status.json").read_text() or "{}")
print("    " + json.dumps(final, indent=2, sort_keys=True).replace("\n", "\n    "))
PY
echo "phase1-soak: report in $OUT/report.txt"
