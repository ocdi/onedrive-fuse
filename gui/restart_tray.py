"""Reload only the running copy updated by update.sh, via the session bus."""

import os
from pathlib import Path
import subprocess
import sys
import time

try:
    import gi
    from gi.repository import Gio, GLib
except ImportError:
    sys.exit("Automatic tray restart requires Python GObject bindings (python3-gi).")


APP = "io.github.ocdi.OneDriveFuse"
BUS = "org.freedesktop.DBus"


def restart(target, helper, installed):
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)

    def call(dest, path, interface, method, args):
        return bus.call_sync(
            dest, path, interface, method, args, None,
            Gio.DBusCallFlags.NO_AUTO_START, 3000, None,
        ).unpack()

    def query(method, name):
        return call(BUS, "/org/freedesktop/DBus", BUS, method, GLib.Variant("(s)", (name,)))[0]

    def owner():
        # The tray can exit between two bus calls, so use one lookup.
        try:
            return query("GetNameOwner", APP)
        except GLib.Error as error:
            if error.matches(Gio.dbus_error_quark(), Gio.DBusError.NAME_HAS_NO_OWNER):
                return None
            raise

    previous = owner()
    if not previous:
        print("Tray left stopped.")
        return
    pid = query("GetConnectionUnixProcessID", previous)
    # Cargo and atomic installs unlink the old executable while it is running.
    running = Path(os.readlink(f"/proc/{pid}/exe").removesuffix(" (deleted)"))
    if running in (target / mode / helper.name for mode in ("debug", "release")):
        binary = helper
    elif running in installed:
        binary = running
    else:
        print("The running tray belongs to another installation. Left it running.")
        return
    # Check the new process can open the display before asking the old one
    # to quit. SSH shells can share the user's session bus without a display.
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk, Gdk
    if not os.access(binary, os.X_OK) or not Gtk.init_check() or Gdk.Display.get_default() is None:
        raise RuntimeError("A working desktop session and updated tray are required.")

    def actions(method, args=None):
        return call(previous, "/io/github/ocdi/OneDriveFuse", "org.gtk.Actions", method, args)

    if "quit-for-update" in actions("List")[0]:
        actions("Activate", GLib.Variant("(sava{sv})", ("quit-for-update", [], {})))
    else:
        # Older trays expose only the normal Quit tray menu item. Address
        # its unique owner and verify it belongs to the same process.
        menu = query("GetNameOwner", f"org.kde.StatusNotifierItem-{pid}-1")
        if query("GetConnectionUnixProcessID", menu) != pid:
            raise RuntimeError("Unexpected tray menu owner.")

        def menu_call(method, args):
            return call(menu, "/MenuBar", "com.canonical.dbusmenu", method, args)

        _, (_, _, items) = menu_call("GetLayout", GLib.Variant("(iias)", (0, 1, ["label"])))
        quit_ids = [key for key, props, _ in items if props.get("label") == "Quit tray"]
        if len(quit_ids) != 1:
            raise RuntimeError("Cannot identify Quit tray.")
        menu_call("Event", GLib.Variant("(isvu)", (quit_ids[0], "clicked", GLib.Variant("i", 0), 0)))

    deadline = time.monotonic() + 5
    while owner() == previous:
        if time.monotonic() >= deadline:
            raise RuntimeError("Tray is busy. Finish any open dialogs first.")
        time.sleep(0.1)
    if owner():
        print("Another tray is already running.")
        return
    child = subprocess.Popen(
        [binary], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL, start_new_session=True, cwd=Path.home(),
    )
    deadline = time.monotonic() + 10
    while not owner():
        if child.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError(f"Could not confirm startup of {binary}.")
        time.sleep(0.1)
    print(f"Restarted the tray: {binary}")


if __name__ == "__main__":
    try:
        restart(Path(sys.argv[1]), Path(sys.argv[2]), list(map(Path, sys.argv[3:])))
    except (GLib.Error, OSError, RuntimeError, ImportError, ValueError) as error:
        sys.exit(str(error))
