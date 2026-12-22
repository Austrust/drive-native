"""Desktop login simulation. No real systemd, keyring, NAS or D-Bus calls."""

import io
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from PySide6.QtCore import QCoreApplication, QEventLoop, QObject, QThread, QTimer, Signal

from drive_native_gui import autostart, config, credentials, startup
from kwallet_fake import FOLDER, V6, FakeKWalletBus, factory


PROFILE = {"schema": 1, "host": "nas.invalid", "username": "user", "task_id": "test-task"}
SLOT = "a" * 32
CANARY = "synthetic-login-canary"


class IsolatedTest(unittest.TestCase):
    def patched(self, context):
        result = context.start()
        self.addCleanup(context.stop)
        return result

    def setUp(self):
        self.log = self.patched(patch.object(sys, "stderr", new_callable=io.StringIO))


class LoginTests(IsolatedTest):
    def setUp(self):
        super().setUp()
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.patched(patch.dict(os.environ, {
            "XDG_CONFIG_HOME": directory.name,
            "XDG_RUNTIME_DIR": str(Path(directory.name) / "run"),
            "DRIVE_NATIVE_SYSTEMCTL": "/fake/systemctl",
        }, clear=True))
        self.patched(patch.object(startup.resource, "setrlimit"))
        self.sleep = self.patched(patch.object(startup.time, "sleep"))
        self.command = self.patched(patch.object(autostart, "run_command"))
        self.command.side_effect = self.run_command
        self.enabled = {}
        self.active = {}
        self.requests = []

    def run_command(self, argv, *, timeout):
        self.assertEqual(argv[:2], ["/fake/systemctl", "--user"])
        unit = argv[-1]
        if argv[2] == "is-enabled":
            state = self.enabled.get(unit, "enabled")
            if state == "bus-unavailable":
                return autostart.CommandResult(tuple(argv), 1, "", "Failed to connect to bus: No such file")
            code = int(state not in ("enabled", "enabled-runtime", "static"))
            return autostart.CommandResult(tuple(argv), code, state + "\n")
        if argv[2] == "is-active":
            state = self.active.get(unit, "inactive")
            return autostart.CommandResult(tuple(argv), 0 if state == "active" else 3, state + "\n")
        self.assertEqual(argv[2], "--no-block")
        self.requests.append(tuple(argv[3:]))
        return autostart.CommandResult(tuple(argv), 0)

    def test_no_accounts_or_development_environment_do_nothing(self):
        self.assertEqual(startup.login_main(), 0)
        config._save_profile(PROFILE, "")
        os.environ["DRIVE_NATIVE_BIN_DIR"] = "/fake"
        self.assertEqual(startup.login_main(), 0)
        self.command.assert_not_called()
        self.sleep.assert_not_called()
        self.assertEqual(self.log.getvalue(), "")

    def test_upgrade_without_tray_recovers_only_enabled_mounts(self):
        config._save_profile(PROFILE, "")
        self.active[config.service_unit("")] = "active"
        for name, state in zip("abcde", ("enabled-runtime", "disabled", "masked", "static", "not-found")):
            slot = name * 32
            config._save_profile(dict(PROFILE, task_id=name), slot)
            unit = config.service_unit(slot)
            self.enabled[unit] = state
            self.active[unit] = "failed"
        os.environ["DRIVE_NATIVE_INSTANCE"] = "d" * 32
        self.assertEqual(startup.login_main(), 0)
        self.assertEqual(self.requests, [
            ("restart", "drive-native-unlock.service"),
            ("start", config.service_unit(SLOT)),
        ])
        self.sleep.assert_not_called()
        self.assertFalse(autostart.tray_installed())

    def test_invalid_profiles_do_not_block_recovery(self):
        config._save_profile(PROFILE, "").chmod(0o644)
        config._save_profile(PROFILE, SLOT)
        config._save_profile({"schema": 1}, "b" * 32)
        config._save_profile(PROFILE, "c" * 32).write_text("[]")
        config.config_path(SLOT).with_name("bad.json").write_text("{}")
        self.active[config.service_unit(SLOT)] = "active"
        self.assertEqual(startup.login_main(), 0)
        self.assertEqual(self.requests, [("restart", f"drive-native-unlock@{SLOT}.service")])

    def test_slow_bus_retries_only_pending_units(self):
        config._save_profile(PROFILE, "")
        config._save_profile(PROFILE, SLOT)
        self.enabled[config.service_unit(SLOT)] = "bus-unavailable"
        self.sleep.side_effect = lambda _delay: self.enabled.clear()
        self.assertEqual(startup.login_main(), 0)
        self.assertEqual(self.requests, [("start", config.service_unit(slot)) for slot in ("", SLOT)])
        self.sleep.assert_called_once_with(1)
        self.assertEqual(os.environ["DBUS_SESSION_BUS_ADDRESS"],
                         "unix:path=" + os.environ["XDG_RUNTIME_DIR"] + "/bus")

    def test_stop_and_opt_out_during_login_are_respected(self):
        config._save_profile(PROFILE, "")
        self.active[config.service_unit("")] = "deactivating"
        self.assertEqual(startup.login_main(), 0)
        self.sleep.assert_not_called()
        self.enabled[config.service_unit("")] = "bus-unavailable"
        self.sleep.side_effect = lambda _delay: autostart.remove_desktop_entry()
        self.assertEqual(startup.login_main(), 0)
        self.sleep.assert_called_once_with(1)
        self.assertEqual(self.requests, [])
        self.command.reset_mock()
        self.assertEqual(startup.login_main(), 0)
        self.command.assert_not_called()

    def test_permanent_session_failure_is_bounded(self):
        os.environ["DBUS_SESSION_BUS_ADDRESS"] = "unix:path=/fake/bus"
        config._save_profile(PROFILE, "")
        self.enabled[config.service_unit("")] = "bus-unavailable"
        self.assertEqual(startup.login_main(), 1)
        self.assertEqual(os.environ["DBUS_SESSION_BUS_ADDRESS"], "unix:path=/fake/bus")
        self.assertEqual(self.sleep.call_count, 5)
        self.assertEqual(self.requests, [])
        self.assertIn("用户服务", self.log.getvalue())


