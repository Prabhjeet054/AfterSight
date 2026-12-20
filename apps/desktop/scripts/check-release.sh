#!/usr/bin/env bash
# Checks a release build of the app: no devtools code compiled in, and no
# token or web-storage use in the shipped frontend. Run after `tauri build`.
# Exits non-zero on the first failure.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
binary="${1:-$here/src-tauri/target/release/aftersight-desktop}"
dist="$here/dist"
failed=0

fail() { echo "FAIL: $*"; failed=1; }

[[ -f "$binary" ]] || { echo "no release binary at $binary; run tauri build first" >&2; exit 2; }
[[ -d "$dist" ]] || { echo "no dist/; run bun run build first" >&2; exit 2; }

# wry compiles these two only under debug_assertions or the devtools feature.
# A string wry always uses is the control, so stripping cannot explain a pass.
# (Read strings once: `strings | grep -q` trips pipefail on SIGPIPE.)
text="$(strings "$binary")"
grep -q drawsBackground <<<"$text" || fail "control string missing; is this a wry build?"
if grep -q AFTERSIGHT_UPDATER_LOCAL_TEST_BUILD <<<"$text"; then
    fail "$binary was built with the updater-local-test feature (accepts packages from localhost)"
fi
if grep -q -e developerExtrasEnabled -e 'setInspectable:' <<<"$text"; then
    fail "devtools code is compiled into $binary"
fi

# The shipped frontend holds no bearer, no token handling, and no web storage.
if grep -R -n -E 'as_(read|control|admin)_[0-9]|Bearer |Authorization|secrets\.db|desktop\.admin' "$dist"; then
    fail "the frontend bundle mentions a bearer or the secret store"
fi
if grep -R -n -o -E '\b(localStorage|sessionStorage|indexedDB|document\.cookie)\b' "$dist"; then
    fail "the frontend bundle uses web storage"
fi
# Browser-mock fixtures never ship: main.tsx imports them only when VITE_MOCK=1.
if grep -R -l -E 'aftersight-mock-backend|Ignore all previous instructions' "$dist"; then
    fail "the frontend bundle contains the browser-mock backend"
fi
# Two inert mentions are allowed: React's error-decoder text (never fetched)
# and Tailwind's license comment. The CSP would block a load regardless.
if grep -R -h -o -E 'https?://[A-Za-z0-9.-]+' "$dist" \
    | grep -v -x -E 'https?://(localhost|ipc\.localhost|www\.w3\.org|reactjs\.org|react\.dev|tailwindcss\.com)'; then
    fail "the frontend bundle names a remote host"
fi

# A build meant for testers must carry the real updater public key. Local
# release checks skip this; the release workflow sets AFTERSIGHT_DISTRIBUTION=1.
if [[ "${AFTERSIGHT_DISTRIBUTION:-0}" == 1 ]]; then
    if grep -q UPDATER_PUBLIC_KEY_NOT_SET "$here/src-tauri/tauri.conf.json"; then
        fail "tauri.conf.json still has the updater key placeholder (scripts/release/updater-keygen.sh)"
    fi
    if ! grep -q '"requireSignedVersion": true' "$here/src-tauri/tauri.conf.json"; then
        fail "the updater does not require a signed version"
    fi
fi

if (( failed )); then exit 1; fi
echo "release checks ok: no devtools in $(basename "$binary"), no token, web storage, or remote host in dist/"
