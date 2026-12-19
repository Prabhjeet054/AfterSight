#!/usr/bin/env bash
# Phase 1 bench: the Phase 0 workload, plus two scripted meetings, background
# podcast audio, a chat question every 10 minutes, and one index backfill.
#
#   scripts/bench/phase1.sh [--minutes 60] [--out DIR] [--update-baseline] [--dry-run]
#
# It takes over the screen and plays audio through the speakers for the whole
# run. Close anything private first. Needs a release aftersightd with capture
# on, the aftersight CLI, and Accessibility for this terminal. Energy impact
# is recorded when `powermetrics` can run without a password; otherwise that
# row is left unmeasured and the report says so.
#
# Recorded on top of the Phase 0 files: CPU avg/p95, RSS while a meeting is
# playing (models in use) and while idle, disk growth split into audio files
# and everything else, transcript lag, index lag, hybrid-search p95, and chat
# first-token latency. scripts/bench/phase1_report.py fails a budget miss or
# a regression of more than 15% against docs/perf/phase1-baseline.json.

set -euo pipefail

PHASE1_SOURCING=1
# shellcheck source=phase0.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/phase0.sh"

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
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[[ "$MINUTES" =~ ^[0-9]+$ && "$MINUTES" -ge 2 ]] || { echo "--minutes is a whole number, at least 2" >&2; exit 2; }
OUT="${OUT:-$ROOT/target/bench/phase1-$(date +%Y%m%d-%H%M%S)}"
CHAT_EVERY_S=$(( MINUTES >= 20 ? 600 : 90 ))

