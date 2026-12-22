"""Consistent Qt foreground/background pairs across third-party Mint themes."""
from PySide6.QtCore import Qt
from PySide6.QtGui import QColor, QPalette
from PySide6.QtWidgets import QApplication

def palette_for(dark):
    p = QPalette()
    values = {
        QPalette.Window: "#171e2b" if dark else "#f7f9fd",
        QPalette.WindowText: "#f1f3f5" if dark else "#172947",
        QPalette.Base: "#202939" if dark else "#ffffff",
        QPalette.AlternateBase: "#283448" if dark else "#f2f5fb",
        QPalette.Text: "#f1f3f5" if dark else "#172947",
        QPalette.Button: "#202939" if dark else "#ffffff",
        QPalette.ButtonText: "#f1f3f5" if dark else "#172947",
        QPalette.Highlight: "#355bb0",
        QPalette.HighlightedText: "#ffffff",
        QPalette.ToolTipBase: "#202939" if dark else "#ffffff",
        QPalette.ToolTipText: "#f1f3f5" if dark else "#172947",
        QPalette.PlaceholderText: "#b5bfce" if dark else "#596575",
        QPalette.Mid: "#aab5c5" if dark else "#626d7c",
        QPalette.Midlight: "#38485e" if dark else "#dce4ef",
        QPalette.Link: "#9ebdff" if dark else "#2855ad",
    }
    for group in (QPalette.Active, QPalette.Inactive, QPalette.Disabled):
        for role, value in values.items(): p.setColor(group, role, QColor(value))
    for role in (QPalette.Text, QPalette.WindowText, QPalette.ButtonText):
        p.setColor(QPalette.Disabled, role, QColor("#aab5c5" if dark else "#626d7c"))
    return p

def install_theme(app):
    hints = app.styleHints()
    scheme = hints.colorScheme()
    dark = scheme == Qt.ColorScheme.Dark or (scheme == Qt.ColorScheme.Unknown and app.palette().color(QPalette.Window).lightness() < 128)
    # Native GTK/Kvantum styles may paint independently of the requested palette.
    app.setStyle("Fusion")
    app.setPalette(palette_for(dark))
    def changed(scheme):
        app.setPalette(palette_for(scheme == Qt.ColorScheme.Dark))
        for widget in app.topLevelWidgets():
            if hasattr(widget, "apply_theme"): widget.apply_theme()
    hints.colorSchemeChanged.connect(changed)


