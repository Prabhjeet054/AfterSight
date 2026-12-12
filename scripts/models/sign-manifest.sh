#!/usr/bin/env bash
# Signs models/manifest.json with the Ed25519 key from the CI secret
# MODEL_MANIFEST_SIGNING_KEY and writes models/manifest.json.sig (128 hex
# characters). Runs in CI only; the private key never touches a developer
# machine or the repository.
#
#   CI=true MODEL_MANIFEST_SIGNING_KEY="$(cat key.pem)" scripts/models/sign-manifest.sh
#   scripts/models/sign-manifest.sh --verify      # anyone: check the committed signature

set -euo pipefail
umask 077

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MANIFEST="$ROOT/models/manifest.json"
SIG="$ROOT/models/manifest.json.sig"
PUB_HEX="$(tr -d '[:space:]' < "$ROOT/models/manifest.pub")"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

[[ "$PUB_HEX" =~ ^[0-9a-f]{64}$ ]] || {
  echo "models/manifest.pub is not set. Run scripts/models/manifest-keygen.sh first." >&2
  exit 2
}

# DER SubjectPublicKeyInfo for an Ed25519 key: fixed prefix + 32 raw bytes.
printf '302a300506032b6570032100%s' "$PUB_HEX" | xxd -r -p > "$WORK/pub.der"

verify() {
  local hex
  hex="$(tr -d '[:space:]' < "$SIG")"
  [[ "$hex" =~ ^[0-9a-f]{128}$ ]] || { echo "models/manifest.json.sig is not a signature" >&2; return 1; }
  printf '%s' "$hex" | xxd -r -p > "$WORK/sig.bin"
  openssl pkeyutl -verify -pubin -keyform DER -inkey "$WORK/pub.der" -rawin \
    -in "$MANIFEST" -sigfile "$WORK/sig.bin" >/dev/null
}

if [[ "${1:-}" == "--verify" ]]; then
  verify && echo "models/manifest.json.sig verifies with models/manifest.pub"
  exit
fi

[[ "${CI:-}" == "true" ]] || { echo "refusing: signing runs in CI only" >&2; exit 2; }
[[ -n "${MODEL_MANIFEST_SIGNING_KEY:-}" ]] || { echo "MODEL_MANIFEST_SIGNING_KEY is not set" >&2; exit 2; }

printf '%s\n' "$MODEL_MANIFEST_SIGNING_KEY" > "$WORK/key.pem"
# The secret must match the committed public key, or the build would refuse it.
derived="$(openssl pkey -in "$WORK/key.pem" -pubout -outform DER | tail -c 32 | xxd -p -c 64)"
[[ "$derived" == "$PUB_HEX" ]] || { echo "the signing key does not match models/manifest.pub" >&2; exit 1; }

openssl pkeyutl -sign -inkey "$WORK/key.pem" -rawin -in "$MANIFEST" -out "$WORK/sig.bin"
xxd -p -c 64 "$WORK/sig.bin" > "$SIG"
verify
echo "signed models/manifest.json -> models/manifest.json.sig"
