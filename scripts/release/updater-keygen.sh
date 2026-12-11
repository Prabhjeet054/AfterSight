#!/usr/bin/env bash
# One-time (and rotation) generation of the updater's Ed25519 key pair.
# Run it on a maintainer's machine, not in CI. See docs/SECURITY.md,
# "Update signing key".
#
#   scripts/release/updater-keygen.sh <dir outside the repo>
#
# It writes <dir>/aftersight-updater.key (private, password-protected) and
# <dir>/aftersight-updater.key.pub, then prints what to do with each:
#   - the private key and its password become the GitHub Actions secrets
#     TAURI_SIGNING_PRIVATE_KEY and TAURI_SIGNING_PRIVATE_KEY_PASSWORD;
#   - the public key goes into apps/desktop/src-tauri/tauri.conf.json
#     (plugins.updater.pubkey) in a reviewed commit;
#   - the private key file is then moved to offline storage, and the copy on
#     this machine is deleted.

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
KEY="$DIR/aftersight-updater.key"
[[ ! -e "$KEY" ]] || { echo "refusing: $KEY exists" >&2; exit 2; }

echo "You will be asked for a password. Use a long random one and store it in"
echo "your password manager; it becomes TAURI_SIGNING_PRIVATE_KEY_PASSWORD."
(cd "$ROOT/apps/desktop" && bunx tauri signer generate -w "$KEY")
chmod 600 "$KEY"

cat <<EOF

Done.
  private key: $KEY   (mode 600)
  public key:  $KEY.pub

Next:
  1. gh secret set TAURI_SIGNING_PRIVATE_KEY < "$KEY"
     gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD
  2. Put the contents of $KEY.pub in apps/desktop/src-tauri/tauri.conf.json
     at plugins.updater.pubkey, in a commit a second maintainer reviews.
  3. Copy $KEY to offline storage (two places), then delete it here.
EOF