def apply_window_theme(window):
    # A styled window may still have its previous palette during a theme switch.
    dark = is_dark_palette(QApplication.palette())
    colors = {'MUTED': '#a8b2c2' if dark else '#626d7c',
              'ACTIVE': '#97bdff' if dark else '#225bd5',
              'SOFT': '#293f61' if dark else '#e5eeff'}
    stylesheet = """
        QWidget {font-size:14px;}
        QMainWindow, QScrollArea {background:palette(window);}
        QFrame#sidebar {background:palette(base);border-right:1px solid palette(midlight);}
        QLabel#brand {font-size:18px;font-weight:700;}
        QLabel#heading {font-size:26px;font-weight:700;}
        QLabel#section {font-size:18px;font-weight:600;}
        QLabel#metric {font-size:22px;font-weight:600;}
        QLabel#muted, QLabel#transferSummary {color:MUTED;font-size:13px;}
        QFrame#card, QGroupBox {background:palette(base);border:1px solid palette(midlight);border-radius:13px;}
        QGroupBox {padding:42px 14px 10px 14px;font-weight:bold;font-size:16px;}
        QGroupBox::title {subcontrol-origin:padding;left:21px;top:14px;}
        QCheckBox {spacing:9px;padding:3px 0;}
        QPushButton {color:palette(button-text);padding:8px 13px;border:1px solid palette(midlight);border-radius:8px;background:palette(base);}
        QPushButton:hover {background:palette(alternate-base);border-color:ACTIVE;}
        QPushButton:pressed, QPushButton:checked {background:SOFT;color:ACTIVE;}
        QPushButton#primary {padding:10px 17px;background:#245fe1;color:white;font-weight:600;border:1px solid #245fe1;}
        QPushButton#primary:hover {background:#174fc8;}
        QPushButton:disabled, QPushButton#primary:disabled {color:palette(mid);background:palette(alternate-base);border-color:palette(midlight);}
        QPushButton:focus, QLineEdit:focus, QTreeWidget:focus {border:1px solid ACTIVE;}
        QLineEdit {color:palette(text);padding:9px;border:1px solid palette(midlight);border-radius:7px;background:palette(base);}
        QTreeWidget {border:1px solid palette(midlight);border-radius:10px;background:palette(base);color:palette(text);selection-background-color:SOFT;selection-color:ACTIVE;}
        QTreeWidget::item {padding:9px 10px;}
        QTreeWidget#rail {border:1px solid transparent;background:transparent;outline:none;}
        QTreeWidget#rail:focus {border:1px solid transparent;}
        QTreeWidget#rail::item:selected:focus {border-left:3px solid ACTIVE;}
        QTreeWidget#rail::item {padding:10px 8px;margin:2px 0;border-radius:8px;}
        QTreeWidget#rail::item:hover {background:palette(alternate-base);}
        QTreeWidget#rail::item:selected {background:SOFT;color:ACTIVE;font-weight:600;}
        QTreeWidget#rail::branch {background:transparent;}
        QHeaderView::section {color:MUTED;font-size:13px;padding:9px 12px;background:palette(alternate-base);border:none;}
        QLabel#message {padding:12px;border-radius:8px;background:SOFT;}
        QTabWidget::pane {border:0;border-top:1px solid palette(midlight);}
        QTabBar::tab {padding:12px 13px;margin-right:10px;color:MUTED;border-bottom:3px solid transparent;}
        QTabBar::tab:hover {color:ACTIVE;}
        QTabBar::tab:selected {color:ACTIVE;border-bottom:3px solid ACTIVE;font-weight:600;}
        QProgressBar#coverage {border:0;border-radius:3px;background:palette(midlight);}
        QProgressBar#coverage::chunk {border-radius:3px;background:#3675eb;}
    """
    for token, value in colors.items():
        stylesheet = stylesheet.replace(token, value)
    window.setStyleSheet(stylesheet)


# Semantic status kinds shared by the tray icon and the main window.  Keeping
# the colours here stops each widget from hard-coding its own hex values and
# lets the mapping follow the active light/dark palette.
STATUS_KINDS = ("idle", "syncing", "paused", "attention", "unknown")
STATUS_COLORS = {
    "light": {"idle": "#27966f", "syncing": "#4c78c5", "paused": "#748094",
              "attention": "#c14c58", "unknown": "#626d7c"},
    "dark": {"idle": "#5fd3a8", "syncing": "#8fb4f5", "paused": "#a8b2c2",
             "attention": "#ff929c", "unknown": "#b5bfce"},
}
STATUS_ICONS = {"idle": "\u2713", "syncing": "\u00b7", "paused": "\u2016",
                "attention": "!", "unknown": "?"}
CONNECTION_KINDS = {
    "online": "idle", "connecting": "syncing", "paused": "paused",
    "locked": "attention", "needs_attention": "attention",
    "offline": "paused", "stopping": "paused",
}
FILE_STATUS_KINDS = {
    "local_complete": "idle", "pinned_complete": "idle",
    "pending_upload": "syncing", "downloading": "syncing",
    "updating": "syncing", "pinning": "syncing",
    "download_retry": "syncing", "update_retry": "syncing",
    "online_only": "unknown", "initializing": "unknown",
    "conflict": "attention", "download_failed": "attention",
    "update_failed": "attention", "deleted": "paused",
}


def is_dark_palette(palette=None):
    if palette is None:
        return False
    return palette.color(QPalette.Window).lightness() < 128


def status_color(kind, *, dark=None, palette=None):
    """Return the hex colour for a semantic status kind."""
    if dark is None:
        dark = is_dark_palette(palette)
    table = STATUS_COLORS["dark" if dark else "light"]
    return table.get(kind, table["unknown"])


def status_icon(kind):
    """Return the glyph for a semantic status kind (no Qt instance required)."""
    return STATUS_ICONS.get(kind, STATUS_ICONS["unknown"])


def status_kind(source):
    """Map a backend connection value, file status or semantic state to a kind."""
    if source in STATUS_KINDS:
        return source
    if source in CONNECTION_KINDS:
        return CONNECTION_KINDS[source]
    if source in FILE_STATUS_KINDS:
        return FILE_STATUS_KINDS[source]
    return "unknown"
