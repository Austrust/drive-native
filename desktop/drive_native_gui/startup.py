"""Recover enabled mounts on desktop login and unlock each in its own user unit."""

import os
import resource
import sys
import time
from PySide6.QtCore import QCoreApplication, QObject, QTimer, Slot
from . import autostart
from .bus import ClientBus
from .config import config_path, load_profile, service_unit
from .credentials import secret_job
from .lifecycle import same_task


def _diagnose(message):
    # Never pass exception text, service replies, account identifiers or secrets.
    print(f"Drive Native: {message}", file=sys.stderr, flush=True)


def _session_bus():
    # An early user manager can predate the display manager's session import.
    # Qt, Jeepney and SecretStorage must all see the same user bus.
    runtime = os.environ.get("XDG_RUNTIME_DIR", "")
    if not os.environ.get("DBUS_SESSION_BUS_ADDRESS") and os.path.isabs(runtime):
        os.environ["DBUS_SESSION_BUS_ADDRESS"] = "unix:path=" + os.path.join(runtime, "bus")


def _has_identity(profile):
    return isinstance(profile, dict) and all(
        isinstance(profile.get(key), str) and profile[key] for key in ("task_id", "host", "username")
    )


def _configured_slots():
    # One damaged profile must not suppress the other mounts. config_path and
    # load_profile enforce slot syntax, file ownership, permissions and schema.
    directory = config_path("").parent / "profiles"
    slots = [""]
    if not directory.is_symlink():
        slots.extend(path.stem for path in sorted(directory.glob("*.json")))
    for slot in slots:
        try:
            if _has_identity(load_profile(slot)):
                yield slot
        except (OSError, ValueError, AttributeError):
            continue


def _recover_slot(slot, runner):
    unit = service_unit(slot)
    result = runner(autostart.query_argv(unit))
    state = autostart.probe_from_result(unit, result).state
    if state != "enabled":
        return state != "unknown" or result.stdout.strip() in autostart.UNKNOWN_UNIT_STATES

    ctl = [autostart.systemctl_path(), "--user"]
    active = runner([*ctl, "is-active", unit])
    if active.ok and active.stdout.strip() == "active":
        # A lingering user manager may have exhausted the early unlock window
        # hours ago. Restart only the bounded helper, never a live filesystem.
        unlock = unit.replace("drive-native", "drive-native-unlock", 1)
        return runner([*ctl, "--no-block", "restart", unlock]).ok
    if active.stdout.strip() in ("inactive", "failed", "activating"):
        # An idempotent start also covers an in-progress login. ExecStartPost
        # schedules the unlock after fsd has acquired its D-Bus name.
        return runner([*ctl, "--no-block", "start", unit]).ok
    # In particular never undo an explicit stop while the unit is deactivating.
    return active.stdout.strip() == "deactivating"


def login_main():
    """XDG entry point. No window, wallet access, unit enablement or mount restart."""
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    if "DRIVE_NATIVE_BIN_DIR" in os.environ:
        return 0
    _session_bus()
    try:
        if autostart.login_disabled():
            return 0
        pending = list(_configured_slots())
    except (ValueError, OSError):
        _diagnose("登录恢复无法读取配置目录。")
        return 1

    # Retry only incomplete requests while the user bus/manager comes online.
    # Once a request was accepted we must not resurrect a later manual stop.
    def run(argv):
        return autostart.run_command(argv, timeout=5)

    for delay in (0, 1, 2, 4, 8, 15):
        if not pending:
            return 0
        if delay:
            time.sleep(delay)
        if autostart.login_disabled():
            return 0
        pending = [slot for slot in pending if not _recover_slot(slot, run)]
    if pending:
        _diagnose("登录恢复未能确认挂载服务状态或提交启动请求，请检查用户服务。")
        return 1
    return 0


