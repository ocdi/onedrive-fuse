"""Run with /usr/bin/python3 -B nautilus/test_status.py. No display required."""
import json
import os
import socket
import unittest
from unittest.mock import patch

import onedrive_fuse as status
from gi.repository import Gio, GLib, GObject


class File(GObject.GObject):
    def __init__(self, path):
        super().__init__()
        self.path = path
        self.invalidations = 0
        self.emblems = []
        self.attributes = {}

    def get_uri_scheme(self):
        return "file"

    def get_location(self):
        return Gio.File.new_for_path(self.path)

    def add_emblem(self, emblem):
        self.emblems.append(emblem)

    def add_string_attribute(self, key, value):
        self.attributes[key] = value

    def invalidate_extension_info(self):
        self.invalidations += 1


class StatusTests(unittest.TestCase):
    def test_mount_boundaries_and_owner(self):
        uid = os.getuid()
        driver = f" - fuse onedrive-fuse rw,user_id={uid},default_permissions"
        table = status.mount_table([
            r"10 1 0:3 / /My\040Drive rw" + driver,
            r"11 1 0:4 / /My\040Drive/Other rw - ext4 /dev/test rw",
            "12 1 0:5 / /Work rw" + driver,
            "13 1 0:6 / /Private rw" + driver.replace(f"={uid}", f"={uid+1}"),
            "14 1 0:7 /a /Bind rw" + driver,
        ])
        self.assertEqual(status.locate(table, "/My Drive/A"), (("10", "0:3"), "/A"))
        self.assertEqual(status.locate(table, "/Work"), (("12", "0:5"), "/"))
        for path in ["/My Drive/Other/Sub", "/My Drive2", "/Private", "/Bind", "//"]:
            self.assertIsNone(status.locate(table, path))

    def test_async_socket_reuses_revision_only_on_same_mount(self):
        device = f"test:{os.getpid()}"
        mount = ("1", device)
        server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.addCleanup(server.close)
        server.bind(f"\0onedrive-fuse.status.v1.{os.getuid()}.{device}")
        server.listen()
        server.settimeout(1)

        def exchange(previous, expected, reply):
            results = []
            status.read_status(mount, "/Work", previous, results.append)
            self.assertFalse(results)
            with server.accept()[0] as client:
                self.assertEqual(json.loads(client.recv(1024)), ["/Work", expected])
                client.sendall(reply)
            while not results:
                GLib.MainContext.default().iteration(True)
            return results[0]

        previous = exchange((("2", device), 7, {}), None, b'[1,{"item":"online"}]')
        self.assertEqual(previous[2], {"item": "online"})
        self.assertIs(exchange(previous, 1, b"[1,null]"), previous)
        self.assertEqual(exchange(previous, 1, b"invalid"), (mount, None, {}))

    def test_updates_are_batched_and_only_changes_invalidate(self):
        provider = status.OneDriveStatus()
        self.assertEqual(provider.get_columns()[0].props.attribute, status.ATTRIBUTE)
        items = [File(f"/Work/{n}") for n in range(100)]
        with patch.object(provider, "_schedule") as schedule:
            for item in items:
                provider.update_file_info(item)
            current = {"/Work": (("1", "0:1"), 1, {"0": "cached", "1": "conflict"})}
            with patch.object(status, "refresh", side_effect=lambda old, done: done(current)) as refresh:
                provider._begin()
                self.assertEqual(refresh.call_args.args[0], {"/Work": None})
            self.assertEqual(sum(f.invalidations for f in items), 2)
            provider.update_file_info(items[1])
            self.assertEqual(items[1].emblems, ["dialog-warning-symbolic"])
            self.assertEqual(items[1].attributes[status.ATTRIBUTE], "Conflict")
            provider._finish(current, current)
            self.assertEqual(sum(f.invalidations for f in items), 2)
            items[1].path = "/Elsewhere/1"
            provider._finish(current, {})
            self.assertEqual(sum(f.invalidations for f in items), 3)
            self.assertFalse(provider.files)
            schedule.assert_called_with(2000)


if __name__ == "__main__":
    unittest.main()
