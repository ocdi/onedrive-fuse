"""Run with /usr/bin/python3 -B nautilus/test_status.py. No display required."""
import json
import os
import socket
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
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

    def is_directory(self):
        return False

    def get_location(self):
        return Gio.File.new_for_path(self.path)

    def add_emblem(self, emblem):
        self.emblems.append(emblem)

    def add_string_attribute(self, key, value):
        self.attributes[key] = value

    def invalidate_extension_info(self):
        self.invalidations += 1


class StatusTests(unittest.TestCase):
    def test_mixed_directory_selection_requires_all_directories_online(self):
        provider = status.OneDriveStatus()
        mount = ("1", "0:1")
        files = [File("/Work/a/cloud"), File("/Work/b/conflict")]
        for folder, name, state, offline in (("a", "cloud", "online", True),
                                             ("b", "conflict", "conflict", False)):
            hints = dict(directory="/" + folder, local=False, offline=offline)
            provider.cache["/Work/" + folder] = (mount, 1, {name: state}, hints)
        for selection in (files, files[::-1]):
            self.assertFalse(provider.get_file_items(selection))
        provider.cache["/Work/a"][3]["offline"] = False
        items = provider.get_file_items(files)[0].props.menu.get_items()
        self.assertIn("Always keep on this device", [item.props.label for item in items])

    def test_only_cloud_and_shortcut_emblems_change_during_outage(self):
        provider = status.OneDriveStatus()
        badges = {"cloud": "online", "pin": "pinned", "part": "partial",
                  "edit": "pending", "copy": "cached", "problem": "conflict"}
        files = {name: File("/Work/" + name) for name in [*badges, "link"]}
        hints = dict(offline=False, local=False, directory="/",
                     shortcuts={"links": {"link": {"owner": "Alex"}}})
        mount = ("1", "0:1")
        provider.cache["/Work"] = (mount, 1, badges, hints)
        with patch.object(GLib, "timeout_add", return_value=1):
            for file in files.values():
                provider.update_file_info(file)
            for revision, offline in [(2, True), (3, False)]:
                provider.inflight.add("/Work")
                provider._finish("/Work", (mount, revision, badges, dict(hints, offline=offline)))
                for name, file in files.items():
                    if name not in ("cloud", "link"):
                        self.assertEqual(file.invalidations, 0)
                        continue
                    self.assertEqual(file.invalidations, revision - 1)
                    file.emblems.clear()
                    provider.update_file_info(file)
                    cloud = "onedrive-fuse-cloud-offline" if offline else "onedrive-fuse-cloud"
                    self.assertEqual(file.emblems, [cloud, status.INCOMING] if name == "link" else [cloud])
                    self.assertIn("Unavailable offline" if offline else "Needs download",
                                  file.attributes[status.ATTRIBUTE])
                rows = provider.get_models([files["link"]])[0].props.model
                self.assertEqual(list(rows)[-1].props.value, "Unavailable offline" if offline else "Online only")

    def test_share_dialog_is_single_selection_online_and_opt_in(self):
        provider = status.OneDriveStatus()
        mount = ("1", "0:1")
        hints = dict(directory="/", sharing=True, local=False, offline=False)
        provider.cache["/Work"] = (mount, 1, {"edit": "pending"}, hints)

        def menu(*names):
            items = provider.get_file_items([File("/Work/" + n) for n in names])
            return {i.props.label: i for i in items[0].props.menu.get_items()} if items else {}

        self.assertNotIn("Share…", menu("a", "b"))
        self.assertNotIn("Share…", menu("edit"))
        self.assertNotIn("Share…", menu(".Trash-123"))
        for opts in [dict(offline=True), dict(sharing=False)]:
            with patch.dict(hints, opts):
                self.assertNotIn("Share…", menu("a"))
        with patch.object(status, "read_mounts", side_effect=lambda done: done({"/Work": mount})), \
                patch.object(status, "review_selection") as launch:
            menu("a")["Share…"].activate()
            self.assertEqual(launch.call_args.args[:2], ("0:1", ["/a"]))
            self.assertTrue(launch.call_args.kwargs["sharing"])

    def test_repin_distinguishes_running_from_incomplete(self):
        mount = ("1", "0:1")
        reply = dict(done=0, skipped=0, bytes=0, running=1)
        with patch.object(status, "read_mounts", side_effect=lambda done: done({"/Work": mount})), \
                patch.object(status, "exchange", side_effect=lambda *a: a[3](json.dumps(reply))), \
                patch.object(status, "notify") as note:
            def message():
                status.activate(None, "pin", mount, [("/Work/tree", "/tree")])
                return note.call_args.args[1]

            text = message()
            self.assertIn("Already downloading", text)
            route = "Manage profiles → Sync status…"
            self.assertIn(route, text)
            self.assertNotIn("incomplete", text)
            self.assertNotIn("Pinned 0", text)
            reply.update(running=0, busy=1)
            self.assertIn("not started", message())
            reply.update(busy=0, skipped=1)
            text = message()
            self.assertIn("incomplete", text)
            self.assertIn(route, text)
            reply.update(running=1)
            self.assertEqual(message().count(route), 1)

    def test_bin_shortcut_works_in_an_empty_folder_and_rechecks_the_mount(self):
        provider = status.OneDriveStatus()
        folder = File("/Work")
        mount = ("1", "0:1")
        table = {"/Work": mount}
        url = "https://onedrive.live.com/recycle"
        hints = dict(directory="/", local=False, offline=False, recycle_bin=url)
        with patch.object(provider, "_schedule") as schedule:
            self.assertFalse(provider.get_background_items(folder))
            schedule.assert_called_once()
        provider.waiting.clear()
        provider.inflight.add("/Work")
        with patch.object(GLib, "timeout_add", return_value=1):
            provider._finish("/Work", (mount, 1, {}, hints))
        background = provider.get_background_items(folder)[0].props.menu.get_items()
        self.assertEqual([i.props.label for i in background], ["View Recycle Bin"])
        items = provider.get_file_items([File("/Work/file")])[0].props.menu.get_items()
        self.assertIn("View Recycle Bin", [i.props.label for i in items])
        with patch.object(status, "read_mounts", side_effect=lambda done: done(table)), \
                patch.object(status, "open_online") as launch, patch.object(status, "notify"):
            background[0].activate()
            self.assertEqual(launch.call_args.args[0], url)
            table.clear()
            background[0].activate()
            launch.assert_called_once()
        for change in [dict(offline=True), dict(local=True), dict(recycle_bin=None),
                       dict(shortcuts={"inside": {"writable": True}})]:
            with patch.dict(hints, change):
                self.assertFalse(provider.get_background_items(folder))

    def test_shortcut_and_contents_have_online_and_incoming_icons_and_properties(self):
        provider = status.OneDriveStatus()
        self.assertNotEqual(status.INCOMING, status.PEOPLE)
        info = {"destination": "Research", "owner": "Alex"}
        for directory, name, shortcuts in [
            ("/Work", "Reports", {"links": {"Reports": info}}),
            ("/Work/Reports", "notes", {"inside": info}),
            ("/Work/.shared-dest/key/folder", "notes", {"inside": info}),
        ]:
            file = File(os.path.join(directory, name))
            hints = dict(directory="/", local=False, offline=False, shortcuts=shortcuts)
            provider.cache[directory] = (("1", "0:1"), 1, {}, hints)
            with patch.object(GLib, "timeout_add", return_value=1):
                provider.update_file_info(file)
            self.assertEqual(file.emblems, ["onedrive-fuse-cloud", status.INCOMING])
            self.assertIn("Shared with me · Read-only", file.attributes[status.ATTRIBUTE])
            self.assertFalse(provider.get_file_items([file]))
            rows = provider.get_models([file])[0].props.model
            self.assertEqual([r.props.value for r in rows],
                             ["Shared with me · Read-only", "Research", "Alex", "Online only"])

    def test_completed_incoming_download_updates_the_emblem_and_properties(self):
        provider = status.OneDriveStatus()
        file = File("/Work/Reports/clip.mp4")
        mount = ("1", "0:1")
        folder = "/Work/Reports"
        def response(version, cached, offline=False):
            hints = dict(directory="/Reports", offline=offline,
                         shortcuts=dict(inside=dict(writable=True), cached=cached))
            return status.decode(json.dumps([version, {}, hints]), mount, None)
        provider.cache[folder] = response(1, [])
        with patch.object(GLib, "timeout_add", return_value=1):
            provider.update_file_info(file)
            provider.inflight.add(folder)
            provider._finish(folder, response(2, ["clip.mp4"]))
            self.assertEqual(file.invalidations, 1)
            file.emblems.clear()
            provider.update_file_info(file)
            self.assertEqual(file.emblems, ["onedrive-fuse-downloaded", status.INCOMING])
            self.assertEqual(file.attributes[status.ATTRIBUTE], "Fully downloaded · Shared with me")
            rows = provider.get_models([file])[0].props.model
            self.assertEqual(list(rows)[-1].props.value, "Fully downloaded · Online access required")
            self.assertFalse(provider.get_file_items([file]))
            self.assertEqual(status.availability(response(3, ["clip.mp4"], True), "clip.mp4"), "unavailable")
            self.assertEqual(status.availability(response(4, []), "clip.mp4"), "online")

    def test_people_emblem_supplements_availability_and_conflicts(self):
        provider = status.OneDriveStatus()
        doc = File("/Work/report")
        current = (("1", "0:1"), 1, {"report": "cached"}, {"shared": ["report"]})
        provider.cache["/Work"] = current
        with patch.object(GLib, "timeout_add", return_value=1):
            provider.update_file_info(doc)
            self.assertEqual(doc.emblems, ["onedrive-fuse-downloaded", status.PEOPLE])
            self.assertEqual(doc.attributes[status.ATTRIBUTE], "Fully downloaded · Shared")
            self.assertEqual(provider.get_models([doc])[0].props.model.get_item(0).props.value, "Shared")
            current[2]["report"] = "conflict"
            doc.emblems.clear()
            provider.update_file_info(doc)
            self.assertEqual(doc.emblems, ["onedrive-fuse-warning", status.PEOPLE])
            provider.inflight.add("/Work")
            provider._finish("/Work", (*current[:3], {}))
            self.assertEqual(doc.invalidations, 1)
            self.assertFalse(provider.get_models([doc]))

    def test_writable_mount_does_not_promise_owner_permission(self):
        provider = status.OneDriveStatus()
        file = File("/Work/note")
        hints = dict(directory="/", shortcuts={"inside": {"writable": True}})
        provider.cache["/Work"] = (("1", "0:1"), 1, {}, hints)
        with patch.object(GLib, "timeout_add", return_value=1):
            provider.update_file_info(file)
        self.assertEqual(file.emblems, ["onedrive-fuse-cloud", status.INCOMING])
        self.assertIn("Shared with me · Online only", file.attributes[status.ATTRIBUTE])
        rows = provider.get_models([file])[0].props.model
        self.assertIn("Subject to owner permissions", [r.props.value for r in rows])
        self.assertFalse(provider.get_file_items([file]))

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
                request = ["/Work", expected]
                if expected is None or len(previous) == 4:
                    request.append(True)
                self.assertEqual(json.loads(client.recv(1024)), request)
                client.sendall(reply)
            while not results:
                GLib.MainContext.default().iteration(True)
            return results[0]

        previous = exchange((("2", device), 7, {}), None, b'[1,{"item":"online"},{"pins":[]}]')
        self.assertEqual(previous[2], {"item": "online"})
        self.assertIs(exchange(previous, 1, b"[1,null]"), previous)
        self.assertEqual(exchange(previous, 1, b"invalid"), (mount, None, {}))

    def test_menu_only_on_one_owned_mount_and_explicit_unpin(self):
        provider = status.OneDriveStatus()
        hints = dict(directory="/docs", local=False, offline=False, pins=["pin"])
        provider.cache["/Work/docs"] = (("1", "0:1"), 1,
                                        {"build": "local", "a": "conflict", "sheet": "locked"}, hints)
        provider.cache["/Personal"] = (("2", "0:2"), 1, {}, hints)

        def menu(*names):
            items = provider.get_file_items([File(os.path.join("/Work/docs", n)) for n in names])
            if not items:
                return {}
            self.assertEqual(items[0].props.label, "OneDrive")
            return {i.props.label: i for i in items[0].props.menu.get_items()}

        for names in [[], ["build"], ["/elsewhere"], ["a", "/Personal/file"]]:
            self.assertFalse(menu(*names))
        line = "─" * 20
        self.assertEqual(list(menu("file")), ["Always keep on this device", "Free up space", line, "View online"])
        self.assertFalse(menu("file")[line].props.sensitive)
        self.assertIn("Unpin", menu("pin"))
        self.assertNotIn("Free up space", menu("pin"))
        with patch.dict(hints, retry_pins=["pin"], protected_by_pin=True):
            self.assertNotIn("Always keep on this device", menu("pin"))
            self.assertIn("Unpin", menu("pin"))
            self.assertNotIn("Free up space", menu("file"))
        with patch.dict(provider.cache["/Work/docs"][2], {"pin": "downloading"}):
            self.assertNotIn("Always keep on this device", menu("pin"))
            self.assertIn("Unpin", menu("pin"))
        self.assertEqual(list(menu("a")), ["Resolve conflicts…", line, "View online"])
        self.assertEqual(list(menu("sheet")), ["View online"])
        self.assertNotIn("View online", menu("a", "pin"))
        with patch.object(status, "activate") as act:
            menu("a", "pin")["Resolve conflicts…"].activate()
            self.assertEqual(act.call_args.args[1:], ("review", ("1", "0:1"), [("/Work/docs/a", "/docs/a")]))
            with patch.dict(hints, retry_pins=["pin"]):
                menu("file", "pin")["Always keep on this device"].activate()
                self.assertEqual(act.call_args.args[-1], [("/Work/docs/file", "/docs/file")])
                menu("file", "pin")["Free up space"].activate()
                self.assertEqual(act.call_args.args[-1], [("/Work/docs/file", "/docs/file")])
        hints["inherited"] = True
        self.assertNotIn("Unpin", menu("file"))
        self.assertNotIn("Free up space", menu("file"))
        hints["offline"] = True
        self.assertEqual(list(menu("pin")), ["Unpin"])
        self.assertFalse(menu("file"))

    def test_pinned_folder_menu_distinguishes_parent_and_direct_pins(self):
        provider = status.OneDriveStatus()
        hints = dict(directory="/docs", local=False, offline=False, inherited=True,
                     pins=["direct", "partial"])
        badges = {"direct": "pinned", "child": "pinned", "partial": "partial"}
        provider.cache["/Work/docs"] = (("1", "0:1"), 1, badges, hints)

        def menu(*names):
            folders = [File("/Work/docs/" + name) for name in names]
            for folder in folders:
                folder.is_directory = lambda: True
            roots = provider.get_file_items(folders)
            return {i.props.label: i for root in roots for i in root.props.menu.get_items()}

        self.assertNotIn("Always keep on this device", menu("direct"))
        self.assertIn("Unpin", menu("direct"))
        self.assertNotIn("Always keep on this device", menu("child"))
        self.assertNotIn("Unpin", menu("child"))
        items = menu("direct", "child", "partial")
        with patch.object(status, "read_mounts", side_effect=lambda done: done({"/Work": ("1", "0:1")})), \
                patch.object(status, "read_status", side_effect=lambda m, p, old, done: done(old)), \
                patch.object(status, "exchange") as send, patch.object(status, "notify") as note:
            for label, name in [("Refresh offline copy", "direct"), ("Pin separately", "child"),
                                ("Always keep on this device", "partial")]:
                items[label].activate()
                self.assertEqual(send.call_args.args[:3], (
                    "actions", ("1", "0:1"), ["pin", ["/docs/" + name]]))
                send.call_args.args[3](b'{"done":1,"bytes":1,"skipped":0}')
                self.assertIn("Refreshed" if name == "direct" else "Pinned", note.call_args.args[1])
        with patch.object(status, "exchange") as send, patch.object(status, "notify") as note:
            for label in ["Refresh offline copy", "Pin separately"]:
                items[label].activate()
                self.assertEqual(send.call_args.args[:3], ("status", ("1", "0:1"), ["/docs", 1, True]))
                send.call_args.args[3](b'[2,{"direct":"pinned","child":"pinned"},{"pins":[]}]')
                self.assertIn("Select the folders again", note.call_args.args[1])
            self.assertEqual(send.call_count, 2)
        hints["offline"] = True
        self.assertEqual(list(menu("direct", "child")), ["Unpin"])

    def test_search_rules_only_apply_to_one_folder_in_selected_mode(self):
        provider = status.OneDriveStatus()
        mount = ("1", "0:1")
        hints = dict(directory="/", local=False, offline=True)
        provider.cache["/Work"] = (mount, 1, {"docs": "online", "file": "cached"}, hints)
        folder = File("/Work/docs")
        folder.is_directory = lambda: True

        def menu(*files):
            return {item.props.label: item for root in provider.get_file_items(files)
                    for item in root.props.menu.get_items()}

        self.assertFalse(menu(folder))
        hints["search_exclusions"] = []
        provider.cache["/Work"][2]["docs"] = "pending"
        hints["search_folders"] = []
        self.assertFalse(menu(folder))
        hints["search_folders"] = ["docs"]  # confirmed folder with pending children
        self.assertFalse(menu(File("/Work/file")))
        self.assertFalse(menu(folder, File("/Work/file")))
        with patch.object(status, "read_mounts", side_effect=lambda done: done({"/Work": mount})), \
                patch.object(status, "exchange") as send, patch.object(status, "notify") as note:
            for name, action in [("Exclude from search indexing", "excludeindex"),
                                 ("Remove search exclusion", "removeexclusion")]:
                menu(folder)[name].activate()
                self.assertEqual(send.call_args.args[:3], ("actions", mount, [action, ["/docs"]]))
                send.call_args.args[3](b'{"done":1,"skipped":0,"bytes":0}')
                self.assertIn("Search exclusion", note.call_args.args[1])
                hints["search_exclusions"] = ["docs"]
        hints.update(search_exclusions=[], search_inherited=True)
        items = menu(folder)
        self.assertEqual(list(items), ["Excluded from search by parent folder"])
        self.assertFalse(next(iter(items.values())).props.sensitive)

    def test_action_rechecks_mount_and_only_passes_relative_names(self):
        mount = ("1", "0:1")
        table = {"/Work": ("2", "0:1")}
        entries = [("/Work/é", "/é")]
        with patch.object(status, "read_mounts", side_effect=lambda done: done(table)), \
                patch.object(status, "exchange") as exchange, patch.object(status, "notify") as notice:
            status.activate(None, "free", mount, entries)
            exchange.assert_not_called()
            self.assertIn("Mount changed", notice.call_args.args[1])
            table["/Work"] = mount
            status.activate(None, "free", mount, entries)
            self.assertEqual(exchange.call_args.args[:3], ("actions", mount, ["free", ["/é"]]))
            exchange.call_args.args[3](b'{"done":1,"bytes":10,"skipped":2}')
            self.assertIn("Kept 2", notice.call_args.args[1])
            with patch.object(status, "review_selection") as review:
                status.activate(None, "review", mount, entries)
                self.assertEqual(review.call_args.args[:2], ("0:1", ["/é"]))

    def test_recycle_requires_a_single_writable_ordinary_folder(self):
        provider = status.OneDriveStatus()
        hints = dict(directory="/", local=False, offline=False, recycle_tree=True)
        badges = {}
        provider.cache["/Work"] = (("1", "0:1"), 1, badges, hints)
        folder = File("/Work/Folder")
        folder.is_directory = lambda: True

        def offered(*files):
            roots = provider.get_file_items(list(files))
            return any(item.props.label == "Recycle folder…" for root in roots
                       for item in root.props.menu.get_items())

        self.assertTrue(offered(folder))
        self.assertNotIn("GNOME Trash", status.recycle_message(folder.path))
        for name in [".Trash", ".Trash-1002"]:
            trash = File("/Work/" + name)
            self.assertFalse(offered(trash))
            trash.is_directory = lambda: True
            self.assertTrue(offered(trash))
            message = status.recycle_message(trash.path)
            self.assertIn("GNOME Trash", message)
            self.assertIn("OneDrive Recycle Bin", message)
            self.assertIn("added by others", message)
            with patch.dict(hints, directory="/" + name):
                child = File(trash.path + "/files")
                child.is_directory = lambda: True
                provider.cache[trash.path] = provider.cache["/Work"]
                self.assertFalse(offered(child))
        with patch.dict(hints, recycle_bin="https://onedrive.live.com/recycle"):
            items = provider.get_file_items([folder])[0].props.menu.get_items()
            self.assertEqual([i.props.label if i.props.sensitive else "|" for i in items],
                             ["Always keep on this device", "Free up space", "|",
                              "View online", "View Recycle Bin", "|", "Recycle folder…"])
        self.assertFalse(offered(File("/Work/file")))
        self.assertFalse(offered(folder, File("/Work/file")))
        for key, value in [("offline", True), ("recycle_tree", False), ("pins", ["Folder"]),
                           ("shortcuts", {"links": {"Folder": {"writable": True}}})]:
            with patch.dict(hints, {key: value}):
                self.assertFalse(offered(folder))
        for state in ("pending", "editing", "conflict", "local"):
            badges["Folder"] = state
            self.assertFalse(offered(folder))

    def test_recycle_requires_confirmation_and_rechecks_mount_after_dialog(self):
        mount = ("1", "0:1")
        table = {"/Work": mount}
        nonce = "A" * 32
        with patch.object(status, "exchange") as exchange, \
                patch.object(status, "confirm_recycle") as dialog, \
                patch.object(status, "read_mounts", side_effect=lambda done: done(table)), \
                patch.object(status, "notify"), patch.object(status, "reload_reviewed"):
            status.activate(None, "recycle", mount, [("/Work/Folder", "/Folder")])
            self.assertEqual(exchange.call_args.args[2], ["preparerecycle", ["/Folder"]])
            prepared = exchange.call_args.args[3]
            prepared(b'{"skipped":1}')
            dialog.assert_not_called()
            prepared(json.dumps({"ticket": nonce}))
            accepted = dialog.call_args.args[1]
            self.assertEqual(exchange.call_count, 1)
            table["/Work"] = ("2", "0:1")
            accepted()
            self.assertEqual(exchange.call_count, 1)
            table["/Work"] = mount
            accepted()
            self.assertEqual(exchange.call_args.args[2], ["recycle", ["/Folder", nonce]])

    def test_only_launch_microsoft_browser_addresses(self):
        with patch.object(Gio.AppInfo, "launch_default_for_uri_async") as launch, \
                patch.object(status, "notify"):
            for url in ["file:///etc/passwd", "https://onedrive.live.com@other.com/",
                        "https://evil.sharepoint.com.evil/", "https://onedrive.live.com\\@evil/"]:
                status.open_online(url, "test")
            launch.assert_not_called()
            status.open_online("https://team.sharepoint.com/sites/foo", "test")
            launch.assert_called_once()

    def test_updates_are_batched_and_only_changes_invalidate(self):
        provider = status.OneDriveStatus()
        self.assertEqual(provider.get_columns()[0].props.attribute, status.ATTRIBUTE)
        items = [File(f"/Work/{n}") for n in range(100)]
        with patch.object(GLib, "timeout_add", return_value=1) as timer:
            for item in items:
                provider.update_file_info(item)
            timer.assert_called_once_with(status.BATCH_MS, provider._begin)
            current = (("1", "0:1"), 1, {"0": "cached", "1": "conflict"})
            with patch.object(status, "refresh", side_effect=lambda old, done: done("/Work", current)) as refresh:
                provider._begin()
                self.assertEqual(refresh.call_args.args[0], {"/Work": None})
                self.assertEqual(sum(f.invalidations for f in items), 2)
                provider.update_file_info(items[1])
                self.assertEqual(items[1].emblems, ["onedrive-fuse-warning"])
                self.assertEqual(items[1].attributes[status.ATTRIBUTE], "Conflict")
                timer.assert_called_with(status.REFRESH_MS, provider._poll)
                provider._poll()
                self.assertEqual(sum(f.invalidations for f in items), 2)
                items[1].path = "/Elsewhere/1"
                current = None
                provider._poll()
            self.assertEqual(sum(f.invalidations for f in items), 3)
            self.assertFalse(provider.files)
            self.assertFalse(provider._poll())

    def test_new_tab_and_late_file_do_not_wait_for_periodic_poll(self):
        provider = status.OneDriveStatus()
        first, late, other = File("/A/one"), File("/A/two"), File("/B/new")
        with patch.object(GLib, "timeout_add", return_value=1) as timer, \
                patch.object(status, "refresh") as refresh:
            provider.update_file_info(first)
            provider._begin()
            provider.update_file_info(late)
            provider.update_file_info(other)
            provider._begin()
            self.assertEqual(refresh.call_count, 2)
            self.assertEqual(refresh.call_args.args[0], {"/B": None})
            mount = ("1", "0:1")
            provider._finish("/B", (mount, 1, {"new": "partial"}))
            self.assertEqual(other.invalidations, 1)
            self.assertEqual(first.invalidations, 0)
            old = (mount, 1, {"one": "cached"})
            provider._finish("/A", old)
            timer.assert_called_with(status.BATCH_MS, provider._begin)
            provider._begin()
            self.assertEqual(refresh.call_args.args[0], {"/A": old})
            provider._finish("/A", (mount, 2, {"one": "cached", "two": "online"}))
            self.assertEqual((first.invalidations, late.invalidations), (1, 1))
            provider.update_file_info(first)
            self.assertEqual(first.emblems, ["onedrive-fuse-downloaded"])
            self.assertFalse(provider.waiting)
            del first, late, other
            self.assertFalse(provider._poll())
            self.assertFalse(provider.cache)

    def test_refresh_delivers_fast_directory_before_slow_directory(self):
        callbacks = {}
        results = {}
        table = {"/Work": ("1", "0:1")}
        def hold(mount, path, previous, done):
            callbacks[path] = done
        with patch.object(status, "mount_table", return_value=table), \
                patch.object(status, "read_status", side_effect=hold):
            status.refresh({"/Work/slow": None, "/Work/fast": None}, results.__setitem__)
            while not callbacks:
                GLib.MainContext.default().iteration(True)
            self.assertEqual(set(callbacks), {"/slow", "/fast"})
            callbacks["/fast"]("ready")
            self.assertEqual(results, {"/Work/fast": "ready"})
            callbacks["/slow"]("later")

    def test_matching_emblems_are_available_for_installation(self):
        icons = Path(__file__).parent / "icons"
        for name, _ in [*status.STATES.values(), (status.PEOPLE, "Shared"),
                        (status.INCOMING, "Shared with me")]:
            if name.startswith("onedrive-fuse-"):
                svg = ET.parse(icons / f"{name}.svg").getroot()
                self.assertEqual(svg.get("viewBox"), "0 0 16 16")


if __name__ == "__main__":
    unittest.main()