audio_bytes() {
  python3 - "$DATA" <<'PY'
import os, sys
root = os.path.join(sys.argv[1], "media")
total = 0
if os.path.isdir(root):
    for dirpath, _, names in os.walk(root):
        for name in names:
            if name.endswith(".asm"):
                try:
                    total += os.path.getsize(os.path.join(dirpath, name))
                except OSError:
                    pass
print(total // 1024)
PY
}

disk_sampler() {
  while :; do
    local now total audio
    now="$(now_ms)"
    total="$(du -sk "$DATA" 2>/dev/null | awk '{print $1}')"
    audio="$(audio_bytes)"
    echo "$now,$total" >>"$OUT/disk.csv"
    echo "$now,$audio,$(( total - audio ))" >>"$OUT/disk-split.csv"
    sleep 60
  done
}

energy_sampler() {
  # powermetrics needs root. A missing sample is reported, not invented.
  if ! powermetrics -h >/dev/null 2>&1; then
    echo "unavailable" >"$OUT/energy.txt"
    return 0
  fi
  powermetrics --samplers cpu_power -i 10000 -n $(( MINUTES * 6 )) >"$OUT/energy.txt" 2>"$OUT/energy.err" || true
}

speak() {
  local voice="$1" text="$2" out="$3"
  say -v "$voice" -o "$out" "$text" 2>/dev/null || say -o "$out" "$text"
}

meeting() {
  local n="$1" token
  token="meeting${n}$(python3 -c 'import secrets,string; print("".join(secrets.choice(string.ascii_lowercase) for _ in range(8)))')"
  set_phase meeting
  echo "$(now_ms),start,$n,$token" >>"$OUT/meetings.csv"
  open -a Safari "$FIX/meeting.html"
  activate Safari
  # Two voices, played through the speakers while the meeting window is front.
  speak "Samantha" "The launch date is the token ${token}. We decided to ship it." "$FIX/meet-a.aiff" || true
  speak "Alex" "I agree with ${token}. The other speaker heard the same words." "$FIX/meet-b.aiff" || true
  afplay "$FIX/meet-a.aiff" || true
  afplay "$FIX/meet-b.aiff" || true
  local start found
  start="$(now_ms)"
  found=""
  for _ in $(seq 1 80); do
    local hits
    hits="$("$CLI" --json transcripts search "$token" --since 1h 2>/dev/null || true)"
    if [[ "$hits" == *"$token"* || "$hits" == *'"id"'* ]]; then
      found="$(python3 -c "print(($(now_ms) - $start) / 1000)")"
      break
    fi
    sleep 0.5
  done
  echo "$(now_ms),end,$n,$token,$found" >>"$OUT/meetings.csv"
  echo "$start,$token,$found" >>"$OUT/transcript-lag.csv"
}

podcast() {
  set_phase podcast
  speak "Alex" "This is background audio, a spoken article, and not a meeting." "$FIX/podcast.aiff" || true
  afplay "$FIX/podcast.aiff" >/dev/null 2>&1 &
  echo $! >"$OUT/podcast.pid"
  sleep 20
  if [[ -f "$OUT/podcast.pid" ]]; then
    kill "$(cat "$OUT/podcast.pid")" 2>/dev/null || true
  fi
}

chat_probe() {
  local start first
  start="$(now_ms)"
  # First byte of the answer is the first-token stand-in: the CLI prints the
  # answer when the local model finishes a chunk of it.
  first=""
  if "$CLI" ask "What changed on screen in the last few minutes? Answer in one sentence." >"$OUT/chat-last.txt" 2>"$OUT/chat-last.err"; then
    first="$(python3 -c "print(($(now_ms) - $start) / 1000)")"
  fi
  echo "$start,$first" >>"$OUT/chat.csv"
}

search_probe() {
  local start elapsed
  start="$(now_ms)"
  "$CLI" --json search "bench" --mode hybrid --since 1h --limit 5 >/dev/null 2>&1 || true
  elapsed="$(python3 -c "print(($(now_ms) - $start) / 1000)")"
  echo "$start,$elapsed" >>"$OUT/hybrid.csv"
}

index_backfill() {
  "$CLI" --json index status >"$OUT/index-start.json" 2>/dev/null || echo '{"waiting":null}' >"$OUT/index-start.json"
  local start
  start="$(now_ms)"
  "$CLI" index rebuild >/dev/null 2>&1 || true
  echo "$start" >"$OUT/index-rebuild-ms"
}

if [[ "$DRY" == 1 ]]; then
  echo "plan: $MINUTES minutes, Phase 0 blocks plus 2 meetings, podcast audio, chat every ${CHAT_EVERY_S}s, one index backfill"
  echo "out:  $OUT"
  preflight
  echo "preflight ok: aftersightd pid $PID ($DAEMON), load $(load)"
  exit 0
fi

preflight
mkdir -p "$OUT" "$OUT/fixtures"
FIX="$OUT/fixtures"
cat >"$FIX/meeting.html" <<'HTML'
<!doctype html><meta charset=utf-8><title>Meet — Bench</title>
<body style="font:20px system-ui"><h1>Bench meeting</h1><p>A meeting window is in front while the fixture audio plays.</p>
HTML
fixtures
"$CLI" --json status >"$OUT/status-start.json"
LOAD_START="$(load)"
START="$(now_ms)"
set_phase idle
: >"$OUT/samples.csv"; : >"$OUT/disk.csv"; : >"$OUT/disk-split.csv"
: >"$OUT/latency.csv"; : >"$OUT/meetings.csv"; : >"$OUT/transcript-lag.csv"
: >"$OUT/chat.csv"; : >"$OUT/hybrid.csv"
sampler & SAMPLER=$!
disk_sampler & DISK=$!
energy_sampler & ENERGY=$!
trap 'kill $SAMPLER $DISK $ENERGY 2>/dev/null || true; [[ -f "$OUT/podcast.pid" ]] && kill "$(cat "$OUT/podcast.pid")" 2>/dev/null || true' EXIT

echo "phase1 bench: $MINUTES minutes, output in $OUT"
index_backfill
open_apps
DEADLINE=$(( $(date +%s) + MINUTES * 60 ))
meeting 1
podcast
next_chat=$(( $(date +%s) + CHAT_EVERY_S ))
next_search=$(( $(date +%s) + 60 ))
met_second=0
SCALE_ACTIVE=$ACTIVE_S
while (( $(date +%s) < DEADLINE )); do
  left=$(( DEADLINE - $(date +%s) ))
  ACTIVE_S=$(( left < SCALE_ACTIVE ? left * 2 / 3 : SCALE_ACTIVE ))
  (( ACTIVE_S < 30 )) && break
  active_block
  if (( met_second == 0 && $(date +%s) > DEADLINE - MINUTES * 30 )); then
    meeting 2
    met_second=1
  fi
  if (( $(date +%s) >= next_chat )); then
    chat_probe
    next_chat=$(( $(date +%s) + CHAT_EVERY_S ))
  fi
  if (( $(date +%s) >= next_search )); then
    search_probe
    next_search=$(( $(date +%s) + 120 ))
  fi
  left=$(( DEADLINE - $(date +%s) ))
  (( left <= 0 )) && break
  IDLE_S=$(( left < 120 ? left : 120 ))
  idle_block
done

set_phase idle
sleep 20
"$CLI" --json index status >"$OUT/index-end.json" 2>/dev/null || echo '{"waiting":null}' >"$OUT/index-end.json"
echo "$(now_ms),$(du -sk "$DATA" | awk '{print $1}')" >>"$OUT/disk.csv"
echo "$(now_ms),$(audio_bytes),0" >>"$OUT/disk-split.csv"
"$CLI" --json status >"$OUT/status-end.json"
python3 - "$OUT/meta.json" "$MINUTES" "$START" "$(now_ms)" "$LOAD_START" "$(load)" "$DAEMON" <<'PY'
import json, platform, subprocess, sys
out, minutes, start, end, load_start, load_end, daemon = sys.argv[1:]
model = subprocess.run(["sysctl", "-n", "hw.model"], capture_output=True, text=True).stdout.strip()
chip = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip()
json.dump({"bench": "phase1", "minutes": int(minutes), "start_ms": int(start), "end_ms": int(end),
           "load_start": load_start, "load_end": load_end, "daemon": daemon,
           "machine": f"{model} ({chip})", "macos": platform.mac_ver()[0]}, open(out, "w"), indent=2)
PY
kill "$SAMPLER" "$DISK" "$ENERGY" 2>/dev/null || true
set +e
python3 "$ROOT/scripts/bench/phase0_report.py" "$OUT"
phase0_status=$?
python3 "$ROOT/scripts/bench/phase1_report.py" "$OUT" $UPDATE
phase1_status=$?
set -e
if (( phase0_status != 0 || phase1_status != 0 )); then
  exit 1
fi
