"""Manual GUI unlock saves the password to the preferred keyring backend.

Only a password the user just typed in the GUI may be written back; the
automatic keyring path must never rewrite its own value, and a failed save must
never block or fail the unlock.  The keyring job is replaced by a recorder, so
no real keyring (and no real password) is involved.
"""

import os
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

from PySide6.QtCore import QObject, Signal, QCoreApplication, QEvent
from PySide6.QtWidgets import QApplication, QCheckBox

from drive_native_gui import autostart
from drive_native_gui.window import MainWindow

app = QApplication.instance() or QApplication([])

PROFILE = {
    "task_id": "synthetic-task",
    "host": "test.invalid",
    "username": "synthetic-user",
}
LOCKED = {
    "connection": "locked",
    "mounted": True,
    "pending_operations": 0,
    "mount": "/tmp/synthetic-mount",
    "task_id": PROFILE["task_id"],
    "host": PROFILE["host"],
    "username": PROFILE["username"],
}
SAVE_ERROR = "系统钥匙环不可用或尚未解锁，请手动输入密码。"


class Bus(QObject):
    changed = Signal()
    progress_changed = Signal()
    availability = Signal(bool)
    owner = ":1.synthetic"

    def __init__(self, parent=None, *, instance=None):
        super().__init__(parent)
        self.overview = dict(LOCKED)
        self.unlock_calls = []
        self.unlock_error = None

    def call(self, method, args=(), callback=None):
        if method == "GetOverview":
            callback(dict(self.overview), None)
        elif method == "Unlock":
            self.unlock_calls.append(list(args))
            if self.unlock_error is None:
                callback({"schema": 1, "ok": True}, None)
            else:
                callback(None, self.unlock_error)


class SecretJobRecorder:
    """Stands in for credentials.secret_job inside the window module."""

    def __init__(self):
        self.calls = []

    def __call__(self, task_id, callback, password=None):
        self.calls.append((task_id, callback, password))
        return SimpleNamespace(task_id=task_id)


