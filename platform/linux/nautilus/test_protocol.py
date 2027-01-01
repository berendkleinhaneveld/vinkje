"""Checks the socket client of the Nautilus extension against a running
Vinkje service. Nautilus itself is not needed.

    VINKJE_SOCKET=/path/to/v.sock python3 test_protocol.py /a/synced/file
"""

import os
import sys
import threading

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import vinkje_nautilus as ext  # noqa: E402

service = ext.Service(timeout=2)
version = service.call("version", {})
assert version and version["protocol"] == 1, version
state = service.call("status", {"path": sys.argv[1]})
assert state and state["state"] in ext.EMBLEMS, state
outside = service.call("status", {"path": "/definitely/not/synced"})
assert outside == {"state": "unknown"}, outside
assert service.call("no.such.method", {}) is None

seen = threading.Event()
stop = threading.Event()
threading.Thread(target=ext.listen, args=(seen.set, stop), daemon=True).start()
import time  # noqa: E402

time.sleep(0.3)
service.call("sync", {})
assert seen.wait(10), "no event arrived after asking for a sync"
stop.set()
print("ok")
