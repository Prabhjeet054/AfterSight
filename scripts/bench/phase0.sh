#!/usr/bin/env bash
# Phase 0 bench: a scripted desktop workload against the running daemon, then
# a report against scripts/bench/budget.json (docs/PERF_BUDGET.md) and the
# baseline in docs/perf/phase0-baseline.json.
#
#   scripts/bench/phase0.sh [--minutes 60] [--out DIR] [--update-baseline] [--dry-run]
#
# The workload repeats blocks of 8 active minutes and 4 idle minutes:
#   active  switch between TextEdit, Safari (local pages only), Terminal, and
#           Finder every 15-40 s, page through each, type a line now and then;
#           every 3 minutes a latency probe types a fresh word into TextEdit,
#           switches away and back (a capture trigger), and times how long
#           until `aftersight search` finds it;
#   idle    no input at all.
#
# Recorded: aftersightd CPU time and RSS every 2 s (CPU % is CPU-time delta
# over wall time, % of one core), data-folder size every 60 s, the pipeline
# counters from `aftersight status --json` at start and end, and the probe
# latencies. Needs: a release aftersightd running with capture on, the
# `aftersight` CLI on PATH (or AFTERSIGHT_CLI), and Accessibility permission
# for the terminal running this (System Events drives the keyboard).
#
# It takes over the screen for the whole run. Close anything private first;
# everything on screen is captured like normal use. Run on a quiet machine:
# background load moves the CPU numbers (the report records load average).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=../lib/find-cli.sh
source "$ROOT/scripts/lib/find-cli.sh"
aftersight_use_cli "$ROOT"
# AFTERSIGHT_DATA_ROOT: the daemon's --data-root, for an isolated test daemon.
DATA="${AFTERSIGHT_DATA_ROOT:-$HOME}/Library/Application Support/Aftersight"
ACTIVE_S=480
IDLE_S=240
PROBE_EVERY_S=180

# phase1.sh sources this file for the workload functions. It sets
# PHASE1_SOURCING=1 first so this file does not parse phase1's arguments
# or start a run of its own.
if [[ "${PHASE1_SOURCING:-}" != 1 ]]; then
MINUTES=60
OUT=""
UPDATE=""
DRY=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --minutes) MINUTES="${2:?}"; shift 2 ;;
    --out) OUT="${2:?}"; shift 2 ;;
    --update-baseline) UPDATE="--update-baseline"; shift ;;
    --dry-run) DRY=1; shift ;;
    -h|--help) sed -n '2,26p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[[ "$MINUTES" =~ ^[0-9]+$ && "$MINUTES" -ge 2 ]] || { echo "--minutes is a whole number, at least 2" >&2; exit 2; }
OUT="${OUT:-$ROOT/target/bench/phase0-$(date +%Y%m%d-%H%M%S)}"
fi

die() { echo "phase0: $*" >&2; exit 1; }
now_ms() { python3 -c 'import time; print(int(time.time()*1000))'; }
load() { sysctl -n vm.loadavg | awk '{print $2}'; }

