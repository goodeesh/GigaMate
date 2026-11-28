"""Full-window overlay shown while the dGPU power rail is switching.

Connecting AC in Auto mode powers the discrete GPU back on, which takes an
ACPI ``_ON`` plus a PCI rescan and driver rebind — ten to forty-five seconds on
a cold PG00. Powering it off drains holders and cuts the rail. During that time
the window must not look frozen: this overlay covers the window, explains what
is happening with an indeterminate progress bar and an elapsed timer, and
swallows mouse and keyboard input until the transition finishes.
"""

from __future__ import annotations

import logging
import time
from typing import Optional

from PyQt6.QtCore import Qt, QTimer, pyqtSignal
from PyQt6.QtGui import QColor, QPainter
from PyQt6.QtWidgets import (
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from .controls import M3ProgressBar
from .. import icons
from ..theme import THEME


logger = logging.getLogger(__name__)


_ORIGIN_TEXT = {
    "watcher_restore": "Triggered automatically when AC power was connected.",
    "watcher_gate_off": "Triggered automatically on battery power.",
    "watcher_boot": "Triggered automatically on battery power.",
    "resume": "Re-applying the power policy after resume.",
    "set_mode": "Requested from the GPU page.",
    "confirm_dialog": "Confirmed by you.",
    "cli": "Started from the command line.",
    "manual": "",
}


class TransitionOverlay(QWidget):
    """Translucent busy layer that blocks the window during a dGPU transition."""

    dismissed = pyqtSignal()

    def __init__(self, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self._state: dict = {}
        self._running = False
        self._error_visible = False
        self._last_elapsed_tick = 0.0
        self.setObjectName("TransitionOverlay")
        self.setFocusPolicy(Qt.FocusPolicy.StrongFocus)
        self.setCursor(Qt.CursorShape.BusyCursor)
        self._build_ui()

        self._tick = QTimer(self)
        self._tick.setInterval(500)
        self._tick.timeout.connect(self._update_elapsed)
        self.hide()

    # ── construction ──
    def _build_ui(self) -> None:
        outer = QVBoxLayout(self)
        outer.setContentsMargins(24, 24, 24, 24)
        outer.addStretch(1)

        row = QHBoxLayout()
        row.addStretch(1)

        self._card = QFrame()
        self._card.setObjectName("TransitionCard")
        self._card.setFixedWidth(460)
        self._card.setStyleSheet(
            f"QFrame#TransitionCard {{"
            f"  background-color: {THEME.surface_container};"
            f"  border: 1px solid {THEME.outline_variant};"
            f"  border-radius: 16px;"
            f"}}"
        )
        card = QVBoxLayout(self._card)
        card.setContentsMargins(28, 26, 28, 24)
        card.setSpacing(14)

        header = QHBoxLayout()
        header.setSpacing(14)

        self._icon = QLabel()
        self._icon.setFixedSize(44, 44)
        self._icon.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self._icon.setPixmap(
            icons.render_icon_pixmap("gpu", color=THEME.gated, size=24)
        )
        self._icon.setStyleSheet(
            f"background-color: {THEME.gated_container}; border-radius: 22px;"
        )
        header.addWidget(self._icon, alignment=Qt.AlignmentFlag.AlignTop)

        title_col = QVBoxLayout()
        title_col.setSpacing(3)
        self._title = QLabel("GPU power transition")
        self._title.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_card_title}px;"
            " font-weight: 700; background: transparent;"
        )
        self._title.setWordWrap(True)
        self._phase = QLabel("")
        self._phase.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_overline}px;"
            f" font-family: {THEME.mono_family}; background: transparent;"
        )
        title_col.addWidget(self._title)
        title_col.addWidget(self._phase)
        header.addLayout(title_col, 1)
        card.addLayout(header)

        self._detail = QLabel("")
        self._detail.setWordWrap(True)
        self._detail.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_body}px;"
            " background: transparent;"
        )
        card.addWidget(self._detail)

        self._bar = M3ProgressBar()
        self._bar.setRange(0, 0)  # indeterminate
        self._bar.setTextVisible(False)
        card.addWidget(self._bar)

        self._elapsed = QLabel("")
        self._elapsed.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_overline}px;"
            f" font-family: {THEME.mono_family}; background: transparent;"
        )
        card.addWidget(self._elapsed)

        self._dismiss_btn = QPushButton("Dismiss")
        self._dismiss_btn.setCursor(Qt.CursorShape.PointingHandCursor)
        self._dismiss_btn.setStyleSheet(
            f"QPushButton {{ background-color: {THEME.surface_container_high};"
            f" color: {THEME.on_surface}; border: 1px solid {THEME.outline_variant};"
            f" border-radius: 8px; padding: 7px 16px; font-weight: 600; }}"
            f"QPushButton:hover {{ background-color: {THEME.surface_container_highest}; }}"
        )
        self._dismiss_btn.clicked.connect(self._on_dismiss_clicked)
        self._dismiss_btn.hide()
        footer = QHBoxLayout()
        footer.addStretch(1)
        footer.addWidget(self._dismiss_btn)
        card.addLayout(footer)

        row.addWidget(self._card)
        row.addStretch(1)
        outer.addLayout(row)
        outer.addStretch(1)

    # ── state ──
    def show_running(self, state: dict) -> None:
        """Show (or update) the busy overlay for an in-flight transition."""
        was_visible = self.isVisible()
        self._state = dict(state or {})
        self._running = True
        self._error_visible = False
        if not was_visible:
            self._last_elapsed_tick = time.time()
        kind = str(self._state.get("kind") or "")
        phase = str(self._state.get("phase") or "")
        mode = str(self._state.get("mode") or "").upper()

        if kind == "on" or phase == "powering_on":
            title = "Powering the dGPU back on"
            icon, tone, container = "plug", THEME.gated, THEME.gated_container
        elif kind == "off":
            title = "Powering the dGPU off"
            icon, tone, container = "power", THEME.warning, THEME.warning_container
        else:
            title = "dGPU power transition"
            icon, tone, container = "refresh", THEME.info, THEME.info_container
        if mode:
            title = f"{title} · {mode}"

        self._title.setText(title)
        self._icon.setPixmap(icons.render_icon_pixmap(icon, color=tone, size=24))
        self._icon.setStyleSheet(
            f"background-color: {container}; border-radius: 22px;"
        )
        self._bar.show()
        self._bar.set_fill_color(THEME.warning if kind == "off" else THEME.primary)
        self._bar.setRange(0, 0)
        self._dismiss_btn.hide()
        self._detail.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_body}px;"
            " background: transparent;"
        )
        self._detail.setText(
            str(
                self._state.get("detail")
                or "Waiting for the dGPU power transition to finish…"
            )
        )
        origin = _ORIGIN_TEXT.get(str(self._state.get("requested_by") or ""), "")
        self._phase.setText(origin)
        self._phase.setVisible(bool(origin))
        self._update_elapsed()
        self._show_overlay()

    def show_error(self, state: dict) -> None:
        """Keep a failed transition visible until the user dismisses it."""
        self._state = dict(state or {})
        self._running = False
        self._error_visible = True
        kind = str(self._state.get("kind") or "")
        self._title.setText(
            "dGPU could not be powered on"
            if kind == "on"
            else "dGPU could not be powered off"
        )
        self._icon.setPixmap(
            icons.render_icon_pixmap("error", color=THEME.error, size=24)
        )
        self._icon.setStyleSheet(
            f"background-color: {THEME.error_container}; border-radius: 22px;"
        )
        self._bar.hide()
        self._phase.setVisible(False)
        self._detail.setStyleSheet(
            f"color: {THEME.error}; font-size: {THEME.text_body}px;"
            " background: transparent;"
        )
        self._detail.setText(
            str(
                self._state.get("error")
                or "The dGPU power transition did not complete."
            )
        )
        self._elapsed.setText("")
        self._dismiss_btn.show()
        self._show_overlay()
        self._dismiss_btn.setFocus()

    def hide_overlay(self) -> None:
        self._running = False
        self._error_visible = False
        self._last_elapsed_tick = 0.0
        self._tick.stop()
        if self.isVisible():
            self.releaseKeyboard()
        self.hide()

    # ── internals ──
    def _show_overlay(self) -> None:
        parent = self.parentWidget()
        if parent is not None:
            self.setGeometry(parent.rect())
        if self.isVisible():
            self.raise_()
        else:
            self.raise_()
            self.show()
            self.setFocus()
            # Block keyboard shortcuts/tab focus from reaching the window below.
            try:
                self.grabKeyboard()
            except Exception:  # noqa: BLE001
                pass
        if self._running and not self._tick.isActive():
            self._tick.start()

    def _update_elapsed(self) -> None:
        if not self._running:
            return
        now = time.time()
        if self._last_elapsed_tick:
            gap = now - self._last_elapsed_tick
            if gap >= 2.0:
                # The overlay timer stops running when the Qt event loop stalls;
                # this names the freeze instead of silently skipping seconds.
                logger.warning(
                    "UI thread was blocked for %.1fs during the dGPU transition", gap
                )
        self._last_elapsed_tick = now
        try:
            started = float(self._state.get("started_at") or 0.0)
        except (TypeError, ValueError):
            started = 0.0
        if started <= 0.0:
            self._elapsed.setText("")
            return
        seconds = max(0, int(time.time() - started))
        self._elapsed.setText(f"Elapsed: {seconds} s")

    def _on_dismiss_clicked(self) -> None:
        self.dismissed.emit()

    # ── input blocking ──
    def paintEvent(self, event) -> None:  # noqa: N802
        painter = QPainter(self)
        painter.setRenderHint(QPainter.RenderHint.Antialiasing)
        scrim = QColor(THEME.surface)
        scrim.setAlpha(216)
        painter.fillRect(self.rect(), scrim)

    def keyPressEvent(self, event) -> None:  # noqa: N802
        if self._error_visible and event.key() in (
            Qt.Key.Key_Return,
            Qt.Key.Key_Enter,
            Qt.Key.Key_Escape,
        ):
            self._on_dismiss_clicked()
            return
        event.accept()

    def mousePressEvent(self, event) -> None:  # noqa: N802
        # Swallow clicks on the scrim; the card's own buttons still work.
        event.accept()

    def wheelEvent(self, event) -> None:  # noqa: N802
        event.accept()
