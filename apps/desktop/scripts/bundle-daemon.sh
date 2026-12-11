#!/usr/bin/env bash
# Builds aftersightd in release mode and places it where `tauri build` with
# tauri.release.conf.json expects the sidecar. Tauri copies it into
# Aftersight.app/Contents/MacOS/aftersightd, the path the LaunchAgent plist's
# BundleProgram names.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
root="$(cd "$here/../.." && pwd)"
profile="${AFTERSIGHT_DAEMON_PROFILE:-release}"
triple="$(rustc -vV | sed -n 's/^host: //p')"

flag=(--release)
dir=release
if [[ "$profile" == "debug" ]]; then
    flag=()
    dir=debug
fi

cargo build --locked --manifest-path "$root/Cargo.toml" -p aftersight-daemon --bin aftersightd ${flag[@]+"${flag[@]}"}
mkdir -p "$here/src-tauri/binaries"
install -m 0755 "$root/target/$dir/aftersightd" "$here/src-tauri/binaries/aftersightd-$triple"
echo "bundled aftersightd ($dir) for $triple"
