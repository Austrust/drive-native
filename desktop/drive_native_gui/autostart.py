"""登录自启：用户级 systemd 单元 + XDG autostart 托盘入口。

本模块只依赖标准库，便于宿主机 ``python3`` 直接运行单元测试；GUI 通过
``manager.LoginAutostart`` 用 QProcess 异步调用这里的命令构造函数，不在界面
线程里同步等待 ``systemctl``。

当前挂载和托盘的状态来源：

* 已配置挂载对应的用户单元 ``drive-native.service`` /
  ``drive-native@<slot>.service`` 的 ``systemctl --user is-enabled`` 状态；
* ``$XDG_CONFIG_HOME/autostart/drive-native-tray.desktop`` 是否存在且有效
  （默认 ``~/.config/autostart``）。

关闭自启时用 XDG 的 Hidden=true 覆盖系统登录恢复入口，让尚未创建的挂载
也能继承用户选择。``gui-settings.json`` 不保存自启开关。
"""

import os
import re
import stat
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

APPLICATION_NAME = "Drive Native"
AUTOSTART_FILENAME = "drive-native-tray.desktop"
LOGIN_FILENAME = "drive-native-login.desktop"
_DISABLED_LOGIN = (
    "[Desktop Entry]\nType=Application\nName=Drive Native\n"
    "Hidden=true\nX-Drive-Native-Managed=true\n"
)
# 打包安装后的固定入口；发行版打包会安装 /usr/bin/drive-native 并透传参数给 GUI。
SYSTEM_LAUNCHER = Path("/usr/bin/drive-native")
SYSTEMCTL = "/usr/bin/systemctl"
# 测试/开发隔离：设置后优先使用该命令，不落盘、不触碰真实用户单元。
SYSTEMCTL_ENV = "DRIVE_NATIVE_SYSTEMCTL"
# 测试/开发隔离：强制使用指定的 GUI 可执行文件路径（用于验证 Exec 转义）。
EXECUTABLE_ENV = "DRIVE_NATIVE_GUI_EXECUTABLE"
AUTOSTART_DIR_ENV = "XDG_CONFIG_HOME"

# is-enabled 也会对 static 等状态返回 0，只有以下两种状态授权登录启动。
ENABLED_UNIT_STATES = frozenset({"enabled", "enabled-runtime"})
NOT_ENABLED_UNIT_STATES = frozenset(
    {"disabled", "masked", "masked-runtime", "not-found", "linked", "linked-runtime"}
)
UNKNOWN_UNIT_STATES = frozenset(
    {"static", "alias", "indirect", "generated", "transient", "bad", "unknown"}
)

# Exec 中允许不加引号的字符集合；其余情况统一加双引号（见 Desktop Entry 规范）。
_EXEC_SAFE = frozenset(
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789/._+-@:"
)
_EXEC_FORBIDDEN = ("\x00", "\n", "\r")


@dataclass(frozen=True)
class CommandResult:
    """一次外部命令（默认 systemctl）执行结果，便于注入 fake runner。"""

    argv: tuple
    returncode: int
    stdout: str = ""
    stderr: str = ""

    @property
    def ok(self):
        return self.returncode == 0


@dataclass(frozen=True)
class UnitProbe:
    """单个用户单元的登录自启状态。"""

    unit: str
    state: str  # enabled | disabled | masked | not-found | unknown
    error: str = ""


@dataclass(frozen=True)
class AutostartState:
    """登录自启的聚合状态。kind: all | partial | none | unknown。"""

    kind: str
    enabled: int
    total: int
    tray: bool
    units: tuple = ()
    error: str = ""

    def description(self):
        if self.kind == "all":
            if self.total:
                return (
                    f"已启用：{self.total} 个挂载的后台同步服务与托盘都会在登录后自动启动。"
                )
            return "已启用：托盘会在登录后自动启动（尚未添加挂载）。"
        if self.kind == "partial":
            parts = []
            if self.total:
                parts.append(f"{self.enabled}/{self.total} 个挂载服务已启用")
            else:
                parts.append("尚未添加挂载")
            parts.append("托盘自启已配置" if self.tray else "托盘自启未配置")
            unknown = [probe.unit for probe in self.units if probe.state == "unknown"]
            if unknown:
                parts.append(f"{len(unknown)} 个服务状态未知")
            return "部分启用：" + "；".join(parts) + "。"
        if self.kind == "unknown":
            detail = f"（{self.error}）" if self.error else ""
            return f"状态未知：暂时无法读取登录自启状态{detail}。"
        return "未启用：登录后不会自动启动后台同步服务或托盘。"