class StartupUnlock(QObject):
    def __init__(self, app):
        super().__init__(app)
        self.app = app
        self.profile = load_profile()
        self.bus = ClientBus(self)
        self.bus.changed.connect(self.schedule)
        self.bus.availability.connect(lambda _: self.schedule())
        self.busy = False
        self.done = False
        self.job = None
        self.retry = QTimer(self)
        self.retry.setSingleShot(True)
        self.next_delay = 2000
        self.retry.timeout.connect(self.check)
        self.limit = QTimer(self)
        self.limit.setSingleShot(True)
        self.limit.setInterval(300000)
        self.waiting = "后台服务尚未就绪"
        self.limit.timeout.connect(self.timed_out)
        self.limit.start()
        QTimer.singleShot(0, self.check)

    def schedule(self):
        if not self.done and not self.busy and not self.retry.isActive():
            self.retry.start(self.next_delay)
            # Avoid hammering a locked or absent keyring throughout a slow login.
            self.next_delay = min(15000, self.next_delay * 2)

    def check(self):
        if self.done or self.busy:
            return
        if not _has_identity(self.profile):
            self.finish(0)
            return
        self.busy = True
        self.bus.call("GetOverview", callback=self.observed)

    def observed(self, data, error):
        if self.done:
            return
        self.busy = False
        if error or not self.bus.owner:
            self.waiting = "后台服务尚未就绪"
            self.schedule()
            return
        if not isinstance(data, dict) or not same_task(self.profile, data):
            _diagnose("后台任务与本地配置不一致，已取消自动解锁。")
            self.finish(1)
            return
        if data.get("connection") != "locked":
            self.finish(0)
            return
        self.busy = True
        self.owner = self.bus.owner
        self.waiting = "正在等待系统钥匙环响应"
        self.job = secret_job(
            self.profile["task_id"],
            self.loaded,
            allow_unlock=False,
        )

    @Slot(object, object)
    def loaded(self, password, error):
        if self.done:
            return
        owner = self.owner
        if error or not password or owner != self.bus.owner:
            if owner != self.bus.owner:
                self.waiting = "后台服务已更换"
            elif error:
                self.waiting = "系统钥匙环不可用或尚未解锁"
            else:
                self.waiting = "未找到已保存的登录凭据"
            self.busy = False
            self.schedule()
            return

        self.waiting = "正在等待后台服务响应"

        def checked(data, failure):
            if self.done:
                return
            if failure or owner != self.bus.owner:
                self.busy = False
                self.schedule()
                return
            # Configuration can be removed/replaced while a keyring job runs.
            try:
                current = load_profile()
            except (OSError, ValueError, AttributeError):
                current = None
            if (not isinstance(data, dict) or not same_task(self.profile, data)
                    or not same_task(self.profile, current)):
                _diagnose("后台任务或本地配置已变化，已取消自动解锁。")
                self.finish(1)
                return
            if data.get("connection") != "locked":
                self.finish(0)
                return
            self.bus.call("Unlock", [password], self.unlocked)

        self.bus.call("GetOverview", callback=checked)

    def unlocked(self, _data, error):
        if self.done:
            return
        self.busy = False
        # Do not replay a rejected credential or an ambiguous timed-out Unlock.
        if error:
            _diagnose("未确认后台服务已解锁，已停止自动尝试。")
        self.finish(int(bool(error)))

    def timed_out(self):
        if not self.done:
            _diagnose(f"自动解锁超时，{self.waiting}。")
            self.finish(0)

    def finish(self, code):
        if self.done:
            return
        self.done = True
        self.retry.stop()
        self.limit.stop()
        self.app.exit(code)


def main():
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    _session_bus()
    app = QCoreApplication(sys.argv)
    try:
        controller = StartupUnlock(app)
    except Exception:
        _diagnose("无法初始化自动解锁，请检查挂载配置和用户会话总线。")
        return 1
    return app.exec()


if __name__ == "__main__":
    raise SystemExit(main())