preflight() {
  [[ "$(uname -s)" == Darwin ]] || die "macOS only"
  command -v "$CLI" >/dev/null || die "the aftersight CLI was not found (build target/release/aftersight, or set AFTERSIGHT_CLI)"
  PID="$(pgrep -x aftersightd | head -1 || true)"
  [[ -n "$PID" ]] || die "aftersightd is not running"
  DAEMON="$(ps -o comm= -p "$PID")"
  local status
  status="$("$CLI" --json status)" || die "aftersight status failed"
  python3 - "$status" <<'PY' || die "capture is not running and healthy, or the CLI is too old (no pipeline counters)"
import json, sys
s = json.loads(sys.argv[1])
assert s["state"] == "running" and not s["paused"] and "pipeline" in s, s["state"]
PY
  [[ -d "$DATA" ]] || die "no data folder at $DATA"
  osascript -e 'tell application "System Events" to count processes' >/dev/null 2>&1 \
    || die "this terminal needs Accessibility permission to drive System Events"
  case "$DAEMON" in
    *target/debug/*) die "aftersightd is a debug build; bench a release build" ;;
  esac
  local l; l="$(load)"
  if python3 -c "import os,sys; sys.exit(0 if float('$l') > os.cpu_count()/2 else 1)"; then
    echo "warning: load average $l is high; CPU numbers will be noisy" >&2
  fi
}

fixtures() {
  FIX="$OUT/fixtures"
  mkdir -p "$FIX"
  python3 - "$FIX" <<'PY'
import sys, pathlib
out = pathlib.Path(sys.argv[1])
words = ("ledger quarterly roadmap capture latency budget review notes kernel "
         "compiler window search timeline privacy monitor archive").split()
for page in range(3):
    paras = "\n".join(
        f"<p>Section {page}.{i}: " + " ".join(words[(i * 7 + j) % len(words)] for j in range(60)) + "</p>"
        for i in range(400))
    (out / f"page{page}.html").write_text(
        f"<!doctype html><meta charset=utf-8><title>Bench page {page}</title><body style='font:16px system-ui;max-width:52em;margin:auto'>{paras}")
(out / "notes.txt").write_text("\n".join(f"line {i}: " + " ".join(words) for i in range(300)) + "\n")
PY
}

as() { osascript -e "$1" >/dev/null 2>&1 || true; }
activate() { as "tell application \"$1\" to activate"; }
page_down() { as "tell application \"System Events\" to key code 121"; }
type_line() { as "tell application \"System Events\" to keystroke \"$1\""; }

open_apps() {
  open -a TextEdit "$FIX/notes.txt"
  open -a Safari "$FIX/page0.html" "$FIX/page1.html" "$FIX/page2.html"
  as 'tell application "Terminal" to do script "cd /tmp; clear; seq 1 3000"'
  open -a Finder "$FIX"
  sleep 5
}

set_phase() { echo "$1" >"$OUT/phase"; }

sampler() {
  while :; do
    local line
    line="$(ps -o time=,rss= -p "$PID" 2>/dev/null || true)"
    [[ -n "$line" ]] && echo "$(now_ms),$(cat "$OUT/phase"),$(awk '{print $1","$2}' <<<"$line")" >>"$OUT/samples.csv"
    sleep 2
  done
}

disk_sampler() {
  while :; do
    echo "$(now_ms),$(du -sk "$DATA" 2>/dev/null | awk '{print $1}')" >>"$OUT/disk.csv"
    sleep 60
  done
}

probe() {
  local token start found
  # (No `tr </dev/urandom | head`: under pipefail its SIGPIPE ends the run.)
  token="benchprobe$(python3 -c 'import secrets,string; print("".join(secrets.choice(string.ascii_lowercase) for _ in range(10)))')"
  activate TextEdit
  type_line " $token "
  activate Finder
  sleep 1
  # The clock starts before the switch back, which is the capture trigger.
  start="$(now_ms)"
  activate TextEdit
  found=""
  for _ in $(seq 1 120); do
    local hits
    hits="$("$CLI" --json search "$token" --since 10m --limit 1 2>/dev/null || true)"
    if [[ "$hits" == *'"frame_id"'* ]]; then
      found="$(python3 -c "print(($(now_ms) - $start) / 1000)")"
      break
    fi
    sleep 0.25
  done
  echo "$start,$token,$found" >>"$OUT/latency.csv"
}

active_block() {
  set_phase active
  local until=$(( $(date +%s) + ACTIVE_S )) next_probe=$(( $(date +%s) + 30 ))
  local apps=(TextEdit Safari Terminal Finder) i=0
  while (( $(date +%s) < until )); do
    activate "${apps[$((i % 4))]}"
    i=$((i + 1))
    local stay=$(( 15 + RANDOM % 26 )) t=0
    while (( t < stay )); do
      page_down
      (( RANDOM % 6 == 0 )) && [[ "${apps[$(((i - 1) % 4))]}" == TextEdit ]] && type_line "bench line $RANDOM. "
      sleep 3
      t=$((t + 3))
    done
    if (( $(date +%s) >= next_probe )); then
      probe
      next_probe=$(( $(date +%s) + PROBE_EVERY_S ))
    fi
  done
}

idle_block() {
  set_phase idle
  sleep "$IDLE_S"
}

if [[ "${PHASE1_SOURCING:-}" != 1 && "$DRY" == 1 ]]; then
  echo "plan: $MINUTES minutes in blocks of ${ACTIVE_S}s active / ${IDLE_S}s idle, a probe every ${PROBE_EVERY_S}s"
  echo "out:  $OUT"
  preflight
  echo "preflight ok: aftersightd pid $PID ($DAEMON), load $(load)"
  exit 0
fi

if [[ "${PHASE1_SOURCING:-}" == 1 ]]; then
  return 0 2>/dev/null || exit 0
fi

preflight
mkdir -p "$OUT"
fixtures
"$CLI" --json status >"$OUT/status-start.json"
LOAD_START="$(load)"
START="$(now_ms)"
set_phase idle
: >"$OUT/samples.csv"; : >"$OUT/disk.csv"; : >"$OUT/latency.csv"
sampler & SAMPLER=$!
disk_sampler & DISK=$!
trap 'kill $SAMPLER $DISK 2>/dev/null || true' EXIT

echo "bench: $MINUTES minutes, output in $OUT"
open_apps
DEADLINE=$(( $(date +%s) + MINUTES * 60 ))
SCALE_ACTIVE=$ACTIVE_S
while (( $(date +%s) < DEADLINE )); do
  left=$(( DEADLINE - $(date +%s) ))
  ACTIVE_S=$(( left < SCALE_ACTIVE ? left * 2 / 3 : SCALE_ACTIVE ))
  active_block
  left=$(( DEADLINE - $(date +%s) ))
  (( left <= 0 )) && break
  IDLE_S=$(( left < 240 ? left : 240 ))
  idle_block
done

# Let in-flight frames finish before reading the counters.
set_phase idle
sleep 20
echo "$(now_ms),$(du -sk "$DATA" | awk '{print $1}')" >>"$OUT/disk.csv"
"$CLI" --json status >"$OUT/status-end.json"
python3 - "$OUT/meta.json" "$MINUTES" "$START" "$(now_ms)" "$LOAD_START" "$(load)" "$DAEMON" <<'PY'
import json, platform, subprocess, sys
out, minutes, start, end, load_start, load_end, daemon = sys.argv[1:]
model = subprocess.run(["sysctl", "-n", "hw.model"], capture_output=True, text=True).stdout.strip()
chip = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
json.dump({"minutes": int(minutes), "start_ms": int(start), "end_ms": int(end),
           "load_start": load_start, "load_end": load_end, "daemon": daemon,
           "machine": f"{model} ({chip})", "macos": platform.mac_ver()[0]}, open(out, "w"), indent=2)
PY
kill "$SAMPLER" "$DISK" 2>/dev/null || true
python3 "$ROOT/scripts/bench/phase0_report.py" "$OUT" $UPDATE
