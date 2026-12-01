"""Standalone active confirmation window for cutting dGPU power (AI Power Gear III).

Launched both from the system tray / GigaMate Center when switching to ECO or
battery Auto mode, and proactively by the background watcher when AC power is
unplugged in Auto mode. Lists any apps or user services currently holding
``/dev/nvidia*`` so the user can choose either to close them and power off the
dGPU immediately, or revert to Optimus to keep them running.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import fcntl
import os
import queue
import sys
import threading
import time
from pathlib import Path
from typing import Any, List, Optional

from PyQt6.QtCore import QSize, Qt, QTimer
from PyQt6.QtWidgets import (
    QApplication,
    QDialog,
    QFrame,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QScrollArea,
    QSizePolicy,
    QVBoxLayout,
    QWidget,
)

from . import icons, ipc_client
from .constants import (
    DGPU_MODE_AUTO,
    DGPU_MODE_ECO,
    DGPU_MODE_OPTIMUS,
    DGPU_VALID_MODES,
)
from .styles import apply_theme, dialog_stylesheet
from .theme import THEME
from .widgets import M3Card


HOLDERS_REFRESH_INTERVAL_MS = 2000


@dataclass(frozen=True)
class HolderEntry:
    """Normalized display representation of a process holding the dGPU."""

    label: str
    cmdline: str = ""


def _normalize_holders(raw: Any) -> List[HolderEntry]:
    if not isinstance(raw, list):
        return []
    out: List[HolderEntry] = []
    for item in raw:
        if isinstance(item, HolderEntry):
            out.append(item)
        elif isinstance(item, dict):
            label = str(item.get("label") or item.get("comm") or item.get("name") or "").strip()
            cmdline = str(item.get("cmdline") or "").strip()
            if label:
                out.append(HolderEntry(label=label, cmdline=cmdline))
        elif isinstance(item, str) and item.strip():
            out.append(HolderEntry(label=item.strip()))
    return out


def _extract_gate_snapshot(snap: Any) -> tuple[bool, List[str], List[HolderEntry], bool, bool]:
    """Return ``(ok, displays, holders, dgpu_present, gated_now)`` from an IPC snapshot."""
    if not isinstance(snap, dict) or not snap.get("ok"):
        return False, [], [], True, False
    dgpu = snap.get("dgpu")
    if not isinstance(dgpu, dict):
        return True, [], [], False, False
    policy = dgpu.get("policy")
    if not isinstance(policy, dict):
        policy = {}
    raw_displays = dgpu.get("displays")
    if not isinstance(raw_displays, list):
        raw_displays = policy.get("displays") if isinstance(policy.get("displays"), list) else []
    displays = [str(d) for d in raw_displays if d]
    holders = _normalize_holders(policy.get("holders"))
    present = bool(dgpu.get("present", True))
    gated = bool(dgpu.get("gated", False))
    return True, displays, holders, present, gated


class DgpuGateConfirmDialog(QDialog):
    """Modal confirmation window enumerating dGPU holders before gating off."""

    def __init__(
        self,
        trigger: str = "eco",
        target_mode: str = DGPU_MODE_ECO,
        prev_mode: Optional[str] = None,
        parent: Optional[QWidget] = None,
        start_timers: bool = True,
    ) -> None:
        super().__init__(parent)
        self.trigger = trigger
        self.target_mode = (
            target_mode if target_mode in DGPU_VALID_MODES else DGPU_MODE_ECO
        )
        self.prev_mode = prev_mode
        self._busy = False
        self._user_acted = False
        self._auto_dismissed = False
        self._dgpu_present = True
        self._gated_now = False
        self._results: queue.Queue = queue.Queue()

        self._poll_timer = QTimer(self)
        self._poll_timer.setInterval(100)
        self._poll_timer.timeout.connect(self._collect_result)

        self._ac_timer = QTimer(self)
        self._ac_timer.setInterval(1000)
        self._ac_timer.timeout.connect(self._check_ac_returned)

        self._holders_timer = QTimer(self)
        self._holders_timer.setInterval(HOLDERS_REFRESH_INTERVAL_MS)
        self._holders_timer.timeout.connect(self._start_holders_refresh)

        self._refresh_queue: queue.Queue = queue.Queue()
        self._refresh_in_flight = False
        self._refresh_poll_timer = QTimer(self)
        self._refresh_poll_timer.setInterval(150)
        self._refresh_poll_timer.timeout.connect(self._collect_holders_refresh)

        self.setWindowTitle("GigaMate — dGPU Power Gate")
        self.setWindowFlags(
            self.windowFlags()
            | Qt.WindowType.Window
            | Qt.WindowType.WindowStaysOnTopHint
        )
        self.setMinimumWidth(580)
        self.setMaximumWidth(660)
        self.setStyleSheet(dialog_stylesheet())

        self._scan_state()
        self._build_ui()

        if start_timers and self.trigger in ("auto_ac_unplug", "boot_battery"):
            self._ac_timer.start()
        if start_timers and (
            self.displays or self.closable or self.trigger in ("auto_ac_unplug", "boot_battery")
        ):
            self._holders_timer.start()

    def _is_auto_session(self) -> bool:
        return self.trigger == "auto_ac_unplug" or self.target_mode == DGPU_MODE_AUTO

    def _scan_state(self) -> None:
        try:
            snap = ipc_client.snapshot()
        except Exception:  # noqa: BLE001
            snap = {}
        _ok, displays, closable, present, gated = _extract_gate_snapshot(snap)
        self.displays: List[str] = displays
        self.closable: List[HolderEntry] = closable
        self._dgpu_present = present
        self._gated_now = gated

    def _header_copy(self) -> tuple[str, str]:
        if self.trigger == "auto_ac_unplug":
            return (
                "Battery Power Detected — Power Off dGPU?",
                "AC power was disconnected while GigaMate is in Auto mode. "
                "Power off the discrete GPU rail now to maximize battery life, or "
                "keep the dGPU on for now (stays in Auto mode).",
            )
        if self.trigger == "boot_battery":
            mode_note = (
                "(stays in Auto mode)"
                if self.target_mode == DGPU_MODE_AUTO
                else "(reverts to Optimus)"
            )
            return (
                "On Battery Power — Power Off dGPU?",
                "Laptop booted on battery while dGPU power gating is enabled, and apps "
                f"are using the discrete GPU. Close them and cut the power rail now, or "
                f"keep the dGPU on for now {mode_note}.",
            )
        if self.trigger == "auto":
            return (
                "Switch to Auto Mode — Power Off dGPU?",
                "Laptop is currently on battery. Confirm powering off the "
                "discrete GPU rail now, or keep the dGPU on for now (stays in Auto mode).",
            )
        return (
            "Switch to ECO Mode — Power Off dGPU?",
            "Cutting the discrete GPU power rail drops idle dGPU draw to ~0 W "
            "until you switch back to Optimus (or plug in AC in Auto mode).",
        )

    def _build_ui(self) -> None:
        root = QVBoxLayout(self)
        root.setContentsMargins(24, 24, 24, 24)
        root.setSpacing(16)

        title_txt, sub_txt = self._header_copy()
        hdr_row = QHBoxLayout()
        hdr_row.setSpacing(14)

        if self.displays:
            badge_bg, badge_fg, badge_icon = THEME.error_container, THEME.error, "monitor"
        elif self.closable:
            badge_bg, badge_fg, badge_icon = THEME.warning_container, THEME.warning, "warning"
        else:
            badge_bg, badge_fg, badge_icon = THEME.gated_container, THEME.gated, "power_off"

        icon_badge = QLabel()
        icon_badge.setFixedSize(40, 40)
        icon_badge.setAlignment(Qt.AlignmentFlag.AlignCenter)
        icon_badge.setPixmap(icons.render_icon_pixmap(badge_icon, color=badge_fg, size=20))
        icon_badge.setStyleSheet(
            f"background-color: {badge_bg}; border-radius: 20px;"
        )
        hdr_row.addWidget(icon_badge, alignment=Qt.AlignmentFlag.AlignTop)

        title_col = QVBoxLayout()
        title_col.setContentsMargins(0, 0, 0, 0)
        title_col.setSpacing(4)

        self.title_lbl = QLabel(title_txt)
        self.title_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 18px; font-weight: 700; background: transparent;"
        )
        self.title_lbl.setWordWrap(True)
        title_col.addWidget(self.title_lbl)

        self.subtitle_lbl = QLabel(sub_txt)
        self.subtitle_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_body}px; background: transparent;"
        )
        self.subtitle_lbl.setWordWrap(True)
        title_col.addWidget(self.subtitle_lbl)
        hdr_row.addLayout(title_col, 1)
        root.addLayout(hdr_row)

        # Summary of hardware effects card
        info_card = M3Card()
        info_lay = QVBoxLayout(info_card)
        info_lay.setContentsMargins(16, 14, 16, 14)
        info_lay.setSpacing(6)
        info_hdr = QLabel("What this action will do")
        info_hdr.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_section}px; font-weight: 700; background: transparent;"
        )
        info_lay.addWidget(info_hdr)
        info_body = QLabel(
            "• Cut the dGPU power rail via ACPI and remove its PCI device (~0 W draw)\n"
            "• Preserve your saved undervolt / overclock profile (re-applies automatically on wake)\n"
            "• Disable HDMI/DisplayPort outputs wired directly to the dGPU while off"
        )
        info_body.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; background: transparent;"
        )
        info_body.setWordWrap(True)
        info_lay.addWidget(info_body)
        root.addWidget(info_card)

        # Holders / blocker section
        self.holders_card = QFrame()
        self._holders_lay = QVBoxLayout(self.holders_card)
        self._holders_lay.setContentsMargins(16, 14, 16, 14)
        self._holders_lay.setSpacing(8)
        self._populate_holders_card()
        root.addWidget(self.holders_card)

        if self._dgpu_present and not self.displays:
            audio_row = QHBoxLayout()
            audio_row.setSpacing(6)
            audio_ico = QLabel()
            audio_ico.setFixedSize(14, 14)
            audio_ico.setPixmap(icons.render_icon_pixmap("volume", color=THEME.on_surface_muted, size=14))
            audio_ico.setStyleSheet("background: transparent;")
            audio_row.addWidget(audio_ico, alignment=Qt.AlignmentFlag.AlignTop)
            audio_note = QLabel(
                "Audio note: Sound may pause briefly (~0.5 s) while detaching the GPU's HDMI audio device."
            )
            audio_note.setStyleSheet(
                f"color: {THEME.on_surface_muted}; font-size: {THEME.text_overline}px; background: transparent;"
            )
            audio_note.setWordWrap(True)
            audio_row.addWidget(audio_note, 1)
            root.addLayout(audio_row)

        self.status_lbl = QLabel("")
        self.status_lbl.setStyleSheet(
            f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 600; background: transparent;"
        )
        self.status_lbl.setWordWrap(True)
        self.status_lbl.setVisible(False)
        root.addWidget(self.status_lbl)

        btn_row = QHBoxLayout()
        btn_row.setSpacing(10)
        self.revert_btn = QPushButton("Keep dGPU On for Now")
        self.revert_btn.setProperty("class", "OutlinedButton")
        self.revert_btn.setIcon(
            icons.make_icon("undo", color=THEME.on_surface, size=15)
        )
        self.revert_btn.setIconSize(QSize(15, 15))
        self.revert_btn.setMinimumHeight(40)
        self.revert_btn.setSizePolicy(QSizePolicy.Policy.Minimum, QSizePolicy.Policy.Fixed)
        self.revert_btn.setCursor(Qt.CursorShape.PointingHandCursor)
        self.revert_btn.clicked.connect(self._on_revert_clicked)
        btn_row.addWidget(self.revert_btn)

        btn_row.addStretch()

        self.confirm_btn = QPushButton()
        self.confirm_btn.setIconSize(QSize(15, 15))
        self.confirm_btn.setMinimumHeight(40)
        self.confirm_btn.setSizePolicy(QSizePolicy.Policy.Minimum, QSizePolicy.Policy.Fixed)
        self._sync_confirm_btn_state()
        self.confirm_btn.clicked.connect(self._on_confirm_clicked)
        btn_row.addWidget(self.confirm_btn)

        root.addLayout(btn_row)

    def _clear_layout(self, layout) -> None:
        while layout.count():
            item = layout.takeAt(0)
            if item.widget() is not None:
                item.widget().deleteLater()
            elif item.layout() is not None:
                self._clear_layout(item.layout())

    def _populate_holders_card(self) -> None:
        self._clear_layout(self._holders_lay)
        holders_lay = self._holders_lay

        if self.displays:
            self.holders_card.setStyleSheet(
                f"QFrame {{ background-color: {THEME.error_container}; "
                f"border: 1px solid {THEME.error_border}; border-radius: {THEME.radius_tile}px; }}"
            )
            h_row = QHBoxLayout()
            h_row.setSpacing(8)
            h_ico = QLabel()
            h_ico.setFixedSize(18, 18)
            h_ico.setPixmap(icons.render_icon_pixmap("monitor", color=THEME.error, size=18))
            h_ico.setStyleSheet("background: transparent; border: none;")
            h_row.addWidget(h_ico)
            hdr = QLabel("External display connected to dGPU")
            hdr.setStyleSheet(
                f"color: {THEME.error}; font-size: {THEME.text_section}px; font-weight: 700; "
                f"background: transparent; border: none;"
            )
            h_row.addWidget(hdr, 1)
            holders_lay.addLayout(h_row)
            msg = QLabel(
                f"Connected display output(s): {', '.join(self.displays)}\n\n"
                "Disconnect displays wired to the discrete GPU before powering it off."
            )
            msg.setStyleSheet(
                f"color: {THEME.on_surface}; font-size: {THEME.text_caption}px; "
                f"background: transparent; border: none;"
            )
            msg.setWordWrap(True)
            holders_lay.addWidget(msg)
        elif self.closable:
            self.holders_card.setStyleSheet(
                f"QFrame {{ background-color: {THEME.warning_container}; "
                f"border: 1px solid {THEME.warning_border}; border-radius: {THEME.radius_tile}px; }}"
            )
            h_row = QHBoxLayout()
            h_row.setSpacing(8)
            h_ico = QLabel()
            h_ico.setFixedSize(18, 18)
            h_ico.setPixmap(icons.render_icon_pixmap("warning", color=THEME.warning, size=18))
            h_ico.setStyleSheet("background: transparent; border: none;")
            h_row.addWidget(h_ico)
            hdr = QLabel(f"Apps/services to be closed ({len(self.closable)})")
            hdr.setStyleSheet(
                f"color: {THEME.warning}; font-size: {THEME.text_section}px; font-weight: 700; "
                f"background: transparent; border: none;"
            )
            h_row.addWidget(hdr, 1)
            holders_lay.addLayout(h_row)
            warn = QLabel(
                "These apps/services currently hold the discrete GPU open and will be "
                "closed immediately before cutting power (unsaved work may be lost):"
            )
            warn.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; "
                f"background: transparent; border: none;"
            )
            warn.setWordWrap(True)
            holders_lay.addWidget(warn)

            scroll = QScrollArea()
            scroll.setWidgetResizable(True)
            scroll.setFrameShape(QFrame.Shape.NoFrame)
            row_count = min(4, len(self.closable))
            scroll.setMinimumHeight(min(140, row_count * 38 + 6))
            scroll.setMaximumHeight(180)
            scroll.setStyleSheet("background: transparent; border: none;")
            list_container = QWidget()
            list_container.setStyleSheet("background: transparent;")
            list_lay = QVBoxLayout(list_container)
            list_lay.setContentsMargins(0, 2, 0, 2)
            list_lay.setSpacing(6)
            for h in self.closable:
                row_pill = QFrame()
                row_pill.setStyleSheet(
                    f"QFrame {{ background-color: {THEME.surface_container}; "
                    f"border-radius: 10px; border: none; }}"
                )
                rp_lay = QHBoxLayout(row_pill)
                rp_lay.setContentsMargins(10, 6, 10, 6)
                row_lbl = QLabel(h.label)
                row_lbl.setStyleSheet(
                    f"color: {THEME.on_surface}; font-size: {THEME.text_caption}px; "
                    f"font-weight: 600; background: transparent;"
                )
                if h.cmdline:
                    row_pill.setToolTip(h.cmdline)
                rp_lay.addWidget(row_lbl)
                list_lay.addWidget(row_pill)
            list_lay.addStretch()
            scroll.setWidget(list_container)
            holders_lay.addWidget(scroll)

            recheck_note = QLabel(
                "Re-checking every 2 s — will power off automatically once apps release the dGPU."
            )
            recheck_note.setStyleSheet(
                f"color: {THEME.on_surface_muted}; font-size: {THEME.text_overline}px; "
                f"background: transparent; border: none;"
            )
            recheck_note.setWordWrap(True)
            holders_lay.addWidget(recheck_note)
        else:
            self.holders_card.setStyleSheet(
                f"QFrame {{ background-color: {THEME.gated_container}; "
                f"border: 1px solid {THEME.gated_border}; border-radius: {THEME.radius_tile}px; }}"
            )
            h_row = QHBoxLayout()
            h_row.setSpacing(8)
            h_ico = QLabel()
            h_ico.setFixedSize(18, 18)
            h_ico.setPixmap(icons.render_icon_pixmap("check", color=THEME.gated, size=18))
            h_ico.setStyleSheet("background: transparent; border: none;")
            h_row.addWidget(h_ico)
            hdr = QLabel("No apps holding the discrete GPU")
            hdr.setStyleSheet(
                f"color: {THEME.gated}; font-size: {THEME.text_section}px; font-weight: 700; "
                f"background: transparent; border: none;"
            )
            h_row.addWidget(hdr, 1)
            holders_lay.addLayout(h_row)
            msg = QLabel(
                "No user applications are currently using the discrete GPU — it can "
                "power off cleanly without closing anything."
            )
            msg.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; "
                f"background: transparent; border: none;"
            )
            msg.setWordWrap(True)
            holders_lay.addWidget(msg)

    def _sync_confirm_btn_state(self) -> None:
        if self.closable:
            self.confirm_btn.setText("Close Apps && Power Off dGPU")
            self.confirm_btn.setProperty("class", "DangerButton")
        else:
            self.confirm_btn.setText("Power Off dGPU")
            self.confirm_btn.setProperty("class", "SuccessButton")
        self.confirm_btn.setIcon(
            icons.make_icon("power_off", color=THEME.on_accent_cta, size=15)
        )
        if self.displays:
            self.confirm_btn.setCursor(Qt.CursorShape.ForbiddenCursor)
            self.confirm_btn.setToolTip(
                "Disconnect external displays wired to the discrete GPU first"
            )
            self.confirm_btn.setEnabled(False)
        else:
            self.confirm_btn.setCursor(Qt.CursorShape.PointingHandCursor)
            self.confirm_btn.setToolTip("")
            self.confirm_btn.setEnabled(True)

    def _stop_all_timers(self) -> None:
        self._ac_timer.stop()
        self._holders_timer.stop()
        self._refresh_poll_timer.stop()

    def _decline_or_dismiss(self) -> None:
        self._stop_all_timers()
        if self._user_acted or self._auto_dismissed:
            return
        self._user_acted = True
        if self._is_auto_session():
            try:
                ipc_client.gpu_gate_cancel()
            except Exception:  # noqa: BLE001
                pass
        else:
            fallback = (
                self.prev_mode
                if self.prev_mode in DGPU_VALID_MODES
                and self.prev_mode != DGPU_MODE_ECO
                else DGPU_MODE_OPTIMUS
            )
            try:
                ipc_client.patch_config({"dgpu_power_mode": fallback})
                ipc_client.gpu_gate_cancel()
            except Exception:  # noqa: BLE001
                pass

    def _on_revert_clicked(self) -> None:
        if self._busy:
            return
        self._decline_or_dismiss()
        self.reject()

    def _on_confirm_clicked(
        self, _checked: bool = False, *, auto_triggered: bool = False
    ) -> None:
        if self._busy or self.displays:
            return
        self._busy = True
        self._stop_all_timers()
        self.revert_btn.setEnabled(False)
        self.confirm_btn.setEnabled(False)
        self.status_lbl.setStyleSheet(
            f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 600; background: transparent;"
        )
        if auto_triggered:
            self.status_lbl.setText(
                "All apps released dGPU — cutting power rail automatically…"
            )
        else:
            self.status_lbl.setText(
                "Closing apps holding dGPU and cutting power rail…"
                if self.closable
                else "Cutting discrete GPU power rail…"
            )
        self.status_lbl.setVisible(True)

        target_mode = self.target_mode

        def _worker() -> None:
            try:
                ipc_client.patch_config({"dgpu_power_mode": target_mode})
                res = ipc_client.gpu_gate_off(force=True)
                if res.get("ok") and res.get("started"):
                    # Wait for the non-blocking background gate worker to finish
                    # so this dialog reports the true outcome while Center stays responsive.
                    deadline = time.monotonic() + 50.0
                    while time.monotonic() < deadline:
                        time.sleep(0.25)
                        snap = ipc_client.snapshot()
                        dgpu = snap.get("dgpu") if isinstance(snap, dict) else None
                        if not isinstance(dgpu, dict):
                            continue
                        tr = dgpu.get("transition") if isinstance(dgpu.get("transition"), dict) else {}
                        if not dgpu.get("transition_running") and not tr.get("running"):
                            if dgpu.get("gated") or tr.get("phase") == "done":
                                res = {"ok": True, "gated": bool(dgpu.get("gated"))}
                            else:
                                err_msg = tr.get("error") or (
                                    (dgpu.get("policy") or {}).get("last_error")
                                    if isinstance(dgpu.get("policy"), dict)
                                    else None
                                ) or "dGPU power-off failed"
                                res = {"ok": False, "error": str(err_msg)}
                            break
            except Exception as exc:  # noqa: BLE001
                res = {"ok": False, "error": str(exc)}
            self._results.put(res)

        threading.Thread(target=_worker, name="gigamate-gate-confirm", daemon=True).start()
        self._poll_timer.start()

    def _collect_result(self) -> None:
        try:
            res = self._results.get_nowait()
        except queue.Empty:
            return
        self._poll_timer.stop()
        self._busy = False
        if res.get("ok"):
            self._user_acted = True
            self.accept()
            return

        err = str(res.get("error") or "Failed to power off discrete GPU.")
        self.status_lbl.setStyleSheet(
            f"color: {THEME.error}; font-size: {THEME.text_caption}px; font-weight: 600; background: transparent;"
        )
        self.status_lbl.setText(f"Could not power off dGPU: {err}")
        self.status_lbl.setVisible(True)
        self.revert_btn.setEnabled(True)
        self.confirm_btn.setEnabled(not bool(self.displays))
        self.confirm_btn.setCursor(
            Qt.CursorShape.ForbiddenCursor
            if self.displays
            else Qt.CursorShape.PointingHandCursor
        )

    def _start_holders_refresh(self) -> None:
        if (
            self._busy
            or self._user_acted
            or self._auto_dismissed
            or self._refresh_in_flight
        ):
            return
        self._refresh_in_flight = True

        def _worker() -> None:
            try:
                snap = ipc_client.snapshot()
                ok, displays, closable, _present, _gated = _extract_gate_snapshot(snap)
                if not ok:
                    displays = self.displays
                    closable = self.closable
            except Exception:  # noqa: BLE001
                displays = self.displays
                closable = self.closable
            self._refresh_queue.put((displays, closable))

        threading.Thread(
            target=_worker, name="gigamate-gate-holders-refresh", daemon=True
        ).start()
        self._refresh_poll_timer.start()

    def _collect_holders_refresh(self) -> None:
        latest = None
        while True:
            try:
                latest = self._refresh_queue.get_nowait()
            except queue.Empty:
                break
        if latest is None:
            return
        self._refresh_in_flight = False
        self._refresh_poll_timer.stop()
        if self._busy or self._user_acted or self._auto_dismissed:
            return

        new_displays, new_closable = latest
        changed = new_displays != self.displays or new_closable != self.closable
        self.displays = new_displays
        self.closable = new_closable

        if not self.displays and not self.closable:
            self._holders_timer.stop()
            self._on_confirm_clicked(auto_triggered=True)
            return

        if changed:
            self._populate_holders_card()
            self._sync_confirm_btn_state()

    def _check_ac_returned(self) -> None:
        if self._busy or self._user_acted:
            return
        try:
            snap = ipc_client.snapshot()
            if not isinstance(snap, dict) or not snap.get("ok"):
                return
            ac_online = snap.get("ac_online")
            if ac_online is None and isinstance(snap.get("battery"), dict):
                ac_online = snap["battery"].get("ac_online")
            if ac_online is True:
                self._auto_dismissed = True
                self._stop_all_timers()
                ipc_client.gpu_gate_cancel()
                self.reject()
        except Exception:  # noqa: BLE001
            pass

    def closeEvent(self, event) -> None:  # noqa: N802
        if self._busy:
            event.ignore()
            return
        self._decline_or_dismiss()
        super().closeEvent(event)

    def reject(self) -> None:
        if self._busy:
            return
        self._decline_or_dismiss()
        super().reject()

    def accept(self) -> None:
        self._stop_all_timers()
        super().accept()


def _lock_path() -> Path:
    rdir = os.environ.get("XDG_RUNTIME_DIR")
    if rdir and os.path.isdir(rdir):
        return Path(rdir) / "gigamate-dgpu-confirm.lock"
    return Path(f"/tmp/gigamate-dgpu-confirm-{os.getuid()}.lock")


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(prog="gigamate-dgpu-confirm")
    parser.add_argument(
        "--trigger",
        default="eco",
        choices=("eco", "auto", "auto_ac_unplug", "boot_battery"),
    )
    parser.add_argument(
        "--target-mode",
        default=DGPU_MODE_ECO,
        choices=DGPU_VALID_MODES,
    )
    parser.add_argument("--prev-mode", default=None)
    args = parser.parse_args(argv)

    lock_fh = None
    try:
        lp = _lock_path()
        lp.parent.mkdir(parents=True, exist_ok=True)
        lock_fh = open(lp, "a+", encoding="utf-8")
        fcntl.flock(lock_fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        if lock_fh is not None:
            lock_fh.close()
        return 0
    except OSError:
        lock_fh = None

    try:
        caps = ipc_client.get_capabilities()
        if not isinstance(caps, dict) or not caps.get("ok"):
            print(
                "dGPU Power Gate unavailable: gigamate-core daemon is not reachable.",
                file=sys.stderr,
            )
            return 1
        if not caps.get("dgpu_gate_supported", False):
            print(
                "dGPU Power Gate is not supported on this hardware.",
                file=sys.stderr,
            )
            return 1

        app = QApplication.instance() or QApplication(sys.argv[:1])
        apply_theme(app)
        dlg = DgpuGateConfirmDialog(
            trigger=args.trigger,
            target_mode=args.target_mode,
            prev_mode=args.prev_mode,
        )
        screen = app.primaryScreen()
        if screen is not None:
            geom = screen.availableGeometry()
            dlg.adjustSize()
            dlg.move(
                geom.center().x() - dlg.width() // 2,
                geom.center().y() - dlg.height() // 2,
            )
        dlg.show()
        dlg.raise_()
        dlg.activateWindow()
        dlg.exec()
        return 0
    finally:
        if lock_fh is not None:
            try:
                fcntl.flock(lock_fh, fcntl.LOCK_UN)
                lock_fh.close()
            except OSError:
                pass


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
