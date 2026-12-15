#!/usr/bin/env bash
# Runs the embedder's tests under sandbox-exec with every network operation
# denied, loopback included (macOS; Testing prompt P1-15 item 5). Passing
# proves tokenizing, ONNX Runtime (CPU and CoreML), the scrubber check, and
# the re-embed run on the device.
#
#   scripts/embed-sandbox-test.sh           # unit tests (fake engine)
#   scripts/embed-sandbox-test.sh --real    # also the real-model tests
#
# --real needs the model installed in the eval store once, outside the
# sandbox (the install goes through a local test server):
#   python3 -I evals/embed/fetch_models.py
#   cargo test --profile eval -p aftersight-embed --lib real_tests::loads -- --ignored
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

# Build outside the sandbox (cargo may need the registry), run inside. The
# eval profile: release optimisation, with the debug assertions the test
# model key needs.
binary=$(cargo test --profile eval -p aftersight-embed --lib --no-run --message-format=json 2>/dev/null \
    | /usr/bin/python3 -I -c '
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("reason") == "compiler-artifact" and message.get("executable") \
            and message["target"]["name"] == "aftersight_embed":
        print(message["executable"])
')
if [[ -z "$binary" ]]; then
    echo "could not find the aftersight-embed test binary" >&2
    exit 1
fi

sandbox-exec -p "$profile" "$binary" --test-threads 1
if [[ "${1:-}" == "--real" ]]; then
    sandbox-exec -p "$profile" "$binary" --ignored --skip probe --test-threads 1 --nocapture
fi
