"""登录自启纯标准库单元测试；不启动 Qt、不触碰真实用户单元。

运行：PYTHONPATH=desktop python3 desktop/tests/autostart_test.py
"""

import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from drive_native_gui import autostart
from drive_native_gui.autostart import (
    AutostartResult,
    CommandResult,
    UnitProbe,
    apply_autostart,
    autostart_state,
    build_state,
    command_error_text,
    current_executable,
    desktop_entry,
    quote_exec_argument,
    remove_desktop_entry,
    tray_installed,
    write_desktop_entry,
)

LAUNCHER = "/usr/bin/drive-native"


class FakeRunner:
    """按 argv 前缀返回预设结果，并记录调用顺序。"""

    def __init__(self, results=None, default=None, raises=None):
        self.results = dict(results or {})
        self.default = default
        self.raises = raises or {}
        self.calls = []

    def __call__(self, argv):
        argv = list(argv)
        self.calls.append(argv)
        joined = " ".join(argv)
        for key, value in self.raises.items():
            if key in joined:
                raise value
        for key, value in self.results.items():
            if key in joined:
                return value(argv) if callable(value) else value
        if self.default is not None:
            return self.default
        return CommandResult(tuple(argv), 0, "enabled\n", "")


def enabled(argv):
    return CommandResult(tuple(argv), 0, "enabled\n", "")


def disabled(argv):
    return CommandResult(tuple(argv), 1, "disabled\n", "")


def not_found(argv):
    return CommandResult(tuple(argv), 1, "", "Failed to enable unit: Unit file x.service does not exist.\n")


