#!/bin/sh
# run-x11.sh BIN TEST [VAR=VALUE...]: run one live test (tests/live_linux.rs) on
# an X11 desktop of its own: Xvfb :7 with openbox, a private D-Bus session and
# accessibility bus. Needs Xvfb, openbox, dbus-daemon (dbus-run-session) and
# at-spi2-core. Switch windows for item 7 from another shell with
#   DISPLAY=:7 xdotool search --onlyvisible --name '^Switch A$' windowactivate
bin=$1; filter=$2; shift 2
# shellcheck disable=SC2163 # each argument is VAR=VALUE
for kv in "$@"; do export "$kv"; done
unset WAYLAND_DISPLAY
# No Wayland socket, as in a real X11 session (GTK would try wayland-0).
export GDK_BACKEND=x11
export XDG_SESSION_TYPE=x11 XDG_CURRENT_DESKTOP=openbox DISPLAY=:7 TMPDIR=/var/tmp \
  RUST_BACKTRACE=1 AFTERSIGHT_LIVE_BACKEND=x11
# shellcheck disable=SC2016 # the inner script expands in the new session
exec dbus-run-session -- sh -c '
  Xvfb :7 -screen 0 1280x800x24 -nolisten tcp >/var/tmp/xvfb.log 2>&1 & xpid=$!
  sleep 1; openbox >/dev/null 2>&1 & opid=$!
  # This bus cannot spawn the accessibility bus or registry itself.
  /usr/libexec/at-spi-bus-launcher --launch-immediately >/dev/null 2>&1 & apid=$!
  sleep 2
  /usr/libexec/at-spi2-registryd >/dev/null 2>&1 & rpid=$!
  sleep 1
  gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled "<true>" >/dev/null
  "$0" --ignored --exact "$1" --test-threads=1 --nocapture; rc=$?
  kill $rpid $apid $opid $xpid; exit $rc' "$bin" "$filter"
