"""Manage independent mounts; credentials remain in each task's existing UI/keyring."""
import json
import time
import uuid
from pathlib import Path
from PySide6.QtCore import QObject, Qt, QTimer, Signal, QProcess
from PySide6.QtGui import QDesktopServices, QKeySequence, QShortcut
from PySide6.QtCore import QUrl
from PySide6.QtWidgets import (
    QMainWindow, QWidget, QVBoxLayout, QHBoxLayout, QLabel, QPushButton, QTreeWidget,
    QTreeWidgetItem, QInputDialog, QStackedWidget, QApplication, QHeaderView, QFrame,
    QTabWidget, QMenu, QCheckBox, QGroupBox, QMessageBox,
)
from .config import profile_records, config_path, load_gui_settings, save_gui_settings
from .bus import ClientBus
from .lifecycle import ServiceLauncher, prepare_systemctl
from .config import service_unit
from . import autostart
from .initialization import progress_text
from .shutdown import STOP_DEADLINE_SECONDS, blocking_reason_text, shutdown_text, ShutdownWatcher
from .theme import apply_window_theme
from .dashboard import MountDelegate, ProgressDelegate, icon, label, metric, scroll_page
from .queue_health import queue_caption, queue_notice, uncertain_operations
from .history import HistoryPage, HistorySource
from .transfers import PHASES as TRANSFER_PHASES, transfer_row
from .notifications import NotificationCenter
from .dbus_notifications import FreedesktopNotifications, NotificationDelivery

LABELS = {"locked":"等待解锁", "connecting":"连接中", "online":"已连接", "offline":"离线", "paused":"已暂停", "needs_attention":"需要处理", "stopping":"正在停止"}
STOP_TIMEOUT_SECONDS = STOP_DEADLINE_SECONDS
SUCCESS_POLL_MS = 30 * 1000
TRANSFER_POLL_MS = 2000
TRANSFER_HIDDEN_POLL_MS = 5000
# Per-mount GetTransfers pacing (issue #92): a reply schedules at most one
# follow-up for its own mount.  This is the maximum query frequency per mount.
TRANSFER_MIN_INTERVAL = 1.0
STATUS_SIGNAL_INTERVAL = 1.0
TRANSFER_LIMIT = 128
# 自启状态查询/开关命令的单步超时；systemctl --user 在正常桌面上是毫秒级。
AUTOSTART_QUERY_TIMEOUT_MS = 5000
AUTOSTART_ACTION_TIMEOUT_MS = 15000


class LoginAutostart(QObject):
    """登录自启的异步控制器：QProcess 逐条执行 systemctl，界面线程不等待。

    纯逻辑（命令构造、状态聚合、XDG 文件读写）在 autostart.py 中，由宿主机
    python3 单元测试覆盖；这里只负责 QProcess 时序、超时与最后一击生效（用户
    快速连点时以最后一次意图为准）。
    """

    state_ready = Signal(object)
    apply_finished = Signal(object)

    def __init__(self, parent=None):
        super().__init__(parent)
        self.timer = QTimer(self)
        self.timer.setSingleShot(True)
        self.timer.timeout.connect(self._timed_out)
        self.mode = "idle"  # idle | query | apply
        self.units = []
        self.queue = []
        self.probes = []
        self.errors = []
        self.wanted = False
        self.current = None
        self.process = None
        self.pending_result = None
        self.needs_refresh = False

    # ---- 对外接口 -----------------------------------------------------------

    def refresh(self, units):
        units = list(units)
        if self.mode == "apply":
            self.units = units
            self.needs_refresh = True
            return
        if self.mode == "query" and units == self.units:
            return
        self.units = units
        self._start_query()

    def set_enabled(self, enabled, units):
        self.units = list(units)
        self.wanted = bool(enabled)
        self._abandon()
        self.mode = "apply"
        self.errors = []
        self.pending_result = None
        self.needs_refresh = False
        commands = []
        for unit in self.units:
            argv = autostart.enable_argv(unit) if self.wanted else autostart.disable_argv(unit)
            commands.append((argv, unit))
        self.queue = commands
        self._next()

    # ---- 内部状态机 ---------------------------------------------------------

    def _start_query(self):
        self._abandon()
        self.mode = "query"
        self.probes = []
        self.queue = [(autostart.query_argv(unit), unit) for unit in self.units]
        self._next()

    def stop(self):
        """停止在途的 systemctl 查询/开关（窗口退出或界面销毁时调用）。"""
        self._abandon()
        self.mode = "idle"
        self.pending_result = None
        self.needs_refresh = False

    def _abandon(self):
        self.timer.stop()
        self.queue = []
        self.current = None
        process, self.process = self.process, None
        if process is not None:
            try:
                if process.state() != QProcess.NotRunning:
                    process.kill()
            except RuntimeError:
                pass

    def _next(self):
        if self.queue:
            argv, unit = self.queue.pop(0)
            self._start(argv, unit)
            return
        if self.mode == "query":
            self.mode = "idle"
            state = autostart.build_state(
                self.units, self.probes, autostart.tray_installed()
            )
            self.state_ready.emit(state)
            result, self.pending_result = self.pending_result, None
            if result is not None:
                self.apply_finished.emit(result)
            if self.needs_refresh:
                self.needs_refresh = False
                self._start_query()
            return
        if self.mode == "apply":
            try:
                if self.wanted:
                    autostart.write_desktop_entry()
                else:
                    autostart.remove_desktop_entry()
                tray_ok = True
            except (OSError, ValueError) as error:
                self.errors.append(f"托盘自启文件操作失败：{error}")
                tray_ok = False
            self.pending_result = autostart.AutostartResult(
                self.wanted, tuple(self.errors), tuple(self.units), tray_ok
            )
            self.mode = "query"
            self.probes = []
            self.queue = [(autostart.query_argv(unit), unit) for unit in self.units]
            self._next()

    def _start(self, argv, unit):
        self.current = {"argv": list(argv), "unit": unit}
        process = QProcess(self)
        process.finished.connect(
            lambda code, status, child=process: self._finished(child, code, status)
        )
        process.errorOccurred.connect(
            lambda error, child=process: self._error(child, error)
        )
        self.process = process
        timeout = (
            AUTOSTART_QUERY_TIMEOUT_MS if self.mode == "query" else AUTOSTART_ACTION_TIMEOUT_MS
        )
        self.timer.start(timeout)
        prepare_systemctl(process)
        process.start(argv[0], argv[1:])

    def _finished(self, process, code, status):
        stale = process is not self.process
        try:
            stdout = bytes(process.readAllStandardOutput()).decode("utf-8", "replace")
            stderr = bytes(process.readAllStandardError()).decode("utf-8", "replace")
        except RuntimeError:
            return  # 窗口已销毁，底层 QProcess 不再可访问
        try:
            process.deleteLater()
        except RuntimeError:
            return
        if stale:
            return
        self.process = None
        self.timer.stop()
        current, self.current = self.current, None
        if current is None:
            return
        argv = current["argv"]
        if status == QProcess.NormalExit:
            result = autostart.CommandResult(tuple(argv), code, stdout, stderr)
        else:
            result = autostart.CommandResult(tuple(argv), -1, stdout, stderr)
        self._collect(current, result, code == 0 and status == QProcess.NormalExit)

    def _error(self, process, error):
        if process is not self.process:
            return
        if error != QProcess.FailedToStart:
            return  # 崩溃/异常退出由 finished 统一处理
        self.process = None
        self.timer.stop()
        try:
            process.deleteLater()
        except RuntimeError:
            return
        current, self.current = self.current, None
        if current is None:
            return
        argv = current["argv"]
        self._collect_failure(current, f"无法执行 {argv[0]}")

    def _timed_out(self):
        process, self.process = self.process, None
        if process is None:
            return
        try:
            process.kill()
        except RuntimeError:
            pass
        current, self.current = self.current, None
        if current is None:
            return
        self._collect_failure(current, "命令执行超时")

    def _collect_failure(self, current, detail):
        argv = current["argv"]
        if self.mode == "query":
            self.probes.append(
                autostart.UnitProbe(current["unit"], "unknown", f"{' '.join(argv)} 失败：{detail}")
            )
        else:
            self.errors.append(f"{' '.join(argv)} 失败：{detail}")
        self._next()

    def _collect(self, current, result, ok):
        if self.mode == "query":
            self.probes.append(autostart.probe_from_result(current["unit"], result))
        elif not ok:
            self.errors.append(
                autostart.command_error_text(
                    result.argv, result.stdout, result.stderr, result.returncode
                )
            )
        self._next()


