#!/usr/bin/env bash
# Updater tamper and downgrade test over local HTTPS, without installing.
#
#   scripts/release/updater-local-test.sh [--app Aftersight.app] [--work DIR]
#
# Uses throwaway minisign keys, a self-signed localhost certificate, and copies
# of a built Aftersight.app packaged as 0.1.0 and 0.1.1. For each case it
# serves a manifest and package over HTTPS and runs
# `examples/updater-https.rs` (the app's real check_for_update and everything
# install_update does before install). Exit 0 when every case matches its
# expectation. Writes results.md in the work folder.
#
# The manifest endpoint itself is fixed to HTTPS in the shipped config (pinned
# by a lib.rs test) and is not varied here: a debug build of the plugin only
# warns about an http endpoint, so that case would not show what release does.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
APP="$ROOT/apps/desktop/src-tauri/target/release/bundle/macos/Aftersight.app"
WORK=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --app) APP="${2:?}"; shift 2 ;;
    --work) WORK="${2:?}"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[[ -d "$APP" ]] || { echo "no app at $APP; build it with: cd apps/desktop && bun run app:build -- --bundles app" >&2; exit 2; }
WORK="${WORK:-$(mktemp -d)}"
mkdir -p "$WORK/www"
cd "$WORK"

echo "==> Throwaway keys and certificate in $WORK"
(cd "$ROOT/apps/desktop" && bunx tauri signer generate --ci -f -p test -w "$WORK/test.key" >/dev/null \
  && bunx tauri signer generate --ci -f -p other -w "$WORK/other.key" >/dev/null)
PUB="$(cat "$WORK/test.key.pub")"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=localhost" \
  -addext "subjectAltName=DNS:localhost" -keyout key.pem -out cert.pem 2>/dev/null

echo "==> Packages"
package() { # <version> <out.tar.gz>
  rm -rf "pkg"; mkdir pkg
  ditto "$APP" pkg/Aftersight.app
  plutil -replace CFBundleShortVersionString -string "$1" pkg/Aftersight.app/Contents/Info.plist
  plutil -replace CFBundleVersion -string "$1" pkg/Aftersight.app/Contents/Info.plist
  COPYFILE_DISABLE=1 tar -czf "$2" -C pkg Aftersight.app
  rm -rf pkg
}
sign() { # <key> <password> <signed version> <file>
  (cd "$ROOT/apps/desktop" && bunx tauri signer sign -f "$1" -p "$2" --app-version "$3" "$WORK/$4" >/dev/null)
}
package 0.1.1 www/good.tar.gz
sign "$WORK/test.key" test 0.1.1 www/good.tar.gz
package 0.1.0 www/old.tar.gz
sign "$WORK/test.key" test 0.1.1 www/old.tar.gz            # an old build relabelled as 0.1.1
cp www/good.tar.gz www/other.tar.gz
sign "$WORK/other.key" other 0.1.1 www/other.tar.gz        # right package, wrong key
python3 - www/good.tar.gz www/tampered.tar.gz <<'PY'
import sys
data = bytearray(open(sys.argv[1], "rb").read())
data[len(data) // 2] ^= 0x01                               # one bit in the middle
open(sys.argv[2], "wb").write(data)
PY
cp www/good.tar.gz.sig www/tampered.tar.gz.sig

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("localhost",0)); print(s.getsockname()[1])')"
python3 - "$WORK/www" "$PORT" "$WORK/cert.pem" "$WORK/key.pem" <<'PY' &
import functools, http.server, ssl, sys
root, port, cert, key = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args): pass
server = http.server.ThreadingHTTPServer(("localhost", port), functools.partial(Quiet, directory=root))
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
PY
SERVER=$!
trap 'kill $SERVER 2>/dev/null || true' EXIT
BASE="https://localhost:$PORT"
sleep 1

echo "==> Building the harness"
(cd "$ROOT/apps/desktop/src-tauri" && cargo build -q --features updater-local-test --example updater-https)
HARNESS="$ROOT/apps/desktop/src-tauri/target/debug/examples/updater-https"

manifest() { # <version> <package file> <url>
  python3 - "$1" "$(cat "www/$2.sig")" "$3" >www/latest.json <<'PY'
import json, sys
version, sig, url = sys.argv[1:]
json.dump({"version": version, "notes": "local test", "pub_date": "2026-01-01T00:00:00Z",
           "platforms": {"darwin-aarch64": {"signature": sig, "url": url}}}, sys.stdout)
PY
}

PASS=0; FAIL=0
printf '| Case | Expected | Result | Detail |\n| --- | --- | --- | --- |\n' >results.md
run() { # <name> <expected: install|refused|not-offered>
  local out offered verified detail got
  out="$("$HARNESS" "$BASE/latest.json" "$PUB" 0.1.0 2>>harness.log)"
  offered="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["offered"])' "$out")"
  verified="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["verified"])' "$out")"
  detail="$(python3 -c 'import json,sys; e=json.loads(sys.argv[1]).get("error"); print((e or {}).get("message","") if isinstance(e,dict) else (e or ""))' "$out")"
  # refused: an error at the check or before install; not-offered: no error, no newer version.
  if [[ "$verified" == True ]]; then got=install; elif [[ -n "$detail" ]]; then got=refused; else got=not-offered; detail="up to date"; fi
  [[ "$offered" == True && "$got" == refused ]] && detail="offered, then: $detail"
  if [[ "$got" == "$2" ]]; then PASS=$((PASS + 1)); mark=PASS; else FAIL=$((FAIL + 1)); mark=FAIL; fi
  printf '%-4s %-46s expected %-11s got %-11s %s\n' "$mark" "$1" "$2" "$got" "$detail"
  printf '| %s | %s | %s %s | %s |\n' "$1" "$2" "$mark" "$got" "$detail" >>results.md
}

manifest 0.1.1 good.tar.gz "$BASE/good.tar.gz";        run "good 0.1.1 update (control)" install
manifest 0.1.1 good.tar.gz "$BASE/tampered.tar.gz";    run "tampered bytes, same manifest" refused
manifest 0.0.9 good.tar.gz "$BASE/good.tar.gz";        run "downgrade to 0.0.9" not-offered
manifest 0.1.0 good.tar.gz "$BASE/good.tar.gz";        run "same version 0.1.0" not-offered
manifest 0.2.0-rc.1 good.tar.gz "$BASE/good.tar.gz";   run "pre-release offered to stable" not-offered
manifest 0.1.1 old.tar.gz "$BASE/old.tar.gz";          run "old 0.1.0 build signed as 0.1.1" refused
manifest 0.1.2 good.tar.gz "$BASE/good.tar.gz";        run "manifest 0.1.2, signature says 0.1.1" refused
manifest 0.1.1 other.tar.gz "$BASE/other.tar.gz";      run "signed by another key" refused
manifest 0.1.1 good.tar.gz "http://localhost:$PORT/good.tar.gz";  run "package over plain http" refused
manifest 0.1.1 good.tar.gz "https://127.0.0.1:$PORT/good.tar.gz"; run "package from another host" refused

echo "==> $PASS passed, $FAIL failed (results in $WORK/results.md)"
[[ "$FAIL" == 0 ]]
