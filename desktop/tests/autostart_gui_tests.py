"""登录自启 GUI 回归：设置页三态开关、QProcess 异步 enable/disable、--tray 模式。

全程使用临时 XDG_CONFIG_HOME 与 fake systemctl（DRIVE_NATIVE_SYSTEMCTL），不触碰
真实用户 systemd 单元或 ~/.config/autostart。
"""

import os
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from PySide6.QtCore import QObject, Qt, QCoreApplication, QEvent, Signal
from PySide6.QtWidgets import QApplication, QMainWindow

from drive_native_gui import autostart, config
from drive_native_gui import __main__ as entry
from drive_native_gui.manager import MountManager
from drive_native_gui.window import MainWindow

APP = QApplication.instance() or QApplication([])
A, B = "a" * 32, "b" * 32

FAKE_SYSTEMCTL = """#!/bin/sh
state=${FAKE_SYSTEMCTL_STATE:?}
log="$state/calls.log"
printf '%s\\n' "$*" >> "$log"
if [ "$1" = "--user" ]; then shift; fi
action=$1
unit=$2
case "$action" in
  is-enabled)
    if [ -f "$state/$unit" ]; then echo enabled; exit 0; else echo disabled; exit 1; fi ;;
  enable)
    : > "$state/$unit"; exit 0 ;;
  disable)
    rm -f "$state/$unit"; exit 0 ;;
esac
exit 1
"""

FAILING_SYSTEMCTL = """#!/bin/sh
state=${FAKE_SYSTEMCTL_STATE:?}
printf '%s\\n' "$*" >> "$state/calls.log"
if [ "$1" = "--user" ]; then shift; fi
action=$1
if [ "$action" = "is-enabled" ]; then echo disabled; exit 1; fi
echo "Failed to enable unit: Interactive authentication required." >&2
exit 1
"""


def wait_for(predicate, timeout=10.0):
    limit = time.monotonic() + timeout
    while time.monotonic() < limit:
        APP.processEvents()
        if predicate():
            return True
        time.sleep(0.01)
    APP.processEvents()
    return predicate()


class Bus(QObject):
    changed = Signal()
    changed2 = Signal(object)
    progress_changed = Signal()
    availability = Signal(bool)
    owner = ":1.synthetic"

    def __init__(self, parent=None, *, instance=None):
        super().__init__(parent)
        self.instance = instance
        self.calls = []
        self.waiting = []

    def call(self, method, args=(), callback=None):
        self.calls.append(method)
        if callback:
            self.waiting.append((method, callback))


class Launcher(QObject):
    completed = Signal(object)

    def __init__(self, parent=None, *, managed=True, unit="", instance=None):
        super().__init__(parent)
        self.managed = managed
        self.unit = unit
        self.instance = instance

    def start(self, enable=True):
        return None


class AutostartGuiTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="drive-native-autostart-gui-")
        root = Path(self.tmp.name)
        self.config_home = root / "config"
        self.config_home.mkdir()
        self.state = root / "systemd"
        self.state.mkdir()
        self.fake_systemctl = root / "fake-systemctl"
        self.fake_systemctl.write_text(FAKE_SYSTEMCTL, encoding="utf-8")
        self.fake_systemctl.chmod(0o755)
        self.failing_systemctl = root / "failing-systemctl"
        self.failing_systemctl.write_text(FAILING_SYSTEMCTL, encoding="utf-8")
        self.failing_systemctl.chmod(0o755)
        self.env = patch.dict(
            os.environ,
            {
                "XDG_CONFIG_HOME": str(self.config_home),
                "DRIVE_NATIVE_SYSTEMCTL": str(self.fake_systemctl),
                "FAKE_SYSTEMCTL_STATE": str(self.state),
                "DRIVE_NATIVE_GUI_EXECUTABLE": "/usr/bin/drive-native",
                "DRIVE_NATIVE_INSTANCE": B,
            },
        )
        self.env.start()
        self.records = [
            (
                slot,
                {
                    "schema": 1,
                    "task_id": "task-" + slot,
                    "mount": str(root / slot),
                    "scope": {"path": "/"},
                    "host": "fixture",
                    "username": "synthetic",
                },
            )
            for slot in (A, B)
        ]
        self.patches = [
            patch("drive_native_gui.manager.profile_records", lambda: list(self.records)),
            patch("drive_native_gui.manager.ClientBus", Bus),
            patch("drive_native_gui.window.ClientBus", Bus),
            patch("drive_native_gui.manager.ServiceLauncher", Launcher),
            patch.object(MainWindow, "start", lambda _: None),
        ]
        for patcher in self.patches:
            patcher.start()
        self.window = MountManager()
        self.window.show()
        APP.processEvents()

    def tearDown(self):
        self.window.login_autostart.stop()
        APP.processEvents()
        time.sleep(0.01)
        APP.processEvents()
        self.window.tray.icon.hide()
        self.window.hide()
        self.window.deleteLater()
        QCoreApplication.sendPostedEvents(None, QEvent.DeferredDelete)
        for patcher in reversed(self.patches):
            patcher.stop()
        self.env.stop()
        self.tmp.cleanup()

    # ---- helpers -----------------------------------------------------------

    def calls(self):
        log = self.state / "calls.log"
        return log.read_text(encoding="utf-8").splitlines() if log.exists() else []

    def unit_files(self):
        return sorted(
            path.name for path in self.state.iterdir() if path.name != "calls.log"
        )

    def open_settings(self):
        self.window.show_settings()
        self.assertTrue(wait_for(lambda: self.window.autostart_state is not None))
        APP.processEvents()
        return self.window.autostart_state

    # ---- 设置页与真实状态 ---------------------------------------------------

    def test_settings_page_has_autostart_switch_and_queries_real_state(self):
        check = self.window.login_autostart_check
        self.assertIn("登录时自动启动 Drive Native", check.text())
        self.assertIn("后台同步 + 托盘", check.text())
        self.assertEqual(check.accessibleName(), "登录时自动启动 Drive Native")
        self.assertTrue(check.isTristate())
        state = self.open_settings()
        self.assertEqual(state.kind, "none")
        self.assertEqual(check.checkState(), Qt.Unchecked)
        self.assertIn("未启用", self.window.login_autostart_status.text())
        queries = [line for line in self.calls() if "is-enabled" in line]
        self.assertEqual(len(queries), 2)
        self.assertTrue(any(config.service_unit(A) in line for line in queries))
        self.assertTrue(any(config.service_unit(B) in line for line in queries))

    def test_enable_then_disable_runs_unit_commands_and_manages_tray_entry(self):
        self.open_settings()
        self.window.login_autostart_check.click()
        self.assertTrue(
            wait_for(
                lambda: self.window.autostart_state is not None
                and self.window.autostart_state.kind == "all"
            )
        )
        self.assertTrue(wait_for(lambda: not self.window.autostart_busy))
        self.assertEqual(self.unit_files(), sorted([config.service_unit(A), config.service_unit(B)]))
        enabling = [line for line in self.calls() if " enable " in line]
        self.assertEqual(len(enabling), 2)
        self.assertIn("已开启登录自启", self.window.settings_message.text())
        entry_path = autostart.autostart_path()
        self.assertTrue(entry_path.is_file())
        content = entry_path.read_text(encoding="utf-8")
        self.assertIn("Type=Application", content)
        self.assertIn("Exec=", content)
        self.assertIn("--tray", content)
        self.assertIn("X-GNOME-Autostart-enabled=true", content)
        self.assertIn("X-KDE-autostart-after=panel", content)
        self.assertEqual(entry_path.stat().st_mode & 0o777, 0o644)
        self.assertEqual(self.window.login_autostart_check.checkState(), Qt.Checked)

        self.window.login_autostart_check.click()
        self.assertTrue(
            wait_for(
                lambda: self.window.autostart_state is not None
                and self.window.autostart_state.kind == "none"
            )
        )
        self.assertTrue(wait_for(lambda: not self.window.autostart_busy))
        self.assertEqual(self.unit_files(), [])
        self.assertFalse(entry_path.exists())
        self.assertIn("已关闭登录自启", self.window.settings_message.text())
        disabling = [line for line in self.calls() if " disable " in line]
        self.assertEqual(len(disabling), 2)
        self.assertEqual(self.window.login_autostart_check.checkState(), Qt.Unchecked)

    def test_enable_is_idempotent_and_writes_tray_entry_once(self):
        self.open_settings()
        controller = self.window.login_autostart
        entry_path = autostart.autostart_path()
        controller.set_enabled(True, self.window.login_autostart_units())
        self.assertTrue(wait_for(lambda: entry_path.is_file() and
                                 self.window.autostart_state is not None
                                 and self.window.autostart_state.kind == "all"))
        first = entry_path.read_text(encoding="utf-8")
        controller.set_enabled(True, self.window.login_autostart_units())
        self.assertTrue(wait_for(lambda: len(
            [line for line in self.calls() if " enable " in line]) == 4))
        self.assertTrue(wait_for(lambda: entry_path.is_file() and
                                 self.window.autostart_state is not None
                                 and self.window.autostart_state.kind == "all"))
        self.assertEqual(entry_path.read_text(encoding="utf-8"), first)
        self.assertEqual(self.unit_files(), sorted([config.service_unit(A), config.service_unit(B)]))

    def test_partial_state_is_shown_as_tristate_and_click_enables_rest(self):
        (self.state / config.service_unit(A)).touch()
        state = self.open_settings()
        self.assertEqual(state.kind, "partial")
        self.assertEqual(self.window.login_autostart_check.checkState(), Qt.PartiallyChecked)
        self.assertIn("部分启用", self.window.login_autostart_status.text())
        self.assertIn("1/2", self.window.login_autostart_status.text())
        self.window.login_autostart_check.click()
        self.assertTrue(
            wait_for(
                lambda: self.window.autostart_state is not None
                and self.window.autostart_state.kind == "all"
            )
        )
        self.assertTrue(wait_for(lambda: not self.window.autostart_busy))
        self.assertEqual(self.unit_files(), sorted([config.service_unit(A), config.service_unit(B)]))
        self.assertTrue(autostart.autostart_path().is_file())

    def test_apply_errors_are_visible_and_do_not_block_tray_entry(self):
        os.environ["DRIVE_NATIVE_SYSTEMCTL"] = str(self.failing_systemctl)
        self.open_settings()
        self.window.login_autostart_check.click()
        self.assertTrue(wait_for(lambda: not self.window.autostart_busy and
                                 "未完全生效" in self.window.settings_message.text()))
        message = self.window.settings_message.text()
        self.assertIn("未完全生效", message)
        self.assertIn("enable", message)
        self.assertIn(message, self.window.message.text())
        self.assertIn("Failed to enable unit", message)
        # 单元命令失败时仍会写入托盘入口，状态显示为部分启用。
        self.assertTrue(autostart.autostart_path().is_file())
        self.assertTrue(
            wait_for(
                lambda: self.window.autostart_state is not None
                and self.window.autostart_state.kind == "partial"
            )
        )
        self.assertIn("部分启用", self.window.login_autostart_status.text())

    def test_missing_systemctl_reports_unknown_state_without_crashing(self):
        os.environ["DRIVE_NATIVE_SYSTEMCTL"] = str(Path(self.tmp.name) / "missing-systemctl")
        state = self.open_settings()
        self.assertEqual(state.kind, "unknown")
        self.assertEqual(self.window.login_autostart_check.checkState(), Qt.PartiallyChecked)
        self.assertIn("状态未知", self.window.login_autostart_status.text())
        self.assertFalse(autostart.autostart_path().exists())