class FakeBus(QObject):
    changed = Signal()
    availability = Signal(bool)

    def __init__(self, parent):
        super().__init__(parent)
        self.owner = ":fake.1"
        self.data = dict(PROFILE, connection="locked")
        self.calls = []
        self.unlock_error = None
        self.threads = []

    def call(self, method, args=(), callback=None):
        self.threads.append(QThread.currentThread())
        self.calls.append((method, tuple(args)))
        if method == "GetOverview":
            callback(self.data, None if self.owner else "unavailable")
        elif method == "Unlock":
            callback(None, self.unlock_error)
        else:
            raise AssertionError(method)


class UnlockTests(IsolatedTest):
    @classmethod
    def setUpClass(cls):
        cls.qt = QCoreApplication.instance() or QCoreApplication([])

    def setUp(self):
        super().setUp()
        self.patched(patch.object(startup, "ClientBus", FakeBus))
        self.profile = self.patched(patch.object(startup, "load_profile", return_value=PROFILE))
        self.app = QObject()
        self.app.exit = Mock()
        self.controller = startup.StartupUnlock(self.app)
        self.bus = self.controller.bus
        self.addCleanup(self.controller.finish, 0)

    def test_owner_and_keyring_arrive_late(self):
        with patch.object(startup, "secret_job") as job:
            self.bus.owner = ""
            self.controller.check()
            self.assertEqual(self.controller.retry.interval(), 2000)
            job.assert_not_called()
            self.bus.owner = ":fake.2"
            for value, error in ((None, "locked"), (None, None), (CANARY, None)):
                self.assertTrue(self.controller.retry.isActive())
                self.controller.retry.stop()
                self.controller.check()
                job.assert_called_with(PROFILE["task_id"], self.controller.loaded, allow_unlock=False)
                job.call_args.args[1](value, error)
        self.app.exit.assert_called_once_with(0)
        self.assertEqual(self.bus.calls[-2:], [("GetOverview", ()), ("Unlock", (CANARY,))])
        self.assertFalse(self.controller.retry.isActive())

    def test_wrong_or_unlocked_task_never_reads_a_secret(self):
        with patch.object(startup, "secret_job") as job:
            for change in ({"task_id": "other"}, {"username": "other"}, {"host": "other.invalid"},
                           {"connection": "connecting"}, {"connection": "paused"}, {"connection": "error"}):
                controller = startup.StartupUnlock(self.app)
                controller.bus.data.update(change)
                controller.check()
                self.assertTrue(controller.done)
            job.assert_not_called()

    def test_owner_replacement_discards_in_flight_password(self):
        with patch.object(startup, "secret_job") as job:
            self.controller.check()
            self.bus.owner = ":fake.2"
            job.call_args.args[1](CANARY, None)
        self.assertEqual(self.bus.calls, [("GetOverview", ())])
        self.assertTrue(self.controller.retry.isActive())

    def test_configuration_removed_during_lookup(self):
        with patch.object(startup, "secret_job") as job:
            self.controller.check()
            self.profile.return_value = None
            job.call_args.args[1](CANARY, None)
        self.app.exit.assert_called_once_with(1)
        self.assertEqual(self.bus.calls, [("GetOverview", ())] * 2)

    def test_already_unlocked_while_waiting_does_not_reconnect(self):
        with patch.object(startup, "secret_job") as job:
            self.controller.check()
            self.bus.data["connection"] = "connected"
            job.call_args.args[1](CANARY, None)
        self.app.exit.assert_called_once_with(0)
        self.assertEqual(self.bus.calls, [("GetOverview", ())] * 2)

    def test_timeout_ignores_late_keyring_result(self):
        with patch.object(startup, "secret_job") as job:
            self.controller.check()
            self.controller.limit.timeout.emit()
            job.call_args.args[1](CANARY, None)
        self.app.exit.assert_called_once_with(0)
        self.assertEqual(self.bus.calls, [("GetOverview", ())])
        self.assertIn("自动解锁超时", self.log.getvalue())
        self.assertNotIn(CANARY, self.log.getvalue())

    def test_missing_and_locked_diagnostics_never_log_raw_errors_or_identity(self):
        with patch.object(startup, "secret_job") as job:
            for error, reason in ((None, "未找到已保存的登录凭据"), (CANARY, "系统钥匙环不可用")):
                controller = startup.StartupUnlock(self.app)
                controller.check()
                job.call_args.args[1](None, error)
                controller.limit.timeout.emit()
                self.assertIn(reason, self.log.getvalue())
        for value in (CANARY, PROFILE["host"], PROFILE["task_id"], PROFILE["username"]):
            self.assertNotIn(value, self.log.getvalue())

    def test_real_worker_delivers_on_qt_thread_and_never_replays_unlock(self):
        self.bus.unlock_error = "timeout"
        loop = QEventLoop()
        self.app.exit.side_effect = lambda _code: loop.quit()
        timeout = QTimer()
        timeout.setSingleShot(True)
        timeout.timeout.connect(loop.quit)
        timeout.start(3000)
        with patch.object(credentials, "read_credential", return_value=(CANARY, None)) as read:
            loop.exec()
            self.controller.check()
        self.app.exit.assert_called_once_with(1)
        self.assertEqual(read.call_count, 1)
        self.assertFalse(read.call_args.kwargs["allow_unlock"])
        self.assertEqual(self.bus.calls.count(("Unlock", (CANARY,))), 1)
        self.assertTrue(all(thread == self.qt.thread() for thread in self.bus.threads))