@dataclass(frozen=True)
class AutostartResult:
    """enable/disable 一次操作的结果；errors 为空才算完全成功。"""

    enabled: bool
    errors: tuple = ()
    units: tuple = ()
    tray_ok: bool = False

    @property
    def ok(self):
        return not self.errors


def autostart_dir():
    """用户级 XDG autostart 目录（默认 ~/.config/autostart）。"""
    base = os.environ.get(AUTOSTART_DIR_ENV) or str(Path.home() / ".config")
    path = Path(base)
    if not path.is_absolute():
        raise ValueError("配置目录必须是绝对路径")
    return path / "autostart"


def autostart_path():
    return autostart_dir() / AUTOSTART_FILENAME


def systemctl_path():
    override = os.environ.get(SYSTEMCTL_ENV, "")
    return override or SYSTEMCTL


def current_executable():
    """托盘自启的 Exec 目标：/usr/bin/drive-native，否则当前可执行文件。"""
    override = os.environ.get(EXECUTABLE_ENV, "")
    if override:
        target = Path(override)
        if not target.is_absolute():
            raise ValueError("GUI 可执行文件路径必须是绝对路径")
        return str(target)
    if SYSTEM_LAUNCHER.is_file() and os.access(SYSTEM_LAUNCHER, os.X_OK):
        return str(SYSTEM_LAUNCHER)
    # PyInstaller 冻结后 sys.executable 即应用二进制本身；开发环境为 python。
    executable = sys.executable or sys.argv[0]
    target = Path(executable)
    if not target.is_absolute():
        target = Path.cwd() / target
    return str(target)


def quote_exec_argument(value):
    """按 Desktop Entry 规范引用一个 Exec 参数。"""
    value = str(value)
    if not value:
        raise ValueError("Exec 参数不能为空")
    for forbidden in _EXEC_FORBIDDEN:
        if forbidden in value:
            raise ValueError("Exec 参数不能包含控制字符")
    if all(character in _EXEC_SAFE for character in value) and "%" not in value:
        return value
    escaped = (
        value.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("`", "\\`")
        .replace("$", "\\$")
        .replace("%", "%%")
    )
    return '"' + escaped + '"'


def desktop_entry(executable=None):
    """生成托盘自启 desktop 文件内容（KDE/GNOME 均读取的 XDG 子集）。"""
    executable = current_executable() if executable is None else executable
    exec_line = f"{quote_exec_argument(executable)} --tray"
    return (
        "[Desktop Entry]\n"
        "Type=Application\n"
        "Version=1.0\n"
        f"Name={APPLICATION_NAME}\n"
        "Comment=登录后自动启动后台同步服务与系统托盘\n"
        f"Exec={exec_line}\n"
        "Icon=drivenative\n"
        "Terminal=false\n"
        "Categories=Network;FileTransfer;\n"
        "StartupNotify=false\n"
        "X-GNOME-Autostart-enabled=true\n"
        "X-KDE-autostart-after=panel\n"
        "X-KDE-autostart-phase=2\n"
        "X-Drive-Native-Managed=true\n"
    )


def _checked_autostart_dir(path):
    directory = Path(path).parent
    directory.mkdir(parents=True, mode=0o700, exist_ok=True)
    info = directory.lstat()
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        raise ValueError("自启目录不能是符号链接")
    if info.st_uid != os.getuid():
        raise ValueError("自启目录必须属于当前用户")
    return directory


def _write_entry(target, content):
    directory = _checked_autostart_dir(target)
    descriptor, temporary = tempfile.mkstemp(prefix=".drive-native-tray-", dir=directory)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as stream:
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        os.chmod(temporary, 0o644)
        os.replace(temporary, target)
        directory_fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)
    finally:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
    return target


def write_desktop_entry(executable=None, path=None):
    """原子写入托盘入口，同时撤销本应用创建的禁用覆盖。"""
    target = Path(path) if path is not None else autostart_path()
    _write_entry(target, desktop_entry(executable))
    override = target.with_name(LOGIN_FILENAME)
    if _read_text(override) == _DISABLED_LOGIN:
        override.unlink(missing_ok=True)
    return target


