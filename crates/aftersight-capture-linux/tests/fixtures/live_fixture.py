#!/usr/bin/env python3
"""The window the Linux live tests drive (tests/live_linux.rs).

A GTK 4 app, so it registers on the accessibility bus like the apps users
run. One window, built from the arguments:

  --app-id ID       application id; also the program name AT-SPI reports
  --title TEXT      window title
  --size WxH        default 900x600
  --color RRGGBB    fill the window with one solid colour (no text)
  --password VALUE  a focused password entry holding VALUE, under a label
  --image LINE      draw LINE as pixels only (repeatable): no accessible text
  --text LINE       an ordinary label (repeatable)
  --clock           a label that shows the time, updated twice a second
  --undecorated     no title bar (so an image-only window has no text at all)

Prints "READY <pid>" on stdout once the window is mapped. Test-only: it
never reads input beyond what GTK does for its own widgets.
"""

import argparse
import os
import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402


def parse():
    p = argparse.ArgumentParser()
    p.add_argument("--app-id", default="com.aftersight.LiveFixture")
    p.add_argument("--title", default="Aftersight live fixture")
    p.add_argument("--size", default="900x600")
    p.add_argument("--color")
    p.add_argument("--password")
    p.add_argument("--image", action="append", default=[])
    p.add_argument("--text", action="append", default=[])
    p.add_argument("--clock", action="store_true")
    p.add_argument("--undecorated", action="store_true")
    return p.parse_args()


def main():
    args = parse()
    GLib.set_prgname(args.app_id)
    GLib.set_application_name(args.title)
    width, height = (int(v) for v in args.size.split("x"))
    # A fixture is never a single instance: each run is its own window.
    app = Gtk.Application(application_id=args.app_id, flags=Gio.ApplicationFlags.NON_UNIQUE)

    def activate(app):
        win = Gtk.ApplicationWindow(application=app, title=args.title)
        win.set_default_size(width, height)
        if args.undecorated:
            win.set_decorated(False)
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
        box.set_hexpand(True)
        box.set_vexpand(True)
        focus = None
        if args.color:
            css = Gtk.CssProvider()
            css.load_from_string(
                "window, .fill { background: #%s; background-image: none; }" % args.color
            )
            Gtk.StyleContext.add_provider_for_display(
                win.get_display(), css, Gtk.STYLE_PROVIDER_PRIORITY_USER
            )
            fill = Gtk.Box()
            fill.add_css_class("fill")
            fill.set_hexpand(True)
            fill.set_vexpand(True)
            box.append(fill)
        for line in args.text:
            label = Gtk.Label(label=line)
            label.set_xalign(0)
            box.append(label)
        if args.clock:
            clock = Gtk.Label(label="")

            def tick():
                clock.set_label(GLib.DateTime.new_now_local().format("%H:%M:%S.%f")[:12])
                return True

            tick()
            GLib.timeout_add(500, tick)
            box.append(clock)
        if args.password is not None:
            box.append(Gtk.Label(label="Fixture login"))
            entry = Gtk.PasswordEntry()
            entry.set_text(args.password)
            box.append(entry)
            focus = entry
        if args.image:
            lines = list(args.image)
            area = Gtk.DrawingArea()
            area.set_hexpand(True)
            area.set_vexpand(True)

            def draw(_area, cr, w, h, _data=None):
                cr.set_source_rgb(1, 1, 1)
                cr.paint()
                cr.set_source_rgb(0, 0, 0)
                cr.select_font_face("DejaVu Sans Mono")
                cr.set_font_size(30)
                for index, text in enumerate(lines):
                    cr.move_to(30, 70 + index * 70)
                    cr.show_text(text)

            area.set_draw_func(draw)
            box.append(area)
        win.set_child(box)

        def mapped(_widget):
            if focus is not None:
                focus.grab_focus()
            print("READY %d" % os.getpid(), flush=True)

        win.connect("map", mapped)
        win.present()

    app.connect("activate", activate)
    return app.run([sys.argv[0]])


if __name__ == "__main__":
    sys.exit(main())