class TrayOnlyWindowTests(unittest.TestCase):
    """窗口从不 show 时，托盘图标与轮询定时器仍然存在并运行（--tray 的前提）。"""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="drive-native-tray-only-")
        self.env = patch.dict(
            os.environ,
            {
                "XDG_CONFIG_HOME": str(Path(self.tmp.name) / "config"),
                "DRIVE_NATIVE_INSTANCE": "",
            },
        )
        self.env.start()
        self.window = MountManager()

    def tearDown(self):
        self.window.login_autostart.stop()
        self.window.tray.icon.hide()
        self.window.deleteLater()
        QCoreApplication.sendPostedEvents(None, QEvent.DeferredDelete)
        self.env.stop()
        self.tmp.cleanup()

    def test_window_hidden_tray_and_polling_stay_active(self):
        self.assertFalse(self.window.isVisible())
        self.assertTrue(self.window.tray.icon.isVisible())
        self.assertTrue(self.window.timer.isActive())            # 挂载目录轮询
        self.assertTrue(self.window.transfer_timer.isActive())   # 托盘传输状态轮询
        self.assertTrue(self.window.tray.monitor.isActive())     # 托盘可达性监控
        self.window.tray.rebuild_menu()
        self.assertIsNotNone(self.window.tray.menu)


class FakeBus:
    def __init__(self, connected=True):
        self.connected = connected

    def isConnected(self):
        return self.connected


class FakeInstance:
    def __init__(self, primary=True, connected=True):
        self.primary = primary
        self.bus = FakeBus(connected)
        self.calls = []
        self.handler = None

    def claim_or_activate(self, task="", name="", *, activate=True):
        self.calls.append((task, name, activate))
        return self.primary

    def bind(self, handler):
        self.handler = handler


class FakeTray:
    def __init__(self, available=True, raises=False):
        self._available = available
        self._raises = raises
        self.icon_visible = True

    def available(self):
        if self._raises:
            raise RuntimeError("tray backend crashed")
        return self._available


class FakeLabel:
    def __init__(self):
        self.text = ""

    def setText(self, value):
        self.text = value


class FakeManager(QMainWindow):
    instances = []
    tray_available = True
    tray_raises = False

    def __init__(self):
        super().__init__()
        FakeManager.instances.append(self)
        self.activated = []
        self.shown = 0
        self.tray = FakeTray(FakeManager.tray_available, FakeManager.tray_raises)
        self.message = FakeLabel()

    def activate(self, task="", name=""):
        self.activated.append((task, name))

    def show(self):
        self.shown += 1