class AutostartTest(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="drive-native-autostart-")
        self.home = Path(self.scratch.name)
        self.env = patch.dict(
            os.environ,
            {
                "XDG_CONFIG_HOME": str(self.home / "config"),
                autostart.EXECUTABLE_ENV: LAUNCHER,
            },
        )
        self.env.start()

    def tearDown(self):
        self.env.stop()
        self.scratch.cleanup()

    # ---- 文件内容与 Exec 转义 -------------------------------------------------

    def test_desktop_entry_contains_required_keys_and_tray_exec(self):
        content = desktop_entry()
        for line in (
            "[Desktop Entry]",
            "Type=Application",
            "Name=Drive Native",
            f"Exec={LAUNCHER} --tray",
            "Icon=drivenative",
            "Terminal=false",
            "X-GNOME-Autostart-enabled=true",
            "X-KDE-autostart-after=panel",
        ):
            self.assertIn(line, content.splitlines(), line)
        self.assertTrue(content.endswith("\n"))

    def test_current_executable_prefers_system_launcher_then_falls_back(self):
        executable = self.home / "bin" / "drive-native"
        executable.parent.mkdir()
        executable.write_text("#!/bin/sh\n")
        executable.chmod(0o755)
        with patch.object(autostart, "SYSTEM_LAUNCHER", executable):
            os.environ.pop(autostart.EXECUTABLE_ENV, None)
            self.assertEqual(current_executable(), str(executable))
        with patch.object(autostart, "SYSTEM_LAUNCHER", self.home / "missing"):
            with patch.object(autostart.sys, "executable", str(self.home / "python3")):
                self.assertEqual(current_executable(), str(self.home / "python3"))
        os.environ[autostart.EXECUTABLE_ENV] = "relative/path"
        with self.assertRaises(ValueError):
            current_executable()

    def test_exec_quoting_escapes_reserved_characters_and_percent(self):
        weird = '/tmp/Weird Dir/答 案$`\\".run'
        quoted = quote_exec_argument(weird)
        self.assertTrue(quoted.startswith('"') and quoted.endswith('"'))
        self.assertIn("\\\\", quoted)  # 反斜杠双写
        self.assertIn('\\"', quoted)  # 双引号转义
        self.assertIn("\\$", quoted)
        self.assertIn("\\`", quoted)
        self.assertEqual(quote_exec_argument("/usr/bin/drive-native"), "/usr/bin/drive-native")
        self.assertEqual(quote_exec_argument("/tmp/100%.run"), '"/tmp/100%%.run"')
        for bad in ("", "a\nb", "a\x00b"):
            with self.assertRaises(ValueError, msg=repr(bad)):
                quote_exec_argument(bad)

    def test_desktop_entry_quotes_special_executable(self):
        weird = "/tmp/有 空格/drïve-native"
        content = desktop_entry(weird)
        exec_line = next(line for line in content.splitlines() if line.startswith("Exec="))
        self.assertEqual(exec_line, f'Exec="{weird}" --tray')

    # ---- 原子写入 / 删除 / 幂等 ----------------------------------------------

    def test_write_is_atomic_private_and_idempotent(self):
        target = write_desktop_entry()
        self.assertEqual(target, autostart.autostart_path())
        self.assertTrue(target.is_file())
        self.assertEqual(target.stat().st_mode & 0o777, 0o644)
        self.assertEqual(target.read_text(encoding="utf-8"), desktop_entry())
        self.assertTrue(tray_installed())
        first = target.read_text(encoding="utf-8")
        write_desktop_entry()
        self.assertEqual(target.read_text(encoding="utf-8"), first)
        leftovers = [path for path in target.parent.iterdir() if path != target]
        self.assertEqual(leftovers, [])

    def test_autostart_dir_must_be_absolute_and_not_symlinked(self):
        os.environ["XDG_CONFIG_HOME"] = "relative/config"
        with self.assertRaises(ValueError):
            autostart.autostart_dir()
        os.environ["XDG_CONFIG_HOME"] = str(self.home / "config")
        real = self.home / "real-autostart"
        real.mkdir(mode=0o700)
        link = self.home / "config" / "autostart"
        link.parent.mkdir(parents=True, exist_ok=True)
        link.symlink_to(real)
        with self.assertRaises(ValueError):
            write_desktop_entry()

    def test_remove_is_idempotent(self):
        write_desktop_entry()
        self.assertTrue(remove_desktop_entry())
        self.assertFalse(autostart.autostart_path().exists())
        self.assertFalse(remove_desktop_entry())
        self.assertFalse(tray_installed())

    def test_missing_tray_is_distinct_from_explicit_disable(self):
        self.assertTrue(autostart.should_enable_new_mount())
        self.assertFalse(remove_desktop_entry())
        path = autostart.autostart_dir() / autostart.LOGIN_FILENAME
        self.assertIn("Hidden=true", path.read_text().splitlines())
        self.assertTrue(autostart.login_disabled())
        self.assertFalse(autostart.should_enable_new_mount())
        write_desktop_entry()
        self.assertFalse(path.exists())
        self.assertTrue(autostart.should_enable_new_mount())

    def test_preserves_user_overrides_and_honors_hidden_old_tray(self):
        tray = write_desktop_entry()
        tray.write_text("[Desktop Entry]\nX-GNOME-Autostart-enabled=false\n")
        self.assertFalse(autostart.should_enable_new_mount())
        path = tray.with_name(autostart.LOGIN_FILENAME)
        override = "[Desktop Entry]\nName=My override\nHidden=true\n"
        path.write_text(override)
        remove_desktop_entry()
        write_desktop_entry()
        self.assertEqual(path.read_text(), override)
        self.assertTrue(autostart.login_disabled())
        self.assertFalse(autostart.should_enable_new_mount())

    def test_tray_installed_rejects_foreign_or_disabled_entries(self):
        write_desktop_entry()
        path = autostart.autostart_path()
        self.assertTrue(tray_installed())
        case = [("Hidden=true", False), ("Type=Link", False)]
        original = path.read_text(encoding="utf-8")
        path.write_text(original.replace("Terminal=false", "Hidden=true"), encoding="utf-8")
        self.assertFalse(tray_installed())
        path.write_text(original.replace("X-GNOME-Autostart-enabled=true",
                                         "X-GNOME-Autostart-enabled=false"), encoding="utf-8")
        self.assertFalse(tray_installed())
        path.write_text(original.replace(" --tray", ""), encoding="utf-8")
        self.assertFalse(tray_installed())
        path.write_text(original.replace("Type=Application", "Type=Link"), encoding="utf-8")
        self.assertFalse(tray_installed())
        path.unlink()
        elsewhere = self.home / "elsewhere.desktop"
        write_desktop_entry(path=elsewhere)
        path.symlink_to(elsewhere)
        self.assertFalse(tray_installed())
        del case

    def test_tray_installed_tolerates_extra_keys_and_comments(self):
        write_desktop_entry()
        path = autostart.autostart_path()
        original = path.read_text(encoding="utf-8")
        path.write_text("# generated\n\n" + original, encoding="utf-8")
        self.assertTrue(tray_installed())

    # ---- 单元状态聚合 ---------------------------------------------------------

    def test_state_all_units_and_tray_enabled(self):
        write_desktop_entry()
        state = autostart_state(["drive-native.service", "drive-native@abc.service"],
                                runner=FakeRunner())
        self.assertEqual(state.kind, "all")
        self.assertEqual((state.enabled, state.total), (2, 2))
        self.assertTrue(state.tray)
        self.assertIn("已启用", state.description())

    def test_state_partial_when_one_unit_disabled(self):
        write_desktop_entry()
        runner = FakeRunner(results={"drive-native@abc.service": disabled})
        state = autostart_state(["drive-native.service", "drive-native@abc.service"], runner=runner)
        self.assertEqual(state.kind, "partial")
        self.assertEqual((state.enabled, state.total), (1, 2))
        self.assertIn("部分启用", state.description())
        self.assertIn("1/2", state.description())

    def test_state_none_when_units_and_tray_disabled(self):
        state = autostart_state(["drive-native.service"], runner=FakeRunner(default=disabled([])))
        self.assertEqual(state.kind, "none")
        self.assertEqual(state.enabled, 0)
        self.assertFalse(state.tray)
        self.assertIn("未启用", state.description())

    def test_state_partial_when_units_enabled_but_tray_missing(self):
        state = autostart_state(["drive-native.service"], runner=FakeRunner())
        self.assertEqual(state.kind, "partial")
        self.assertIn("托盘自启未配置", state.description())

    def test_state_partial_tray_only_without_mounts(self):
        write_desktop_entry()
        state = autostart_state([], runner=FakeRunner())
        self.assertEqual(state.kind, "all")
        self.assertEqual(state.total, 0)
        self.assertIn("尚未添加挂载", state.description())

    def test_state_unknown_when_probe_fails(self):
        runner = FakeRunner(raises={"is-enabled": OSError("no session bus")})
        state = autostart_state(["drive-native.service"], runner=runner)
        self.assertEqual(state.kind, "unknown")
        self.assertIn("状态未知", state.description())

    def test_missing_legacy_unit_is_reported_but_not_fatal(self):
        write_desktop_entry()
        runner = FakeRunner(results={"drive-native.service": not_found})
        state = autostart_state(["drive-native.service", "drive-native@abc.service"], runner=runner)
        self.assertEqual(state.kind, "partial")
        self.assertEqual(state.enabled, 1)
        self.assertEqual(state.units[0].state, "not-found")
        self.assertTrue(any(probe.state == "not-found" for probe in state.units))

    def test_build_state_marks_unknown_units_in_partial(self):
        state = build_state(
            ["a.service", "b.service"],
            [UnitProbe("a.service", "enabled"), UnitProbe("b.service", "unknown", "bus error")],
            tray=True,
        )
        self.assertEqual(state.kind, "partial")
        self.assertIn("状态未知", state.description())

    def test_command_error_text_prefers_last_stderr_line_and_truncates(self):
        text = command_error_text(["systemctl", "--user", "enable", "x.service"],
                                  "", "first\nFailed to connect to bus\n", 1)
        self.assertIn("Failed to connect to bus", text)
        self.assertIn("x.service", text)
        long = command_error_text(["systemctl"], "", "x" * 500, 1)
        self.assertLess(len(long), 300)

    # ---- enable / disable 命令序列与错误收集 ---------------------------------

    def test_apply_enable_runs_each_unit_then_writes_tray_entry(self):
        runner = FakeRunner()
        result = apply_autostart(True, ["drive-native.service", "drive-native@abc.service"],
                                 runner=runner)
        self.assertIsInstance(result, AutostartResult)
        self.assertTrue(result.ok, result.errors)
        self.assertEqual(
            runner.calls,
            [
                ["/usr/bin/systemctl", "--user", "enable", "drive-native.service"],
                ["/usr/bin/systemctl", "--user", "enable", "drive-native@abc.service"],
            ],
        )
        self.assertTrue(autostart.autostart_path().is_file())
        self.assertTrue(result.tray_ok)

    def test_apply_enable_continues_after_missing_unit_and_reports_error(self):
        runner = FakeRunner(results={"drive-native.service": not_found})
        result = apply_autostart(True, ["drive-native.service", "drive-native@abc.service"],
                                 runner=runner)
        self.assertFalse(result.ok)
        self.assertEqual(len(result.errors), 1)
        self.assertIn("drive-native.service", result.errors[0])
        self.assertIn("does not exist", result.errors[0])
        self.assertEqual(len(runner.calls), 2)  # 缺失单元不中断后续单元
        self.assertTrue(autostart.autostart_path().is_file())

    def test_apply_enable_runner_exception_is_collected_and_file_still_written(self):
        runner = FakeRunner(raises={"enable": OSError("systemctl 不存在")})
        result = apply_autostart(True, ["drive-native.service"], runner=runner)
        self.assertFalse(result.ok)
        self.assertIn("systemctl 不存在", result.errors[0])
        self.assertTrue(autostart.autostart_path().is_file())

    def test_apply_disable_removes_units_and_tray_entry(self):
        write_desktop_entry()
        runner = FakeRunner()
        result = apply_autostart(False, ["drive-native.service"], runner=runner)
        self.assertTrue(result.ok, result.errors)
        self.assertEqual(
            runner.calls, [["/usr/bin/systemctl", "--user", "disable", "drive-native.service"]]
        )
        self.assertFalse(autostart.autostart_path().exists())
        self.assertTrue(result.tray_ok)

    def test_apply_disable_is_idempotent_without_file(self):
        runner = FakeRunner()
        result = apply_autostart(False, ["drive-native.service"], runner=runner)
        self.assertTrue(result.ok, result.errors)
        self.assertFalse(autostart.autostart_path().exists())
        self.assertTrue(result.tray_ok)

    def test_apply_disable_collects_unit_errors_but_still_removes_file(self):
        write_desktop_entry()
        runner = FakeRunner(results={"drive-native.service": not_found})
        result = apply_autostart(False, ["drive-native.service"], runner=runner)
        self.assertFalse(result.ok)
        self.assertIn("drive-native.service", result.errors[0])
        self.assertFalse(autostart.autostart_path().exists())

    def test_apply_uses_systemctl_override_for_tests(self):
        os.environ[autostart.SYSTEMCTL_ENV] = "/tmp/fake-systemctl"
        try:
            self.assertEqual(autostart.enable_argv("x.service"),
                             ["/tmp/fake-systemctl", "--user", "enable", "x.service"])
            self.assertEqual(autostart.query_argv("x.service"),
                             ["/tmp/fake-systemctl", "--user", "is-enabled", "x.service"])
        finally:
            os.environ.pop(autostart.SYSTEMCTL_ENV, None)


