# Drives the mock logind, UPower and power-profiles services for
# scripts/linux/dbus-mock-check.sh: one change every few seconds, each
# printed with a DRIVE timestamp to line up with the probe output.

import sys, time, dbus
bus = dbus.SystemBus()
def obj(name, path): return bus.get_object(name, path)
L = 'org.freedesktop.login1'
mgr = obj(L, '/org/freedesktop/login1')
mock = dbus.Interface(mgr, 'org.freedesktop.DBus.Mock')
sess_path = mock.AddSession('c1', 'seat0', dbus.UInt32(1000), 'tester', True)
print('session', sess_path, flush=True)
sess = obj(L, sess_path)
sprops = dbus.Interface(sess, 'org.freedesktop.DBus.Properties')
SI = 'org.freedesktop.login1.Session'
U = 'org.freedesktop.UPower'
up = obj(U, '/org/freedesktop/UPower')
upmock = dbus.Interface(up, 'org.freedesktop.DBus.Mock')
# DisplayDevice: type 2 battery, present, 80 %, state 1 charging
upmock.SetupDisplayDevice(dbus.UInt32(2), dbus.UInt32(1), dbus.Double(80.0), dbus.Double(0), dbus.Double(0), dbus.Double(0), dbus.Int64(0), dbus.Int64(0), True, 'battery', dbus.UInt32(0))
upprops = dbus.Interface(up, 'org.freedesktop.DBus.Properties')
dd = dbus.Interface(obj(U, '/org/freedesktop/UPower/devices/DisplayDevice'), 'org.freedesktop.DBus.Properties')
P = 'net.hadess.PowerProfiles'
pp = dbus.Interface(obj(P, '/net/hadess/PowerProfiles'), 'org.freedesktop.DBus.Properties')
def mark(what): print('DRIVE', time.strftime('%H:%M:%S'), what, flush=True)
time.sleep(4)
mark('lock');          sprops.Set(SI, 'LockedHint', True); time.sleep(3)
mark('unlock');        sprops.Set(SI, 'LockedHint', False); time.sleep(3)
mark('switch away');   sprops.Set(SI, 'Active', False); time.sleep(3)
mark('switch back');   sprops.Set(SI, 'Active', True); time.sleep(3)
mark('battery 42');    upprops.Set(U, 'OnBattery', True); dd.Set(U + '.Device', 'Percentage', dbus.Double(42.0)); time.sleep(3)
mark('power-saver');   pp.Set(P, 'ActiveProfile', 'power-saver'); time.sleep(3)
mark('sleep');         dbus.Interface(mgr, 'org.freedesktop.DBus.Mock').EmitSignal('org.freedesktop.login1.Manager', 'PrepareForSleep', 'b', [True]); time.sleep(2)
mark('wake');          dbus.Interface(mgr, 'org.freedesktop.DBus.Mock').EmitSignal('org.freedesktop.login1.Manager', 'PrepareForSleep', 'b', [False]); time.sleep(2)
mark('remote');        sprops.Set(SI, 'Remote', True); sprops.Set(SI, 'RemoteHost', '10.0.0.9'); time.sleep(3)
mark('done')