class UnlockSaveTests(unittest.TestCase):
    def setUp(self):
        self.start_patch = patch.object(MainWindow, "start", lambda _window: None)
        self.start_patch.start()
        self.bus_patch = patch("drive_native_gui.window.ClientBus", Bus)
        self.bus_patch.start()
        self.save = SecretJobRecorder()
        self.secret_patch = patch("drive_native_gui.window.secret_job", self.save)
        self.secret_patch.start()
        self.window = MainWindow()
        self.window.profile = dict(PROFILE)
        self.window.refresh_timer.stop()

    def tearDown(self):
        self.secret_patch.stop()
        self.bus_patch.stop()
        self.start_patch.stop()
        self.window.close()
        self.window.deleteLater()
        QCoreApplication.sendPostedEvents(None, QEvent.DeferredDelete)

    def dialog_unlock(self, password="manual-secret"):
        self.window.unlock_if_matching(password, remember=True)
        self.assertEqual(self.window.bus.unlock_calls, [[password]])

    def test_dialog_unlock_saves_password_after_success(self):
        self.dialog_unlock()
        self.assertEqual(len(self.save.calls), 1)
        task_id, callback, password = self.save.calls[0]
        self.assertEqual((task_id, password), (PROFILE["task_id"], "manual-secret"))
        self.assertIsNotNone(self.window.keyring_save_job)
        callback(True, None)
        self.assertIn("已保存到系统钥匙环", self.window.keyring_notice.text())
        self.assertFalse(self.window.keyring_notice.isHidden())
        self.assertTrue(self.window.banner.isHidden())

    def test_save_failure_is_gentle_and_does_not_fail_unlock(self):
        self.dialog_unlock()
        callback = self.save.calls[0][1]
        callback(None, SAVE_ERROR)
        self.assertIn("未能保存到系统钥匙环", self.window.keyring_notice.text())
        self.assertIn("本次可连接", self.window.keyring_notice.text())
        self.assertTrue(self.window.banner.isHidden())
        # The unlock itself already happened; nothing rolled it back.
        self.assertEqual(self.window.bus.unlock_calls, [["manual-secret"]])

    def test_unlock_failure_never_saves(self):
        self.window.bus.unlock_error = "timeout"
        self.window.unlock_if_matching("manual-secret", remember=True)
        self.assertEqual(self.save.calls, [])
        self.assertIn("操作未完成", self.window.banner.text())
        self.assertFalse(self.window.banner.isHidden())

    def test_automatic_keyring_path_does_not_rewrite(self):
        self.window.keyring_loaded("auto-secret", None)
        self.assertEqual(self.window.bus.unlock_calls, [["auto-secret"]])
        self.assertEqual(self.save.calls, [])

    def test_pending_password_saves_only_when_remembered(self):
        for remember in (True, False):
            self.save.calls.clear()
            self.window.bus.unlock_calls.clear()
            self.window.pending_password = "pending-secret"
            self.window.pending_password_remember = remember
            self.window.received_overview(dict(LOCKED), None)
            self.assertIsNone(self.window.pending_password)
            self.assertFalse(self.window.pending_password_remember)
            if remember:
                self.assertEqual(len(self.save.calls), 1)
                self.assertEqual(self.save.calls[0][2], "pending-secret")
            else:
                self.assertEqual(self.save.calls, [])
            self.window.bus.unlock_calls.clear()
        self.save.calls.clear()

    def test_wizard_remember_checkbox_decides_pending_save(self):
        with patch.object(MainWindow, "start_service", lambda _window, *, enable=False: None):
            checkbox = QCheckBox()
            checkbox.setChecked(True)
            self.window.wizard = SimpleNamespace(remember=checkbox)
            self.window.configured(dict(PROFILE), "wizard-secret")
            self.assertTrue(self.window.pending_password_remember)
            # The wizard saved it itself on success; an unchecked box must not
            # be overridden later by the pending-password path.
            self.window.pending_password = "wizard-secret"
            checkbox.setChecked(False)
            self.window.configured(dict(PROFILE), "wizard-secret")
            self.assertFalse(self.window.pending_password_remember)

    def test_new_mount_honors_login_opt_out_while_manual_start_never_enables(self):
        with tempfile.TemporaryDirectory() as home, patch.dict(os.environ, {"XDG_CONFIG_HOME": home}), \
                patch.object(self.window.launcher, "start") as start:
            self.window.configured(dict(PROFILE), "wizard-secret")
            start.assert_called_once_with(enable=True)
            start.reset_mock()
            autostart.remove_desktop_entry()
            self.window.configured(dict(PROFILE), "wizard-secret")
            start.assert_called_once_with(enable=False)
            start.reset_mock()
            autostart.write_desktop_entry(executable="/fake/drive-native")
            self.assertTrue(self.window.start_mount())
            start.assert_called_once_with(enable=False)

    def test_unlock_dialog_path_saves(self):
        with patch("drive_native_gui.window.QInputDialog.getText", return_value=("dialog-secret", True)):
            self.window.configure_account()
        self.assertEqual(self.window.bus.unlock_calls, [["dialog-secret"]])
        self.assertEqual(len(self.save.calls), 1)
        self.assertEqual(self.save.calls[0][2], "dialog-secret")

    def test_unlock_dialog_cancel_does_nothing(self):
        with patch("drive_native_gui.window.QInputDialog.getText", return_value=("", False)):
            self.window.configure_account()
        self.assertEqual(self.window.bus.unlock_calls, [])
        self.assertEqual(self.save.calls, [])

    def test_new_manual_attempt_clears_stale_notice(self):
        self.window.show_keyring_notice("old notice")
        self.assertFalse(self.window.keyring_notice.isHidden())
        with patch("drive_native_gui.window.QInputDialog.getText", return_value=("dialog-secret", True)):
            self.window.configure_account()
        self.assertTrue(self.window.keyring_notice.isHidden())

    def test_mismatched_task_never_sends_password(self):
        self.window.bus.overview = dict(LOCKED, task_id="different-task")
        self.window.unlock_if_matching("manual-secret", remember=True)
        self.assertEqual(self.window.bus.unlock_calls, [])
        self.assertEqual(self.save.calls, [])
        self.assertIn("不一致", self.window.banner.text())


if __name__ == "__main__":
    if not unittest.main(exit=False, verbosity=2).result.wasSuccessful():
        raise SystemExit(1)
    print('{"passed": true, "manual_unlock_save": "preferred-backend"}')
