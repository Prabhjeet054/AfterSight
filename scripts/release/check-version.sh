#!/usr/bin/env bash
# Every version in the repo matches the release, and CHANGELOG.md has its section.
#
#   scripts/release/check-version.sh 0.1.0      (or v0.1.0, or $GITHUB_REF_NAME)

set -euo pipefail
want="${1:?usage: $0 <version>}"
want="${want#v}"
root="$(cd "$(dirname "$0")/../.." && pwd)"
failed=0
check() {
  local what="$1" got="$2"
  if [[ "$got" == "$want" ]]; then
    printf '  ok    %-44s %s\n' "$what" "$got"
  else
    printf '  FAIL  %-44s %s (want %s)\n' "$what" "${got:-missing}" "$want"
    failed=1
  fi
}
json() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$1"; }
toml() { sed -n "/^\[$2\]/,/^\[/s/^version = \"\(.*\)\"/\1/p" "$1" | head -1; }

[[ "$want" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || { echo "not semver: $want" >&2; exit 2; }
echo "release $want"
check "Cargo.toml [workspace.package]" "$(toml "$root/Cargo.toml" workspace.package)"
check "apps/desktop/src-tauri/Cargo.toml" "$(toml "$root/apps/desktop/src-tauri/Cargo.toml" package)"
check "apps/desktop/src-tauri/tauri.conf.json" "$(json "$root/apps/desktop/src-tauri/tauri.conf.json")"
check "apps/desktop/package.json" "$(json "$root/apps/desktop/package.json")"
check "packages/client-ts/package.json" "$(json "$root/packages/client-ts/package.json")"
for crate in aftersight-daemon aftersight-cli aftersight-desktop; do
  lock="$root/Cargo.lock"
  [[ "$crate" == aftersight-desktop ]] && lock="$root/apps/desktop/src-tauri/Cargo.lock"
  check "Cargo.lock $crate" "$(awk -v n="$crate" '$0=="name = \""n"\"" {getline; gsub(/version = |"/,""); print; exit}' "$lock")"
done
if grep -q "^## \[$want\]" "$root/CHANGELOG.md" 2>/dev/null; then
  printf '  ok    %-44s %s\n' "CHANGELOG.md section" "$want"
else
  printf '  FAIL  %-44s %s\n' "CHANGELOG.md section" "no '## [$want]' heading"
  failed=1
fi
exit "$failed"
