#!/usr/bin/env bash
# Runs the speech-to-text tests under sandbox-exec with every network
# operation denied, loopback included (macOS; Testing prompt P1-09). Passing
# proves transcription, scrubbing, and storage run on the device. Only the
# engine-selection tests, which install fake models from a local test
# server, are allowed loopback (and nothing else).
#
#   scripts/stt-sandbox-test.sh           # unit tests (mock engines)
#   scripts/stt-sandbox-test.sh --real    # also the real Whisper tests
#
# --real needs the models installed once outside the sandbox, which the
# install path does through a local test server:
#   python3 -I evals/vad/fetch_model.py && python3 -I evals/vad/fixtures.py
#   python3 -I evals/stt/fetch_models.py whisper-small
#   python3 -I evals/stt/fixtures.py pipeline
#   cargo test -p aftersight-audio --lib stt_real_tests -- --ignored --test-threads 1
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

if [[ "$(uname)" != "Darwin" ]]; then
    echo "sandbox-exec is macOS only" >&2
    exit 2
fi

profile='(version 1) (allow default) (deny network*)'

# The sandbox must refuse a connection outright. 192.0.2.1 is TEST-NET-1
# (RFC 5737), never routed, so no packet leaves even outside the sandbox.
control=$(sandbox-exec -p "$profile" /usr/bin/python3 -I -c '
import errno, socket
s = socket.socket()
s.settimeout(3)
try:
    s.connect(("192.0.2.1", 443))
    print("connected")
except OSError as error:
    print("refused" if error.errno == errno.EPERM else f"other: {error}")
')
if [[ "$control" != "refused" ]]; then
    echo "the sandbox did not deny the network ($control)" >&2
    exit 1
fi
echo "sandbox check: a connection is refused with EPERM"

# Build outside the sandbox (cargo may need the registry), run inside.
binary=$(cargo test -p aftersight-audio --lib --no-run --message-format=json 2>/dev/null \
    | /usr/bin/python3 -I -c '
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("reason") == "compiler-artifact" and message.get("executable") \
            and message["target"]["name"] == "aftersight_audio":
        print(message["executable"])
')
if [[ -z "$binary" ]]; then
    echo "could not find the aftersight-audio test binary" >&2
    exit 1
fi

# Transcription, guards, scrubbing, storage: no network at all.
sandbox-exec -p "$profile" "$binary" stt_tests --skip stt_tests::selection --test-threads 1
if [[ "${1:-}" == "--real" ]]; then
    sandbox-exec -p "$profile" "$binary" stt_real_tests --ignored --test-threads 1
fi

# Engine selection installs its fake models through the local test server,
# so it may use loopback, and only loopback.
loopback='(version 1) (allow default) (deny network*)
  (allow network* (local ip "localhost:*"))
  (allow network* (remote ip "localhost:*"))'
sandbox-exec -p "$loopback" "$binary" stt_tests::selection --test-threads 1
