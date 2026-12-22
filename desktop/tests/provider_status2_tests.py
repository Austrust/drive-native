"""Tests for the #31 StatusChanged2 consumer in the provider.

Run with a Python that has PyGObject and the Gio typelib (the GUI venv may not):

    /usr/bin/python3 desktop/tests/provider_status2_tests.py

The signal tests use a fake clock, file manager and D-Bus transport.
"""

import importlib.util
import json
import os
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PROVIDER = os.path.join(ROOT, "filemanager", "drive_native_provider.py")


def load_provider():
    spec = importlib.util.spec_from_file_location(
        "drive_native_provider_under_test", PROVIDER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


try:
    provider = load_provider()
except (ImportError, ValueError):  # pragma: no cover - host typelib dependent
    provider = None


@unittest.skipIf(provider is None, "PyGObject/Gio typelib not available")
class StatusChangesParsingTests(unittest.TestCase):
    def test_valid_payload_is_normalized(self):
        changes, truncated = provider.parse_status_changes(
            '{"schema":1,"changes":[{"path":"/mnt/d/Lab/../Lab/a.txt",'
            '"directory":false,"kind":"status"},{"path":"/mnt/d/Lab/",'
            '"directory":true,"kind":"listing"}],"truncated":true}')
        self.assertEqual([
            {"path": "/mnt/d/Lab/a.txt", "directory": False, "kind": "status"},
            {"path": "/mnt/d/Lab", "directory": True, "kind": "listing"},
        ], changes)
        self.assertTrue(truncated)

    def test_empty_change_set_is_valid(self):
        self.assertEqual(([], False), provider.parse_status_changes(
            '{"schema":1,"changes":[]}'))

    def test_missing_change_list_is_valid(self):
        self.assertEqual(([], False), provider.parse_status_changes(
            '{"schema":1}'))

    def test_invalid_payloads_fall_back_to_full_refresh(self):
        for payload in (
                "",
                None,
                "not json",
                "[]",
                '{"schema":2,"changes":[]}',
                '{"schema":1,"changes":"nope"}',
                '{"schema":1,"changes":{}}',
                '{"schema":1,"changes":[{"path":"/a","kind":[]}]}',
                '{"schema":1,"changes":[{"path":"relative","kind":"status"}]}',
                '{"schema":1,"changes":[{"path":"/mnt/d/Lab","kind":"moved"}]}',
                '{"schema":1,"changes":[{"path":"/mnt/d/Lab"}]}',
                '{"schema":1,"changes":[42]}',
        ):
            self.assertEqual((None, False),
                             provider.parse_status_changes(payload), payload)


@unittest.skipIf(provider is None, "PyGObject/Gio typelib not available")
class AffectedTrackedTests(unittest.TestCase):
    def test_status_change_only_marks_the_exact_path(self):
        tracked = {"/mnt/d/Lab/a.txt", "/mnt/d/Lab/b.txt", "/mnt/d/Lab/sub/c.txt"}
        changes = [{"path": "/mnt/d/Lab/a.txt", "directory": False,
                    "kind": "status"}]
        self.assertEqual({"/mnt/d/Lab/a.txt"},
                         provider.affected_tracked(changes, tracked))

    def test_listing_change_marks_descendants_but_not_siblings(self):
        tracked = {"/mnt/d/Lab/a.txt", "/mnt/d/Lab/sub/c.txt",
                   "/mnt/d/Other/d.txt"}
        changes = [{"path": "/mnt/d/Lab", "directory": True, "kind": "listing"}]
        self.assertEqual({"/mnt/d/Lab/a.txt", "/mnt/d/Lab/sub/c.txt"},
                         provider.affected_tracked(changes, tracked))

    def test_subtree_change_marks_nested_tracked_paths(self):
        tracked = {"/mnt/d/Lab/sub/c.txt", "/mnt/d/Labc/x.txt"}
        changes = [{"path": "/mnt/d/Lab", "directory": True, "kind": "subtree"}]
        self.assertEqual({"/mnt/d/Lab/sub/c.txt"},
                         provider.affected_tracked(changes, tracked))

    def test_child_change_does_not_refresh_its_parent(self):
        tracked = {"/mnt/d/Lab"}
        changes = [{"path": "/mnt/d/Lab/a.txt", "directory": False,
                    "kind": "status"}]
        self.assertEqual(set(), provider.affected_tracked(changes, tracked))

    def test_root_change_marks_every_tracked_path(self):
        tracked = {"/mnt/d/a", "/mnt/d/b"}
        changes = [{"path": "/", "directory": True, "kind": "subtree"}]
        self.assertEqual(tracked, provider.affected_tracked(changes, tracked))

    def test_ancestor_aggregate_status_does_not_expand_to_unrelated_files(self):
        tracked = {"/mnt/d", "/mnt/d/a", "/mnt/d/b"}
        changes = [{"path": "/mnt/d", "directory": True, "kind": "status"},
                   {"path": "/mnt/d/a", "directory": False, "kind": "status"}]
        self.assertEqual({"/mnt/d", "/mnt/d/a"},
                         provider.affected_tracked(changes, tracked))


@unittest.skipIf(provider is None, "PyGObject/Gio typelib not available")
class ProviderSignalTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        host = SimpleNamespace(InfoProvider=type("Info", (), {}),
                               ColumnProvider=type("Column", (), {}),
                               MenuProvider=type("Menu", (), {}))
        _, cls.Task = provider.build_provider(host)

    def setUp(self):
        with patch.object(provider.Gio.DBusProxy, "new_for_bus"):
            self.task = self.Task()
        self.task.root = "/mnt/d"
        self.task.connection = "online"
        self.task.status_epoch = "epoch"
        self.task.status_revision = 0
        self.task.files.update({"/mnt/d/a": Mock(), "/mnt/d/b": Mock()})
        self.task._schedule = Mock()
        self.task._call = Mock(side_effect=lambda method, args, done: done(
            {"mount": "/mnt/d", "connection": "online"}, False))
        clock = patch.object(provider.time, "monotonic", return_value=100.0)
        timer = patch.object(provider.GLib, "timeout_add", return_value=42)
        self.clock = clock.start()
        self.addCleanup(clock.stop)
        self.timer = timer.start()
        self.addCleanup(timer.stop)

    def emit(self, revision, changes=(), reset=False, payload=None, overview=True):
        params = Mock()
        if payload is None:
            payload = json.dumps({"schema": 1, "changes": changes})
        params.unpack.return_value = (revision - 1, revision, "epoch", reset, overview, payload)
        self.task._signal(None, None, "StatusChanged2", params)

    def test_overview_burst_keeps_deltas_and_one_trailing_query(self):
        for i in range(4):
            self.clock.return_value = 100 + 0.25 * i
            self.emit(i + 1, [{"path": "/mnt/d/a", "kind": "status"}] if i == 2 else [])
        self.assertEqual(self.task.overview_queries, 1)
        self.assertEqual(self.task.pending, {"/mnt/d/a"})
        self.timer.assert_called_once()
        self.clock.return_value = 101.01
        self.timer.call_args.args[1]()
        self.assertEqual(self.task.overview_queries, 2)
        self.assertEqual(self.task.pending, {"/mnt/d/a"})

    def test_coalesced_full_sync_blocks_release_from_an_old_menu(self):
        self.emit(1)
        self.emit(2)
        self.task._call = lambda method, args, done: done(
            {"mount": "/mnt/d", "connection": "online", "sync_mode": "full"}, False)
        self.clock.return_value += 1.01
        self.timer.call_args.args[1]()
        self.assertTrue(self.task.full_sync)
        self.assertFalse(self.task.pending)
        self.assertEqual(self.task.generation, 0)
        self.task._release = Mock()
        self.task._activate(None, ["/mnt/d/a"], "ReleaseSpace", None)
        self.task._release.assert_not_called()

    def test_reset_stays_full_across_later_overview_signals(self):
        self.emit(1)
        self.emit(2, reset=True)
        self.emit(3)
        self.assertEqual(self.task.overview_queries, 1)
        self.clock.return_value += 1.01
        self.timer.call_args.args[1]()
        self.assertEqual(self.task.pending, set(self.task.files))

    def test_invalid_delta_requests_all_paths_even_without_overview_flag(self):
        self.emit(1, payload="invalid", overview=False)
        self.assertEqual(self.task.pending, set(self.task.files))

    def test_progress_does_not_starve_slow_getstates(self):
        self.task._call = Mock()
        self.task.pending.add("/mnt/d/a")
        self.task._flush()
        states = self.task._call.call_args.args[2]
        self.emit(1)
        self.task._call.call_args.args[2]({"mount": "/mnt/d", "connection": "online"}, False)
        entry = {"path": "/mnt/d/a", "status": "local_complete"}
        states({"entries": [entry]}, False)
        self.assertEqual(self.task.cache, {"/mnt/d/a": entry})
        self.assertFalse(self.task.pending)

    def test_owner_change_cancels_timer_and_restores_legacy_refresh(self):
        self.emit(1)
        self.emit(2)
        with patch.object(provider.GLib, "source_remove") as remove:
            self.task._owner_changed()
            remove.assert_called_once_with(42)
        self.task.pending.clear()
        self.clock.return_value += 2
        self.task._signal(None, None, "StatusChanged", None)
        self.assertEqual(self.task.pending, set(self.task.files))

    def test_overview_preview_transition_requeries_tracked_paths(self):
        self.task.cache["/mnt/d/a"] = {"status": "local_complete"}
        self.task._call = lambda method, args, done: done(
            {"mount": "/mnt/d", "connection": "online", "preview_only": True}, False)
        self.emit(1)
        self.assertFalse(self.task.cache)
        self.assertEqual(self.task.pending, set(self.task.files))

    def test_slow_reply_and_changed_owner_do_not_drop_refresh(self):
        self.task._call = Mock()
        self.emit(1)
        first = self.task._call.call_args.args[2]
        self.clock.return_value += 2
        self.emit(2)
        self.assertEqual(self.task.overview_queries, 1)
        first({"mount": "/mnt/d", "connection": "online"}, False)
        self.assertEqual(self.task.overview_queries, 2)
        second = self.task._call.call_args.args[2]
        self.task._owner_changed()
        second({"mount": "/stale"}, False)
        self.assertEqual(self.task.root, "/mnt/d")
        self.task._call.call_args.args[2]({"mount": "/mnt/d"}, False)
        self.assertEqual(self.task.pending, set(self.task.files))
        self.assertFalse(self.task.status2_seen)


if __name__ == "__main__":
    unittest.main()
