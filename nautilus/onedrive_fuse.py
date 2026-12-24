"""Optional Nautilus 4.x extension. Only the mount knows about Graph or SQLite."""
import json
import os
import re
import socket
import struct

import gi

try:
    gi.require_version("Nautilus", "4.1")
except ValueError:
    gi.require_version("Nautilus", "4.0")
from gi.repository import Gio, GLib, GObject, Nautilus


ATTRIBUTE = "onedrive_fuse_status"
BATCH_MS = 16
REFRESH_MS = 750
STATES = {
    "online": ("onedrive-fuse-cloud", "Needs download"),
    "cached": ("onedrive-fuse-downloaded", "Fully downloaded"),
    "empty": ("onedrive-fuse-downloaded", "Empty file"),
    "pinned": ("onedrive-fuse-pinned", "Pinned offline"),
    "partial": ("onedrive-fuse-partial", "Partially downloaded"),
    "some": ("onedrive-fuse-partial", "Some downloaded · rest unknown"),
    "unknown": ("onedrive-fuse-unknown", "Availability unknown"),
    "snapshot": ("onedrive-fuse-unknown", "Pinned snapshot · contents unknown"),
    "pending": ("onedrive-fuse-pending", "Pending sync"),
    "editing": ("document-edit-symbolic", "Editing"),
    "conflict": ("onedrive-fuse-warning", "Conflict"),
    "interrupted": ("onedrive-fuse-warning", "Interrupted edit"),
    "local": ("drive-harddisk-symbolic", "Local only"),
}


def mount_table(lines):
    """Keep unrelated mounts as boundaries, including nested bind mounts."""
    mounts = {}
    owner = f"user_id={os.getuid()}"
    for line in lines:
        fields, sep, driver = line.partition(" - ")
        parts = fields.split(" ")
        fs = driver.split()
        if not sep or len(parts) < 6 or len(fs) < 3:
            continue
        root = re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), parts[4])
        ours = (root not in mounts and parts[3] == "/" and
                fs[:2] == ["fuse", "onedrive-fuse"] and owner in fs[2].split(","))
        mounts[root] = (parts[0], parts[2]) if ours else None
    return mounts


def locate(mounts, directory):
    root = directory
    while root and root != "/":
        if root in mounts:
            if mounts[root]:
                return mounts[root], directory[len(root):] or "/"
            break
        parent = os.path.dirname(root)
        if parent == root:
            break
        root = parent
    return None


def decode(data, mount, previous):
    version, badges = json.loads(data)
    if badges is None and previous and previous[:2] == (mount, version):
        return previous
    if not isinstance(version, int) or not isinstance(badges, dict):
        raise ValueError("Unexpected status response")
    return mount, version, {k: v for k, v in badges.items()
                            if isinstance(v, str) and v in STATES}


def read_status(mount, path, previous, done):
    """Use the GLib loop: some Nautilus Python hosts hold the GIL between calls."""
    uid = os.getuid()
    revision = previous[1] if previous and previous[0] == mount else None
    missing = (mount, None, {})
    try:
        client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    except OSError:
        done(missing)
        return
    try:
        # Linux AF_UNIX connects immediately or returns EAGAIN if busy.
        client.setblocking(False)
        client.connect(f"\0onedrive-fuse.status.v1.{uid}.{mount[1]}")
        creds = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        if struct.unpack("iII", creds)[1] != uid:
            raise PermissionError("Unexpected mount owner")
        client.sendall(json.dumps([path, revision]).encode())
        client.shutdown(socket.SHUT_WR)
    except OSError:
        client.close()
        done(missing)
        return
    data = bytearray()

    def receive(_fd, _condition):
        try:
            chunk = client.recv(65536)
            if chunk:
                data.extend(chunk)
                if len(data) <= 8 * 1024 * 1024:
                    return GLib.SOURCE_CONTINUE
                raise ValueError("Oversized status response")
            result = decode(data, mount, previous)
        except BlockingIOError:
            return GLib.SOURCE_CONTINUE
        except (OSError, TypeError, ValueError, RecursionError):
            result = missing
        GLib.source_remove(timer)
        client.close()
        done(result)
        return GLib.SOURCE_REMOVE

    def expired():
        GLib.source_remove(watch)
        client.close()
        done(missing)
        return GLib.SOURCE_REMOVE

    watch = GLib.io_add_watch(client.fileno(), GLib.PRIORITY_DEFAULT,
                              GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, receive)
    timer = GLib.timeout_add(1000, expired)