def remove_desktop_entry(path=None):
    """禁用系统级恢复入口并删除托盘文件，保留用户自定义的 XDG 覆盖。"""
    target = Path(path) if path is not None else autostart_path()
    override = target.with_name(LOGIN_FILENAME)
    if not os.path.lexists(override):
        _write_entry(override, _DISABLED_LOGIN)
    try:
        target.unlink()
        return True
    except FileNotFoundError:
        return False


def _read_text(path):
    try:
        descriptor = os.open(Path(path), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return None
    try:
        with os.fdopen(descriptor, "r", encoding="utf-8", errors="replace") as stream:
            info = os.fstat(stream.fileno())
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.getuid()
                or info.st_size > 65536
            ):
                return None
            return stream.read(65537)
    except (OSError, ValueError, UnicodeDecodeError):
        return None


def _desktop_values(content):
    values = {}
    in_entry = False
    for line in content.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.startswith("[") and stripped.endswith("]"):
            in_entry = stripped == "[Desktop Entry]"
            continue
        if not in_entry or "=" not in stripped:
            continue
        key, _, value = stripped.partition("=")
        values[key.strip()] = value.strip()
    return values


def _disabled(values):
    return (
        values.get("Hidden", "").lower() == "true"
        or values.get("X-GNOME-Autostart-enabled", "").lower() == "false"
    )


def login_disabled():
    """Respect the per-user XDG override even for a login job already queued."""
    path = autostart_dir() / LOGIN_FILENAME
    if not os.path.lexists(path):
        return False
    content = _read_text(path)
    return content is None or _disabled(_desktop_values(content))


def should_enable_new_mount():
    """A missing tray file is normal on upgrades. An explicit opt-out persists."""
    if login_disabled():
        return False
    path = autostart_path()
    if not os.path.lexists(path):
        return True
    content = _read_text(path)
    return content is not None and not _disabled(_desktop_values(content))


def tray_installed(path=None):
    """托盘自启文件是否存在且确实是 Drive Native 的 --tray 入口。"""
    target = Path(path) if path is not None else autostart_path()
    content = _read_text(target)
    if content is None:
        return False
    values = _desktop_values(content)
    if values.get("Type") != "Application":
        return False
    if _disabled(values):
        return False
    exec_value = values.get("Exec", "")
    if not exec_value:
        return False
    return "--tray" in exec_value.split()


def query_argv(unit):
    return [systemctl_path(), "--user", "is-enabled", unit]


def enable_argv(unit):
    return [systemctl_path(), "--user", "enable", unit]


def disable_argv(unit):
    return [systemctl_path(), "--user", "disable", unit]


def systemctl_environment():
    """宿主 systemctl 必须加载系统动态库，避免混用 PyInstaller 内的 OpenSSL。"""
    env = os.environ.copy()
    if getattr(sys, "frozen", False):
        if "LD_LIBRARY_PATH_ORIG" in env:
            env["LD_LIBRARY_PATH"] = env["LD_LIBRARY_PATH_ORIG"]
        else:
            env.pop("LD_LIBRARY_PATH", None)
    return env


