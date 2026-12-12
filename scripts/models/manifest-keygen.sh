#!/usr/bin/env bash
# One-time (and rotation) generation of the model manifest's Ed25519 key pair.
# Run it on a maintainer's machine, not in CI. See docs/adr/0025-model-supply-chain.md.
#
#   scripts/models/manifest-keygen.sh <dir outside the repo>
#
# It writes <dir>/aftersight-model-manifest.key (private, PEM) and replaces
# models/manifest.pub with the raw public key in hex. Then:
#   - the private key becomes the GitHub Actions secret
#     MODEL_MANIFEST_SIGNING_KEY in the `release` environment;
#   - models/manifest.pub is committed in a reviewed commit;
#   - the private key file goes to offline storage and is deleted here.
# This key is separate from the updater key.

set -euo pipefail
umask 077

DIR="${1:-}"
[[ -n "$DIR" ]] || { echo "usage: $0 <dir outside the repo>" >&2; exit 2; }
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
mkdir -p "$DIR"
DIR="$(cd "$DIR" && pwd)"
case "$DIR/" in
  "$ROOT"/*) echo "refusing: $DIR is inside the repository" >&2; exit 2 ;;
esac
KEY="$DIR/aftersight-model-manifest.key"
[[ ! -e "$KEY" ]] || { echo "refusing: $KEY exists" >&2; exit 2; }
command -v openssl >/dev/null || { echo "openssl 3 is required" >&2; exit 2; }

openssl genpkey -algorithm ed25519 -out "$KEY"
chmod 600 "$KEY"
# The last 32 bytes of the DER SubjectPublicKeyInfo are the raw key.
openssl pkey -in "$KEY" -pubout -outform DER | tail -c 32 | xxd -p -c 64 > "$ROOT/models/manifest.pub"

cat <<MSG

Done.
  private key: $KEY   (mode 600)
  public key:  models/manifest.pub   ($(cat "$ROOT/models/manifest.pub"))

Next:
  1. gh secret set MODEL_MANIFEST_SIGNING_KEY --env release < "$KEY"
  2. Commit models/manifest.pub in a commit a second maintainer reviews.
  3. Run the "Sign model manifest" workflow and commit models/manifest.json.sig.
  4. Copy $KEY to offline storage (two places), then delete it here.
MSG
