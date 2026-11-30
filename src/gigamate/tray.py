"""GigaMate — PyQt6 System Tray Application.

Thin Qt6 ``QSystemTrayIcon`` shell over :class:`gigamate.daemon.GigaMateDaemon`.
Deliberately has no context menu: clicks open GigaMate Center, the icon and
tooltip carry status. The old per-tick QMenu rebuild leaked the parented
submenu and QActionGroups (see docs/ARCHITECTURE.md §4).
"""

from __future__ import annotations

import fcntl
import logging
import os
import random
import signal
import subprocess
import sys
from typing import Optional

from PyQt6.QtCore import QObject, QTimer, pyqtSignal
from PyQt6.QtGui import QIcon
from PyQt6.QtWidgets import QApplication, QSystemTrayIcon

from .daemon import (
    DaemonSnapshot,
    GigaMateDaemon,
    IDLE_FALLBACK_POLL_MS,
    STATUS_POLL_INTERVAL_MS,
    UPDATE_CHECK_INTERVAL_MS,
)
from .paths import ICON_PATHS, get_runtime_dir
from . import updates as update_checker

logger = logging.getLogger(__name__)

APP_ID = "gigamate"
APP_ICON_PATH = ICON_PATHS["gigamate"]
APP_ICON_PATHS = ICON_PATHS


class GigaMateTrayApp(QObject):
    """Thin PyQt6 QSystemTrayIcon shell wrapping :class:`GigaMateDaemon`."""

    _refresh_requested = pyqtSignal()

    def __init__(
        self,
        daemon: Optional[GigaMateDaemon] = None,
        *,
        start_daemon: bool = True,
    ) -> None:
        super().__init__()
        self.daemon = daemon if daemon is not None else GigaMateDaemon(
            on_state_changed=self._schedule_refresh,
        )
        self._icon_key: Optional[str] = None
        self._last_tooltip_text: Optional[str] = None
        self._quitting: bool = False

        # Optional memory diagnostics: GIGAMATE_TRACEMALLOC=1 logs the top-10
        # retained allocations every ~5 minutes so leaks can be attributed
        # during a soak without a profiler attach.
        self._tm_enabled = os.environ.get("GIGAMATE_TRACEMALLOC") == "1"
        self._tm_snapshot = None
        self._tm_ticks = 0
        if self._tm_enabled:
            import tracemalloc

            tracemalloc.start(25)
            self._tm_snapshot = tracemalloc.take_snapshot()

        self.tray_icon = QSystemTrayIcon(QIcon(APP_ICON_PATH), self)
        self.tray_icon.setToolTip("GigaMate")
        self.tray_icon.activated.connect(self._on_tray_activated)

        self._refresh_requested.connect(self._on_refresh_requested)

        self._status_timer = QTimer(self)
        self._status_timer.setInterval(STATUS_POLL_INTERVAL_MS)
        self._status_timer.timeout.connect(self._on_poll_tick)

        self._fallback_idle_timer = QTimer(self)
        self._fallback_idle_timer.setInterval(IDLE_FALLBACK_POLL_MS)
        self._fallback_idle_timer.timeout.connect(self._on_fallback_idle_tick)

        self._update_timer = QTimer(self)
        jitter_ms = random.randint(0, 30 * 60 * 1000)
        self._update_timer.setInterval(UPDATE_CHECK_INTERVAL_MS + jitter_ms)
        self._update_timer.timeout.connect(
            lambda: self.daemon.check_updates_async(force=False)
        )

        if start_daemon:
            self.daemon.start()
            self._apply_snapshot(self.daemon.snapshot())
            self.tray_icon.show()
            self._status_timer.start()
            self._sync_fallback_idle_timer()
            self._update_timer.start()

    # ────────────────────────────────────────────
    # Thread-safe UI refresh
    # ────────────────────────────────────────────

    def _schedule_refresh(self) -> None:
        if not self._quitting:
            self._refresh_requested.emit()

    def _on_refresh_requested(self) -> None:
        if self._quitting:
            return
        self._apply_snapshot(self.daemon.snapshot())

    # ────────────────────────────────────────────
    # Polling & icon/tooltip updates
    # ────────────────────────────────────────────

    def _on_poll_tick(self) -> None:
        if self._quitting:
            return
        snap = self.daemon.poll_tick()
        self._apply_snapshot(snap)
        self._sync_fallback_idle_timer()
        self._maybe_log_tracemalloc()

    def _maybe_log_tracemalloc(self) -> None:
        if not self._tm_enabled or self._tm_snapshot is None:
            return
        import tracemalloc

        self._tm_ticks += 1
        if self._tm_ticks < 300:
            return
        self._tm_ticks = 0
        snapshot = tracemalloc.take_snapshot()
        diff = snapshot.compare_to(self._tm_snapshot, "lineno")
        self._tm_snapshot = snapshot
        logger.warning(
            "tracemalloc top10: %s",
            [(str(stat), stat.size_diff) for stat in diff[:10]],
        )

    def _apply_snapshot(self, snap: DaemonSnapshot) -> None:
        if snap.icon_key != self._icon_key:
            self._icon_key = snap.icon_key
            icon_path = APP_ICON_PATHS.get(snap.icon_key, APP_ICON_PATH)
            self.tray_icon.setIcon(QIcon(icon_path))

        if snap.status_text != self._last_tooltip_text:
            self._last_tooltip_text = snap.status_text
            self.tray_icon.setToolTip(f"GigaMate\n{snap.status_text}")

        if self._status_timer.interval() != snap.poll_interval_ms:
            self._status_timer.setInterval(snap.poll_interval_ms)

    def _sync_fallback_idle_timer(self) -> None:
        if self.daemon.needs_fallback_idle_poll:
            if not self._fallback_idle_timer.isActive():
                self._fallback_idle_timer.start()
        elif self._fallback_idle_timer.isActive():
            self._fallback_idle_timer.stop()

    def _on_fallback_idle_tick(self) -> None:
        if not self.daemon.poll_fallback_idle():
            self._fallback_idle_timer.stop()

    # ────────────────────────────────────────────
    # User actions
    # ────────────────────────────────────────────

    def _on_tray_activated(self, reason: QSystemTrayIcon.ActivationReason) -> None:
        # No context menu any more: every click opens GigaMate Center.
        if reason in (
            QSystemTrayIcon.ActivationReason.Trigger,
            QSystemTrayIcon.ActivationReason.Context,
        ):
            self.daemon.open_center()

    def quit(self) -> None:
        """Stop timers, shut down daemon cleanly, and exit Qt event loop."""
        if self._quitting:
            return
        self._quitting = True
        self._status_timer.stop()
        self._fallback_idle_timer.stop()
        self._update_timer.stop()
        try:
            self.tray_icon.hide()
        except Exception:
            pass
        self.daemon.stop()
        app = QApplication.instance()
        if app is not None:
            app.quit()


