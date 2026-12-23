#!/bin/sh
# Mock-bus check of the Linux session and power code (docs/testing/linux-platform.md).
#
# Starts a private system bus with python-dbusmock's logind, UPower and
# power-profiles-daemon, then runs `linux_probe watch` as uid 1000 while
# scripts/linux/dbus-mock-drive.py locks, unlocks, switches user, unplugs,
# picks power-saver, suspends, resumes and marks the session remote.
#
# Run as root in a disposable Linux container (it starts its own dbus-daemon),
# with the repository at $REPO (default /src), a user `tester` with uid 1000,
# and packages: dbus, python3-dbusmock, python3-dbus.
#   cargo build -p aftersight-platform --example linux_probe
#   PROBE=target/debug/examples/linux_probe sh scripts/linux/dbus-mock-check.sh
set -e
REPO=${REPO:-/src}
PROBE=${PROBE:-$REPO/target/debug/examples/linux_probe}
mkdir -p /run/dbus
dbus-daemon --config-file="$REPO/scripts/linux/dbus-mock-system.conf" --fork
sleep 0.5
python3 -m dbusmock --system --template logind >/tmp/logind.log 2>&1 &
python3 -m dbusmock --system --template upower >/tmp/upower.log 2>&1 &
python3 -m dbusmock --system --template power_profiles_daemon >/tmp/ppd.log 2>&1 &
sleep 2
cp "$PROBE" /tmp/linux_probe && chmod 755 /tmp/linux_probe
python3 "$REPO/scripts/linux/dbus-mock-drive.py" >/tmp/drive.log 2>&1 &
DRIVER=$!
sleep 1
su tester -c "env XDG_SESSION_ID=c1 /tmp/linux_probe watch 36" >/tmp/probe.log 2>&1 || true
wait $DRIVER || true
cat /tmp/drive.log
echo ----
cat /tmp/probe.log
