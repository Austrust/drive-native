import argparse
import os
import resource
import sys

from PySide6.QtCore import QCoreApplication
from PySide6.QtWidgets import QApplication

TRAY_FALLBACK_UNAVAILABLE = "托盘不可用，已打开主窗口；后台同步继续运行。"
TRAY_FALLBACK_NO_SESSION = "无法连接桌面会话总线，已打开主窗口；后台同步继续运行。"


def parse_args(argv=None):
    parser = argparse.ArgumentParser(prog="drive-native")
    parser.add_argument("--task")
    parser.add_argument("--new-name")
    parser.add_argument(
        "--tray",
        "--autostart",
        dest="tray",
        action="store_true",
        help="只显示系统托盘并启动后台轮询，不弹出主窗口（登录自启用）。",
    )
    return parser.parse_args(argv)


def tray_ready(window):
    """托盘是否真的可用；托盘对象缺失/查询抛错都按不可用处理，绝不让程序无入口。"""
    tray = getattr(window, "tray", None)
    if tray is None:
        return False
    try:
        return bool(tray.available())
    except Exception:
        return False


def session_ready(instance):
    """是否连接了桌面会话总线；无总线时托盘实例与单实例激活都不可靠。"""
    bus = getattr(instance, "bus", None)
    if bus is None:
        return False
    try:
        return bool(bus.isConnected())
    except Exception:
        return False


def main(argv=None, *, run_loop=True):
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    QCoreApplication.setOrganizationName("DriveNative")
    QCoreApplication.setApplicationName("Drive Native")
    args = parse_args(sys.argv[1:] if argv is None else argv)
    app = QApplication.instance() or QApplication(sys.argv)
    from .theme import install_theme

    install_theme(app)
    from .instance import GuiInstance
    from .manager import MountManager

    task = args.task or os.environ.get("DRIVE_NATIVE_INSTANCE", "")
    instance = GuiInstance(app)
    try:
        # 托盘模式只争取主实例；已有界面在运行时安静退出，不再弹窗或抢占焦点。
        if not instance.claim_or_activate(task, args.new_name or "", activate=not args.tray):
            return 0
    except (ValueError, RuntimeError) as error:
        from PySide6.QtWidgets import QMessageBox

        QMessageBox.warning(None, "Drive Native", str(error))
        return 1
    try:
        window = MountManager()
    except Exception as error:
        # 极端情况下托盘/桌面集成初始化失败：至少给出可见错误提示，而不是静默退出。
        if not args.tray:
            raise
        from PySide6.QtWidgets import QMessageBox

        QMessageBox.critical(None, "Drive Native", f"界面初始化失败，无法启动托盘模式：{error}")
        return 1
    instance.bind(window.activate)
    if not args.tray:
        window.activate(task, args.new_name or "")
        window.show()
        return app.exec() if run_loop else 0
    # 登录自启只驻留托盘：不弹主窗口，也不因为“最后一个窗口关闭”退出事件循环。
    app.setQuitOnLastWindowClosed(False)
    has_tray = tray_ready(window)
    has_session = session_ready(instance)
    if has_tray and has_session:
        return app.exec() if run_loop else 0
    # 托盘不可用或没有会话总线时只驻留托盘会让程序没有入口：
    # 回退为正常显示主窗口，并在状态消息里说明原因。
    window.activate(task, args.new_name or "")
    window.show()
    window.message.setText(TRAY_FALLBACK_UNAVAILABLE if not has_tray else TRAY_FALLBACK_NO_SESSION)
    return app.exec() if run_loop else 0


if __name__ == "__main__":
    raise SystemExit(main())
