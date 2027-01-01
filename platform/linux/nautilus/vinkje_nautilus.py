"""Vinkje for Nautilus (GNOME Files).

Shows a sync state emblem on files in synced folders and adds "Copy Vinkje
Link" and "Stop Syncing to This Device" to the right-click menu.

Needs the nautilus-python package. Install this file in
~/.local/share/nautilus-python/extensions/ (or
/usr/share/nautilus-python/extensions/) and restart Nautilus with
`nautilus -q`.

The extension holds no logic. It asks the Vinkje service over its local
socket, one JSON object per line, as described in docs/protocol.md.
"""

import json
import os
import socket
import threading
import weakref

EMBLEMS = {
    "synced": "emblem-default",
    "syncing": "emblem-synchronizing",
    "online_only": "emblem-web",
    "error": "emblem-important",
    "paused": "emblem-synchronizing",
}


def socket_path():
    override = os.environ.get("VINKJE_SOCKET")
    if override:
        return override
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime:
        return os.path.join(runtime, "vinkje", "v.sock")
    data = os.environ.get("XDG_DATA_HOME") or os.path.expanduser("~/.local/share")
    return os.path.join(data, "vinkje", "v.sock")


class Service:
    """A connection to the Vinkje service. Every call is short and has a
    deadline, because Nautilus waits for the answer."""

    def __init__(self, timeout=0.5):
        self.timeout = timeout
        self.lock = threading.Lock()
        self.sock = None
        self.reader = None
        self.next_id = 0

    def _connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(socket_path())
        self.sock = sock
        self.reader = sock.makefile("r", encoding="utf-8")

    def close(self):
        if self.sock is not None:
            try:
                self.sock.close()
            except OSError:
                pass
        self.sock = None
        self.reader = None

    def call(self, method, params, timeout=None):
        """Returns the result, or None when the service is not running or
        refused. Never raises."""
        with self.lock:
            for attempt in (0, 1):
                try:
                    if self.sock is None:
                        self._connect()
                    self.sock.settimeout(timeout or self.timeout)
                    self.next_id += 1
                    request = {"id": self.next_id, "method": method, "params": params}
                    self.sock.sendall((json.dumps(request) + "\n").encode("utf-8"))
                    while True:
                        line = self.reader.readline()
                        if not line:
                            raise OSError("closed")
                        answer = json.loads(line)
                        if answer.get("id") == self.next_id:
                            if answer.get("error"):
                                self.last_error = answer["error"].get("message", "")
                                return None
                            return answer.get("result")
                except (OSError, ValueError):
                    # The service may have restarted: try once more.
                    self.close()
                    if attempt == 1:
                        return None
        return None

    last_error = ""


def listen(on_change, stop):
    """Calls `on_change` whenever the service reports a change. Runs until
    `stop` is set, and reconnects when the service restarts."""
    while not stop.is_set():
        try:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.connect(socket_path())
            sock.sendall(b'{"id":1,"method":"subscribe","params":null}\n')
            reader = sock.makefile("r", encoding="utf-8")
            for line in reader:
                if stop.is_set():
                    break
                try:
                    if "event" in json.loads(line):
                        on_change()
                except ValueError:
                    pass
            sock.close()
        except OSError:
            pass
        stop.wait(3)


try:
    import gi

    try:
        gi.require_version("Nautilus", "4.1")
    except ValueError:
        try:
            gi.require_version("Nautilus", "4.0")
        except ValueError:
            gi.require_version("Nautilus", "3.0")
    from gi.repository import GLib, GObject, Nautilus

    HAVE_NAUTILUS = True
except (ImportError, ValueError):
    HAVE_NAUTILUS = False


if HAVE_NAUTILUS:

    def _local_path(item):
        location = item.get_location()
        return location.get_path() if location is not None else None

    class VinkjeExtension(GObject.GObject, Nautilus.InfoProvider, Nautilus.MenuProvider):
        def __init__(self):
            super().__init__()
            self.service = Service()
            # The files Nautilus has asked about, so they can be refreshed
            # when the service reports a change.
            self.shown = weakref.WeakValueDictionary()
            self.stop = threading.Event()
            self.pending_refresh = False
            thread = threading.Thread(target=listen, args=(self._changed, self.stop), daemon=True)
            thread.start()

        # ---- emblems ----------------------------------------------------

        def update_file_info(self, item):
            path = _local_path(item)
            if path is None:
                return
            answer = self.service.call("status", {"path": path})
            if not answer:
                return
            emblem = EMBLEMS.get(answer.get("state"))
            if emblem:
                item.add_emblem(emblem)
                self.shown[path] = item

        def _changed(self):
            # Called on the listener thread; several changes become one
            # refresh on the main loop.
            if not self.pending_refresh:
                self.pending_refresh = True
                GLib.timeout_add(500, self._refresh)

        def _refresh(self):
            self.pending_refresh = False
            for item in list(self.shown.values()):
                item.invalidate_extension_info()
            return False

        # ---- menu -------------------------------------------------------

        def get_file_items(self, *args):
            # Nautilus 3 passes (window, files), Nautilus 4 passes (files).
            files = args[-1]
            if len(files) != 1:
                return []
            item = files[0]
            path = _local_path(item)
            if path is None:
                return []
            answer = self.service.call("status", {"path": path})
            if not answer or answer.get("state") in (None, "unknown", "ignored"):
                return []
            entries = []
            if answer.get("path") and answer.get("state") != "excluded":
                link = Nautilus.MenuItem(name="Vinkje::link", label="Copy Vinkje Link", tip="Copy a link that shares this item")
                link.connect("activate", self._copy_link, path)
                entries.append(link)
            if item.is_directory() and answer.get("path") and answer.get("state") != "excluded":
                off = Nautilus.MenuItem(name="Vinkje::deselect", label="Stop Syncing to This Device", tip="Remove this folder from this device. It stays on the server.")
                off.connect("activate", self._deselect, path)
                entries.append(off)
            return entries

        def get_background_items(self, *args):
            return []

        def _run(self, arguments):
            # The command line tool does the work, puts the link on the
            # clipboard and shows a notification.
            GLib.spawn_async(["vinkje"] + arguments, flags=GLib.SpawnFlags.SEARCH_PATH)

        def _copy_link(self, _menu, path):
            self._run(["share-link", "--copy", path])

        def _deselect(self, _menu, path):
            self._run(["deselect", path])
