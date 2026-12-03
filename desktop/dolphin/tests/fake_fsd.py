#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Drive Native contributors
# SPDX-License-Identifier: MIT
"""Minimal fake org.drivenative.Client1 daemon for offline plugin tests.

It implements just enough of the Drive Native IPC contract (schema 1) to test
the Dolphin overlay plugin deterministically:

    GetOverview()      -> {"schema":1,"mount":<mount>,"connection":"online",...}
    GetStates(as)      -> {"schema":1,"entries":[{path,status,error?},...]}
    StatusChanged(t)   -> emitted after a few seconds for the "file-flip" path

Usage:
    fake_fsd.py <bus-name> <mount-root> [--flip-after SECONDS]

`bus-name` is usually "org.drivenative.Client1.i<32 lowercase hex digits>" to
exercise the multi-mount naming scheme, or "org.drivenative.Client1" for the
default mount.  Statuses are chosen from the file name so the test script can
assert the emblem mapping; see STATUS_BY_BASENAME below.
"""

import json
import os
import sys

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

STATUS_BY_BASENAME = {
    "file-local": "local_complete",
    "file-pinned": "pinned_complete",
    "file-online": "online_only",
    "file-mixed": "mixed",
    "file-sync": "downloading",
    "file-updating": "updating",
    "file-pending": "pending_upload",
    "file-init": "initializing",
    "file-retry": "download_retry",
    "file-error": "download_failed",
    "file-conflict": "conflict",
    "file-unknown": "some_future_status",
}


# Optional override so tests can run two daemons with different answers and
# prove that the plugin picks the daemon owning the deepest matching mount root.
OVERRIDE_STATUS = os.environ.get("FAKE_OVERLAY_STATUS", "")
# Deliberately broken daemon: malformed JSON for both methods (error-path test).
BAD_JSON = os.environ.get("FAKE_BAD_JSON") == "1"


class FakeClient(dbus.service.Object):
    def __init__(self, bus, mount_root):
        super().__init__(bus, "/org/drivenative/Client1")
        self.mount_root = mount_root
        # Mutable state so the StatusChanged test can observe a transition.
        self.state = {"file-flip": "downloading"}
        self.revision = 0

    @dbus.service.method(
        "org.drivenative.Client1", in_signature="", out_signature="s"
    )
    def GetOverview(self):
        if BAD_JSON:
            return "this is not json"
        return json.dumps(
            {
                "schema": 1,
                "mount": self.mount_root,
                "connection": "online",
                "preview_only": False,
                "mounted": True,
            }
        )

    @dbus.service.method(
        "org.drivenative.Client1", in_signature="as", out_signature="s"
    )
    def GetStates(self, paths):
        if BAD_JSON:
            return '{"schema":1,"entries":"not-a-list"}'
        entries = []
        for path in paths:
            path = str(path)
            basename = os.path.basename(path)
            if basename == "file-missing":
                # The real daemon likewise omits paths it knows nothing about.
                continue
            if basename in self.state:
                entries.append(
                    {"path": path, "directory": False, "error": None,
                     "status": self.state[basename]}
                )
                continue
            if OVERRIDE_STATUS and not basename.startswith(
                    ("file-error", "file-missing", "file-unknown")):
                entries.append(
                    {"path": path, "directory": False, "error": None,
                     "status": OVERRIDE_STATUS}
                )
                continue
            status = STATUS_BY_BASENAME.get(basename)
            if status is None:
                entries.append(
                    {"path": path, "error": "path_or_local_state_unavailable"}
                )
            else:
                entries.append(
                    {"path": path, "directory": False, "error": None, "status": status}
                )
        return json.dumps({"schema": 1, "entries": entries})

    @dbus.service.signal("org.drivenative.Client1", signature="t")
    def StatusChanged(self, revision):
        pass

    @dbus.service.signal("org.drivenative.Client1", signature="ttsbbs")
    def StatusChanged2(self, from_revision, to_revision, epoch, reset,
                       overview_changed, changes):
        pass

    def flip_and_notify(self):
        self.state["file-flip"] = "local_complete"
        self.revision += 1
        self.StatusChanged(self.revision)
        # New daemons dual-emit; the plugin only needs one of them.
        self.StatusChanged2(
            self.revision - 1, self.revision, "test-epoch", False, True, "{}"
        )
        return False


def main():
    if len(sys.argv) < 3:
        print("usage: fake_fsd.py <bus-name> <mount-root> [--flip-after SECONDS]",
              file=sys.stderr)
        return 2
    bus_name = sys.argv[1]
    mount_root = sys.argv[2]
    flip_after = None
    if "--flip-after" in sys.argv:
        flip_after = float(sys.argv[sys.argv.index("--flip-after") + 1])

    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    client = FakeClient(bus, mount_root)
    # Keep a reference: dbus-python releases the name when the BusName object
    # is garbage collected, which happens immediately with a temporary.
    bus_name_handle = dbus.service.BusName(bus_name, bus)  # noqa: F841
    print(f"fake_fsd: {bus_name} serving mount {mount_root}", file=sys.stderr, flush=True)

    if flip_after is not None:
        GLib.timeout_add(int(flip_after * 1000), client.flip_and_notify)

    GLib.MainLoop().run()
    return 0


if __name__ == "__main__":
    sys.exit(main())