class KeyringTests(unittest.TestCase):
    def test_kde_waits_for_pam_and_does_not_write_during_fallback(self):
        bus = FakeKWalletBus(running=())

        def read():
            return credentials.read_credential(PROFILE["task_id"], allow_unlock=False,
                                               environ={"XDG_CURRENT_DESKTOP": "KDE"},
                                               connection_factory=factory(bus))

        with patch.object(credentials, "_read_secret_service", return_value=None) as legacy:
            self.assertIsNone(read()[0])
            self.assertEqual(set(bus.methods()), {"NameHasOwner"})
            bus.running.add(V6)
            self.assertIsNone(read()[0])
            self.assertNotIn("open", bus.methods())
            bus.open = True
            legacy.return_value = "legacy-synthetic"
            self.assertEqual(read(), ("legacy-synthetic", None))
            self.assertNotIn("writePassword", bus.methods())
            bus.folders[FOLDER] = {PROFILE["task_id"]: CANARY}
            self.assertEqual(read(), (CANARY, None))
            self.assertFalse(bus.violations)

    def test_gnome_waits_for_secret_service_without_prompts(self):
        storage = Mock()
        collection = storage.Collection.return_value
        collection.is_locked.side_effect = [True, False]
        item = Mock()
        item.get_secret.return_value = CANARY.encode()
        collection.search_items.return_value = [item]
        with patch.dict(sys.modules, {"secretstorage": storage}):
            args = dict(allow_unlock=False, environ={"XDG_CURRENT_DESKTOP": "GNOME"},
                        connection_factory=factory(FakeKWalletBus(running=())))
            self.assertEqual(credentials.read_credential(PROFILE["task_id"], **args),
                             (None, credentials.KEYRING_UNAVAILABLE))
            self.assertEqual(credentials.read_credential(PROFILE["task_id"], **args), (CANARY, None))
        collection.unlock.assert_not_called()
        collection.search_items.assert_called_once_with({"application": "drive-native", "task": PROFILE["task_id"]})
        self.assertEqual(storage.dbus_init.return_value.close.call_count, 2)


if __name__ == "__main__":
    unittest.main(verbosity=2)