def run_command(argv, timeout=15.0):
    """默认 runner：同步执行一条命令；异常留给调用方转成可读错误。"""
    try:
        completed = subprocess.run(
            list(argv),
            env=systemctl_environment(),
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except FileNotFoundError:
        return CommandResult(tuple(argv), 127, "", "未找到可执行文件")
    except (OSError, subprocess.SubprocessError) as error:
        return CommandResult(tuple(argv), -1, "", str(error))
    return CommandResult(tuple(argv), completed.returncode, completed.stdout, completed.stderr)


def probe_from_result(unit, result):
    """只把明确的 enabled 输出和成功返回码判为启用。"""
    if result is None:
        return UnitProbe(unit, "unknown", "无法执行 systemctl")
    if result.ok and result.stdout.strip() in ENABLED_UNIT_STATES:
        return UnitProbe(unit, "enabled")
    combined = (result.stdout + "\n" + result.stderr).strip()
    lowered = combined.lower()
    tokens = set(re.split(r"[\s,;:]+", lowered.replace(".", " ")))
    for state in ("not-found", "masked", "masked-runtime", "disabled", "linked", "linked-runtime"):
        if state in tokens:
            return UnitProbe(unit, state)
    # 早到的 systemctl 也会因用户总线套接字缺失而输出 No such file。
    # 只在明确提到服务单元时归为 not-found，连接失败仍可稍后重试。
    if (unit.lower() in lowered or "unit file" in lowered) and any(
        marker in lowered
        for marker in ("no such file", "could not be found", "does not exist", "not loaded")
    ):
        return UnitProbe(unit, "not-found")
    if result.returncode == 127:
        return UnitProbe(unit, "unknown", "未找到 systemctl")
    return UnitProbe(
        unit, "unknown", command_error_text(result.argv, result.stdout, result.stderr, result.returncode)
    )


def command_error_text(argv, stdout="", stderr="", returncode=None):
    """把失败命令压缩成一行可读错误（GUI 直接展示）。"""
    detail = ""
    for text in (stderr, stdout):
        lines = [line.strip() for line in (text or "").splitlines() if line.strip()]
        if lines:
            detail = lines[-1][:240]
            break
    if not detail:
        if returncode is None:
            detail = "无法执行命令"
        elif returncode == 127:
            detail = "未找到 systemctl"
        elif returncode < 0:
            detail = f"进程异常退出（{returncode}）"
        else:
            detail = f"退出码 {returncode}"
    return f"{' '.join(argv)} 失败：{detail}"


def _safe_probe(unit, runner):
    argv = query_argv(unit)
    try:
        return probe_from_result(unit, runner(argv))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        return UnitProbe(unit, "unknown", f"{' '.join(argv)} 失败：{error}")


def build_state(units, probes, tray, error=""):
    """根据逐个单元探针与托盘文件状态得出三态聚合。"""
    units = tuple(units)
    probes = tuple(probes)
    enabled = sum(1 for probe in probes if probe.state == "enabled")
    total = len(units)
    tray = bool(tray)
    unknown = any(probe.state == "unknown" for probe in probes)
    if total == 0:
        kind = "all" if tray else "none"
    elif enabled == total:
        kind = "all" if tray else "partial"
    elif enabled == 0:
        if unknown and not tray:
            kind = "unknown"
        else:
            kind = "partial" if tray else "none"
    else:
        kind = "partial"
    message = error
    if not message and unknown:
        message = next((probe.error for probe in probes if probe.error), "")
    return AutostartState(kind, enabled, total, tray, probes, message)


def autostart_state(units, runner=None, path=None):
    """同步查询聚合状态（宿主机测试用；GUI 走 QProcess 异步等价路径）。"""
    runner = run_command if runner is None else runner
    probes = [_safe_probe(unit, runner) for unit in units]
    return build_state(units, probes, tray_installed(path))


def _safe_command(runner, argv):
    try:
        return runner(argv)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        return CommandResult(tuple(argv), -1, "", str(error))


def apply_autostart(enabled, units, runner=None, path=None, executable=None):
    """启用/禁用登录自启：逐个单元执行、收集错误、再写/删托盘入口。

    单元缺失（例如只配置了实例挂载而 legacy 单元不存在）不会中断其余单元的
    处理；文件写删失败也会作为可读错误返回，而不是抛给界面线程。
    """
    runner = run_command if runner is None else runner
    errors = []
    units = tuple(units)
    if enabled:
        for unit in units:
            argv = enable_argv(unit)
            result = _safe_command(runner, argv)
            if not result.ok:
                errors.append(
                    command_error_text(argv, result.stdout, result.stderr, result.returncode)
                )
        tray_written = False
        try:
            write_desktop_entry(executable, path)
            tray_written = True
        except (OSError, ValueError) as error:
            errors.append(f"写入托盘自启文件失败：{error}")
        return AutostartResult(True, tuple(errors), units, tray_written)
    for unit in units:
        argv = disable_argv(unit)
        result = _safe_command(runner, argv)
        if not result.ok:
            errors.append(
                command_error_text(argv, result.stdout, result.stderr, result.returncode)
            )
    tray_removed = True
    try:
        remove_desktop_entry(path)
    except OSError as error:
        errors.append(f"删除托盘自启文件失败：{error}")
        tray_removed = False
    return AutostartResult(False, tuple(errors), units, tray_removed)
