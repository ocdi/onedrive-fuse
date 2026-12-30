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
PEOPLE = "onedrive-fuse-shared"
INCOMING = "onedrive-fuse-incoming"
BATCH_MS = 16
REFRESH_MS = 750
STATES = {
    "online": ("onedrive-fuse-cloud", "Needs download"),
    "unavailable": ("onedrive-fuse-cloud-offline", "Unavailable offline"),
    "cached": ("onedrive-fuse-downloaded", "Fully downloaded"),
    "empty": ("onedrive-fuse-downloaded", "Empty file"),
    "pinned": ("onedrive-fuse-pinned", "Pinned offline"),
    "partial": ("onedrive-fuse-partial", "Partially downloaded"),
    "downloading": ("onedrive-fuse-downloading", "Downloading for offline use"),
    "some": ("onedrive-fuse-partial", "Some downloaded · rest unknown"),
    "unknown": ("onedrive-fuse-unknown", "Availability unknown"),
    "snapshot": ("onedrive-fuse-unknown", "Pinned snapshot · contents unknown"),
    "pending": ("onedrive-fuse-pending", "Pending sync"),
    "locked": ("onedrive-fuse-locked", "Locked online"),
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
    version, badges, *extra = json.loads(data)
    if badges is None and previous and previous[:2] == (mount, version):
        return previous
    if not isinstance(version, int) or not isinstance(badges, dict):
        raise ValueError("Unexpected status response")
    if extra and (len(extra) != 1 or not isinstance(extra[0], dict)):
        raise ValueError("Unexpected menu state")
    if extra:
        extra[0]["shared"] = frozenset(extra[0].get("shared", []))
        shortcuts = extra[0].get("shortcuts")
        if shortcuts and "cached" in shortcuts:
            shortcuts["cached"] = frozenset(shortcuts["cached"])
    return (mount, version, {k: v for k, v in badges.items()
                             if isinstance(v, str) and v in STATES}, *extra)


def exchange(purpose, mount, request, done, timeout):
    """Use the GLib loop: some Nautilus Python hosts hold the GIL between calls."""
    uid = os.getuid()
    payload = json.dumps(request, ensure_ascii=False).encode()
    if len(payload) > 32768:
        done(None)
        return
    try:
        client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    except OSError:
        done(None)
        return
    try:
        # Linux AF_UNIX connects immediately or returns EAGAIN if busy.
        client.setblocking(False)
        client.connect(f"\0onedrive-fuse.{purpose}.v1.{uid}.{mount[1]}")
        creds = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        if struct.unpack("iII", creds)[1] != uid:
            raise PermissionError("Unexpected mount owner")
        client.sendall(payload)
        client.shutdown(socket.SHUT_WR)
    except OSError:
        client.close()
        done(None)
        return
    data = bytearray()

    def receive(_fd, _condition):
        try:
            chunk = client.recv(65536)
            if chunk:
                data.extend(chunk)
                if len(data) <= 8 * 1024 * 1024:
                    return GLib.SOURCE_CONTINUE
                raise ValueError("Oversized response")
            result = data
        except BlockingIOError:
            return GLib.SOURCE_CONTINUE
        except (OSError, ValueError):
            result = None
        GLib.source_remove(timer)
        client.close()
        done(result)
        return GLib.SOURCE_REMOVE

    def expired():
        GLib.source_remove(watch)
        client.close()
        done(None)
        return GLib.SOURCE_REMOVE

    watch = GLib.io_add_watch(client.fileno(), GLib.PRIORITY_DEFAULT,
                              GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, receive)
    timer = GLib.timeout_add(timeout, expired)


def read_status(mount, path, previous, done):
    current = previous if previous and previous[0] == mount else None
    revision = current[1] if current else None
    request = [path, revision]
    if revision is None or len(current) > 3:
        request.append(True)

    def received(data):
        if data == b"" and len(request) == 3:
            # A pre-menu mount closes the connection on the extra field.
            request.pop()
            exchange("status", mount, request, received, 1000)
            return
        try:
            result = decode(data, mount, current)
        except (TypeError, ValueError, RecursionError):
            result = (mount, None, {})
        done(result)

    exchange("status", mount, request, received, 1000)


def read_mounts(done):
    def loaded(file, response):
        try:
            _, data, _ = file.load_contents_finish(response)
            mounts = mount_table(data.decode("utf-8", "surrogateescape").split("\n"))
        except GLib.Error:
            mounts = {}
        done(mounts)

    Gio.File.new_for_path("/proc/self/mountinfo").load_contents_async(None, loaded)


def refresh(previous, done):
    """Read mountinfo once per batch. Deliver each directory independently."""
    pending = iter(previous)

    def loaded(mounts):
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

    read_mounts(loaded)


def notify(key, message):
    app = Gio.Application.get_default()
    if app and app.get_is_registered():
        note = Gio.Notification.new("OneDrive")
        note.set_body(message)
        app.send_notification(key, note)


def reload_reviewed(directories):
    # Keep both changes names outside Nautilus. Some versions expose
    # the active tab and its reload action. Never refresh an unrelated tab.
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk
    app = Gio.Application.get_default()
    window = app.get_active_window() if hasattr(app, "get_active_window") else None
    if window and window.find_property("active-slot"):
        slot = window.get_property("active-slot")
        if slot and slot.find_property("location"):
            location = slot.get_property("location")
            if isinstance(location, Gio.File) and location.get_path() in directories:
                return Gtk.Widget.activate_action(slot, "slot.reload", None)
    return False


def review_selection(device, paths, key, directories, sharing=False):
    title = "sharing" if sharing else "conflict review"
    error = f"Could not open {title}. Install the matching onedrive-fuse-tray."

    def finished(proc, result):
        try:
            _, output, _ = proc.communicate_utf8_finish(result)
            if not proc.get_successful():
                notify(key, error)
            elif "changed" in output.splitlines() and not reload_reviewed(directories):
                notify(key, "Conflict review updated. Press F5 to refresh the folder.")
        except GLib.Error:
            notify(key, error)

    try:
        helper = os.path.join(os.path.dirname(os.path.dirname(__file__)), "onedrive-fuse-tray")
        if not os.access(helper, os.X_OK):
            helper = "onedrive-fuse-tray"
        proc = Gio.Subprocess.new([helper, "--share-selection" if sharing else "--review-selection"],
                                  Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDOUT_PIPE)
        proc.communicate_utf8_async(json.dumps([device, paths], ensure_ascii=False),
                                    None, finished)
    except GLib.Error:
        notify(key, error)


def open_online(url, key):
    def launched(_source, result):
        try:
            Gio.AppInfo.launch_default_for_uri_finish(result)
        except GLib.Error:
            notify(key, "Could not open your default browser.")

    if (isinstance(url, str) and len(url) <= 8192 and
            re.fullmatch(r"https://(?:onedrive\.live\.com|[a-zA-Z0-9-]+\.sharepoint\.com)"
                         r"(?:[/?][^\\#\s\x00-\x1f]*)?", url)):
        Gio.AppInfo.launch_default_for_uri_async(url, None, None, launched)
    else:
        notify(key, "No supported online link. Check the connection and sync status.")


def trash_name(name):
    return name == ".Trash" or name.startswith(".Trash-")


def recycle_message(path):
    warning = ""
    if trash_name(os.path.basename(path)):
        warning = (
            "This moves the contents of GNOME Trash and their restore records to the "
            "OneDrive Recycle Bin. They’ll no longer be available in GNOME Trash. "
            "This may include other users’ items.\n\n"
        )
    return (
        f"{path!r}\n\n{warning}This moves the folder and all its online contents to the "
        "OneDrive Recycle Bin, including files you haven’t seen and files "
        "added by others before the request completes. This affects everyone "
        "using the folder."
    )


def confirm_recycle(path, accepted):
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gtk
    app = Gio.Application.get_default()
    window = app.get_active_window() if hasattr(app, "get_active_window") else None
    dialog = Gtk.MessageDialog(
        transient_for=window, modal=True, destroy_with_parent=True,
        text="Recycle this entire folder on OneDrive?",
        secondary_text=recycle_message(path),
    )
    dialog.add_button("Cancel", Gtk.ResponseType.CANCEL)
    button = dialog.add_button("Recycle entire folder", Gtk.ResponseType.ACCEPT)
    button.add_css_class("destructive-action")
    dialog.set_default_response(Gtk.ResponseType.CANCEL)
    dialog.get_content_area().set_margin_top(16)
    row = button.get_parent()
    if isinstance(row, Gtk.Box):
        row.set_spacing(8)
        row.set_margin_start(20)
        row.set_margin_end(20)
        row.set_margin_bottom(16)

    def response(widget, choice):
        widget.destroy()
        if choice == Gtk.ResponseType.ACCEPT:
            accepted()

    dialog.connect("response", response)
    dialog.present()


def recycle_folder(mount, entry, key):
    path, relative = entry
    directories = {os.path.dirname(path)}

    def prepared(data):
        try:
            ticket = json.loads(data)["ticket"]
            if not isinstance(ticket, str) or not re.fullmatch("[0-9A-F]{32}", ticket):
                raise ValueError()
        except (ValueError, TypeError, KeyError, RecursionError):
            notify(key, "Folder unavailable. Check open files, pins, local folders, shortcuts and pending changes.")
            return

        def finished(data):
            try:
                result = json.loads(data)
                if result["done"] != 1 or result["skipped"] != 0:
                    raise ValueError()
                message = "Folder moved to the OneDrive Recycle Bin."
            except (ValueError, TypeError, KeyError, RecursionError):
                message = "Could not confirm recycling. Check OneDrive and Sync status before retrying."
            if not reload_reviewed(directories):
                message += " Press F5 to refresh."
            notify(key, message)

        def submit(mounts):
            if locate(mounts, path) != (mount, relative):
                notify(key, "Mount changed. Select the folder again.")
                return
            notify(key, "Recycling folder on OneDrive…")
            exchange("actions", mount, ["recycle", [relative, ticket]], finished, 300000)

        confirm_recycle(path, lambda: read_mounts(submit))

    exchange("actions", mount, ["preparerecycle", [relative]], prepared, 5000)


def activate(_item, action, mount, selection, snapshots=None):
    key = f"onedrive-fuse-{GLib.get_monotonic_time()}"
    command = "pin" if action in ("refresh", "separate") else action

    def checked(mounts):
        if any(locate(mounts, path) != (mount, relative) for path, relative in selection):
            notify(key, "Mount changed. Select the items again.")
            return
        paths = [relative for _, relative in selection]
        if len(json.dumps([mount[1], paths], ensure_ascii=False).encode()) > 32768:
            notify(key, "Selection too large. Select fewer items and try again.")
            return
        if action == "share":
            review_selection(mount[1], paths, key, set(), sharing=True)
            return
        if action == "review":
            review_selection(mount[1], paths, key,
                             {os.path.dirname(path) for path, _ in selection})
            return
        if action == "recycle":
            if len(selection) == 1:
                recycle_folder(mount, selection[0], key)
            return

        def progress(*_):
            notify(key, {"pin": "Downloading for offline use…",
                         "refresh": "Refreshing offline copies…",
                         "separate": "Downloading for offline use…",
                         "excludeindex": "Saving search exclusion…",
                         "removeexclusion": "Removing search exclusion…",
                         "free": "Checking saved versions on OneDrive…",
                         "unpin": "Removing pins…", "view": "Looking up the online link…"}[action])
            return GLib.SOURCE_REMOVE

        timer = GLib.timeout_source_new(1000)
        timer.set_callback(progress)
        timer.attach(None)

        def finished(data):
            timer.destroy()
            try:
                reply = json.loads(data)
                done, skipped, size = (reply[k] for k in ("done", "skipped", "bytes"))
                if not all(isinstance(n, int) and 0 <= n < 2**64 for n in (done, skipped, size)):
                    raise ValueError()
                if action == "view":
                    app = Gio.Application.get_default()
                    if app and app.get_is_registered():
                        app.withdraw_notification(key)
                    open_online(reply["url"], key)
                    return
                if action in ("excludeindex", "removeexclusion"):
                    if done != 1 or skipped:
                        message = "Search setting unchanged. Refresh the folder and try again."
                    elif action == "excludeindex":
                        message = "Search exclusion saved for this folder."
                    else:
                        message = "Search exclusion removed. Parent exclusions still apply."
                elif action == "free":
                    message = f"Freed {GLib.format_size(size)} from {done} file(s)."
                    if skipped:
                        message += (f" Kept {skipped} open, pinned, unsynced or unverified item(s)."
                                    " Check sync and connectivity before retrying.")
                elif command == "pin":
                    running, busy = reply.get("running", 0), reply.get("busy", 0)
                    if not all(type(n) is int and 0 <= n <= 256 for n in (running, busy)):
                        raise ValueError()
                    parts = []
                    if done:
                        if action == "refresh":
                            parts.append(f"Refreshed offline copies for {done} folder(s).")
                        else:
                            parts.append(f"Pinned {done} selected item(s) for offline use.")
                    if running:
                        parts.append("Already downloading for offline use.")
                    if busy:
                        parts.append(f"{busy} item(s) not started. Retry when the current download finishes.")
                    if skipped:
                        parts.append(f"{skipped} selected item(s) incomplete."
                                     " A folder counts as one item.")
                    if running or skipped:
                        parts.append("See Manage profiles → Sync status…")
                    if not parts:
                        raise ValueError()
                    message = " ".join(parts)
                else:
                    message = f"Removed {done} pin(s)."
                    if skipped:
                        message += f" Skipped {skipped}. Parent pins still apply."
            except (ValueError, TypeError, KeyError, RecursionError):
                message = "Could not confirm the result. Check the mount and OneDrive status."
            notify(key, message)

        exchange("actions", mount, [command, paths], finished, 24 * 60 * 60 * 1000)

    if action not in ("refresh", "separate"):
        read_mounts(checked)
        return

    # Nautilus has path-only pins. A changed revision can mean a replacement
    # at the same path, even if its badge and pin hints still look identical.
    # The revision covers the whole mount, including multi-directory selections.
    previous = snapshots[os.path.dirname(selection[0][0])]

    def received(current):
        if current is not previous or any(
                snapshots[os.path.dirname(path)][1] != previous[1] for path, _ in selection):
            notify(key, "OneDrive status changed or unavailable. Select the folders again.")
            return
        read_mounts(checked)

    read_status(mount, previous[3]["directory"], previous, received)


def add_recycle_bin(menu, current, directory):
    mount, _, _, hints = current
    url = hints.get("recycle_bin")
    relative = hints.get("directory")
    shortcuts = hints.get("shortcuts") or {}
    if (not isinstance(url, str) or not isinstance(relative, str)
            or hints.get("offline", True) or hints.get("local", True)
            or shortcuts.get("inside") or shortcuts.get("catalog")):
        return

    def clicked(_item):
        key = f"onedrive-fuse-{GLib.get_monotonic_time()}"

        def checked(mounts):
            if locate(mounts, directory) == (mount, relative):
                open_online(url, key)
            else:
                notify(key, "Mount changed. Open the menu again.")

        read_mounts(checked)

    item = Nautilus.MenuItem.new("OneDriveFuse::bin", "View Recycle Bin",
                                 "View and restore deleted items in your browser", None)
    item.connect("activate", clicked)
    menu.append_item(item)


def divider(menu, section):
    # Nautilus.Menu only accepts MenuItems. Disabled rows have no action.
    if menu.get_items():
        line = Nautilus.MenuItem.new("OneDriveFuse::before-" + section,
                                     "─" * 20, None, None)
        line.props.sensitive = False
        menu.append_item(line)


def onedrive_menu(menu):
    if not menu.get_items():
        return []
    root = Nautilus.MenuItem.new("OneDriveFuse::menu", "OneDrive", None, None)
    root.set_submenu(menu)
    return [root]


def shortcut(current, name):
    if current and len(current) == 4:
        shortcuts = current[3].get("shortcuts") or {}
        return shortcuts.get("inside") or shortcuts.get("links", {}).get(name)
    return None


def availability(current, name):
    if shortcut(current, name):
        hints = current[3]
        if hints.get("offline"):
            return "unavailable"
        return "cached" if name in hints["shortcuts"].get("cached", ()) else "online"
    state = current and current[2].get(name)
    if state == "online" and len(current) == 4 and current[3].get("offline"):
        return "unavailable"
    return state


def sharing(current, name):
    info = shortcut(current, name)
    if info:
        if info.get("writable"):
            if availability(current, name) == "cached":
                return "Shared with me"
            return "Shared with me · Online only"
        return "Shared with me · Read-only"
    if current and len(current) == 4:
        hints = current[3]
        if name in hints.get("shared", ()):
            return "Shared"
    return None


class OneDriveStatus(GObject.GObject, Nautilus.InfoProvider, Nautilus.ColumnProvider,
                     Nautilus.MenuProvider, Nautilus.PropertiesModelProvider):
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

    def get_models(self, files):
        if len(files) != 1 or files[0].get_uri_scheme() != "file":
            return []
        directory, name = os.path.split(files[0].get_location().get_path() or "")
        current = self.cache.get(directory)
        shared = sharing(current, name)
        if not shared:
            return []
        rows = Gio.ListStore.new(Nautilus.PropertiesItem)
        rows.append(Nautilus.PropertiesItem.new("Sharing", shared))
        info = shortcut(current, name)
        if info:
            for key, label in [("destination", "Shared folder"), ("owner", "Owner")]:
                value = info.get(key)
                if isinstance(value, str) and value:
                    rows.append(Nautilus.PropertiesItem.new(label, value))
            if info.get("writable"):
                rows.append(Nautilus.PropertiesItem.new("Editing", "Subject to owner permissions"))
            label = "Unavailable offline" if current[3].get("offline") else "Online only"
            if availability(current, name) == "cached":
                label = "Fully downloaded · Online access required"
            rows.append(Nautilus.PropertiesItem.new("Availability", label))
        return [Nautilus.PropertiesModel.new("OneDrive", rows)]

    def get_background_items(self, folder):
        if folder.get_uri_scheme() != "file":
            return []
        directory = folder.get_location().get_path()
        if not directory:
            return []
        # Empty directories have no child FileInfo to trigger a status read.
        self.files.setdefault(directory, {})[""] = folder.weak_ref()
        current = self.cache.get(directory)
        if not current:
            if directory not in self.inflight:
                self.waiting.add(directory)
                self._schedule()
            return []
        menu = Nautilus.Menu.new()
        if len(current) == 4:
            add_recycle_bin(menu, current, directory)
        return onedrive_menu(menu)

    def get_file_items(self, files):
        if not files or len(files) > 256:
            return []
        mount = None
        selection, pinned, conflicts = [], [], []
        to_pin, to_free = [], []
        refresh, separate = [], []
        snapshots = {}
        online = True
        for file in files:
            if file.get_uri_scheme() != "file":
                return []
            path = file.get_location().get_path()
            if not path:
                return []
            directory, name = os.path.split(path)
            current = self.cache.get(directory)
            if not current or len(current) != 4 or (mount and current[0] != mount):
                return []
            mount, _, badges, hints = current
            # Search results can span directories refreshed at different times.
            online = online and not hints.get("offline", True)
            shortcuts = hints.get("shortcuts") or {}
            if (shortcut(current, name) or shortcuts.get("catalog")
                    or (shortcuts.get("root") and name == ".shared-dest")):
                return []
            if hints.get("local", True) or badges.get(name) == "local":
                return []
            relative = hints.get("directory")
            if not isinstance(relative, str) or not name:
                return []
            entry = (path, os.path.join(relative, name))
            selection.append(entry)
            state = badges.get(name)
            protected = state in ("conflict", "pending", "locked", "editing", "interrupted", "downloading")
            blocked = name in hints.get("blocked_pins", [])
            checked = name in hints.get("retry_pins", [])
            explicit = name in hints.get("pins", [])
            if not (protected or blocked or checked):
                if state != "pinned":
                    to_pin.append(entry)
                elif file.is_directory():
                    snapshots[directory] = current
                    if explicit:
                        refresh.append(entry)
                    elif hints.get("inherited"):
                        separate.append(entry)
            if explicit:
                pinned.append(entry)
            elif (not hints.get("protected_by_pin", hints.get("inherited"))
                  and (not blocked or name in hints.get("replacements", []))
                  and (not protected or file.is_directory())):
                to_free.append(entry)
            if state == "conflict":
                conflicts.append(entry)

        menu = Nautilus.Menu.new()

        def add(action, label, tip, entries):
            item = Nautilus.MenuItem.new("OneDriveFuse::" + action, label, tip, None)
            if action in ("refresh", "separate"):
                item.connect("activate", activate, action, mount, entries, snapshots)
            else:
                item.connect("activate", activate, action, mount, entries)
            menu.append_item(item)

        if online and conflicts:
            add("review", "Resolve conflicts…", "Review conflicts in the selection", conflicts)
        if online and to_pin:
            add("pin", "Always keep on this device", "Download and protect a snapshot", to_pin)
        if pinned:
            add("unpin", "Unpin", "Remove explicit pins from the selection", pinned)
        if online and refresh:
            add("refresh", "Refresh offline copy", "Check pinned folders for new or changed files", refresh)
        if online and separate:
            add("separate", "Pin separately", "Keep these folders offline even if you unpin the parent", separate)
        if online and to_free:
            add("free", "Free up space", "Remove only verified, unpinned local copies", to_free)
        if (len(selection) == 1 and file.is_directory() and state
                and name in hints.get("search_folders", ())
                and isinstance(hints.get("search_exclusions"), list)):
            divider(menu, "search")
            if hints.get("search_inherited"):
                item = Nautilus.MenuItem.new("OneDriveFuse::inherited",
                                             "Excluded from search by parent folder", None, None)
                item.props.sensitive = False
                menu.append_item(item)
            if name in hints["search_exclusions"]:
                add("removeexclusion", "Remove search exclusion",
                    "Remove this folder’s search exclusion from the profile", selection)
            elif not hints.get("search_inherited"):
                add("excludeindex", "Exclude from search indexing",
                    "Ask desktop search to skip this folder and its contents", selection)
        if online and len(selection) == 1:
            if (hints.get("sharing") is True and not protected
                    and not any(trash_name(part) for part in selection[0][1].split("/"))):
                divider(menu, "sharing")
                add("share", "Share…", "Inspect access, invite people or copy a sharing link", selection)
            divider(menu, "links")
            add("view", "View online", "Open the OneDrive web page in your browser", selection)
            add_recycle_bin(menu, current, directory)
            if (hints.get("recycle_tree") is True and file.is_directory()
                    and not protected and not pinned
                    and not any(trash_name(part) for part in relative.split("/"))):
                divider(menu, "recycle")
                add("recycle", "Recycle folder…",
                    "Move the entire online folder and its contents to the OneDrive Recycle Bin",
                    selection)
        return onedrive_menu(menu)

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
        status = availability(current, name)
        incoming = shortcut(current, name)
        shared = sharing(current, name)
        labels = []
        if status:
            emblem, label = STATES[status]
            file.add_emblem(emblem)
            labels.append(label)
        if shared:
            file.add_emblem(INCOMING if incoming else PEOPLE)
            labels.append(shared)
        if labels:
            file.add_string_attribute(ATTRIBUTE, " · ".join(labels))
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
        if (old and old[3:]) != (current and current[3:]) or before != after:
            self.emit_items_updated_signal()
        for name, ref in list(files.items()):
            if (availability(old, name) == availability(current, name)
                    and sharing(old, name) == sharing(current, name)):
                continue
            file = ref()
            if file and file.get_location().get_path() == os.path.join(directory, name):
                file.invalidate_extension_info()
