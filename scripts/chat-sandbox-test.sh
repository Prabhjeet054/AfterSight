#!/usr/bin/env bash
# Runs the answer engine's tests under sandbox-exec with every outbound
# connection denied except to loopback (macOS; Testing prompt P1-20 item 4).
# Loopback stays open because the exfiltration test's guard listens there:
# an answer URL that pointed at it and was fetched would be counted, and any
# other host would be refused with EPERM. Passing shows retrieval, context
# building, validation and the echo provider need no network.
#
#   scripts/chat-sandbox-test.sh
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

if [[ "$(uname)" != "Darwin" ]]; then
    echo "sandbox-exec is macOS only" >&2
    exit 2
fi

profile='(version 1) (allow default) (deny network-outbound) (allow network-outbound (remote ip "localhost:*"))'

# The sandbox must refuse a connection to a remote address outright and allow
# one to loopback. 192.0.2.1 is TEST-NET-1 (RFC 5737), never routed, so no
# packet leaves even outside the sandbox.
control=$(sandbox-exec -p "$profile" /usr/bin/python3 -I -c '
import errno, socket
s = socket.socket()
s.settimeout(3)
try:
    s.connect(("192.0.2.1", 443))
    remote = "connected"
except OSError as error:
    remote = "refused" if error.errno == errno.EPERM else f"other: {error}"
server = socket.socket()
server.bind(("127.0.0.1", 0))
server.listen(1)
c = socket.socket()
c.settimeout(3)
try:
    c.connect(server.getsockname())
    local = "connected"
except OSError as error:
    local = f"refused: {error}"
print(remote, local)
')
if [[ "$control" != "refused connected" ]]; then
    echo "the sandbox is not as expected ($control)" >&2
    exit 1
fi
echo "sandbox check: remote connections refused with EPERM, loopback allowed"

# Build outside the sandbox (cargo may need the registry), run inside.
binaries=$(cargo test -p aftersight-llm --lib --test ask_engine --test ask_db --no-run --message-format=json 2>/dev/null \
    | /usr/bin/python3 -I -c '
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("reason") == "compiler-artifact" and message.get("executable"):
        print(message["executable"])
')
if [[ -z "$binaries" ]]; then
    echo "could not find the aftersight-llm test binaries" >&2
    exit 1
fi
while IFS= read -r binary; do
    case "$(basename "$binary")" in
        aftersight_llm-*) sandbox-exec -p "$profile" "$binary" ask:: ;;
        *) sandbox-exec -p "$profile" "$binary" ;;
    esac
done <<< "$binaries"
echo "answer engine tests passed with remote network denied"