class TrayModeTests(unittest.TestCase):
    def setUp(self):
        FakeManager.instances = []
        self.old = os.environ.pop("DRIVE_NATIVE_INSTANCE", None)
        self.quit_on_close = APP.quitOnLastWindowClosed()
        self.patches = [
            patch.object(entry.sys, "argv", ["drive-native"]),
            patch("drive_native_gui.instance.GuiInstance", lambda app: self.instance),
            patch("drive_native_gui.manager.MountManager", FakeManager),
            patch("drive_native_gui.theme.install_theme", lambda app: None),
        ]

    def tearDown(self):
        APP.setQuitOnLastWindowClosed(self.quit_on_close)
        for patcher in reversed(self.patches):
            patcher.stop()
        if self.old is not None:
            os.environ["DRIVE_NATIVE_INSTANCE"] = self.old
        FakeManager.instances = []

    def start(self, argv, primary=True, connected=True, tray_available=True,
              tray_raises=False):
        self.instance = FakeInstance(primary, connected)
        FakeManager.tray_available = tray_available
        FakeManager.tray_raises = tray_raises
        for patcher in self.patches:
            patcher.start()
        result = entry.main(list(argv), run_loop=False)
        return result, self.instance

    def test_tray_and_autostart_flags_are_parsed(self):
        self.assertTrue(entry.parse_args(["--tray"]).tray)
        self.assertTrue(entry.parse_args(["--autostart"]).tray)
        self.assertFalse(entry.parse_args([]).tray)

    def test_tray_mode_only_starts_tray_and_never_shows_main_window(self):
        result, instance = self.start(["--tray"])
        self.assertEqual(result, 0)
        self.assertEqual(instance.calls, [("", "", False)])
        self.assertEqual(len(FakeManager.instances), 1)
        window = FakeManager.instances[0]
        self.assertIs(instance.handler.__self__, window)
        self.assertEqual(instance.handler.__func__.__name__, "activate")
        self.assertEqual(window.shown, 0)
        self.assertEqual(window.activated, [])
        self.assertFalse(APP.quitOnLastWindowClosed())

    def test_normal_mode_activates_and_shows_main_window(self):
        result, instance = self.start([])
        self.assertEqual(result, 0)
        self.assertEqual(instance.calls, [("", "", True)])
        window = FakeManager.instances[0]
        self.assertEqual(window.shown, 1)
        self.assertEqual(window.activated, [("", "")])

    def test_tray_mode_with_existing_gui_exits_quietly_without_window(self):
        result, instance = self.start(["--tray"], primary=False)
        self.assertEqual(result, 0)
        self.assertEqual(instance.calls, [("", "", False)])
        self.assertEqual(FakeManager.instances, [])

    def test_tray_mode_passes_task_without_activating(self):
        result, instance = self.start(["--tray", "--task", A])
        self.assertEqual(result, 0)
        self.assertEqual(instance.calls, [(A, "", False)])
        window = FakeManager.instances[0]
        self.assertEqual(window.activated, [])

    def test_tray_mode_without_tray_falls_back_to_main_window(self):
        result, _instance = self.start(["--tray"], tray_available=False)
        self.assertEqual(result, 0)
        window = FakeManager.instances[0]
        self.assertEqual(window.shown, 1)
        self.assertEqual(window.activated, [("", "")])
        self.assertIn("托盘不可用", window.message.text)
        self.assertIn("已打开主窗口", window.message.text)
        self.assertFalse(APP.quitOnLastWindowClosed())

    def test_tray_mode_without_session_bus_falls_back_to_main_window(self):
        result, _instance = self.start(["--tray"], connected=False)
        self.assertEqual(result, 0)
        window = FakeManager.instances[0]
        self.assertEqual(window.shown, 1)
        self.assertEqual(window.activated, [("", "")])
        self.assertIn("会话总线", window.message.text)
        self.assertIn("已打开主窗口", window.message.text)

    def test_tray_availability_error_falls_back_to_main_window(self):
        result, _instance = self.start(["--tray"], tray_raises=True)
        self.assertEqual(result, 0)
        window = FakeManager.instances[0]
        self.assertEqual(window.shown, 1)
        self.assertIn("托盘不可用", window.message.text)

    def test_tray_mode_manager_init_failure_shows_visible_error(self):
        self.instance = FakeInstance()
        for patcher in self.patches:
            patcher.start()
        with patch("drive_native_gui.manager.MountManager",
                   side_effect=RuntimeError("no tray backend")), \
                patch("PySide6.QtWidgets.QMessageBox.critical") as critical:
            result = entry.main(["--tray"], run_loop=False)
        self.assertEqual(result, 1)
        self.assertEqual(FakeManager.instances, [])
        critical.assert_called_once()
        self.assertIn("界面初始化失败", critical.call_args.args[2])


if __name__ == "__main__":
    unittest.main(verbosity=2)