def refresh(previous, done):
    """Read mountinfo once per batch. Deliver each directory independently."""
    pending = iter(previous)

    def loaded(file, response):
        try:
            _, data, _ = file.load_contents_finish(response)
            mounts = mount_table(data.decode("utf-8", "surrogateescape").split("\n"))
        except GLib.Error:
            mounts = {}

        def next_directory():
            for directory in pending:
                target = locate(mounts, directory)
                if target:
                    def received(status):
                        done(directory, status)
                        GLib.idle_add(next_directory, priority=GLib.PRIORITY_DEFAULT)

                    read_status(*target, previous[directory], received)
                    return GLib.SOURCE_REMOVE
                done(directory, None)
            return GLib.SOURCE_REMOVE

        # Bound the number of connections even for a recursive search.
        for _ in range(min(4, len(previous))):
            next_directory()

    Gio.File.new_for_path("/proc/self/mountinfo").load_contents_async(None, loaded)


class OneDriveStatus(GObject.GObject, Nautilus.InfoProvider, Nautilus.ColumnProvider):
    def __init__(self):
        super().__init__()
        self.files = {}
        self.cache = {}
        self.batch = None
        self.poll = None
        self.waiting = set()
        self.inflight = set()

    def get_columns(self):
        return [Nautilus.Column(
            name="OneDriveFuse::status", attribute=ATTRIBUTE, label="OneDrive",
            description="Local availability and pending OneDrive changes",
        )]

    def update_file_info(self, file):
        if file.get_uri_scheme() != "file":
            return
        path = file.get_location().get_path()
        if not path:
            return
        directory, name = os.path.split(path)
        if not name:
            return
        files = self.files.setdefault(directory, {})
        previous = files.get(name)
        first = previous is None or previous() != file
        files[name] = file.weak_ref()
        current = self.cache.get(directory)
        status = current and current[2].get(name)
        if status:
            emblem, label = STATES[status]
            file.add_emblem(emblem)
            file.add_string_attribute(ATTRIBUTE, label)
        if first:
            self.waiting.add(directory)
            self._schedule()

    def _schedule(self):
        if self.batch is None:
            self.batch = GLib.timeout_add(BATCH_MS, self._begin)

    def _begin(self):
        self.batch = None
        # A new tab never waits behind a periodic scan of other directories.
        ready = self.waiting - self.inflight
        self.waiting.difference_update(ready)
        self._request(ready)
        return GLib.SOURCE_REMOVE

    def _request(self, directories):
        if directories:
            self.inflight.update(directories)
            refresh({d: self.cache.get(d) for d in directories}, self._finish)

    def _poll(self):
        # GObject weak references survive Python wrapper collection without
        # keeping a closed tab or its files alive.
        ready = self.cache.keys() - self.inflight - self.waiting
        for directory in list(ready):
            files = self.files[directory]
            for name, ref in list(files.items()):
                if ref() is None:
                    del files[name]
            if not files:
                del self.files[directory]
                del self.cache[directory]
                ready.remove(directory)
        if not self.cache:
            self.poll = None
            return GLib.SOURCE_REMOVE
        self._request(ready)
        return GLib.SOURCE_CONTINUE

    def _finish(self, directory, current):
        self.inflight.remove(directory)
        old = self.cache.get(directory)
        files = self.files[directory]
        if current is None:
            self.cache.pop(directory, None)
            del self.files[directory]
            self.waiting.discard(directory)
        else:
            self.cache[directory] = current
            if self.poll is None:
                self.poll = GLib.timeout_add(REFRESH_MS, self._poll)
            # A file arrived after this request began. Check the revision
            # again promptly instead of waiting for the next periodic poll.
            if directory in self.waiting:
                self._schedule()
        if current is old:
            return
        before = old[2] if old else {}
        after = current[2] if current else {}
        for name, ref in list(files.items()):
            if before.get(name) == after.get(name):
                continue
            file = ref()
            if file and file.get_location().get_path() == os.path.join(directory, name):
                file.invalidate_extension_info()