def main() -> None:
    """Entry point for the GigaMate tray application."""
    if os.geteuid() == 0:
        print(
            "GigaMate Tray must be run as your desktop user, not root.\n"
            "Running it with sudo would create root-owned settings and cannot "
            "reach your user session. Re-run as your normal user.",
            file=sys.stderr,
        )
        sys.exit(1)

    # Single-instance guard to prevent duplicate tray icons
    runtime_dir = get_runtime_dir()
    lock_file_path = runtime_dir / f"gigamate-tray-{os.getuid()}.lock"
    try:
        lock_fd = open(lock_file_path, "w")
        fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        # Tray already running: focus/raise GigaMate Center instead
        try:
            subprocess.Popen(["gigamate", "center"], start_new_session=True)
        except Exception:
            pass
        return

    try:
        update_checker.migrate_legacy_user_install()
    except Exception:
        logger.debug("Legacy user install migration failed", exc_info=True)

    qt_app = QApplication(sys.argv)
    qt_app.setApplicationName("GigaMate")
    qt_app.setDesktopFileName("gigamate")
    qt_app.setQuitOnLastWindowClosed(False)

    tray_app = GigaMateTrayApp(start_daemon=True)

    # Periodic no-op wakeup so Python signal handlers run promptly inside Qt loop
    sig_timer = QTimer()
    sig_timer.start(500)
    sig_timer.timeout.connect(lambda: None)

    def _handle_signal(_signum, _frame) -> None:
        tray_app.quit()

    signal.signal(signal.SIGINT, _handle_signal)
    signal.signal(signal.SIGTERM, _handle_signal)

    try:
        qt_app.exec()
    finally:
        tray_app.quit()
        try:
            lock_fd.close()
        except Exception:
            pass


if __name__ == "__main__":
    main()
