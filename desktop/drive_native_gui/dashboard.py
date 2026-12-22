"""Palette-aware widgets for the mount list and detail view."""
from functools import lru_cache

from PySide6.QtCore import Qt, QSize, QRect
from PySide6.QtGui import QColor, QIcon, QPainter, QPixmap, QPalette
from PySide6.QtWidgets import (QFrame, QHBoxLayout, QLabel, QScrollArea,
                               QStyle, QStyledItemDelegate, QVBoxLayout, QWidget)

from .theme import is_dark_palette, status_kind


_PATHS = {
    'overview': 'M3 3h7v7H3z M14 3h7v7h-7z M3 14h7v7H3z M14 14h7v7h-7z',
    'folder': 'M3 6a2 2 0 0 1 2-2h5l3 3h6a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z M3 10h18',
    'drive': 'M2 14l3-9h14l3 9v4a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2Z M2 14h20 M17 17h1',
    'settings': 'M3 6h4m4 0h10M3 12h10m4 0h4M3 18h5m4 0h9 M9 4a2 2 0 1 0 .01 0 M15 10a2 2 0 1 0 .01 0M10 16a2 2 0 1 0 .01 0',
    'transfer': 'M3 8h17l-5-5M21 16H4l5 5',
    'alert': 'M12 3a9 9 0 1 0 .01 0 M12 8v5m0 3v.1',
    'add': 'M5 12h14M12 5v14', 'pause': 'M8 5v14M16 5v14',
    'play': 'M7 4v16l13-8Z', 'exit': 'M12 3v9 M7 5a9 9 0 1 0 10 0',
    'upload': 'M12 17V3m-6 6 6-6 6 6 M4 17v4h16v-4',
    'download': 'M12 3v14m-6-6 6 6 6-6 M4 17v4h16v-4',
    'history': 'M3 5v5h5M3.5 10a9 9 0 1 1 1 7M12 7v5l3 2',
}


@lru_cache(maxsize=96)
def icon(name, color='#6182ae'):
    if name == 'brand':
        paths = ('<rect width="24" height="24" rx="7" fill="#235ee8"/>'
                 '<path d="M5 11l4-5h10l-4 5Z" fill="white"/>'
                 '<path d="M19 13l-4 5H5l4-5Z" fill="#8fe7ff"/>')
    else:
        paths = (f'<path d="{_PATHS[name]}" fill="none" stroke="{color}" '
                 'stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>')
    pixmap = QPixmap()
    pixmap.loadFromData(('<svg xmlns="http://www.w3.org/2000/svg" width="96" '
                         f'height="96" viewBox="0 0 24 24">{paths}</svg>').encode(), 'SVG')
    result = QIcon(pixmap)
    result.addPixmap(pixmap, QIcon.Selected)
    return result


def label(text, role):
    widget = QLabel(text)
    widget.setObjectName(role)
    widget.setTextFormat(Qt.PlainText)
    return widget


def scroll_page():
    scroll = QScrollArea()
    scroll.setWidgetResizable(True)
    scroll.setFrameShape(QFrame.NoFrame)
    page = QWidget()
    scroll.setWidget(page)
    return scroll, page


def metric(layout, title, symbol, color):
    card = QFrame()
    card.setObjectName('card')
    box = QHBoxLayout(card)
    box.setContentsMargins(18, 14, 18, 14)
    box.setSpacing(14)
    badge = QLabel()
    badge.setFixedSize(42, 42)
    badge.setAlignment(Qt.AlignCenter)
    badge.setPixmap(icon(symbol, color).pixmap(23, 23))
    rgb = QColor(color)
    badge.setStyleSheet(f'background:rgba({rgb.red()},{rgb.green()},{rgb.blue()},28); border-radius:14px;')
    box.addWidget(badge)
    column = QVBoxLayout()
    column.setSpacing(0)
    value = label('—', 'metric')
    value.setAccessibleName(title)
    column.addWidget(label(title, 'muted'))
    column.addWidget(value)
    box.addLayout(column, 1)
    layout.addWidget(card, 1)
    return value


class MountDelegate(QStyledItemDelegate):
    """Keep native tree selection and accessible items, paint the two-line label."""
    def sizeHint(self, option, index):
        return QSize(96, 72)

    def paint(self, painter, option, index):
        painter.save()
        painter.setClipRect(option.rect)
        painter.setRenderHint(QPainter.Antialiasing)
        dark = is_dark_palette(option.palette)
        if option.state & QStyle.State_Selected:
            painter.fillRect(option.rect, QColor('#253f62' if dark else '#edf4ff'))
        elif option.state & QStyle.State_MouseOver:
            painter.fillRect(option.rect, option.palette.alternateBase())
        box = option.rect.adjusted(14, 0, -8, 0)
        muted = QColor('#b3c0d4' if dark else '#62728c')
        ink = option.palette.color(QPalette.Text)
        text = index.data() or ''
        column = index.column()

        def line(rect, text, color, size=14, bold=False, elide=Qt.ElideRight):
            font = option.font
            font.setPixelSize(size)
            font.setBold(bold)
            painter.setFont(font)
            painter.setPen(color)
            painter.drawText(rect, Qt.AlignVCenter | Qt.AlignLeft,
                             painter.fontMetrics().elidedText(text, elide, rect.width()))

        if column == 0:
            if box.width() > 185:
                icon('folder', '#81b2ff' if dark else '#316de0').paint(
                    painter, QRect(box.left(), box.center().y() - 12, 24, 24))
                box.adjust(38, 0, 0, 0)
            line(box.adjusted(0, 0, 0, -21), text, ink, 15, True)
            path = index.siblingAtColumn(5).data() or ''
            line(box.adjusted(0, 23, 0, 0), path, muted, 12, elide=Qt.ElideMiddle)
        elif column == 1:
            kind = status_kind(index.data(Qt.UserRole))
            color = QColor({'idle': '#19ae84', 'syncing': '#397ef5',
                            'attention': '#e47836'}.get(kind, '#91a1bb'))
            painter.setPen(Qt.NoPen)
            painter.setBrush(color)
            painter.drawEllipse(box.left(), box.center().y() - 4, 9, 9)
            line(box.adjusted(18, 0, 0, 0), text, ink)
        else:
            color = muted if text in ('无', '—') else ink
            if column == 3 and index.data(Qt.UserRole):
                color = QColor('#ffb583' if dark else '#bc5214')
            mode = index.data(Qt.UserRole) if column == 2 else ''
            line(box.adjusted(0, 0, 0, -21 if mode else 0), text, color)
            if mode:
                line(box.adjusted(0, 23, 0, 0), mode, muted, 12)
        painter.restore()


class ProgressDelegate(QStyledItemDelegate):
    def paint(self, painter, option, index):
        value = index.data(Qt.UserRole)
        if value is None:
            return super().paint(painter, option, index)
        painter.save()
        painter.setClipRect(option.rect)
        rect = option.rect.adjusted(12, 0, -12, -9)
        painter.setPen(option.palette.color(QPalette.Text))
        painter.drawText(rect, Qt.AlignVCenter, painter.fontMetrics().elidedText(
            index.data(), Qt.ElideRight, rect.width()))
        rect.setTop(rect.bottom() + 1)
        rect.setHeight(4)
        painter.setPen(Qt.NoPen)
        painter.setBrush(option.palette.midlight())
        painter.drawRoundedRect(rect, 2, 2)
        rect.setWidth(round(rect.width() * min(1000, max(0, value)) / 1000))
        painter.setBrush(QColor('#3978ed'))
        painter.drawRoundedRect(rect, 2, 2)
        painter.restore()