def count(value):
    return value if type(value) is int and 0 <= value < 1 << 64 else 0


def active_transfer(entry):
    """A cache entry only counts while it describes a real in-flight transfer."""
    if not isinstance(entry, dict):
        return False
    progress = entry.get("progress")
    if not isinstance(progress, dict) or not progress:
        return False
    if progress.get("phase") not in TRANSFER_PHASES:
        return False
    if progress.get("direction") not in ("upload", "download"):
        return False
    done, total = progress.get("bytes"), progress.get("total")
    return type(done) is int and type(total) is int and 0 <= done <= total


class MountManager(QMainWindow):
    transfers_changed = Signal()

    def __init__(self):
        super().__init__()
        self.setWindowTitle("Drive Native")
        self.resize(1240, 780)
        self.setMinimumSize(720, 420)
        self.pages = {}
        self.nav_items = {}
        self.overviews = {}
        self.shutdown_watchers = {}
        self.status_pending = set()
        self.status_again = set()
        self.records = {}
        self.buses = {}
        self.items = {}
        self.launchers = []
        self.signature = None
        self.progress_pending = set()
        self.progress_again = set()
        self.gui_settings = load_gui_settings()
        self.stop_pending = {}
        self.shortcuts = []
        self.transfer_cache = {}
        self.transfer_pending = set()
        self.transfer_again = set()
        # Issue #92: keep one request identity per mount and pace retries per
        # mount.  A reply may only schedule its own follow-up; an old-generation
        # reply is discarded without touching the replacement mount's state.
        self.transfer_inflight = {}
        self.transfer_next_at = {}
        self.transfer_timers = {}
        self.transfer_sequence = 0
        self.transfer_requests = 0
        self.transfer_updates = 0
        root = QWidget(); self.setCentralWidget(root)
        shell = QHBoxLayout(root)
        shell.setContentsMargins(0, 0, 0, 0)
        shell.setSpacing(0)
        sidebar = QFrame()
        sidebar.setObjectName('sidebar')
        sidebar.setFixedWidth(212)
        shell.addWidget(sidebar)
        rail = QVBoxLayout(sidebar)
        rail.setContentsMargins(14, 26, 14, 20)
        brand = QHBoxLayout()
        brand.setContentsMargins(8, 0, 0, 20)
        brand.setSpacing(10)
        mark = QLabel()
        mark.setPixmap(icon('brand').pixmap(34, 34))
        brand.addWidget(mark)
        brand.addWidget(label('Drive Native', 'brand'), 1)
        rail.addLayout(brand)
        self.navigation = QTreeWidget()
        self.navigation.setObjectName('rail')
        self.navigation.setHeaderHidden(True)
        self.navigation.setIndentation(0)
        self.navigation.setRootIsDecorated(False)
        self.navigation.setItemsExpandable(False)
        self.navigation.setHorizontalScrollBarPolicy(Qt.ScrollBarAlwaysOff)
        self.navigation.setAccessibleName('挂载导航')
        self.navigation.itemActivated.connect(self.open_navigation_item)
        rail.addWidget(self.navigation, 1)
        rail.addWidget(label('关闭窗口后继续后台同步', 'muted'), 0, Qt.AlignCenter)
        self.exit_button = QPushButton('退出…')
        self.exit_button.setIcon(icon('exit'))
        rail.addWidget(self.exit_button)
        self.stack = QStackedWidget()
        shell.addWidget(self.stack, 1)
        self.all_page = QWidget()
        self.stack.addWidget(self.all_page)
        self.build_settings_page()
        self.stack.addWidget(self.settings_page)
        self.navigation.currentItemChanged.connect(self.navigate)
        all_layout = QVBoxLayout(self.all_page)
        all_layout.setContentsMargins(30, 22, 30, 18)
        heading = QHBoxLayout()
        heading.addWidget(label('同步概览', 'heading'), 1)
        add_button = QPushButton('添加挂载')
        add_button.setObjectName('primary')
        add_button.setIcon(icon('add', 'white'))
        add_button.clicked.connect(self.add)
        heading.addWidget(add_button)
        all_layout.addLayout(heading)
        self.all_tabs = QTabWidget()
        all_layout.addWidget(self.all_tabs)
        scroll, all_overview = scroll_page()
        self.all_tabs.addTab(scroll, icon('overview'), '概览')
        self.history_page = HistoryPage(self.history_sources, self, mount_actions=self)
        self.all_tabs.addTab(self.history_page, icon('history'), '同步历史')
        layout = QVBoxLayout(all_overview)
        layout.setContentsMargins(0, 16, 0, 0)
        layout.setSpacing(12)
        metrics = QHBoxLayout()
        metrics.setSpacing(16)
        self.mounted_metric = metric(metrics, '已挂载', 'drive', '#3978ed')
        self.active_metric = metric(metrics, '传输中', 'transfer', '#139e87')
        self.issue_metric = metric(metrics, '待处理', 'alert', '#e38a31')
        layout.addLayout(metrics)
        layout.addSpacing(2)
        bar = QHBoxLayout()
        bar.addWidget(label('我的挂载', 'section'), 1)
        self.row_actions = []
        for text, symbol, fn in [('查看详情', 'overview', self.open_task), ('启动挂载', 'play', self.start),
                                 ('暂停同步', 'pause', self.pause), ('打开文件夹', 'folder', self.open_folder)]:
            button = QPushButton(text)
            button.setIcon(icon(symbol))
            button.clicked.connect(fn)
            self.row_actions.append(button)
            bar.addWidget(button)
        layout.addLayout(bar)
        self.table = QTreeWidget()
        self.table.setHeaderLabels(['挂载名称', '状态', '同步活动', '问题', '远端目录', '本地位置'])
        self.table.setRootIsDecorated(False)
        self.table.setMouseTracking(True)
        self.table.setMinimumHeight(126)
        self.table.setItemDelegate(MountDelegate(self.table))
        self.table.header().setStretchLastSection(False)
        self.table.header().setSectionResizeMode(0, QHeaderView.Stretch)
        self.table.header().setMinimumSectionSize(100)
        for column, width in [(1, 117), (2, 134), (3, 109)]:
            self.table.setColumnWidth(column, width)
        self.table.hideColumn(4)
        self.table.hideColumn(5)
        self.table.itemDoubleClicked.connect(lambda *_: self.open_task())
        self.table.currentItemChanged.connect(self.update_actions)
        self.table.setAccessibleName('所有挂载列表')
        self.table.setContextMenuPolicy(Qt.CustomContextMenu)
        self.table.customContextMenuRequested.connect(self.show_mount_menu)
        layout.addWidget(self.table, 1)
        self.empty = QFrame()
        self.empty.setObjectName('card')
        welcome = QVBoxLayout(self.empty)
        welcome.addStretch()
        welcome.addWidget(label('连接你的第一个 NAS 目录', 'section'), 0, Qt.AlignCenter)
        welcome.addWidget(label('选择远端目录和本地位置，连接后即可设置同步方式。', 'muted'), 0, Qt.AlignCenter)
        connect = QPushButton('连接 NAS')
        connect.setObjectName('primary')
        connect.clicked.connect(self.add)
        welcome.addWidget(connect, 0, Qt.AlignCenter)
        welcome.addStretch()
        layout.addWidget(self.empty, 1)
        transfers = QHBoxLayout()
        transfers.addWidget(label('当前传输', 'section'))
        transfers.addSpacing(8)
        self.transfer_summary = QLabel('当前没有正在传输的文件')
        self.transfer_summary.setObjectName('transferSummary')
        self.transfer_summary.setAccessibleName('所有挂载的当前传输摘要')
        self.transfer_summary.setWordWrap(True)
        transfers.addWidget(self.transfer_summary, 1)
        layout.addLayout(transfers)
        self.transfer_table = QTreeWidget()
        self.transfer_table.setObjectName('transferTable')
        self.transfer_table.setAccessibleName('所有挂载的当前传输')
        self.transfer_table.setHeaderLabels(['挂载', '文件', '阶段', '传输进度'])
        self.transfer_table.setRootIsDecorated(False)
        self.transfer_table.setSelectionMode(QTreeWidget.NoSelection)
        self.transfer_table.setItemDelegateForColumn(3, ProgressDelegate(self.transfer_table))
        self.transfer_table.header().setMinimumSectionSize(96)
        self.transfer_table.header().setSectionResizeMode(1, QHeaderView.Stretch)
        self.transfer_table.setColumnWidth(0, 116)
        self.transfer_table.setColumnWidth(2, 102)
        self.transfer_table.setColumnWidth(3, 160)
        self.transfer_table.setVisible(False)
        layout.addWidget(self.transfer_table)
        self.message = label('', 'muted')
        self.message.setWordWrap(True)
        layout.addWidget(self.message)
        self.timer = QTimer(self); self.timer.setInterval(2000); self.timer.timeout.connect(self.refresh_catalog); self.timer.start()
        self.stop_timer = QTimer(self); self.stop_timer.setInterval(500); self.stop_timer.timeout.connect(self.poll_stop_tasks)
        # Transfers are polled even while hidden: the tray must stay accurate
        # without the main window; the backend call is cheap and per mount.
        self.transfer_timer = QTimer(self); self.transfer_timer.setInterval(TRANSFER_POLL_MS)
        self.transfer_timer.timeout.connect(self.refresh_transfers); self.transfer_timer.start()
        # Signal-driven overview refreshes are coalesced per mount (issue #29);
        # the polled fallback in refresh_catalog stays unthrottled.
        self.status_queried = {}
        self.status_timers = {}
        self.overview_queries = 0
        # #31 revisioned change-set tracking (per mount): status-only changes do
        # not re-query the overview; reset/gap/overview_changed do.
        self.status2_seen = {}
        self.status_epoch = {}
        self.status_revision = {}
        self.status2_events = 0
        self.refresh_catalog()
        from .tray import MountTray
        self.tray = MountTray(self)
        # Delivery policy is injected so the GUI and tests share one center.  The
        # tray stays the first channel; when it cannot show messages the
        # freedesktop D-Bus service takes over (#2).
        self.freedesktop_notifications = FreedesktopNotifications(parent=self)
        self.notification_delivery = NotificationDelivery(self.tray, self.freedesktop_notifications)
        self.notifications = NotificationCenter(
            self.notification_delivery, self.notification_target, parent=self)
        self.notifications.set_enabled(self.gui_settings["notifications"])
        # Freedesktop clicks arrive with the mount slot recorded for that
        # notification id; the tray's messageClicked has no id and falls back to
        # the policy's latest target.  Both share the same entry point.
        self.freedesktop_notifications.clicked.connect(self.notifications.clicked)
        self.tray.notifications = self.notifications
        self.success_timer = QTimer(self); self.success_timer.setInterval(SUCCESS_POLL_MS)
        self.success_timer.timeout.connect(self.poll_success_notifications)
        if self.notifications.enabled_success():
            self.success_timer.start()
        self.exit_menu = QMenu(self.exit_button)
        self.exit_menu.addAction("退出界面，继续同步", self.tray.quit_interface)
        self.exit_menu.addAction("停止全部同步并退出", self.tray.stop_all_and_quit)
        self.exit_button.setMenu(self.exit_menu)
        self.install_shortcuts()
        self.apply_theme()

    def build_settings_page(self):
        self.settings_page, page = scroll_page()
        self.settings_page.setAccessibleName("全局界面设置")
        settings = QVBoxLayout(page)
        settings.setContentsMargins(30, 24, 30, 22)
        settings.setSpacing(16)
        settings.addWidget(label('全局设置', 'heading'))
        settings.addWidget(label('应用于这台电脑上的所有挂载，更改后自动保存。', 'muted'))
        startup_box = QGroupBox("启动")
        startup_layout = QVBoxLayout(startup_box)
        self.login_autostart_check = QCheckBox(
            "登录时自动启动 Drive Native（后台同步 + 托盘）"
        )
        self.login_autostart_check.setObjectName("loginAutostartCheck")
        self.login_autostart_check.setAccessibleName("登录时自动启动 Drive Native")
        # 三态：全部启用=选中，部分启用/状态未知=半选，未启用=未选中。
        self.login_autostart_check.setTristate(True)
        self.login_autostart_check.setCheckState(Qt.PartiallyChecked)
        startup_layout.addWidget(self.login_autostart_check)
        self.login_autostart_status = QLabel("正在读取登录自启状态…")
        self.login_autostart_status.setObjectName("loginAutostartStatus")
        self.login_autostart_status.setWordWrap(True)
        startup_layout.addWidget(self.login_autostart_status)
        startup_note = label('登录桌面后自动挂载已启用的目录。请将密码保存到随登录解锁的系统钱包。关闭自启不会中断当前同步。', 'muted')
        startup_note.setWordWrap(True)
        startup_layout.addWidget(startup_note)
        settings.addWidget(startup_box)
        self.login_autostart = LoginAutostart(self)
        self.login_autostart.state_ready.connect(self.render_login_autostart)
        self.login_autostart.apply_finished.connect(self.render_login_autostart_result)
        self.autostart_state = None
        self.autostart_busy = False
        self.login_autostart_check.clicked.connect(self.toggle_login_autostart)
        instance = QApplication.instance()
        if instance is not None:
            instance.aboutToQuit.connect(self.login_autostart.stop)

        notifications_box = QGroupBox("桌面通知")
        notifications_layout = QVBoxLayout(notifications_box)
        self.problems_check = QCheckBox("登录失效、冲突或同步持续失败时通知我")
        self.problems_check.setAccessibleName("同步问题通知")
        notifications_layout.addWidget(self.problems_check)
        self.success_check = QCheckBox("同步成功时按挂载汇总通知（默认关闭）")
        self.success_check.setAccessibleName("同步成功通知")
        notifications_layout.addWidget(self.success_check)
        notification_note = label('同一挂载的同类问题在 30 分钟内只提醒一次。点击通知即可查看详情。', 'muted')
        notification_note.setWordWrap(True); notifications_layout.addWidget(notification_note)
        settings.addWidget(notifications_box)

        history_box = QGroupBox("同步历史")
        history_layout = QVBoxLayout(history_box)
        history_note = label('默认保留 30 天，最多 10,000 条。可在各挂载的同步历史中调整。清理记录不会删除文件。', 'muted')
        history_note.setWordWrap(True); history_layout.addWidget(history_note)
        self.open_history_button = QPushButton("打开同步历史")
        self.open_history_button.setAccessibleName("打开同步历史")
        self.open_history_button.clicked.connect(lambda: self.show_history())
        history_layout.addWidget(self.open_history_button, 0, Qt.AlignLeft)
        settings.addWidget(history_box)

        behavior_box = QGroupBox("行为与键盘")
        behavior_layout = QVBoxLayout(behavior_box)
        behavior = label('Ctrl + 1…5    切换挂载标签页        Ctrl + ,    全局设置        F6    切换导航焦点\nCtrl + H    同步历史        Ctrl + W    隐藏到托盘        Ctrl + Q    退出菜单', 'muted')
        behavior.setWordWrap(True); behavior_layout.addWidget(behavior)
        settings.addWidget(behavior_box)

        self.settings_message = QLabel(); self.settings_message.setWordWrap(True)
        settings.addWidget(self.settings_message)
        settings.addStretch()

        self.problems_check.setChecked(bool(self.gui_settings["notifications"]["problems"]))
        self.success_check.setChecked(bool(self.gui_settings["notifications"]["success"]))
        # Connect after the stored state is displayed, so startup never rewrites it.
        self.problems_check.toggled.connect(self.set_problem_notifications)
        self.success_check.toggled.connect(self.set_success_notifications)

    def install_shortcuts(self):
        for index in range(1, 6):
            shortcut = QShortcut(QKeySequence(f"Ctrl+{index}"), self)
            shortcut.setObjectName(f"action_tab_{index}")
            shortcut.setContext(Qt.WindowShortcut)
            shortcut.activated.connect(lambda index=index: self.activate_tab(index))
            self.shortcuts.append(shortcut)
        shortcut = QShortcut(QKeySequence("Ctrl+,"), self)
        shortcut.setObjectName("action_show_settings")
        shortcut.setContext(Qt.WindowShortcut)
        shortcut.activated.connect(self.show_settings)
        self.shortcuts.append(shortcut)
        extra = [
            ("action_add_mount", "Ctrl+Shift+A", self.add),
            ("action_show_history", "Ctrl+H", self.show_history),
            ("action_hide_window", "Ctrl+W", self.hide_to_tray),
            ("action_exit_menu", "Ctrl+Q", self.open_exit_menu),
            ("action_focus_cycle", "F6", self.focus_cycle),
        ]
        for name, keys, callback in extra:
            shortcut = QShortcut(QKeySequence(keys), self)
            shortcut.setObjectName(name)
            shortcut.setContext(Qt.WindowShortcut)
            shortcut.activated.connect(callback)
            self.shortcuts.append(shortcut)

    def apply_theme(self):
        apply_window_theme(self)
        for page in self.pages.values(): page.apply_theme()

    def hide_to_tray(self):
        """Ctrl+W hides only when the tray keeps the app reachable."""
        if self.tray.available():
            self.hide()
            return True
        self.showNormal(); self.raise_(); self.activateWindow()
        self.message.setText("托盘不可用，窗口保持打开；如需仅退出界面并继续同步，请使用“退出…”菜单。")
        return False

    def open_exit_menu(self):
        """Ctrl+Q shows the two explicit exit choices instead of quitting directly."""
        self.activate()
        self.exit_menu.popup(self.exit_button.mapToGlobal(self.exit_button.rect().bottomLeft()))
        return self.exit_menu

    def render_shutdown(self, slot, value, mounted):
        if slot not in self.items: return
        text = shutdown_text(value)
        if text:
            self.items[slot].setText(1, text)
            self.items[slot].setData(1, Qt.UserRole, 'stopping')
            if slot in self.overviews and type(mounted) is bool:
                self.overviews[slot]['mounted'] = mounted

    def selected(self):
        item = self.table.currentItem()
        return item.data(0, Qt.UserRole) if item else None

    def update_actions(self, *_):
        slot = self.selected()
        state = self.overviews.get(slot, {})
        details, start, pause, folder = self.row_actions
        details.setVisible(slot is not None)
        start.setVisible(slot is not None and not state.get('mounted'))
        pause.setVisible(state.get('connection') in ('online', 'paused'))
        paused = state.get('connection') == 'paused'
        pause.setText('恢复同步' if paused else '暂停同步')
        pause.setIcon(icon('play' if paused else 'pause'))
        folder.setVisible(bool(state.get('mounted')))

    def update_metrics(self):
        mounted = sum(d.get('mounted') is True for d in self.overviews.values())
        self.mounted_metric.setText(f'{mounted} / {len(self.records)}')
        self.active_metric.setText(str(self.transfer_total()))
        issues = sum(item.data(3, Qt.UserRole) or 0 for item in self.items.values())
        self.issue_metric.setText(str(issues))
        self.update_actions()

    def refresh_catalog(self):
        try:
            records = dict(profile_records())
        except (OSError, ValueError, KeyError) as error:
            self.message.setText(str(error)); return
        signature = tuple((key, p["task_id"], p["mount"], p["scope"]["path"]) for key, p in records.items())
        if signature == self.signature:
            return
        selected = self.selected(); self.signature = signature
        for slot in set(self.records) | set(self.pages):
            old, current = self.records.get(slot), records.get(slot)
            page = self.pages.get(slot)
            changed = (old is not None and (current is None or old["task_id"] != current["task_id"]))
            arrived = old is None and current is not None and page is not None
            if changed or arrived:
                old_task = old["task_id"] if old else None
                keep_page = page is not None and (
                    page.owns_catalog_transition(old_task, current)
                    or (old is None and current is not None and page.profile is not None
                        and page.profile.get("task_id") == current["task_id"]))
                if keep_page and old is None:
                    page.catalog_replacement = None
                if page is not None and not keep_page:
                    self.pages.pop(slot)
                    self.stack.removeWidget(page); page.hide(); page.deleteLater()
                self.overviews.pop(slot, None)
                self.shutdown_watchers.pop(slot, None)
                old_bus = self.buses.pop(slot, None)
                if old_bus is not None: old_bus.deleteLater()
                self.status_pending.discard(slot); self.status_again.discard(slot)
                self.status2_seen.pop(slot, None); self.status_epoch.pop(slot, None)
                self.status_revision.pop(slot, None)
                self.progress_pending.discard(slot); self.progress_again.discard(slot)
                self._drop_transfer(slot)
                self.transfer_cache.pop(slot, None)
                self.stop_pending.pop(slot, None)
                if hasattr(self, "notifications"): self.notifications.forget(slot)
        self.records = records
        self.table.clear(); self.items = {}
        for slot, profile in records.items():
            item = QTreeWidgetItem([Path(profile["mount"]).name, "正在读取状态…", "—", "—",
                                    profile["scope"]["path"], profile["mount"]])
            item.setData(0, Qt.UserRole, slot); self.table.addTopLevelItem(item); self.items[slot] = item
            item.setToolTip(0, f"{profile['scope']['path']}  →  {profile['mount']}")
            if slot == selected:
                self.table.setCurrentItem(item)
            if slot not in self.buses:
                bus = ClientBus(self, instance=slot); self.buses[slot] = bus
                bus.changed.connect(lambda key=slot: self._legacy_status(key))
                if hasattr(bus, "changed2"):
                    bus.changed2.connect(lambda event, key=slot: self.status2_changed(key, event))
                bus.progress_changed.connect(lambda key=slot: self.refresh_progress(key))
                bus.availability.connect(lambda _up, key=slot: self.schedule_status(key))
                watcher = ShutdownWatcher(bus, lambda key=slot: self.records.get(key, {}).get("task_id"), lambda value, mounted, key=slot: self.render_shutdown(key, value, mounted), bus)
                self.shutdown_watchers[slot] = watcher
                if hasattr(bus, "shutdown_changed"): watcher.refresh()
            if slot in self.overviews:
                self.update_activity(slot)
            self.refresh_status(slot)
        self.rebuild_navigation()
        self.render_transfers()
        self.history_page.refresh()
        for page in self.pages.values(): page.history_page.refresh()
        if hasattr(self, "tray"): self.tray.activity.history.refresh()
        if hasattr(self, "tray"): self.tray.refresh()
        self.empty.setVisible(not records)
        self.table.setVisible(bool(records))
        self.message.setText('双击挂载查看详情与同步方式' if records else '')
        # 挂载集合变化会改变需要随登录启动的单元；设置页可见时刷新真实状态。
        if (
            hasattr(self, "login_autostart")
            and self.stack.currentWidget() is self.settings_page
        ):
            self.refresh_login_autostart()


    def schedule_status(self, slot):
        """Coalesce StatusChanged/availability bursts into one query per second.

        The old path answered every signal and then re-queried 100 ms after any
        overlapping reply, which kept an unbounded signal/query loop alive
        (issue #29).
        """
        if slot not in self.items: return
        if slot in self.status_pending:
            self.status_again.add(slot); return
        elapsed = time.monotonic() - self.status_queried.get(slot, 0.0)
        delay = int((STATUS_SIGNAL_INTERVAL - elapsed) * 1000)
        if delay <= 0:
            self.refresh_status(slot)
            return
        timer = self.status_timers.get(slot)
        if timer is None:
            timer = QTimer(self); timer.setSingleShot(True)
            timer.timeout.connect(lambda key=slot: self._scheduled_status(key))
            self.status_timers[slot] = timer
        if not timer.isActive():
            timer.start(delay)

    def _scheduled_status(self, slot):
        timer = self.status_timers.get(slot)
        if timer is not None: timer.stop()
        self.refresh_status(slot)

    def _legacy_status(self, slot):
        # An old daemon only emits the unversioned signal, which always means a
        # full refresh; after StatusChanged2 was seen the legacy signal is a
        # duplicate of the same revision (issue #31).
        if self.status2_seen.get(slot):
            return
        self.schedule_status(slot)

    def status2_changed(self, slot, event):
        """Apply one revisioned StatusChanged2 event for a mount (issue #31).

        Only reset/gap/invalid/overview_changed events require a new overview;
        a plain status change just updates the mount row's activity counts via
        the regular coalesced query path when the GUI needs it.
        """
        if slot not in self.items: return
        self.status2_events += 1
        if event.epoch:
            self.status2_seen[slot] = True
        else:
            # Owner-change sentinel; a replacement daemon may speak v1 only.
            self.status2_seen[slot] = False
        full = event.discontinuous(self.status_epoch.get(slot),
                                   self.status_revision.get(slot))
        self.status_epoch[slot] = event.epoch or None
        self.status_revision[slot] = event.to_revision
        if full or event.overview_changed:
            self.schedule_status(slot)

    def refresh_status(self, slot):
        if slot not in self.items: return
        if slot in self.status_pending:
            self.status_again.add(slot); return
        self.status_pending.add(slot)
        self.status_queried[slot] = time.monotonic()
        self.overview_queries += 1
        expected = self.records[slot]["task_id"]
        bus = self.buses[slot]
        def received(data, error):
            if self.buses.get(slot) is not bus: return
            self.status_pending.discard(slot)
            if slot in self.status_again:
                self.status_again.discard(slot)
                self.schedule_status(slot)
            if slot not in self.items: return
            profile = self.records[slot]
            if profile["task_id"] != expected: return
            self.overviews.pop(slot, None)
            self.items[slot].setData(1, Qt.UserRole, None)
            self.items[slot].setData(2, Qt.UserRole, None)
            self.items[slot].setData(3, Qt.UserRole, None)
            if error or data.get('task_id') != profile['task_id']:
                self.update_metrics()
            if error:
                self.items[slot].setText(1, "状态暂不可用")
                self.items[slot].setText(2, "—"); self.items[slot].setText(3, "—")
                if hasattr(self, "tray"): self.tray.refresh()
                return
            if data.get("task_id") != profile["task_id"]:
                self.items[slot].setText(1, "任务不匹配"); return
            self.overviews[slot] = data
            self.items[slot].setText(1, LABELS.get(data.get("connection"), "状态未知"))
            self.items[slot].setData(1, Qt.UserRole, data.get("connection"))
            self.render_progress(slot, data.get("initialization"))
            self.update_activity(slot)
            if hasattr(self, "notifications"):
                self.notifications.observe_overview(slot, Path(profile["mount"]).name, data)
            watcher = self.shutdown_watchers.get(slot)
            stop = shutdown_text(watcher.value if watcher and watcher.value is not None else data.get("shutdown"))
            if stop:
                self.render_shutdown(slot, watcher.value if watcher and watcher.value is not None else data.get("shutdown"), watcher.mounted if watcher and watcher.value is not None else data.get("mounted"))
            if hasattr(self, "tray"): self.tray.refresh()
        self.buses[slot].call("GetOverview", callback=received)

    def update_activity(self, slot):
        """Show real in-flight transfers first, then pending work from the overview."""
        item = self.items.get(slot)
        if item is None: return
        data = self.overviews.get(slot)
        if not isinstance(data, dict):
            item.setText(2, "—"); item.setText(3, "—")
            item.setToolTip(2, ""); item.setToolTip(3, "")
            return
        active = self.transfer_counts().get(slot, 0)
        pending = count(data.get("pending_operations"))
        if active:
            activity = f"{active} 项传输中"
        elif pending:
            activity = f"{pending} 项待同步"
        else:
            activity = "无"
        issues = (count(data.get("download_errors")) + uncertain_operations(data)
                  + int(data.get("connection") in ("needs_attention", "locked"))
                  + int(bool(data.get("background_error")) or bool(data.get("error")))
                  + int(bool(data.get("upload_block"))))
        item.setData(2, Qt.UserRole, '全量同步' if data.get('sync_mode') == 'full' else '按需同步')
        item.setData(3, Qt.UserRole, issues)
        self.update_metrics()
        item.setText(2, activity)
        item.setText(3, "无" if not issues else f"{issues} 项待处理")
        item.setToolTip(2, "当前在途传输来自后台实时状态；待同步操作来自概览。" if activity != "无" else "当前没有传输或待同步操作。")
        item.setToolTip(3, "打开同步问题可查看诊断和恢复操作。" if issues else "当前没有待处理的同步问题。")

    def refresh_transfers(self):
        """Poll this mount's in-flight transfers on a per-mount schedule.

        Issue #92: this periodic pass only decides which mounts are due.  A
        mount whose reply is still in flight records one merged follow-up
        demand; it never re-arms the other mounts.  Replies therefore cannot
        chain into a cross-mount feedback loop and a slow mount cannot delay a
        fast one.  ``transfer_cache`` keeps the last confirmed rows.
        """
        if not self.records: return
        now = time.monotonic()
        for slot in list(self.records):
            if slot not in self.buses: continue
            if slot in self.transfer_pending:
                self.transfer_again.add(slot); continue
            if now < self.transfer_next_at.get(slot, 0.0):
                # Respect the per-mount minimum interval; one timer delivers
                # the merged demand as soon as this mount may be queried again.
                self.transfer_again.add(slot)
                self._schedule_transfer(slot)
                continue
            self.transfer_again.discard(slot)
            self._send_transfer(slot, now)

    def _send_transfer(self, slot, now):
        """Start one GetTransfers for this mount and bind its reply identity."""
        profile = self.records.get(slot)
        bus = self.buses.get(slot)
        if profile is None or bus is None:
            self._drop_transfer(slot)
            return False
        if slot in self.transfer_pending:
            self.transfer_again.add(slot)
            return False
        self.transfer_next_at[slot] = now + TRANSFER_MIN_INTERVAL
        self.transfer_pending.add(slot)
        self.transfer_sequence += 1
        token = (self.transfer_sequence, bus, profile["task_id"],
                 getattr(bus, "generation", None))
        self.transfer_inflight[slot] = token
        self.transfer_requests += 1

        def received(data, error, slot=slot, token=token):
            self._transfer_reply(slot, token, data, error)

        bus.call("GetTransfers", callback=received)
        return True

    def _transfer_reply(self, slot, token, data, error):
        """Apply a reply only while it is still this mount's current request."""
        if self.transfer_inflight.get(slot) is not token:
            # The mount, task or request was replaced while this reply was in
            # flight: it must not clear the current in-flight marker, overwrite
            # the replacement mount's rows or schedule its follow-up.
            return
        self.transfer_inflight.pop(slot, None)
        self.transfer_pending.discard(slot)
        _sequence, bus, task, generation = token
        if self.buses.get(slot) is not bus: return
        if self.records.get(slot, {}).get("task_id") != task: return
        if getattr(bus, "generation", None) != generation:
            # The D-Bus owner changed after this request was sent; the payload
            # belongs to the previous generation.  Drop it and let the next
            # tick retry against the new owner.
            return
        self.transfer_received(slot, data, error)
        if slot in self.transfer_again:
            self.transfer_again.discard(slot)
            self._schedule_transfer(slot)

    def _schedule_transfer(self, slot):
        """Arm at most one follow-up request timer for this mount."""
        timer = self.transfer_timers.get(slot)
        if timer is None:
            timer = QTimer(self); timer.setSingleShot(True)
            timer.timeout.connect(lambda key=slot: self._transfer_due(key))
            self.transfer_timers[slot] = timer
        if timer.isActive(): return
        delay = max(0.0, self.transfer_next_at.get(slot, 0.0) - time.monotonic())
        timer.start(int(delay * 1000) + 1)

    def _transfer_due(self, slot):
        timer = self.transfer_timers.get(slot)
        if timer is not None: timer.stop()
        if slot not in self.records or slot not in self.buses:
            self._drop_transfer(slot); return
        now = time.monotonic()
        if now < self.transfer_next_at.get(slot, 0.0):
            self._schedule_transfer(slot); return
        if slot in self.transfer_pending:
            self.transfer_again.add(slot); return
        self.transfer_again.discard(slot)
        self._send_transfer(slot, now)

    def _drop_transfer(self, slot):
        """Forget a replaced or removed mount's transfer polling state."""
        self.transfer_pending.discard(slot)
        self.transfer_again.discard(slot)
        self.transfer_inflight.pop(slot, None)
        self.transfer_next_at.pop(slot, None)
        timer = self.transfer_timers.pop(slot, None)
        if timer is not None:
            timer.stop(); timer.deleteLater()

    def transfer_received(self, slot, data, error):
        task = self.records.get(slot, {}).get("task_id")
        if task is None: return
        previous = self.transfer_cache.get(slot, {})
        entries = previous.get("entries", []) if previous.get("task_id") == task else []
        state = {"task_id": task, "entries": entries, "error": True, "at": time.monotonic()}
        if not error and isinstance(data, dict) and data.get("schema") == 1 and data.get("task_id") == task:
            raw = data.get("entries")
            state["entries"] = list(raw)[:TRANSFER_LIMIT] if isinstance(raw, list) else []
            state["error"] = bool(data.get("error"))
        self.transfer_cache[slot] = state
        self.transfer_updates += 1
        self.render_transfers()
        self.update_activity(slot)
        if hasattr(self, "tray"): self.tray.refresh()
        self.transfers_changed.emit()

    def transfer_counts(self):
        """Number of real in-flight transfers per mount; unreadable data counts as 0."""
        counts = {}
        for slot, cached in self.transfer_cache.items():
            if slot not in self.records: continue
            if cached.get("error"): counts[slot] = 0; continue
            counts[slot] = sum(1 for entry in (cached.get("entries") or []) if active_transfer(entry))
        return counts

    def transfer_total(self):
        return sum(self.transfer_counts().values())

    def render_transfers(self):
        """Summarize all mounts' in-flight transfers for the global overview."""
        if not hasattr(self, "transfer_table"): return
        total = self.transfer_total()
        errors = any(cached.get("error") for slot, cached in self.transfer_cache.items()
                     if slot in self.records and cached.get("task_id") == self.records[slot].get("task_id"))
        summary = f"正在传输 {total} 项" if total else "当前没有正在传输的文件"
        if errors:
            summary += "（部分挂载状态暂不可用）"
        self.transfer_summary.setText(summary)
        self.transfer_table.clear()
        rows = 0
        for slot, profile in self.records.items():
            cached = self.transfer_cache.get(slot)
            if not cached or cached.get("task_id") != profile["task_id"]: continue
            for entry in (cached.get("entries") or [])[:TRANSFER_LIMIT]:
                row = transfer_row(entry) if isinstance(entry, dict) else None
                if row is None: continue
                item = QTreeWidgetItem([Path(profile["mount"]).name, row["path"],
                                        row["phase"], row["progress_text"] or "—"])
                item.setData(3, Qt.UserRole, row['percent'])
                if row['direction'] != '—':
                    upload = row['direction'] == '上传'
                    item.setIcon(1, icon('upload' if upload else 'download', '#3978ed' if upload else '#159c80'))
                item.setToolTip(1, row['direction'] + ' · ' + row['path'])
                self.transfer_table.addTopLevelItem(item)
                rows += 1
                if rows >= 8: break
            if rows >= 8: break
        self.update_metrics()
        self.transfer_table.setFixedHeight(42 + 46 * min(3, rows))
        self.transfer_table.setVisible(bool(rows))
        self.transfer_table.setToolTip("仅显示部分在途传输；打开各挂载可查看完整列表。" if rows else "")

    def render_progress(self, slot, progress):
        title, detail = progress_text(progress)
        item = self.items[slot]
        if title:
            item.setToolTip(1, detail)
            if item.data(1, Qt.UserRole) in (None, "connecting", "online"):
                item.setText(1, title)
        else:
            item.setToolTip(1, "")
        overview = self.overviews.get(slot, {})
        caption = queue_caption(overview)
        if caption:
            state = overview.get("connection")
            item.setText(1, f"{LABELS.get(state, '状态未知')} · {caption}")
            item.setToolTip(1, queue_notice(overview) + ("\n" + detail if detail else ""))

    def refresh_progress(self, slot):
        if not self.isVisible() or slot not in self.items:
            return
        if slot in self.progress_pending:
            self.progress_again.add(slot)
            return
        self.progress_pending.add(slot)
        bus = self.buses[slot]
        def received(data, error):
            if self.buses.get(slot) is not bus: return
            self.progress_pending.discard(slot)
            if slot in self.progress_again:
                self.progress_again.discard(slot)
                QTimer.singleShot(100, self, lambda: self.refresh_progress(slot))
            if error or slot not in self.items or data.get("task_id") != self.records[slot]["task_id"]:
                return
            self.render_progress(slot, data.get("initialization"))
        self.buses[slot].call("GetInitialization", callback=received)

    def rebuild_navigation(self):
        current = self.navigation.currentItem()
        selected = current.data(0, Qt.UserRole) if current else ("all", "")
        self.navigation.blockSignals(True)
        self.navigation.clear(); self.nav_items = {}
        group = QTreeWidgetItem(["我的挂载"])
        group.setFlags(group.flags() & ~Qt.ItemIsSelectable)
        for key, title in [(('all', ''), '所有挂载')] + [
            (('task', slot), Path(profile['mount']).name) for slot, profile in self.records.items()
        ] + [(('task', slot), page.new_name or '新挂载') for slot, page in self.pages.items() if slot not in self.records] + [(('settings', ''), '全局设置')]:
            item = QTreeWidgetItem([title]); item.setData(0, Qt.UserRole, key)
            item.setIcon(0, icon({'task': 'folder', 'all': 'overview', 'settings': 'settings'}[key[0]]))
            item.setToolTip(0, title)
            if key[0] == 'task': group.addChild(item)
            else: self.navigation.addTopLevelItem(item)
            self.nav_items[key] = item
        self.navigation.insertTopLevelItem(1, group); group.setExpanded(True)
        self.navigation.setCurrentItem(self.nav_items.get(selected, self.nav_items[('all', '')]))
        self.navigation.blockSignals(False)
        self.navigate(self.navigation.currentItem(), None)

    def navigate(self, item, _previous):
        if item is None or item.data(0, Qt.UserRole) is None: return
        kind, slot = item.data(0, Qt.UserRole)
        if kind == 'task':
            self.activate_task(slot)
        else:
            self.stack.setCurrentWidget(self.all_page if kind == 'all' else self.settings_page)
            if kind == 'settings':
                # 打开设置页时异步读取真实自启状态（systemd + XDG 文件）。
                self.refresh_login_autostart()

    def open_navigation_item(self, item, _column=0):
        # Enter on the navigation tree behaves like clicking the entry.
        if item is None: return
        self.navigate(item, None)

    def activate_tab(self, index):
        """Ctrl+1..Ctrl+5: tabs of the current view; global view maps 3 to history."""
        page = self.stack.currentWidget()
        for candidate in self.pages.values():
            if candidate is page:
                candidate.tabs.setCurrentIndex(index - 1)
                return "mount"
        if page is self.all_page:
            if index == 1: self.all_tabs.setCurrentIndex(0)
            elif index in (2, 3): self.all_tabs.setCurrentIndex(1)
            return "overview" if index == 1 else "history" if index in (2, 3) else "global"
        return "settings" if page is self.settings_page else None

    def page_focus_target(self):
        page = self.stack.currentWidget()
        widget = getattr(page, "tabs", None)
        if page is self.all_page: widget = self.all_tabs
        elif page is self.settings_page: widget = self.problems_check
        if widget is not None: return widget
        for child in page.findChildren(QWidget):
            if child.focusPolicy() & Qt.TabFocus and child.isVisibleTo(page) and child.isEnabled():
                return child
        return page

    def focus_cycle(self):
        focus = QApplication.focusWidget()
        if focus is not None and (focus is self.navigation or self.navigation.isAncestorOf(focus)):
            self.page_focus_target().setFocus(Qt.TabFocusReason)
            return "page"
        self.navigation.setFocus(Qt.TabFocusReason)
        return "navigation"

    def activate_task(self, slot=None, name=None):
        if slot is None:
            self.navigation.setCurrentItem(self.nav_items[('all', '')])
            self.stack.setCurrentWidget(self.all_page)
            return
        config_path(slot)  # Validate before constructing any task-bound component.
        if slot not in self.pages:
            from .window import MainWindow
            page = MainWindow(self.stack, instance=slot, new_name=name)
            page.setWindowFlags(Qt.Widget)
            page.ready.connect(self.refresh_catalog)
            page.pause_intent.connect(lambda key=slot: self.tray.manual_pause_intent(key))
            # window.py confirms once on its button; the manager must not ask again.
            if hasattr(page, "stop_requested"):
                page.stop_requested.connect(lambda key=slot: self.begin_stop(key))
            self.pages[slot] = page; self.stack.addWidget(page)
            self.rebuild_navigation()
        page = self.pages[slot]
        self.stack.setCurrentWidget(page)
        item = self.nav_items.get(('task', slot))
        if item and item is not self.navigation.currentItem():
            self.navigation.setCurrentItem(item)

    def activate(self, task='', name=''):
        # The CLI uses 'legacy' for the old profile, '' for the global overview.
        self.activate_task(None if task == '' else '' if task == 'legacy' else task, name or None)
        self.showNormal(); self.raise_(); self.activateWindow()

    def notification_target(self, slot):
        # Tray clicks carry no payload; reopen the mount behind the last notice.
        if slot not in self.records:
            self.activate('')
        elif slot == '':
            self.activate('legacy')
        else:
            self.activate(slot)

    def spawn(self, slot, name=None):
        # Kept as an internal compatibility entry point; never launches a process.
        self.activate_task(slot, name)

    def showEvent(self, event):
        # Foreground: keep the fast transfer poll that feeds the table.
        self.transfer_timer.setInterval(TRANSFER_POLL_MS)
        super().showEvent(event)

    def hideEvent(self, event):
        # Hidden (tray-only): the tray still needs activity, but the full table
        # does not. Slow the poll instead of stopping it (issue #29).
        self.transfer_timer.setInterval(TRANSFER_HIDDEN_POLL_MS)
        super().hideEvent(event)

    def closeEvent(self, event):
        if self.tray.available():
            self.hide(); event.ignore()
        else:
            # Keep the last reachable UI when no system tray is available.
            self.showNormal(); event.ignore()
            self.message.setText("托盘不可用，窗口保持打开。需要退出时请使用“退出界面，继续同步”。")

    def history_sources(self):
        return {slot: HistorySource(slot, Path(profile['mount']).name, self.buses[slot],
                                   profile['task_id'], profile['mount'])
                for slot, profile in self.records.items() if slot in self.buses}

    def show_history(self, slot=None):
        self.activate('' if slot is None else slot or 'legacy')
        if slot is None:
            self.all_tabs.setCurrentWidget(self.history_page)
        elif slot in self.pages:
            self.pages[slot].show_history()

    def show_settings(self):
        self.activate()
        self.navigation.setCurrentItem(self.nav_items[('settings', '')])
        # setCurrentItem 在已选中时不会触发 navigate；显式刷新一次真实自启状态。
        self.refresh_login_autostart()

    def add(self):
        name, ok = QInputDialog.getText(self, "添加挂载", "挂载名称（本地文件夹名称，可在配置时修改）")
        if not ok: return
        name = name.strip()
        if not name or name in (".", "..") or "/" in name or any(ord(c) < 32 for c in name) or len(name.encode()) > 255:
            self.message.setText("请输入有效名称，不能含斜杠或控制字符。"); return
        slot = uuid.uuid4().hex
        self.spawn(slot, name)
        if slot in self.pages:
            self.pages[slot].configure_account()

    def open_task(self):
        slot = self.selected()
        if slot is not None: self.spawn(slot)

    def mount_menu(self, slot):
        """Row context menu; also the keyboard/mouse entry to stop one mount."""
        if slot not in self.records:
            return None
        overview = self.overviews.get(slot, {})
        state = overview.get("connection")
        menu = QMenu(self.table)
        action = menu.addAction("打开管理")
        action.triggered.connect(lambda _checked=False, slot=slot: self.activate_task(slot))
        action = menu.addAction("打开文件夹")
        action.triggered.connect(lambda _checked=False, slot=slot: self.open_task_folder(slot))
        action = menu.addAction("恢复同步" if state == "paused" else "暂停同步")
        action.triggered.connect(lambda _checked=False, slot=slot: self.toggle_pause_slot(slot))
        action.setEnabled(state not in (None, "stopping"))
        action = menu.addAction("停止此挂载并卸载…")
        action.triggered.connect(lambda _checked=False, slot=slot: self.stop_task(slot))
        action.setEnabled(state != "stopping" and slot not in self.stop_pending)
        action = menu.addAction("同步历史")
        action.triggered.connect(lambda _checked=False, slot=slot: self.show_history(slot))
        return menu

    def show_mount_menu(self, position):
        item = self.table.itemAt(position)
        if item is None: return
        slot = item.data(0, Qt.UserRole)
        menu = self.mount_menu(slot)
        if menu is not None:
            menu.exec(self.table.viewport().mapToGlobal(position))

    def toggle_pause_slot(self, slot):
        if slot not in self.items or getattr(self.tray, "stopping", False): return
        self.table.setCurrentItem(self.items[slot])
        self.pause()

    def stop_task(self, slot):
        """Stop and unmount one mount; never force-kill or delete local data."""
        if slot in self.stop_pending:
            self.message.setText("该挂载正在停止，请等待后台确认。"); return False
        if slot not in self.records or slot not in self.buses:
            self.message.setText("挂载已不存在，无法停止。"); return False
        name = Path(self.records[slot]["mount"]).name
        text = (f"「{name}」可以选择：\n"
                "暂停同步（保留挂载）：只暂停传输，挂载保留，可随时恢复。\n"
                "停止并卸载（结束挂载和服务）：正常结束该挂载的后台、保存状态并卸载目录。\n\n"
                "停止不会删除缓存、草稿或远端文件，也不会强制结束进程；取消则保持当前状态。")
        answer = QMessageBox.question(self, "停止此挂载并卸载", text,
                                      QMessageBox.Yes | QMessageBox.Cancel, QMessageBox.Cancel)
        if answer != QMessageBox.Yes:
            self.message.setText("已取消停止，挂载保持当前状态。")
            return False
        return self.begin_stop(slot)

    def begin_stop(self, slot):
        bus = self.buses[slot]
        profile = self.records[slot]
        task = profile["task_id"]
        name = Path(profile["mount"]).name
        self.stop_pending[slot] = {"bus": bus, "task": task,
                                   "deadline": time.monotonic() + STOP_TIMEOUT_SECONDS}
        self.items[slot].setText(1, "正在停止…")
        self.items[slot].setData(1, Qt.UserRole, "stopping")
        self.message.setText(f"正在正常停止「{name}」：已请求停止，等待后台确认。不会强制结束后台。")
        page = self.pages.get(slot)
        if page is not None and hasattr(page, "set_stopping"):
            page.set_stopping(True)
        if hasattr(self, "tray"): self.tray.refresh()

        def done(data, error):
            if self.buses.get(slot) is not bus or self.records.get(slot, {}).get("task_id") != task:
                return
            if (error and error != "service_changed") or (isinstance(data, dict) and data.get("error")):
                self.finish_stop(slot, False, "停止请求未被后台确认，挂载状态未知。")
        bus.call("StopMount", callback=done)
        watcher = self.shutdown_watchers.get(slot)
        if watcher is not None: watcher.refresh()
        self.stop_timer.start()
        return True

    def poll_stop_tasks(self):
        if not self.stop_pending:
            self.stop_timer.stop(); return
        now = time.monotonic()
        for slot, state in list(self.stop_pending.items()):
            if self.buses.get(slot) is not state["bus"] or self.records.get(slot, {}).get("task_id") != state["task"]:
                self.finish_stop(slot, False, "挂载或任务已经变化。"); continue
            watcher = self.shutdown_watchers.get(slot)
            value = watcher.value if watcher is not None else None
            # Older backends may omit "mounted" from GetShutdown; the overview
            # still reports it, so never turn a confirmed stop into a timeout.
            mounted = watcher.mounted if watcher is not None else None
            if mounted is None:
                mounted = self.overviews.get(slot, {}).get("mounted")
            if value and value.get("phase") == "complete" and mounted is False:
                self.finish_stop(slot, True); continue
            if value and value.get("phase") == "failed":
                self.finish_stop(slot, False, "后台报告停止未完成：" + (shutdown_text(value) or "停止失败") + "。"); continue
            if now >= state["deadline"]:
                reason = f"等待后台确认停止超时（已等待超过 {STOP_DEADLINE_SECONDS} 秒）。"
                blocking = blocking_reason_text(value) if isinstance(value, dict) else ""
                if blocking: reason += f"阻塞原因：{blocking}；"
                reason += "不会强制结束后台；请打开诊断并检查正在使用该目录的程序。"
                self.finish_stop(slot, False, reason); continue
            if watcher is not None: watcher.refresh()
            name = Path(self.records[slot]["mount"]).name
            stage = shutdown_text(value) if value else "已请求停止，等待后台确认"
            self.items[slot].setText(1, stage)
            self.message.setText(f"正在停止「{name}」：{stage}。不会强制结束后台或删除数据。")

    def finish_stop(self, slot, stopped, reason=""):
        self.stop_pending.pop(slot, None)
        if not self.stop_pending:
            self.stop_timer.stop()
        if slot not in self.records:
            return
        name = Path(self.records[slot]["mount"]).name
        page = self.pages.get(slot)
        if stopped:
            text = f"已停止并卸载「{name}」，可稍后启动挂载。"
            self.message.setText(text)
            if page is not None and hasattr(page, "set_stopping"):
                page.set_stopping(False, text)
        else:
            text = f"「{name}」停止未确认：{reason}界面保持打开；不会强制结束后台，也不会清理缓存或草稿。"
            self.message.setText(text)
            if page is not None and hasattr(page, "set_stopping"):
                page.set_stopping(False, text)
            self.open_stop_diagnostics(slot)
        if hasattr(self, "tray"): self.tray.refresh()

    def open_stop_diagnostics(self, slot):
        if slot not in self.records: return
        self.activate_task(slot)
        page = self.pages.get(slot)
        if page is not None and getattr(page, "overview", None) is not None:
            page.show_issues()

    def poll_success_notifications(self):
        if not self.notifications.enabled_success(): return
        for slot, profile in list(self.records.items()):
            bus = self.buses.get(slot)
            if bus is None: continue
            expected = profile["task_id"]
            title = Path(profile["mount"]).name

            def received(data, error, slot=slot, expected=expected, bus=bus, title=title):
                if self.buses.get(slot) is not bus or self.records.get(slot, {}).get("task_id") != expected:
                    return
                if error or not isinstance(data, dict): return
                self.notifications.observe_activity(slot, title, data.get("records", []))
            if hasattr(bus, "get_recent_activity"):
                bus.get_recent_activity(20, received)
            else:
                bus.call("GetRecentActivity", [json.dumps({"limit": 20})], received)

    def set_problem_notifications(self, checked):
        checked = bool(checked)
        self.gui_settings["notifications"]["problems"] = checked
        if hasattr(self, "notifications"):
            self.notifications.set_enabled(problems=checked)
        self.persist_gui_settings()

    def set_success_notifications(self, checked):
        checked = bool(checked)
        self.gui_settings["notifications"]["success"] = checked
        if hasattr(self, "notifications"):
            self.notifications.set_enabled(success=checked)
        timer = getattr(self, "success_timer", None)
        if timer is not None:
            if checked: timer.start()
            else: timer.stop()
        self.persist_gui_settings()

    def persist_gui_settings(self):
        try:
            save_gui_settings(self.gui_settings)
        except (OSError, ValueError) as error:
            message = f"无法保存全局界面设置：{error}"
            self.settings_message.setText(message)
            self.message.setText(message)

    # ---- 登录自启 -----------------------------------------------------------

    def login_autostart_units(self):
        """已配置挂载对应的用户单元：legacy 单挂载 + drive-native@<slot>。"""
        try:
            return [service_unit(slot) for slot in self.records]
        except (ValueError, OSError):
            return []

    def refresh_login_autostart(self):
        controller = getattr(self, "login_autostart", None)
        if controller is None or self.autostart_busy:
            # 开关操作进行中不插入查询，避免覆盖“正在启用/关闭”的状态文字。
            return
        self.login_autostart_status.setText("正在读取登录自启状态…")
        controller.refresh(self.login_autostart_units())

    def toggle_login_autostart(self, _checked=False):
        controller = getattr(self, "login_autostart", None)
        if controller is None or self.autostart_busy:
            return
        # 半选/未启用/未知时点击表示“开启”；只有全部启用时点击才表示“关闭”。
        enabled = not (self.autostart_state is not None
                       and self.autostart_state.kind == "all")
        units = self.login_autostart_units()
        self.autostart_busy = True
        self.login_autostart_check.setEnabled(False)
        self.login_autostart_check.setCheckState(Qt.Checked if enabled else Qt.Unchecked)
        self.login_autostart_status.setText(
            "正在启用登录自启…" if enabled else "正在关闭登录自启…"
        )
        self.settings_message.clear()
        controller.set_enabled(enabled, units)

    def render_login_autostart(self, state):
        self.autostart_state = state
        self.autostart_busy = False
        self.login_autostart_check.setEnabled(True)
        checked = {
            "all": Qt.Checked,
            "none": Qt.Unchecked,
            "partial": Qt.PartiallyChecked,
            "unknown": Qt.PartiallyChecked,
        }.get(state.kind, Qt.PartiallyChecked)
        self.login_autostart_check.setCheckState(checked)
        self.login_autostart_status.setText(state.description())
        tooltip = state.description()
        if state.error:
            tooltip += f"\n诊断：{state.error}"
        self.login_autostart_check.setToolTip(tooltip)
        self.login_autostart_status.setToolTip(tooltip)
        self.login_autostart_check.setAccessibleDescription(state.description())

    def render_login_autostart_result(self, result):
        self.autostart_busy = False
        self.login_autostart_check.setEnabled(True)
        if result.errors:
            shown = "；".join(result.errors[:3])
            if len(result.errors) > 3:
                shown += f"（另有 {len(result.errors) - 3} 项）"
            message = f"登录自启设置未完全生效：{shown}"
            self.settings_message.setText(message)
            self.message.setText(message)
            return
        if result.enabled:
            message = "已开启登录自启：后台同步服务与托盘将在登录后自动启动。"
        else:
            message = "已关闭登录自启：登录后不再自动启动后台同步或托盘；当前同步不受影响。"
        self.settings_message.setText(message)

    def start_slot(self, slot=None):
        """Start one mount's service; history pages reuse this for "start and retry"."""
        if slot is None: slot = self.selected()
        if slot is None:
            self.message.setText("请先在挂载列表中选择一个挂载。"); return False
        if slot not in self.records or slot not in self.buses:
            self.message.setText("该挂载未配置或已移除，无法启动；请先在“添加挂载”中完成设置。"); return False
        name = Path(self.records[slot]["mount"]).name
        launcher = ServiceLauncher(self, managed=True, unit=service_unit(slot), instance=slot)
        self.launchers.append(launcher)
        self.message.setText(f"正在启动「{name}」的挂载服务；完成后可重试打开文件。")
        def done(error):
            if error: self.message.setText(f"启动「{name}」失败：{error}")
            else: self.message.setText(f"已请求启动「{name}」；启动完成后可再次重试。")
            self.refresh_status(slot)
            self.launchers.remove(launcher); launcher.deleteLater()
        launcher.completed.connect(done); launcher.start(enable=False)
        return True

    def start_mount(self, slot=None):
        """Duck-typed hook used by HistoryActions (same contract as window.py)."""
        return self.start_slot(slot)

    def start(self):
        self.start_slot(self.selected())

    def pause(self):
        slot = self.selected()
        if slot is None: return
        self.tray.manual_pause_intent(slot)
        state = self.items[slot].data(1, Qt.UserRole)
        if state is None:
            self.message.setText("状态未确认，请稍后重试。"); return
        self.buses[slot].call("Resume" if state == "paused" else "Pause", callback=lambda _data, _error: self.refresh_status(slot))

    def open_folder(self):
        slot = self.selected()
        if slot is not None: self.open_task_folder(slot)

    def open_task_folder(self, slot):
        data = self.overviews.get(slot, {})
        if slot not in self.records or not data.get("mounted"):
            self.activate()
            self.message.setText("挂载尚不可用，请先检查该任务的连接和初始化状态。"); return
        if not QDesktopServices.openUrl(QUrl.fromLocalFile(self.records[slot]["mount"])):
            self.activate()
            self.message.setText("无法打开文件管理器，请检查桌面默认应用设置。")
