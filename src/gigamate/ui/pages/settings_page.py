"""GigaMate Center — Settings & System Preferences Page.

Allows configuring:
- Visible Power Profiles (which ACPI profiles appear in Dashboard / Tray)
- Input & Desktop Shortcuts (hardware hotkey capture + KDE/GNOME registration)
- Background user systemd service management (gigamate.service) & driver repair
- System diagnostics, Doctor report & updates
"""

from __future__ import annotations

import subprocess
import time
from typing import Any, Dict, Optional

from PyQt6.QtCore import QSize, Qt, QThread, QTimer, pyqtSignal
from PyQt6.QtWidgets import (
    QApplication,
    QCheckBox,
    QFrame,
    QHBoxLayout,
    QLabel,
    QMessageBox,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from .. import icons, ipc_client
from ..constants import (
    ACTION_BACKLIGHT_CYCLE,
    ACTION_MODE_SWITCH,
    ACTION_OPEN_CENTER,
    PROFILE_NAMES,
    VERSION,
    desktop_shortcut_command,
    register_desktop_shortcut,
)
from ..theme import THEME
from ..widgets import (
    M3Card,
    M3IconHelpButton,
    M3PageHeader,
    M3ResponsiveGrid,
    M3SegmentButton,
    M3StatusPill,
    M3SwitchRow,
)

_PROFILE_NAMES = PROFILE_NAMES

_SHORTCUT_ACTIONS = (
    (ACTION_OPEN_CENTER, "Open GigaMate Center", "Meta+G"),
    (ACTION_MODE_SWITCH, "Cycle Power Profile", "Meta+Shift+M"),
    (ACTION_BACKLIGHT_CYCLE, "Cycle Keyboard Brightness", "Meta+Shift+B"),
)


class _HotkeyCaptureThread(QThread):
    """Capture a single hardware hotkey press via gigamate-core off the UI thread."""

    captured = pyqtSignal(object)

    def __init__(self, timeout_sec: float = 5.0, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.timeout_sec = timeout_sec

    def run(self) -> None:
        try:
            res = ipc_client.capture_hotkey(timeout_ms=int(self.timeout_sec * 1000))
            if (
                isinstance(res, dict)
                and res.get("ok")
                and res.get("captured")
                and isinstance(res.get("spec"), dict)
            ):
                spec = res["spec"]
            else:
                spec = None
        except Exception:
            spec = None
        self.captured.emit(spec)


class _UpdateCheckThread(QThread):
    """Check for upstream GigaMate releases via gigamate-core off the UI thread."""

    finished_check = pyqtSignal(object)

    def run(self) -> None:
        try:
            res = ipc_client.get_updates_status()
        except Exception as exc:
            res = {"ok": False, "error": str(exc)}
        self.finished_check.emit(res)


class _RepairRunThread(QThread):
    """Run privileged ACPI driver repair via gigamate-core off the UI thread."""

    finished_repair = pyqtSignal(object)

    def run(self) -> None:
        try:
            res = ipc_client.repair_run()
        except Exception as exc:
            res = {"ok": False, "error": str(exc)}
        self.finished_repair.emit(res)


class _AcpiPg00FixThread(QThread):
    """Run privileged dynamic SSDT PG00._ON patch + initramfs rebuild off the UI thread."""

    finished_fix = pyqtSignal(object)

    def run(self) -> None:
        try:
            res = ipc_client.repair_acpi_pg00_fix()
        except Exception as exc:
            res = {"ok": False, "error": str(exc)}
        self.finished_fix.emit(res)


class SettingsPage(QWidget):
    """Settings page for appearance, visible profiles, shortcuts, daemon, diagnostics & updates."""

    navigate_requested = pyqtSignal(str)
    theme_changed = pyqtSignal(str)

    def __init__(self) -> None:
        super().__init__()
        self.cfg: Dict[str, Any] = self._load_cfg()
        self._last_caps: Dict[str, Any] = {}
        self._theme_buttons: Dict[str, M3SegmentButton] = {}
        self._profile_enable_checks: Dict[int, QCheckBox] = {}
        self._hotkey_labels: Dict[str, QLabel] = {}
        self._record_buttons: Dict[str, QPushButton] = {}
        self._capture_thread: Optional[_HotkeyCaptureThread] = None
        self._update_thread: Optional[_UpdateCheckThread] = None
        self._repair_thread: Optional[_RepairRunThread] = None
        self._acpi_pg00_thread: Optional[_AcpiPg00FixThread] = None
        self._acpi_pg00_status: Dict[str, Any] = {}
        self._service_status_cache = None
        self._init_ui()

    @staticmethod
    def _load_cfg() -> Dict[str, Any]:
        res = ipc_client.get_config()
        if isinstance(res, dict) and res.get("ok") and isinstance(res.get("config"), dict):
            return dict(res["config"])
        return {}

    @staticmethod
    def _load_caps() -> Dict[str, Any]:
        res = ipc_client.get_capabilities()
        if isinstance(res, dict) and res.get("ok"):
            return dict(res)
        return {}

    @staticmethod
    def _make_divider() -> QFrame:
        line = QFrame()
        line.setFrameShape(QFrame.Shape.HLine)
        line.setFixedHeight(1)
        line.setStyleSheet(f"background-color: {THEME.divider}; border: none;")
        return line

    @staticmethod
    def _make_card_header(title: str, help_tooltip: str) -> QHBoxLayout:
        hdr = QHBoxLayout()
        hdr.setSpacing(8)
        lbl = QLabel(title)
        lbl.setProperty("class", "CardTitle")
        hdr.addWidget(lbl)
        hdr.addStretch()
        hdr.addWidget(M3IconHelpButton(help_tooltip))
        return hdr

    def _init_ui(self) -> None:
        layout = QVBoxLayout(self)
        layout.setContentsMargins(24, 20, 24, 24)
        layout.setSpacing(16)

        layout.addWidget(
            M3PageHeader(
                "Settings",
                "Appearance, visible profiles, shortcuts, background daemon, diagnostics & updates",
            )
        )

        # ── Card 0: Appearance (Dark / Light / System) ──
        self.appearance_card = M3Card()
        a_layout = QVBoxLayout(self.appearance_card)
        a_layout.setContentsMargins(20, 18, 20, 18)
        a_layout.setSpacing(10)
        a_layout.addLayout(
            self._make_card_header(
                "Appearance",
                "Follow your desktop color scheme automatically, or force Dark / Light mode.",
            )
        )
        theme_row = QHBoxLayout()
        theme_row.setSpacing(12)
        theme_info = QVBoxLayout()
        theme_info.setSpacing(2)
        theme_lbl = QLabel("Color scheme")
        theme_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; font-weight: 500; background: transparent;"
        )
        theme_sub = QLabel("Automatically follows KDE / GNOME dark & light mode when set to System.")
        theme_sub.setWordWrap(True)
        theme_sub.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        theme_info.addWidget(theme_lbl)
        theme_info.addWidget(theme_sub)
        theme_row.addLayout(theme_info, stretch=1)

        seg_row = QHBoxLayout()
        seg_row.setSpacing(6)
        current_pref = str(self.cfg.get("ui_theme", "system")).lower()
        for key, label in (("system", "System"), ("dark", "Dark"), ("light", "Light")):
            btn = M3SegmentButton(label)
            btn.setChecked(key == current_pref)
            btn.setMinimumWidth(72)
            btn.clicked.connect(lambda _checked=False, k=key: self._on_theme_selected(k))
            self._theme_buttons[key] = btn
            seg_row.addWidget(btn)
        theme_row.addLayout(seg_row)
        a_layout.addLayout(theme_row)
        layout.addWidget(self.appearance_card)

        # ── Card 1: Visible Power Profiles ──
        self.profiles_card = M3Card()
        p_layout = QVBoxLayout(self.profiles_card)
        p_layout.setContentsMargins(20, 18, 20, 18)
        p_layout.setSpacing(10)
        p_layout.addLayout(
            self._make_card_header(
                "Visible Power Profiles",
                "Choose which ACPI power profiles are shown in Dashboard, Tray, and Automation.",
            )
        )
        p_sub = QLabel(
            "Disable profiles you don't use. At least one profile must remain enabled."
        )
        p_sub.setProperty("class", "CardSubtitle")
        p_sub.setWordWrap(True)
        p_layout.addWidget(p_sub)

        checks_row = QHBoxLayout()
        checks_row.setSpacing(16)
        for pid, name in self._all_discovered_profiles():
            chk = QCheckBox(name)
            chk.toggled.connect(lambda checked, p=pid: self._on_profile_enable_toggled(p, checked))
            self._profile_enable_checks[pid] = chk
            checks_row.addWidget(chk)
        checks_row.addStretch()
        p_layout.addLayout(checks_row)
        layout.addWidget(self.profiles_card)
        self._sections: Dict[str, QWidget] = {"visible_profiles": self.profiles_card}

        # ── Card 1b: Overview Telemetry (opt-in live measured power) ──
        self._overview_profile_checks: Dict[int, QCheckBox] = {}
        self.overview_card = M3Card()
        o_layout = QVBoxLayout(self.overview_card)
        o_layout.setContentsMargins(20, 18, 20, 18)
        o_layout.setSpacing(10)
        o_layout.addLayout(
            self._make_card_header(
                "Overview Telemetry",
                "Opt-in live measured power and dGPU thermals. The dGPU part is gated so it never wakes a sleeping GPU.",
            )
        )
        self.overview_cpu_row = M3SwitchRow(
            "CPU package power",
            "Measured from the RAPL energy counter via a read-only GigaMate system helper. "
            "The helper runs only while the Overview is open (not minimized).",
            checked=bool(self.cfg.get("overview_cpu_power_enabled", False)),
        )
        self.overview_cpu_row.switch.toggled.connect(self._on_overview_cpu_power_toggled)
        o_layout.addWidget(self.overview_cpu_row)
        self.overview_dgpu_row = M3SwitchRow(
            "dGPU temperature & power",
            "Only while the Overview is open (not minimized), on AC, on the allowed profiles below, and when "
            "the dGPU is already awake. Reading keeps the dGPU awake until you leave the Overview. "
            "Never shown in the tray.",
            checked=bool(self.cfg.get("overview_dgpu_telemetry_enabled", False)),
        )
        self.overview_dgpu_row.switch.toggled.connect(self._on_overview_dgpu_telemetry_toggled)
        o_layout.addWidget(self.overview_dgpu_row)
        o_profile_col = QVBoxLayout()
        o_profile_col.setSpacing(6)
        o_allowed_lbl = QLabel(
            "Allowed profiles — dGPU telemetry is only read on these power profiles"
        )
        o_allowed_lbl.setProperty("class", "CardSubtitle")
        o_allowed_lbl.setWordWrap(True)
        o_profile_col.addWidget(o_allowed_lbl)
        o_checks_row = QHBoxLayout()
        o_checks_row.setSpacing(16)
        for pid, name in self._all_discovered_profiles():
            chk = QCheckBox(name)
            chk.toggled.connect(
                lambda checked, p=pid: self._on_overview_dgpu_profile_toggled(p, checked)
            )
            self._overview_profile_checks[pid] = chk
            o_checks_row.addWidget(chk)
        o_checks_row.addStretch()
        o_profile_col.addLayout(o_checks_row)
        o_layout.addLayout(o_profile_col)
        layout.addWidget(self.overview_card)
        self._sync_overview_profile_checks()

        # ── Card 2: Input & Desktop Shortcuts ──
        shortcuts_card = M3Card()
        sh_layout = QVBoxLayout(shortcuts_card)
        sh_layout.setContentsMargins(20, 18, 20, 18)
        sh_layout.setSpacing(10)
        sh_layout.addLayout(
            self._make_card_header(
                "Input & Desktop Shortcuts",
                "Bind hardware keys or register desktop environment shortcuts.",
            )
        )

        for action, title, default_key in _SHORTCUT_ACTIONS:
            row = QHBoxLayout()
            row.setContentsMargins(0, 4, 0, 4)
            row.setSpacing(10)

            info_col = QVBoxLayout()
            info_col.setSpacing(2)
            title_lbl = QLabel(title)
            title_lbl.setStyleSheet(
                f"color: {THEME.on_surface}; font-size: 13px; font-weight: 500; background: transparent;"
            )
            info_col.addWidget(title_lbl)

            binding_lbl = QLabel(self._format_hotkey_binding(action, default_key))
            binding_lbl.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
            )
            self._hotkey_labels[action] = binding_lbl
            info_col.addWidget(binding_lbl)
            row.addLayout(info_col)
            row.addStretch()

            rec_btn = QPushButton("Record Hardware Key")
            rec_btn.setProperty("class", "TonalButton")
            rec_btn.setCursor(Qt.CursorShape.PointingHandCursor)
            rec_btn.clicked.connect(lambda _checked=False, a=action: self._start_hotkey_capture(a))
            self._record_buttons[action] = rec_btn
            row.addWidget(rec_btn)

            rst_btn = QPushButton("Reset")
            rst_btn.setProperty("class", "OutlinedButton")
            rst_btn.setCursor(Qt.CursorShape.PointingHandCursor)
            rst_btn.clicked.connect(
                lambda _checked=False, a=action, dk=default_key: self._reset_hotkey(a, dk)
            )
            row.addWidget(rst_btn)

            sh_layout.addLayout(row)

        sh_layout.addWidget(self._make_divider())

        helper_title = QLabel("Desktop Shortcut Helper")
        helper_title.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; font-weight: 600; background: transparent;"
        )
        sh_layout.addWidget(helper_title)

        for action, title, default_key in _SHORTCUT_ACTIONS:
            cmd = desktop_shortcut_command(action)
            cmd_row = QHBoxLayout()
            cmd_row.setSpacing(8)
            cmd_lbl = QLabel(f"{title}: <code>{cmd}</code>")
            cmd_lbl.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
            )
            cmd_row.addWidget(cmd_lbl)
            cmd_row.addStretch()

            copy_btn = QPushButton("Copy")
            copy_btn.setProperty("class", "OutlinedButton")
            copy_btn.setFixedWidth(72)
            copy_btn.setCursor(Qt.CursorShape.PointingHandCursor)
            copy_btn.clicked.connect(lambda _checked=False, c=cmd: self._copy_command(c))
            cmd_row.addWidget(copy_btn)

            reg_btn = QPushButton(f"Register ({default_key})")
            reg_btn.setProperty("class", "TonalButton")
            reg_btn.setFixedWidth(188)
            reg_btn.setCursor(Qt.CursorShape.PointingHandCursor)
            reg_btn.clicked.connect(
                lambda _checked=False, a=action, dk=default_key: self._register_desktop_shortcut(a, dk)
            )
            cmd_row.addWidget(reg_btn)
            sh_layout.addLayout(cmd_row)

        self.shortcut_status_lbl = QLabel("")
        self.shortcut_status_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        sh_layout.addWidget(self.shortcut_status_lbl)
        layout.addWidget(shortcuts_card)

        # ── Card 3: Background Daemon & Driver ──
        service_card = M3Card()
        svc_layout = QVBoxLayout(service_card)
        svc_layout.setContentsMargins(20, 18, 20, 18)
        svc_layout.setSpacing(14)

        svc_hdr = QHBoxLayout()
        svc_hdr.setSpacing(12)
        svc_title = QLabel("Background Daemon & Driver")
        svc_title.setProperty("class", "CardTitle")
        svc_hdr.addWidget(svc_title)
        svc_hdr.addStretch()

        self.service_status_label = M3StatusPill("Daemon: Checking...", tone="neutral")
        svc_hdr.addWidget(self.service_status_label)
        svc_layout.addLayout(svc_hdr)

        svc_sub = QLabel(
            "GigaMate runs a lightweight user daemon (gigamate.service) for hardware hotkeys and tray integration."
        )
        svc_sub.setProperty("class", "CardSubtitle")
        svc_sub.setWordWrap(True)
        svc_layout.addWidget(svc_sub)

        svc_row = QHBoxLayout()
        svc_row.setSpacing(10)

        self.btn_restart_service = QPushButton("Restart Daemon")
        self.btn_restart_service.setIcon(icons.make_icon("refresh", color=THEME.on_surface, size=15))
        self.btn_restart_service.setIconSize(QSize(15, 15))
        self.btn_restart_service.setMinimumHeight(38)
        self.btn_restart_service.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_restart_service.clicked.connect(self._on_restart_service_clicked)
        svc_row.addWidget(self.btn_restart_service, stretch=1)

        self.btn_repair_driver = QPushButton("Repair Driver")
        self.btn_repair_driver.setIcon(icons.make_icon("wrench", color=THEME.on_surface, size=15))
        self.btn_repair_driver.setIconSize(QSize(15, 15))
        self.btn_repair_driver.setMinimumHeight(38)
        self.btn_repair_driver.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_repair_driver.clicked.connect(self._on_repair_driver_clicked)
        svc_row.addWidget(self.btn_repair_driver, stretch=1)

        self.btn_setup = QPushButton("Run Setup Again")
        self.btn_setup.setIcon(icons.make_icon("sparkles", color=THEME.on_surface, size=15))
        self.btn_setup.setIconSize(QSize(15, 15))
        self.btn_setup.setMinimumHeight(38)
        self.btn_setup.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_setup.clicked.connect(self._on_run_setup_clicked)
        svc_row.addWidget(self.btn_setup, stretch=1)

        svc_layout.addLayout(svc_row)

        acpi_row = QHBoxLayout()
        acpi_row.setSpacing(12)
        acpi_text_col = QVBoxLayout()
        acpi_text_col.setSpacing(2)
        acpi_title = QLabel("dGPU ACPI Timeout Fix (PG00._ON)")
        acpi_title.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_body}px; font-weight: 600; background: transparent;"
        )
        acpi_text_col.addWidget(acpi_title)
        self.acpi_pg00_status_lbl = QLabel("Checking kernel logs for PG00._ON ACPI timeouts…")
        self.acpi_pg00_status_lbl.setProperty("class", "CardSubtitle")
        self.acpi_pg00_status_lbl.setWordWrap(True)
        acpi_text_col.addWidget(self.acpi_pg00_status_lbl)
        acpi_row.addLayout(acpi_text_col, stretch=1)

        self.btn_fix_acpi_pg00 = QPushButton("Fix dGPU ACPI")
        self.btn_fix_acpi_pg00.setIcon(icons.make_icon("wrench", color=THEME.on_surface, size=15))
        self.btn_fix_acpi_pg00.setIconSize(QSize(15, 15))
        self.btn_fix_acpi_pg00.setMinimumHeight(36)
        self.btn_fix_acpi_pg00.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_fix_acpi_pg00.clicked.connect(self._on_fix_acpi_pg00_clicked)
        acpi_row.addWidget(self.btn_fix_acpi_pg00)
        svc_layout.addLayout(acpi_row)

        self._sections["daemon_driver"] = service_card
        layout.addWidget(service_card)

        # ── Card 4: Hardware Diagnostics & Updates ──
        diag_card = M3Card()
        d_layout = QVBoxLayout(diag_card)
        d_layout.setContentsMargins(20, 18, 20, 18)
        d_layout.setSpacing(14)

        d_hdr = QHBoxLayout()
        d_hdr.setSpacing(8)
        d_title = QLabel("Hardware Diagnostics & Updates")
        d_title.setProperty("class", "CardTitle")
        d_hdr.addWidget(d_title)
        d_hdr.addStretch()

        self.btn_copy_doctor = QPushButton("Copy Doctor Report")
        self.btn_copy_doctor.setProperty("class", "OutlinedButton")
        self.btn_copy_doctor.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_copy_doctor.clicked.connect(self._on_copy_doctor_clicked)
        d_hdr.addWidget(self.btn_copy_doctor)
        d_layout.addLayout(d_hdr)

        self._diag_grid = M3ResponsiveGrid(
            wide_cols=3,
            narrow_cols=2,
            breakpoint=620,
            h_spacing=12,
            v_spacing=12,
        )
        d_layout.addWidget(self._diag_grid)

        d_layout.addWidget(self._make_divider())

        upd_row = QHBoxLayout()
        upd_row.setSpacing(10)
        ver_lbl = QLabel(f"GigaMate v{VERSION}")
        ver_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; font-weight: 600; background: transparent;"
        )
        upd_row.addWidget(ver_lbl)

        self.update_status_lbl = QLabel("")
        self.update_status_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        upd_row.addWidget(self.update_status_lbl)
        upd_row.addStretch()

        self.btn_check_updates = QPushButton("Check for Updates")
        self.btn_check_updates.setProperty("class", "TonalButton")
        self.btn_check_updates.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_check_updates.clicked.connect(self._on_check_updates_clicked)
        upd_row.addWidget(self.btn_check_updates)
        d_layout.addLayout(upd_row)

        layout.addWidget(diag_card)
        layout.addStretch()

        self.reload_from_config()

    def _default_overview_dgpu_profiles(self) -> set[int]:
        """Allowed dGPU-telemetry profiles when the config key is absent.

        Mirrors the Rust default: the high-performance end of the discovered
        set (ids >= 2, i.e. Performance + Gaming on 4-profile machines, the
        top id otherwise).
        """
        ids = [pid for pid, _name in self._all_discovered_profiles()]
        hi = {pid for pid in ids if pid >= 2}
        return hi or ({max(ids)} if ids else set())

    def _overview_allowed_profiles(self) -> set[int]:
        raw = self.cfg.get("overview_dgpu_profiles")
        if isinstance(raw, list) and raw:
            try:
                return {int(x) for x in raw if not isinstance(x, bool)}
            except (TypeError, ValueError):
                pass
        return self._default_overview_dgpu_profiles()

    def _sync_overview_profile_checks(self) -> None:
        """Reflect the dGPU-telemetry master switch and allowed profile set."""
        master = bool(self.cfg.get("overview_dgpu_telemetry_enabled", False))
        allowed = self._overview_allowed_profiles()
        for pid, chk in self._overview_profile_checks.items():
            chk.blockSignals(True)
            chk.setChecked(pid in allowed)
            chk.setEnabled(master)
            chk.setToolTip("" if master else "Enable dGPU temperature & power first")
            chk.blockSignals(False)

    def _on_overview_cpu_power_toggled(self, checked: bool) -> None:
        self.cfg["overview_cpu_power_enabled"] = bool(checked)
        ipc_client.patch_config({"overview_cpu_power_enabled": bool(checked)})

    def _on_overview_dgpu_telemetry_toggled(self, checked: bool) -> None:
        self.cfg["overview_dgpu_telemetry_enabled"] = bool(checked)
        ipc_client.patch_config({"overview_dgpu_telemetry_enabled": bool(checked)})
        self._sync_overview_profile_checks()

    def _on_overview_dgpu_profile_toggled(self, pid: int, checked: bool) -> None:
        allowed = {
            p for p, chk in self._overview_profile_checks.items() if chk.isChecked()
        }
        if not allowed:
            # Keep at least one allowed profile so the setting can never
            # silently fall back to the Rust default.
            self._sync_overview_profile_checks()
            return
        new_ids = sorted(allowed)
        self.cfg["overview_dgpu_profiles"] = new_ids
        ipc_client.patch_config({"overview_dgpu_profiles": new_ids})

    def _all_discovered_profiles(self) -> list[tuple[int, str]]:
        try:
            res = ipc_client.get_power_limits()
        except Exception:
            res = {}
        profiles = res.get("profiles") if isinstance(res, dict) and res.get("ok") else None
        if isinstance(profiles, list) and profiles:
            items: list[tuple[int, str]] = []
            for entry in profiles:
                if isinstance(entry, dict) and entry.get("id") is not None:
                    pid = int(entry["id"])
                    name = str(entry.get("name") or f"Profile {pid}")
                    items.append((pid, name))
            if items:
                return sorted(items, key=lambda pair: pair[0])
        return list(_PROFILE_NAMES)

    def _sync_profile_enable_checks(self) -> None:
        disabled = {int(x) for x in (self.cfg.get("disabled_profiles") or [])}
        enabled_pids = [pid for pid in self._profile_enable_checks if pid not in disabled]
        for pid, chk in self._profile_enable_checks.items():
            is_enabled = pid not in disabled
            chk.blockSignals(True)
            chk.setChecked(is_enabled)
            is_last = is_enabled and len(enabled_pids) <= 1
            chk.setEnabled(not is_last)
            chk.setToolTip("At least one profile must remain enabled" if is_last else "")
            chk.blockSignals(False)

    def _on_profile_enable_toggled(self, pid: int, checked: bool) -> None:
        disabled = {int(x) for x in (self.cfg.get("disabled_profiles") or [])}
        if checked:
            disabled.discard(pid)
        else:
            all_pids = set(self._profile_enable_checks.keys())
            if len(all_pids - disabled) <= 1:
                self._sync_profile_enable_checks()
                return
            disabled.add(pid)

        new_disabled = sorted(disabled)
        self.cfg["disabled_profiles"] = new_disabled
        ipc_client.patch_config({"disabled_profiles": new_disabled})
        self._sync_profile_enable_checks()

        # If active profile was just disabled, fall back to Balanced (1) or first enabled
        active_pid = int(self.cfg.get("acpi_profile", 1))
        if active_pid in disabled:
            enabled_pids = [p for p in self._profile_enable_checks if p not in disabled]
            fallback = 1 if 1 in enabled_pids else (enabled_pids[0] if enabled_pids else 1)
            try:
                ipc_client.set_profile(fallback)
            except Exception:
                pass

    def _format_hotkey_binding(self, action: str, default_key: str) -> str:
        hotkeys = self.cfg.get("custom_hotkeys") or {}
        spec = hotkeys.get(action)
        if isinstance(spec, dict) and spec.get("key_name"):
            return f"Custom: {spec['key_name']}"
        return f"Default: {default_key}"

    def _start_hotkey_capture(self, action: str) -> None:
        if self._capture_thread is not None and self._capture_thread.isRunning():
            return
        btn = self._record_buttons.get(action)
        if btn is not None:
            btn.setEnabled(False)
            btn.setText("Press key…")
        self._capture_thread = _HotkeyCaptureThread(timeout_sec=5.0, parent=self)
        self._capture_thread.captured.connect(lambda spec, a=action: self._on_hotkey_captured(a, spec))
        self._capture_thread.start()

    def _on_hotkey_captured(self, action: str, spec: Optional[dict]) -> None:
        btn = self._record_buttons.get(action)
        if btn is not None:
            btn.setEnabled(True)
            btn.setText("Record Hardware Key")
        if spec:
            hotkeys = dict(self.cfg.get("custom_hotkeys") or {})
            hotkeys[action] = spec
            self.cfg["custom_hotkeys"] = hotkeys
            ipc_client.patch_config({"custom_hotkeys": hotkeys})
            lbl = self._hotkey_labels.get(action)
            if lbl is not None:
                lbl.setText(self._format_hotkey_binding(action, ""))

    def _reset_hotkey(self, action: str, default_key: str) -> None:
        hotkeys = dict(self.cfg.get("custom_hotkeys") or {})
        hotkeys.pop(action, None)
        self.cfg["custom_hotkeys"] = hotkeys
        ipc_client.patch_config({"custom_hotkeys": hotkeys})
        lbl = self._hotkey_labels.get(action)
        if lbl is not None:
            lbl.setText(self._format_hotkey_binding(action, default_key))

    def _copy_command(self, cmd: str) -> None:
        cb = QApplication.clipboard()
        if cb is not None:
            cb.setText(cmd)
        self.shortcut_status_lbl.setText(f"Copied: {cmd}")

    def _register_desktop_shortcut(self, action: str = ACTION_OPEN_CENTER, default_key: str = "Meta+G") -> None:
        ok, msg = register_desktop_shortcut(action, default_key)
        self.shortcut_status_lbl.setText(msg if msg else ("Shortcut registered." if ok else "Registration failed."))

    def _make_chip(self, title: str, val_text: str, icon_name: str, sub_text: str = "") -> QFrame:
        chip = QFrame()
        chip.setProperty("class", "StatusChip")
        c_lay = QVBoxLayout(chip)
        c_lay.setContentsMargins(16, 12, 16, 12)
        c_lay.setSpacing(3)

        hdr = QHBoxLayout()
        hdr.setSpacing(6)
        hdr.setContentsMargins(0, 0, 0, 0)
        icon_lbl = QLabel()
        icon_lbl.setFixedSize(15, 15)
        icon_lbl.setStyleSheet("background: transparent;")
        icon_lbl.setPixmap(
            icons.render_icon_pixmap(icon_name, color=THEME.on_surface_variant, size=15)
        )
        hdr.addWidget(icon_lbl)

        t_lbl = QLabel(title)
        t_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 10px; font-weight: 700; "
            f"text-transform: uppercase; letter-spacing: 0.5px; background: transparent;"
        )
        hdr.addWidget(t_lbl)
        hdr.addStretch()
        c_lay.addLayout(hdr)

        val_lbl = QLabel(val_text)
        val_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; font-weight: 600; "
            f"margin-top: 2px; background: transparent;"
        )
        c_lay.addWidget(val_lbl)

        if sub_text:
            sub_lbl = QLabel(sub_text)
            if "Active" in sub_text or "Supported" in sub_text or "Mapped" in sub_text:
                sub_color = THEME.success
                sub_weight = 600
            elif "Required" in sub_text or "Uncalibrated" in sub_text:
                sub_color = THEME.warning
                sub_weight = 600
            else:
                sub_color = THEME.on_surface_muted
                sub_weight = 500
            sub_lbl.setStyleSheet(
                f"color: {sub_color}; font-size: 11px; font-weight: {sub_weight}; "
                f"background: transparent;"
            )
            c_lay.addWidget(sub_lbl)

        return chip

    def _populate_diag_chips(self, caps: Optional[Dict[str, Any]] = None) -> None:
        """(Re)build the 5 hardware diagnostic chips from a fresh capability probe."""
        self._diag_grid.clear()
        if caps is None:
            caps = self._load_caps()
        self._last_caps = caps

        is_gigabyte = bool(caps.get("is_gigabyte_laptop", False))
        product_name = str(caps.get("product_name") or "Standard PC")
        kbd_detected = bool(caps.get("keyboard_detected", False))
        kbd_vid_pid = caps.get("keyboard_vid_pid")
        has_lamparray = bool(caps.get("has_lamparray", False))
        acpi_driver_loaded = bool(caps.get("acpi_driver_loaded", False))
        dgpu_gate_supported = bool(caps.get("dgpu_gate_supported", False))
        charge_limit_supported = bool(caps.get("has_battery_limit", False))
        battery_present = bool(caps.get("battery_present", False))

        # 1. Device Model
        model_sub = "(Supported)" if is_gigabyte else "(Generic)"
        self._diag_grid.addWidget(
            self._make_chip("Device Model", product_name, "laptop", model_sub)
        )

        # 2. Keyboard HID
        if (
            kbd_detected
            and isinstance(kbd_vid_pid, (list, tuple))
            and len(kbd_vid_pid) == 2
        ):
            vid, pid = int(kbd_vid_pid[0]), int(kbd_vid_pid[1])
            kbd_val = f"0x{vid:04X}:0x{pid:04X}"
            kbd_sub = "(HID LampArray)" if has_lamparray else "(Unsupported)"
        else:
            kbd_val = "Not Detected"
            kbd_sub = "(No RGB Controller)"
        self._diag_grid.addWidget(
            self._make_chip("Keyboard HID", kbd_val, "keyboard", kbd_sub)
        )

        # 3. ACPI Driver
        if acpi_driver_loaded:
            acpi_val = "gigamate_acpi"
            acpi_sub = "(Active / Loaded)"
        elif is_gigabyte:
            acpi_val = "Not Loaded"
            acpi_sub = "(DKMS Required)"
        else:
            acpi_val = "Standard ACPI"
            acpi_sub = "(Generic Linux)"
        self._diag_grid.addWidget(
            self._make_chip("ACPI Driver", acpi_val, "bolt", acpi_sub)
        )

        # 4. Discrete GPU
        if dgpu_gate_supported:
            dgpu_mode = str(self.cfg.get("dgpu_power_mode", "optimus"))
            dgpu_val = dgpu_mode.capitalize()
            dgpu_sub = "(Gate Supported)"
        else:
            dgpu_val = "Standard"
            dgpu_sub = "(No ACPI Gate)"
        self._diag_grid.addWidget(
            self._make_chip("Discrete GPU", dgpu_val, "gpu", dgpu_sub)
        )

        # 5. Charge Limiter
        if charge_limit_supported:
            bat_val = "Supported"
            bat_sub = "(EC / sysfs)"
        elif battery_present:
            bat_val = "Unsupported"
            bat_sub = "(Firmware Limited)"
        else:
            bat_val = "No Battery"
            bat_sub = "(Continuous AC)"
        self._diag_grid.addWidget(
            self._make_chip("Charge Limiter", bat_val, "battery", bat_sub)
        )

    @staticmethod
    def _format_doctor_report(res: Dict[str, Any]) -> str:
        """Render structured ``doctor.run`` JSON into a human-readable report."""
        if not isinstance(res, dict) or not res.get("ok"):
            err = res.get("error", "daemon offline") if isinstance(res, dict) else "unknown error"
            return f"gigamate doctor error: {err}"
        lines = [f"GigaMate Doctor Report (v{VERSION})"]
        checks = res.get("checks")
        if isinstance(checks, list):
            for chk in checks:
                if not isinstance(chk, dict):
                    continue
                status = str(chk.get("status") or "unknown").upper()
                name = str(chk.get("name") or chk.get("id") or "check")
                detail = str(chk.get("detail") or "")
                lines.append(f"[{status}] {name}: {detail}")
                fix_hint = chk.get("fix_hint")
                if fix_hint:
                    lines.append(f"  Fix: {fix_hint}")
        ok_c = int(res.get("ok_count") or 0)
        warn_c = int(res.get("warn_count") or 0)
        fail_c = int(res.get("fail_count") or 0)
        lines.append(f"Summary: {ok_c} ok, {warn_c} warn, {fail_c} fail")
        return "\n".join(lines)

    def _on_copy_doctor_clicked(self) -> None:
        try:
            res = ipc_client.run_doctor()
            report = self._format_doctor_report(res)
        except Exception as exc:
            report = f"gigamate doctor error: {exc}"
        cb = QApplication.clipboard()
        if cb is not None:
            cb.setText(report)
        self.update_status_lbl.setText("Doctor report copied to clipboard.")

    def _on_check_updates_clicked(self) -> None:
        if self._update_thread is not None and self._update_thread.isRunning():
            return
        self.btn_check_updates.setEnabled(False)
        self.update_status_lbl.setText("Checking for updates…")
        self._update_thread = _UpdateCheckThread(parent=self)
        self._update_thread.finished_check.connect(self._on_update_check_finished)
        self._update_thread.start()

    def _on_update_check_finished(self, res: object) -> None:
        self.btn_check_updates.setEnabled(True)
        if not isinstance(res, dict):
            self.update_status_lbl.setText("Update check failed.")
            return
        if not res.get("ok", True):
            self.update_status_lbl.setText(
                f"Update check failed: {res.get('error', 'daemon offline')}"
            )
            return
        if not res.get("reachable", True):
            self.update_status_lbl.setText("Offline — could not check for updates.")
            return
        if res.get("error"):
            self.update_status_lbl.setText(f"Update check failed: {res['error']}")
            return
        if res.get("update_available"):
            latest = res.get("latest_version") or res.get("latest") or "new version"
            self.update_status_lbl.setText(f"Update available: {latest}")
        else:
            self.update_status_lbl.setText(f"Up to date (v{VERSION})")

    def _on_run_setup_clicked(self) -> None:
        from ..onboarding import OnboardingWizard

        OnboardingWizard(self).exec()
        self.reload_from_config()

    def _on_restart_service_clicked(self) -> None:
        self.btn_restart_service.setEnabled(False)
        self.btn_restart_service.setCursor(Qt.CursorShape.ArrowCursor)
        self.btn_restart_service.setText("Restarting…")
        try:
            subprocess.run(
                ["systemctl", "--user", "restart", "--no-block", "gigamate.service"],
                check=False,
                timeout=5,
            )
        except Exception:
            pass
        finally:
            QTimer.singleShot(1500, self._finish_restart_service)

    def _finish_restart_service(self) -> None:
        self.btn_restart_service.setEnabled(True)
        self.btn_restart_service.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_restart_service.setText("Restart Daemon")
        self._service_status_cache = None
        self._refresh_service_status()

    def _show_manual_repair_info(self) -> None:
        self._show_repair_info(
            "Manual repair",
            "Run the following in a terminal (sudo will ask for your password):\n\n"
            "  sudo dkms install gigamate_acpi/<version> -k $(uname -r) --force\n"
            "  sudo modprobe gigamate_acpi",
        )

    def _on_repair_driver_clicked(self) -> None:
        """Rebuild + reload the ACPI kernel driver via gigamate-core, then restart daemon."""
        if self._repair_thread is not None and self._repair_thread.isRunning():
            return
        try:
            status = ipc_client.repair_status()
        except Exception:
            status = {}
        if isinstance(status, dict) and status.get("ok") and status.get("available") is False:
            self._show_manual_repair_info()
            return

        self.btn_repair_driver.setEnabled(False)
        self.btn_repair_driver.setCursor(Qt.CursorShape.ArrowCursor)
        self.btn_repair_driver.setText("Repairing…")
        self._repair_thread = _RepairRunThread(parent=self)
        self._repair_thread.finished_repair.connect(self._on_repair_finished)
        self._repair_thread.start()

    def _on_repair_finished(self, res: object) -> None:
        ok = isinstance(res, dict) and bool(res.get("ok"))
        err = res.get("error") if isinstance(res, dict) else None
        detail = str(
            (res.get("error") or res.get("output") or "") if isinstance(res, dict) else ""
        ).strip()

        if ok:
            try:
                subprocess.run(
                    ["systemctl", "--user", "restart", "--no-block", "gigamate.service"],
                    check=False,
                    timeout=5,
                )
            except Exception:
                pass
        self.reload_from_config()
        self.btn_repair_driver.setEnabled(True)
        self.btn_repair_driver.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_repair_driver.setText("Repair Driver")
        if ok:
            self._show_repair_info(
                "Repair complete", "The ACPI kernel driver was rebuilt and reloaded."
            )
        elif err == "repair_helper_not_installed":
            self._show_manual_repair_info()
        else:
            self._show_repair_info("Repair incomplete", detail or "Driver repair failed.")

    def _refresh_acpi_pg00_status(self) -> None:
        try:
            res = ipc_client.repair_acpi_pg00_status()
        except Exception:
            res = {}
        if not isinstance(res, dict):
            res = {}
        self._acpi_pg00_status = res
        detail = str(res.get("detail") or "No PG00._ON ACPI timeout detected on this boot.")
        affected = bool(res.get("affected"))
        patched = bool(res.get("patched"))
        if affected and not patched:
            self.acpi_pg00_status_lbl.setStyleSheet(
                f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 600; background: transparent;"
            )
        elif patched:
            self.acpi_pg00_status_lbl.setStyleSheet(
                f"color: {THEME.success}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        else:
            self.acpi_pg00_status_lbl.setStyleSheet("")
            self.acpi_pg00_status_lbl.setProperty("class", "CardSubtitle")
        self.acpi_pg00_status_lbl.setText(detail)

    def _on_fix_acpi_pg00_clicked(self) -> None:
        if self._acpi_pg00_thread is not None and self._acpi_pg00_thread.isRunning():
            return
        reply = QMessageBox.question(
            self,
            "Fix dGPU ACPI Timeout (PG00._ON)",
            "GigaMate will dump your live BIOS SSDT, bound any unbounded PG00._ON / GC6O "
            "wait loop to 200 ms, back up any existing ACPI override (.bak), and rebuild your "
            "initramfs (if supported).\n\n"
            "A full power-off and cold boot is required afterwards to load the patched table.\n\n"
            "Continue?",
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.Cancel,
            QMessageBox.StandardButton.Cancel,
        )
        if reply != QMessageBox.StandardButton.Yes:
            return

        self.btn_fix_acpi_pg00.setEnabled(False)
        self.btn_fix_acpi_pg00.setCursor(Qt.CursorShape.ArrowCursor)
        self.btn_fix_acpi_pg00.setText("Patching…")
        self._acpi_pg00_thread = _AcpiPg00FixThread(parent=self)
        self._acpi_pg00_thread.finished_fix.connect(self._on_fix_acpi_pg00_finished)
        self._acpi_pg00_thread.start()

    def _on_fix_acpi_pg00_finished(self, res: object) -> None:
        ok = isinstance(res, dict) and bool(res.get("ok"))
        detail = str(
            (res.get("detail") or res.get("error") or res.get("output") or "")
            if isinstance(res, dict)
            else ""
        ).strip()
        self.btn_fix_acpi_pg00.setEnabled(True)
        self.btn_fix_acpi_pg00.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_fix_acpi_pg00.setText("Fix dGPU ACPI")
        self._refresh_acpi_pg00_status()
        if ok:
            self._show_repair_info(
                "dGPU ACPI Fix Complete",
                detail or "Patched SSDT override installed. Perform a full power-off and boot to apply.",
            )
        else:
            self._show_repair_info(
                "dGPU ACPI Fix Failed",
                detail or "Could not patch SSDT. See docs/TROUBLESHOOTING.md for manual steps.",
            )

    def _show_repair_info(self, title: str, text: str) -> None:
        box = QMessageBox(self)
        box.setWindowTitle(title)
        box.setText(text)
        box.setStandardButtons(QMessageBox.StandardButton.Ok)
        box.exec()

    def _update_repair_button_state(self, caps: Optional[Dict[str, Any]] = None) -> None:
        try:
            c = caps if isinstance(caps, dict) else (self._last_caps or self._load_caps())
            broken = bool(c.get("is_gigabyte_laptop") and not c.get("acpi_driver_loaded"))
        except Exception:
            broken = False
        self.btn_repair_driver.setProperty("class", "TonalButton" if broken else "")
        self.btn_repair_driver.setIcon(
            icons.make_icon(
                "wrench",
                color=THEME.on_primary_container if broken else THEME.on_surface,
                size=15,
            )
        )
        style = self.btn_repair_driver.style()
        if style is not None:
            style.unpolish(self.btn_repair_driver)
            style.polish(self.btn_repair_driver)
        self.btn_repair_driver.setToolTip(
            "The ACPI kernel driver (gigamate_acpi) is not loaded — rebuild and "
            "reload it for the running kernel."
            if broken
            else "Rebuild and reload the ACPI kernel driver (gigamate_acpi) for the running kernel."
        )

    def _refresh_service_status(self) -> None:
        now = time.monotonic()
        cache = getattr(self, "_service_status_cache", None)
        if cache is not None and (now - cache[0]) < 30.0:
            is_active = cache[1]
        else:
            is_active = False
            try:
                is_active = bool(ipc_client.is_daemon_running())
            except Exception:
                is_active = False
            if not is_active:
                try:
                    res = subprocess.run(
                        ["systemctl", "--user", "is-active", "gigamate.service"],
                        capture_output=True,
                        text=True,
                        check=False,
                        timeout=2,
                    )
                    is_active = res.stdout.strip() == "active"
                except Exception:
                    is_active = False
            self._service_status_cache = (now, is_active)

        if is_active:
            self.service_status_label.setText("Daemon Active · gigamate.service")
            self.service_status_label.set_tone("success")
        else:
            self.service_status_label.setText("Daemon Inactive · service stopped")
            self.service_status_label.set_tone("error")

    def _on_theme_selected(self, pref: str) -> None:
        pref = pref if pref in ("system", "dark", "light") else "system"
        for k, btn in self._theme_buttons.items():
            btn.blockSignals(True)
            btn.setChecked(k == pref)
            btn.blockSignals(False)
        self.cfg["ui_theme"] = pref
        ipc_client.patch_config({"ui_theme": pref})
        self.theme_changed.emit(pref)

    def _sync_theme_buttons(self) -> None:
        pref = str(self.cfg.get("ui_theme", "system")).lower()
        if pref not in self._theme_buttons:
            pref = "system"
        for k, btn in self._theme_buttons.items():
            btn.blockSignals(True)
            btn.setChecked(k == pref)
            btn.blockSignals(False)

    def reload_from_config(self) -> None:
        """Reload and update settings widgets from gigamate-core."""
        self.cfg = self._load_cfg()
        self._sync_theme_buttons()
        self._sync_profile_enable_checks()
        self._sync_overview_profile_checks()
        for action, _title, default_key in _SHORTCUT_ACTIONS:
            lbl = self._hotkey_labels.get(action)
            if lbl is not None:
                lbl.setText(self._format_hotkey_binding(action, default_key))
        caps = self._load_caps()
        self._populate_diag_chips(caps)
        self._update_repair_button_state(caps)
        QTimer.singleShot(0, self._refresh_service_status)
        QTimer.singleShot(0, self._refresh_acpi_pg00_status)

    def resolve_section(self, key: str) -> Optional[QWidget]:
        """Return the target card widget for a deep-link section key."""
        return self._sections.get(key)
