#!/bin/sh
# run-wayland.sh BIN TEST [VAR=VALUE...]: run one live test (tests/live_linux.rs)
# inside the user's running Wayland session, from any shell (SSH included).
# BIN is the built test binary:
#   cargo test -p aftersight-capture-linux --features capture --test live_linux --no-run
set -eu
bin=$1; filter=$2; shift 2
env_of() { systemctl --user show-environment | sed -n "s/^$1=//p"; }
extra=""
for kv in "$@"; do extra="$extra -E $kv"; done
# shellcheck disable=SC2086
exec systemd-run --user --quiet --wait --pipe --collect \
  -E WAYLAND_DISPLAY="$(env_of WAYLAND_DISPLAY)" -E DISPLAY="$(env_of DISPLAY)" \
  -E XDG_SESSION_TYPE=wayland -E XDG_CURRENT_DESKTOP="$(env_of XDG_CURRENT_DESKTOP)" \
  -E DBUS_SESSION_BUS_ADDRESS="$(env_of DBUS_SESSION_BUS_ADDRESS)" \
  -E TMPDIR=/var/tmp -E RUST_BACKTRACE=1 $extra \
  "$bin" --ignored --exact "$filter" --test-threads=1 --nocapture