class CommandResultTests(unittest.TestCase):
    def test_only_accepts_successful_explicit_enablement(self):
        for status, text in ((0, "static"), (0, "alias"), (0, "masked-runtime"),
                             (0, ""), (1, "enabled"), (0, "disabled")):
            with self.subTest(status=status, text=text):
                result = CommandResult(("systemctl",), status, text)
                self.assertNotEqual(autostart.probe_from_result("x.service", result).state, "enabled")
        result = CommandResult(("systemctl",), 0, "enabled-runtime\n")
        self.assertEqual(autostart.probe_from_result("x.service", result).state, "enabled")

    def test_missing_bus_socket_is_not_a_missing_unit(self):
        result = CommandResult(("systemctl",), 1, "", "Failed to connect to bus: No such file or directory")
        self.assertEqual(autostart.probe_from_result("x.service", result).state, "unknown")

    def test_only_frozen_children_restore_host_library_path(self):
        env = {"LD_LIBRARY_PATH": "/app/_internal", "XDG_RUNTIME_DIR": "/run/mock"}
        with patch.dict(os.environ, env, clear=True):
            self.assertEqual(autostart.systemctl_environment(), env)
            with patch.object(sys, "frozen", True, create=True), patch.object(autostart.subprocess, "run") as run:
                autostart.run_command(["fake-systemctl"])
                self.assertEqual(run.call_args.kwargs["env"], {"XDG_RUNTIME_DIR": "/run/mock"})
                os.environ["LD_LIBRARY_PATH_ORIG"] = "/host"
                self.assertEqual(autostart.systemctl_environment()["LD_LIBRARY_PATH"], "/host")
                self.assertEqual(os.environ["LD_LIBRARY_PATH"], "/app/_internal")

    def test_probe_from_result_uses_returncode_then_state_text(self):
        self.assertEqual(
            autostart.probe_from_result("u", CommandResult(("systemctl",), 0, "enabled\n")).state,
            "enabled",
        )
        self.assertEqual(
            autostart.probe_from_result("u", CommandResult(("systemctl",), 1, "disabled\n")).state,
            "disabled",
        )
        self.assertEqual(
            autostart.probe_from_result("u", CommandResult(("systemctl",), 1, "not-found\n")).state,
            "not-found",
        )
        self.assertEqual(
            autostart.probe_from_result("u", CommandResult(("systemctl",), 1, "static\n")).state,
            "unknown",
        )
        unknown = autostart.probe_from_result("u", None)
        self.assertEqual(unknown.state, "unknown")
        self.assertTrue(unknown.error)

    def test_run_command_reports_missing_binary_without_raising(self):
        result = autostart.run_command(["/nonexistent/drive-native-systemctl"])
        self.assertEqual(result.returncode, 127)
        self.assertFalse(result.ok)


if __name__ == "__main__":
    unittest.main(verbosity=2)
