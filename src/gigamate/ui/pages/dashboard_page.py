"""GigaMate Center — Aero Instrument Overview Page."""

from __future__ import annotations

import time
import logging
from typing import Any, Dict, List, Optional
from PyQt6.QtCore import Qt, QTimer, pyqtSignal
from PyQt6.QtGui import QColor, QIcon, QPainter, QPixmap
from PyQt6.QtWidgets import (
    QButtonGroup,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QMessageBox,
    QProgressBar,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from .. import icons, ipc_client
from ..constants import (
    DGPU_DISCLAIMER_TEXT,
    DGPU_DISCLAIMER_TITLE,
    DGPU_MODE_AUTO,
    DGPU_MODE_ECO,
    DGPU_MODE_OPTIMUS,
    effective_brightness_pct,
    effective_rgb_hex,
    enabled_acpi_profiles,
    is_rgb_enabled,
    pct_to_legacy_brightness,
    profile_rgb_for,
)
from ..theme import PROFILE_ACCENTS, THEME
from ..widgets import (
    ArcGaugeWidget,
    LinkPillButton,
    M3Banner,
    M3Card,
    M3PageHeader,
    M3ResponsiveGrid,
    M3SegmentedBar,
    M3Slider,
    M3StatusPill,
    PowerEnvelopeBarWidget,
    SparklineWidget,
    SpinningFanIcon,
)

logger = logging.getLogger(__name__)


class DashboardPage(QWidget):
    """Aero Instrument Overview: power profiles, live thermals, and quick hardware controls."""

    navigate_requested = pyqtSignal(str)
    profile_accent_changed = pyqtSignal(int)

    def __init__(self, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self._profile_buttons: dict = {}
        self._cached_profile: Optional[int] = None
        self._accent_hex: str = THEME.primary
        self._last_emitted_profile: Optional[int] = None
        self._cpu_history: list[float] = []
        self._last_snapshot: Dict[str, Any] = {}
        self._last_caps: Dict[str, Any] = {}
        self._caps_fetched_at: float = 0.0
        self._compare_row_labels: Dict[int, List[tuple]] = {}
        self._last_matrix_active_key: Optional[tuple] = None
        self._init_ui()

        # Telemetry update timer (every 1.5s); only refreshes while visible.
        self.timer = QTimer(self)
        self.timer.timeout.connect(self._on_telemetry_tick)
        self.timer.start(1500)

    def _telemetry_foreground(self) -> bool:
        """Whether the Overview is on screen right now.

        The core daemon uses this to gate the live power/thermal meter: it
        must never sample (and so never keep the dGPU awake) while the page is
        hidden or the window is minimized. Window *focus* is deliberately NOT
        required, so the meter keeps running while a fullscreen game covers
        the Center (e.g. on a second monitor, or for a quick glance).
        """
        window = self.window()
        return bool(self.isVisible() and not window.isMinimized())

    def _on_telemetry_tick(self) -> None:
        """Timer entry point that skips work while the page is hidden or switching."""
        if not self.isVisible():
            return
        if self._dgpu_transition_active():
            return
        started = time.perf_counter()
        self._refresh_telemetry()
        elapsed = time.perf_counter() - started
        if elapsed >= 0.25:
            logger.warning(
                "Dashboard telemetry blocked the UI thread for %.2fs", elapsed
            )

    def _dgpu_transition_active(self, snap: Optional[Dict[str, Any]] = None) -> bool:
        """Whether a dGPU power transition is currently reported active by gigamate-core."""
        source = snap if isinstance(snap, dict) else self._last_snapshot
        if not isinstance(source, dict):
            return False
        if source.get("transition_running"):
            return True
        dgpu = source.get("dgpu")
        if isinstance(dgpu, dict) and dgpu.get("transition_running"):
            return True
        return False

    def reload_from_config(self) -> None:
        """Public page-lifecycle hook: refresh telemetry, profiles, and quick cards."""
        self._caps_fetched_at = 0.0
        self._refresh_telemetry()

    def set_accent(self, accent_hex: str) -> None:
        """Update dynamic accent colors on Overview widgets."""
        self._accent_hex = accent_hex
        if hasattr(self, "cpu_sparkline"):
            self.cpu_sparkline.set_color(accent_hex)
        for spark in (
            getattr(self, "dgpu_thermal_sparkline", None),
            getattr(self, "cpu_power_sparkline", None),
            getattr(self, "dgpu_power_sparkline", None),
        ):
            if spark is not None:
                spark.set_color(accent_hex)
        if hasattr(self, "active_profile_pill"):
            self.active_profile_pill.setStyleSheet(
                f"color: {accent_hex}; background-color: {THEME.surface_container_high}; "
                f"border: 1px solid {accent_hex}; border-radius: 999px; "
                f"padding: 2px 10px; font-size: 11px; font-weight: 700;"
            )

    def _get_capabilities(self, force: bool = False) -> Dict[str, Any]:
        """Fetch hardware capabilities from gigamate-core with a 10 s cache."""
        now = time.monotonic()
        if not force and self._last_caps and (now - self._caps_fetched_at) < 10.0:
            return self._last_caps
        res = ipc_client.get_capabilities()
        if res.get("ok"):
            self._last_caps = res
            self._caps_fetched_at = now
        return self._last_caps

    def _discovered_profiles(
        self,
        snap: Optional[Dict[str, Any]] = None,
        caps: Optional[Dict[str, Any]] = None,
    ) -> Dict[int, Dict[str, Any]]:
        """Extract discovered ACPI power profiles from snapshot or capabilities."""
        sources: List[Any] = []
        if isinstance(snap, dict):
            sources.append(snap.get("profiles"))
        if isinstance(caps, dict):
            sources.append(caps.get("acpi_profiles"))
        elif self._last_caps:
            sources.append(self._last_caps.get("acpi_profiles"))

        for raw in sources:
            if isinstance(raw, list) and raw:
                out: Dict[int, Dict[str, Any]] = {}
                for item in raw:
                    if isinstance(item, dict) and "id" in item:
                        try:
                            pid = int(item["id"])
                        except (TypeError, ValueError):
                            continue
                        out[pid] = item
                if out:
                    return out
        return {}

    def _config(self, snap: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
        if isinstance(snap, dict) and snap.get("ok") and isinstance(snap.get("config"), dict):
            return snap["config"]
        res = ipc_client.get_config()
        if res.get("ok") and isinstance(res.get("config"), dict):
            return res["config"]
        return {}

    def _make_live_tile(
        self,
        label: str,
        gauge_title: str,
        gauge_unit: str,
        gauge_min: float,
        gauge_max: float,
        spark_min: float,
        spark_max: float,
    ) -> tuple[M3Card, M3StatusPill, ArcGaugeWidget, QLabel, QLabel, SparklineWidget]:
        """Hero telemetry tile mirroring the CPU THERMAL tile: header with a
        semantic status pill, animated arc gauge, value/sub column and a
        session sparkline."""
        card = M3Card()
        lay = QVBoxLayout(card)
        lay.setContentsMargins(16, 14, 16, 14)
        lay.setSpacing(10)

        hdr = QHBoxLayout()
        hdr_lbl = QLabel(label)
        hdr_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 10px; font-weight: 700; "
            f"letter-spacing: 0.8px; background: transparent;"
        )
        hdr.addWidget(hdr_lbl)
        hdr.addStretch()
        pill = M3StatusPill("—")
        hdr.addWidget(pill)
        lay.addLayout(hdr)

        body = QHBoxLayout()
        body.setSpacing(12)
        gauge = ArcGaugeWidget(gauge_title, gauge_unit, min_val=gauge_min, max_val=gauge_max)
        body.addWidget(gauge)

        right = QVBoxLayout()
        right.setSpacing(4)
        val_lbl = QLabel("--")
        val_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; font-weight: 700; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )
        right.addWidget(val_lbl)

        sub_lbl = QLabel("")
        sub_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 11px; background: transparent;"
        )
        sub_lbl.setWordWrap(True)
        right.addWidget(sub_lbl)

        sparkline = SparklineWidget(min_val=spark_min, max_val=spark_max)
        right.addWidget(sparkline)
        body.addLayout(right, stretch=1)
        lay.addLayout(body)
        return card, pill, gauge, val_lbl, sub_lbl, sparkline

    def _init_ui(self) -> None:
        layout = QVBoxLayout(self)
        layout.setContentsMargins(24, 20, 24, 24)
        layout.setSpacing(16)

        header = M3PageHeader(
            "Overview",
            "Hardware profiles, live thermals & quick controls",
        )
        layout.addWidget(header)

        # ── Hero Power Profile Card ──
        prof_card = M3Card()
        prof_layout = QVBoxLayout(prof_card)
        prof_layout.setContentsMargins(20, 16, 20, 16)
        prof_layout.setSpacing(12)

        prof_hdr = QHBoxLayout()
        prof_hdr.setSpacing(10)
        p_title = QLabel("Power Profile")
        p_title.setProperty("class", "CardTitle")
        prof_hdr.addWidget(p_title)

        self.active_profile_pill = M3StatusPill("—")
        prof_hdr.addWidget(self.active_profile_pill)
        prof_hdr.addStretch()

        self.btn_customize_profiles = QPushButton("Customize")
        self.btn_customize_profiles.setProperty("class", "TextButton")
        self.btn_customize_profiles.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_customize_profiles.clicked.connect(
            lambda: self.navigate_requested.emit("settings:visible_profiles")
        )
        prof_hdr.addWidget(self.btn_customize_profiles)

        prof_layout.addLayout(prof_hdr)

        # Warning box for uninstalled/unloaded ACPI driver or non-Gigabyte hardware
        self.acpi_warning_box = M3Banner(
            title="ACPI Kernel Driver Not Loaded",
            body=(
                "Hardware fan control and live telemetry require the gigamate_acpi kernel driver. "
                "Reinstall gigamate-dkms (it rebuilds the module for every kernel), or try: sudo modprobe gigamate_acpi."
            ),
            tone="warning",
            icon="warning",
        )
        self.wb_title = self.acpi_warning_box.title_lbl
        self.wb_desc = self.acpi_warning_box.body_lbl
        prof_layout.addWidget(self.acpi_warning_box)

        self.prof_group = QButtonGroup(self)
        self.prof_group.setExclusive(True)
        self.prof_bar = M3SegmentedBar()
        self._btn_ids: list[int] = []
        self._profile_base_labels: dict[int, str] = {}
        prof_layout.addWidget(self.prof_bar)

        self.dgpu_profile_lock_notice = M3Banner(
            title="Performance & Gaming are locked while the discrete GPU is powered off (ECO / gated).",
            tone="warning",
            icon="lock",
            compact=True,
        )
        self.dgpu_profile_lock_notice.setVisible(False)
        prof_layout.addWidget(self.dgpu_profile_lock_notice)

        # ── Power Limits Comparison Matrix (always visible when supported) ──
        self.power_limits_container = QFrame()
        pl_layout = QVBoxLayout(self.power_limits_container)
        pl_layout.setContentsMargins(0, 6, 0, 0)
        pl_layout.setSpacing(8)

        self._battery_notice_row = QWidget()
        self._battery_notice_row.setStyleSheet("background: transparent;")
        bn_layout = QHBoxLayout(self._battery_notice_row)
        bn_layout.setContentsMargins(2, 4, 2, 4)
        bn_layout.setSpacing(6)

        bn_icon = QLabel()
        bn_icon.setFixedSize(14, 14)
        bn_icon.setStyleSheet("background: transparent;")
        bn_icon.setPixmap(icons.render_icon_pixmap("battery", color=THEME.warning, size=14))
        bn_layout.addWidget(bn_icon)

        self.power_battery_notice = QLabel(
            "Running on battery — firmware applies reduced battery power limits."
        )
        self.power_battery_notice.setWordWrap(True)
        self.power_battery_notice.setStyleSheet(
            f"color: {THEME.warning}; font-size: 12px; font-weight: 600; background: transparent;"
        )
        bn_layout.addWidget(self.power_battery_notice, stretch=1)
        self._battery_notice_row.setVisible(False)
        self.power_battery_notice.setVisible(False)
        pl_layout.addWidget(self._battery_notice_row)

        self.compare_limits_frame = QFrame()
        self.compare_limits_frame.setStyleSheet(
            f"background-color: {THEME.surface_container_high}; border-radius: 14px; border: none;"
        )
        self.compare_grid = QGridLayout(self.compare_limits_frame)
        self.compare_grid.setContentsMargins(18, 14, 18, 14)
        self.compare_grid.setHorizontalSpacing(18)
        self.compare_grid.setVerticalSpacing(6)
        pl_layout.addWidget(self.compare_limits_frame)

        self._last_limits_key = None
        self.power_limits_container.setVisible(False)
        prof_layout.addWidget(self.power_limits_container)

        layout.addWidget(prof_card)

        # ── Hero Telemetry Band (4-column Responsive Grid) ──
        self.telemetry_grid = M3ResponsiveGrid(wide_cols=4, narrow_cols=1, breakpoint=620)

        # 1. CPU Thermal Tile
        self.cpu_tile = M3Card()
        cpu_l = QVBoxLayout(self.cpu_tile)
        cpu_l.setContentsMargins(16, 14, 16, 14)
        cpu_l.setSpacing(10)

        cpu_hdr = QHBoxLayout()
        cpu_hdr_lbl = QLabel("CPU THERMAL")
        cpu_hdr_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 10px; font-weight: 700; letter-spacing: 0.8px; background: transparent;"
        )
        cpu_hdr.addWidget(cpu_hdr_lbl)
        cpu_hdr.addStretch()
        self.cpu_status_pill = M3StatusPill("—")
        cpu_hdr.addWidget(self.cpu_status_pill)
        cpu_l.addLayout(cpu_hdr)

        cpu_body = QHBoxLayout()
        cpu_body.setSpacing(12)
        self.cpu_gauge = ArcGaugeWidget("CPU", "°C", min_val=30.0, max_val=95.0)
        cpu_body.addWidget(self.cpu_gauge)

        cpu_right = QVBoxLayout()
        cpu_right.setSpacing(4)
        self.cpu_temp_val = QLabel("--")
        self.cpu_temp_val.setObjectName("cpu_temp_val")
        self.cpu_temp_val.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; font-weight: 700; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )
        cpu_right.addWidget(self.cpu_temp_val)

        self.cpu_temp_sub = QLabel("Monitoring")
        self.cpu_temp_sub.setObjectName("cpu_temp_sub")
        self.cpu_temp_sub.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 11px; background: transparent;"
        )
        cpu_right.addWidget(self.cpu_temp_sub)

        self.cpu_sparkline = SparklineWidget(min_val=35.0, max_val=90.0)
        cpu_right.addWidget(self.cpu_sparkline)
        cpu_body.addLayout(cpu_right, stretch=1)
        cpu_l.addLayout(cpu_body)

        # 1b. dGPU Thermal Tile (gated live telemetry)
        (
            self.dgpu_thermal_tile,
            self.dgpu_thermal_pill,
            self.dgpu_thermal_gauge,
            self.dgpu_thermal_val,
            self.dgpu_thermal_sub,
            self.dgpu_thermal_sparkline,
        ) = self._make_live_tile("dGPU THERMAL", "dGPU", "°C", 30.0, 95.0, 30.0, 95.0)

        # 1c. CPU Package Power Tile (RAPL, no wake cost)
        (
            self.cpu_power_tile,
            self.cpu_power_pill,
            self.cpu_power_gauge,
            self.cpu_power_val,
            self.cpu_power_sub,
            self.cpu_power_sparkline,
        ) = self._make_live_tile("CPU PACKAGE", "PKG", "W", 0.0, 60.0, 0.0, 60.0)

        # 1d. dGPU Power Tile (gated live telemetry)
        (
            self.dgpu_power_tile,
            self.dgpu_power_pill,
            self.dgpu_power_gauge,
            self.dgpu_power_val,
            self.dgpu_power_sub,
            self.dgpu_power_sparkline,
        ) = self._make_live_tile("dGPU POWER", "dGPU", "W", 0.0, 120.0, 0.0, 120.0)

        # 2. Cooling Fans Tile
        self.fans_card = M3Card()
        fans_l = QVBoxLayout(self.fans_card)
        fans_l.setContentsMargins(16, 14, 16, 14)
        fans_l.setSpacing(10)

        fans_hdr = QHBoxLayout()
        fans_hdr_lbl = QLabel("COOLING FANS")
        fans_hdr_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 10px; font-weight: 700; letter-spacing: 0.8px; background: transparent;"
        )
        fans_hdr.addWidget(fans_hdr_lbl)
        fans_hdr.addStretch()
        self.fan_spin_icon = SpinningFanIcon(size=20)
        fans_hdr.addWidget(self.fan_spin_icon)
        fans_l.addLayout(fans_hdr)

        fans_rows = QVBoxLayout()
        fans_rows.setSpacing(8)

        self.fan1_tile, self.fan1_rpm_val, self.fan1_title_lbl = self._make_fan_row("CPU Fan", "fan1_rpm_val", "stat_fan1_rpm_title")
        self.fan2_tile, self.fan2_rpm_val, self.fan2_title_lbl = self._make_fan_row("GPU Fan", "fan2_rpm_val", "stat_fan2_rpm_title")
        self.duty_tile, self.fan_duty_val, _ = self._make_fan_row("Total Duty", "fan_duty_val")

        fans_rows.addWidget(self.fan1_tile)
        fans_rows.addWidget(self.fan2_tile)
        fans_rows.addWidget(self.duty_tile)
        fans_l.addLayout(fans_rows)
        fans_l.addStretch()

        # 3. Power Envelope Tile
        self.power_card = M3Card()
        pwr_l = QVBoxLayout(self.power_card)
        pwr_l.setContentsMargins(16, 14, 16, 14)
        pwr_l.setSpacing(10)

        pwr_hdr = QHBoxLayout()
        pwr_hdr_lbl = QLabel("POWER ENVELOPE")
        pwr_hdr_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 10px; font-weight: 700; letter-spacing: 0.8px; background: transparent;"
        )
        pwr_hdr.addWidget(pwr_hdr_lbl)
        pwr_hdr.addStretch()
        self.power_mode_lbl = QLabel("AC")
        self.power_mode_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 10px; font-weight: 700; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )
        pwr_hdr.addWidget(self.power_mode_lbl)
        pwr_l.addLayout(pwr_hdr)

        self.power_envelope_bar = PowerEnvelopeBarWidget()
        pwr_l.addWidget(self.power_envelope_bar)

        self.power_envelope_sub = QLabel("Active profile CPU + GPU budget")
        self.power_envelope_sub.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 11px; background: transparent;"
        )
        self.power_envelope_sub.setWordWrap(True)
        pwr_l.addWidget(self.power_envelope_sub)

        # Measured live power from the gated telemetry meter; hidden unless
        # the meter currently reports numbers.
        self.power_measured_lbl = QLabel("")
        self.power_measured_lbl.setObjectName("power_measured_lbl")
        self.power_measured_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 11px; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )
        self.power_measured_lbl.setVisible(False)
        pwr_l.addWidget(self.power_measured_lbl)
        pwr_l.addStretch()

        self.telemetry_grid.addWidget(self.cpu_tile)
        self.telemetry_grid.addWidget(self.dgpu_thermal_tile)
        self.telemetry_grid.addWidget(self.cpu_power_tile)
        self.telemetry_grid.addWidget(self.dgpu_power_tile)
        layout.addWidget(self.telemetry_grid)

        # ── Budget Band: fans + wide Power Envelope (2-column span) ──
        self.budget_grid = M3ResponsiveGrid(wide_cols=3, narrow_cols=1, breakpoint=620)
        self.budget_grid.addWidget(self.fans_card)
        self.budget_grid.addWidget(self.power_card, span=2)
        layout.addWidget(self.budget_grid)

        # ── Quick Hardware Strip (3-column Responsive Grid) ──
        self.quick_grid = M3ResponsiveGrid(wide_cols=3, narrow_cols=1, breakpoint=620)

        # 1. Discrete GPU Quick Card
        self.gpu_tile = M3Card()
        gpu_l = QVBoxLayout(self.gpu_tile)
        gpu_l.setContentsMargins(16, 14, 16, 14)
        gpu_l.setSpacing(10)

        gpu_hdr = QHBoxLayout()
        gpu_hdr_lbl = QLabel("DISCRETE GPU")
        gpu_hdr_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 10px; font-weight: 700; letter-spacing: 0.8px; background: transparent;"
        )
        gpu_hdr.addWidget(gpu_hdr_lbl)
        gpu_hdr.addStretch()
        self.gpu_auto_link_pill = LinkPillButton("Auto: OFF ↗", "automation:dgpu_gate")
        self.gpu_auto_link_pill.navigate_requested.connect(self.navigate_requested.emit)
        gpu_hdr.addWidget(self.gpu_auto_link_pill)
        gpu_l.addLayout(gpu_hdr)

        self.gpu_status_val = QLabel("Checking…")
        self.gpu_status_val.setObjectName("gpu_status_val")
        self.gpu_status_val.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 16px; font-weight: 700; background: transparent;"
        )
        gpu_l.addWidget(self.gpu_status_val)

        gpu_btn_row = QHBoxLayout()
        gpu_btn_row.setSpacing(8)
        self.btn_gpu_on = QPushButton("On (Optimus)")
        self.btn_gpu_on.setCheckable(True)
        self.btn_gpu_on.setProperty("class", "SegmentButton")
        self.btn_gpu_on.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_gpu_on.clicked.connect(lambda: self._on_dgpu_toggle(False))

        self.btn_gpu_off = QPushButton("Off (0 W)")
        self.btn_gpu_off.setCheckable(True)
        self.btn_gpu_off.setProperty("class", "SegmentButton")
        self.btn_gpu_off.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_gpu_off.clicked.connect(lambda: self._on_dgpu_toggle(True))

        gpu_btn_row.addWidget(self.btn_gpu_on, stretch=1)
        gpu_btn_row.addWidget(self.btn_gpu_off, stretch=1)
        gpu_l.addLayout(gpu_btn_row)
        gpu_l.addStretch()

        # 2. Battery Quick Card
        self.battery_quick_card = M3Card()
        bat_l = QVBoxLayout(self.battery_quick_card)
        bat_l.setContentsMargins(16, 14, 16, 14)
        bat_l.setSpacing(10)

        bat_hdr = QHBoxLayout()
        bat_hdr_lbl = QLabel("BATTERY")
        bat_hdr_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 10px; font-weight: 700; letter-spacing: 0.8px; background: transparent;"
        )
        bat_hdr.addWidget(bat_hdr_lbl)
        bat_hdr.addStretch()
        self.btn_bat_details = QPushButton("Details →")
        self.btn_bat_details.setProperty("class", "TextButton")
        self.btn_bat_details.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_bat_details.clicked.connect(lambda: self.navigate_requested.emit("battery"))
        bat_hdr.addWidget(self.btn_bat_details)
        bat_l.addLayout(bat_hdr)

        bat_top = QHBoxLayout()
        self.bat_pct_lbl = QLabel("--%")
        self.bat_pct_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 20px; font-weight: 700; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )
        bat_top.addWidget(self.bat_pct_lbl)
        bat_top.addStretch()
        self.bat_health_lbl = QLabel("Health --")
        self.bat_health_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 11px; background: transparent;"
        )
        bat_top.addWidget(self.bat_health_lbl)
        bat_l.addLayout(bat_top)

        self.bat_bar = QProgressBar()
        self.bat_bar.setRange(0, 100)
        self.bat_bar.setTextVisible(False)
        self.bat_bar.setFixedHeight(6)
        bat_l.addWidget(self.bat_bar)

        bat_foot = QHBoxLayout()
        self.bat_cap_lbl = QLabel("Cap: --")
        self.bat_cap_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 11px; background: transparent;"
        )
        bat_foot.addWidget(self.bat_cap_lbl)
        bat_foot.addStretch()
        self.btn_bat_topup = QPushButton("100% Once")
        self.btn_bat_topup.setProperty("class", "TonalButton")
        self.btn_bat_topup.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_bat_topup.clicked.connect(self._on_bat_topup_clicked)
        bat_foot.addWidget(self.btn_bat_topup)
        bat_l.addLayout(bat_foot)

        # 3. Keyboard Quick Card
        self.keyboard_quick_card = M3Card()
        kb_l = QVBoxLayout(self.keyboard_quick_card)
        kb_l.setContentsMargins(16, 14, 16, 14)
        kb_l.setSpacing(10)

        kb_hdr = QHBoxLayout()
        kb_hdr_lbl = QLabel("KEYBOARD RGB")
        kb_hdr_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 10px; font-weight: 700; letter-spacing: 0.8px; background: transparent;"
        )
        kb_hdr.addWidget(kb_hdr_lbl)
        kb_hdr.addStretch()
        self.btn_kb_studio = QPushButton("Studio →")
        self.btn_kb_studio.setProperty("class", "TextButton")
        self.btn_kb_studio.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_kb_studio.clicked.connect(lambda: self.navigate_requested.emit("keyboard"))
        kb_hdr.addWidget(self.btn_kb_studio)
        kb_l.addLayout(kb_hdr)

        kb_mid = QHBoxLayout()
        kb_mid.setSpacing(10)
        self.kb_icon_lbl = QLabel()
        self.kb_icon_lbl.setFixedSize(24, 24)
        self.kb_icon_lbl.setStyleSheet("background: transparent;")
        kb_mid.addWidget(self.kb_icon_lbl)

        self.kb_readout_lbl = QLabel("#FFFFFF · 100%")
        self.kb_readout_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; font-weight: 600; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )
        kb_mid.addWidget(self.kb_readout_lbl)
        kb_mid.addStretch()

        self.btn_kb_toggle = QPushButton("ON")
        self.btn_kb_toggle.setProperty("class", "TonalButton")
        self.btn_kb_toggle.setCheckable(True)
        self.btn_kb_toggle.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_kb_toggle.clicked.connect(self._on_kb_toggle_clicked)
        kb_mid.addWidget(self.btn_kb_toggle)
        kb_l.addLayout(kb_mid)

        self.kb_brightness_slider = M3Slider(Qt.Orientation.Horizontal, ignore_wheel=True)
        self.kb_brightness_slider.setRange(5, 100)
        self.kb_brightness_slider.valueChanged.connect(self._on_kb_brightness_changed)
        kb_l.addWidget(self.kb_brightness_slider)
        kb_l.addStretch()

        self.quick_grid.addWidget(self.gpu_tile)
        self.quick_grid.addWidget(self.battery_quick_card)
        self.quick_grid.addWidget(self.keyboard_quick_card)
        layout.addWidget(self.quick_grid)

        layout.addStretch()
        self._refresh_telemetry()

    @staticmethod
    def _make_fan_row(title: str, val_object_name: str, title_object_name: str = "") -> tuple[QFrame, QLabel, QLabel]:
        row = QFrame()
        row.setStyleSheet(
            f"background-color: {THEME.surface_container_high}; border-radius: 8px; border: none;"
        )
        rl = QHBoxLayout(row)
        rl.setContentsMargins(10, 6, 10, 6)
        rl.setSpacing(8)
        t_lbl = QLabel(title)
        if title_object_name:
            t_lbl.setObjectName(title_object_name)
        t_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; font-weight: 500; background: transparent;"
        )
        v_lbl = QLabel("--")
        v_lbl.setObjectName(val_object_name)
        v_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 12px; font-weight: 700; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )
        rl.addWidget(t_lbl)
        rl.addStretch()
        rl.addWidget(v_lbl)
        return row, v_lbl, t_lbl

    def _select_profile(self, profile_id: int) -> None:
        """Switch ACPI profile via gigamate-core IPC."""
        high_ok = bool(self._last_snapshot.get("high_power_allowed", True))
        if profile_id in (2, 3) and not high_ok:
            self._refresh_telemetry()
            return

        res = ipc_client.set_profile(profile_id, quiet=True)
        if not res.get("ok"):
            self._refresh_telemetry()
            return

        top = self.window()
        if top is not None:
            top.setUpdatesEnabled(False)
        try:
            btn = self._profile_buttons.get(profile_id)
            if btn is not None:
                btn.setChecked(True)
            self._apply_profile_rgb_dots(self._config())

            self.profile_accent_changed.emit(profile_id)
            self._last_emitted_profile = profile_id
            self._refresh_telemetry()
        finally:
            if top is not None:
                top.setUpdatesEnabled(True)

    def _apply_profile_rgb_dots(self, cfg: dict) -> None:
        """Apply profile RGB dot icons (called after setChecked so _sync_icon doesn't overwrite)."""
        show_rgb_dot = bool(cfg.get("profile_rgb_enabled", False))
        for pid, btn in self._profile_buttons.items():
            if show_rgb_dot:
                pm = QPixmap(10, 10)
                pm.fill(Qt.GlobalColor.transparent)
                p = QPainter(pm)
                p.setRenderHint(QPainter.RenderHint.Antialiasing)
                p.setBrush(QColor(profile_rgb_for(cfg, pid)))
                p.setPen(Qt.PenStyle.NoPen)
                p.drawEllipse(1, 1, 8, 8)
                p.end()
                btn.setIcon(QIcon(pm))
                btn.setIconSize(btn.iconSize())
            else:
                btn.setIcon(QIcon())

    def _rebuild_profile_buttons(
        self,
        profiles: dict,
        usable: bool,
        *,
        cfg: Optional[Dict[str, Any]] = None,
        high_ok: bool = True,
    ) -> None:
        """(Re)build the profile buttons from discovered & enabled ACPI profiles."""
        cfg_dict = cfg if isinstance(cfg, dict) else self._config()
        all_profiles = dict(profiles or {})
        enabled_profiles = enabled_acpi_profiles(all_profiles, cfg_dict)
        ids = sorted(int(k) for k in enabled_profiles.keys())
        self.prof_bar.setVisible(bool(ids))

        if ids != self._btn_ids:
            for btn in self._profile_buttons.values():
                self.prof_group.removeButton(btn)
            self.prof_bar.clear_segments()
            self._profile_buttons = {}
            self._profile_base_labels = {}
            self._btn_ids = []
            for pid in ids:
                label = (enabled_profiles.get(pid) or enabled_profiles.get(str(pid)) or {}).get(
                    "name", f"Profile {pid}"
                )
                self._profile_base_labels[pid] = label
                btn = self.prof_bar.add_segment(label, checkable=True, min_height=42)
                btn.clicked.connect(lambda _, p=pid: self._select_profile(p))
                self.prof_group.addButton(btn, pid)
                self._profile_buttons[pid] = btn
                self._btn_ids.append(pid)

        show_rgb_dot = bool(cfg_dict.get("profile_rgb_enabled", False))
        for pid, btn in self._profile_buttons.items():
            base_label = self._profile_base_labels.get(
                pid,
                (enabled_profiles.get(pid) or enabled_profiles.get(str(pid)) or {}).get(
                    "name", f"Profile {pid}"
                ),
            )
            locked_by_gate = usable and not high_ok and pid in (2, 3)
            btn.setText(base_label)
            if show_rgb_dot:
                pm = QPixmap(10, 10)
                pm.fill(Qt.GlobalColor.transparent)
                p = QPainter(pm)
                p.setRenderHint(QPainter.RenderHint.Antialiasing)
                p.setBrush(QColor(profile_rgb_for(cfg_dict, pid)))
                p.setPen(Qt.PenStyle.NoPen)
                p.drawEllipse(1, 1, 8, 8)
                p.end()
                btn.setIcon(QIcon(pm))
                btn.setIconSize(btn.iconSize())
            else:
                btn.setIcon(QIcon())
            if locked_by_gate:
                btn.setLocked(
                    True,
                    tooltip="Unavailable while dGPU is powered off (ECO / gated)",
                )
            elif not usable:
                btn.setLocked(False)
                btn.setEnabled(False)
                btn.setCursor(Qt.CursorShape.ArrowCursor)
                btn.setToolTip("")
            else:
                btn.setLocked(False)
                btn.setEnabled(True)
                btn.setToolTip("")
        if hasattr(self, "dgpu_profile_lock_notice"):
            self.dgpu_profile_lock_notice.setVisible(bool(usable and not high_ok))

    def _apply_offline_state(self) -> None:
        """Render a safe, non-crashing state when gigamate-core is unreachable."""
        self.cpu_tile.setVisible(False)
        self.dgpu_thermal_tile.setVisible(False)
        self.cpu_power_tile.setVisible(False)
        self.dgpu_power_tile.setVisible(False)
        self.fans_card.setVisible(False)
        self.budget_grid.setVisible(False)
        self.power_card.setVisible(False)
        self._battery_notice_row.setVisible(False)
        self.power_battery_notice.setVisible(False)
        self.power_limits_container.setVisible(False)
        self.dgpu_profile_lock_notice.setVisible(False)

        self.acpi_warning_box.setVisible(True)
        self.acpi_warning_box.set_tone("warning", "warning")
        self.wb_title.setText("GigaMate Daemon Offline")
        self.wb_desc.setText(
            "Unable to reach gigamate-core. Start or restart the gigamate-core service "
            "to restore live telemetry and hardware controls."
        )
        for btn in self._profile_buttons.values():
            btn.setEnabled(False)
        self.active_profile_pill.setText("—")

        self.gpu_status_val.setText("Daemon Offline")
        self.gpu_status_val.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: 16px; font-weight: 700; background: transparent;"
        )
        self.btn_gpu_on.setEnabled(False)
        self.btn_gpu_off.setEnabled(False)
        self.bat_pct_lbl.setText("--%")
        self.bat_health_lbl.setText("Health --")
        self.bat_cap_lbl.setText("Cap: --")

    def _refresh_telemetry(self) -> None:
        """Update sensor numbers, profile highlight, and quick hardware cards."""
        snap = ipc_client.snapshot(overview=self._telemetry_foreground())
        if not snap.get("ok"):
            self._apply_offline_state()
            return

        self._last_snapshot = snap
        if self._dgpu_transition_active(snap):
            return

        cfg = snap.get("config") if isinstance(snap.get("config"), dict) else {}
        caps = self._get_capabilities()
        acpi_available = bool(snap.get("acpi_available", False))
        high_ok = bool(snap.get("high_power_allowed", True))
        profiles = self._discovered_profiles(snap, caps)

        current_prof_id: Optional[int] = None
        usable = False

        if acpi_available:
            self.telemetry_grid.setVisible(True)
            self.budget_grid.setVisible(True)
            self.cpu_tile.setVisible(True)
            self.dgpu_thermal_tile.setVisible(True)
            self.cpu_power_tile.setVisible(True)
            self.dgpu_power_tile.setVisible(True)
            self.fans_card.setVisible(True)

            usable = bool(profiles)
            self._rebuild_profile_buttons(profiles, usable, cfg=cfg, high_ok=high_ok)
            if profiles:
                self.acpi_warning_box.setVisible(False)
            else:
                self.acpi_warning_box.setVisible(True)
                self.acpi_warning_box.set_tone("info", "info")
                self.wb_title.setText("No Power Profiles Exposed")
                self.wb_desc.setText(
                    "BIOS does not expose WMBD(0xED) power profiles — sensors and fans remain active."
                )

            has_fan_rpm = bool(caps.get("has_fan_rpm", True)) if caps else True
            try:
                fan_count = int(caps.get("fan_count", 2)) if caps and caps.get("fan_count") is not None else 2
            except (TypeError, ValueError):
                fan_count = 2

            if not has_fan_rpm:
                self.fan1_tile.setVisible(False)
                self.fan2_tile.setVisible(False)
            elif fan_count == 1:
                self.fan1_tile.setVisible(True)
                self.fan2_tile.setVisible(False)
                self.fan1_title_lbl.setText("System Fan Speed")
            else:
                self.fan1_tile.setVisible(True)
                self.fan2_tile.setVisible(True)
                self.fan1_title_lbl.setText("CPU Fan")
                self.fan2_title_lbl.setText("GPU Fan")

            raw_prof = snap.get("acpi_profile")
            if raw_prof is not None and not isinstance(raw_prof, bool):
                try:
                    current_prof_id = int(raw_prof)
                except (TypeError, ValueError):
                    current_prof_id = None

            fans = snap.get("fans") if isinstance(snap.get("fans"), dict) else {}
            temp_cpu = fans.get("temp_cpu")
            fan1_rpm = fans.get("fan1_rpm")
            fan2_rpm = fans.get("fan2_rpm")
            duty_total = fans.get("duty_total")
            if duty_total is None:
                duty_total = fans.get("duty_cpu")

            # CPU Temp
            if temp_cpu is not None and not isinstance(temp_cpu, bool):
                temp_val = int(temp_cpu)
                self.cpu_temp_val.setText(f"Package {temp_val}°C")
                self.cpu_gauge.set_value(float(temp_val))
                self._cpu_history.append(float(temp_val))
                if len(self._cpu_history) > 30:
                    self._cpu_history = self._cpu_history[-30:]
                self.cpu_sparkline.set_data(self._cpu_history)
                if temp_val >= 85:
                    self.cpu_status_pill.setText("Warm")
                    self.cpu_status_pill.set_tone("error")
                elif temp_val >= 65:
                    self.cpu_status_pill.setText("Active")
                    self.cpu_status_pill.set_tone("warning")
                else:
                    self.cpu_status_pill.setText("Optimal")
                    self.cpu_status_pill.set_tone("success")
                self.cpu_temp_sub.setText(
                    "Idle / light load"
                    if temp_val < 65
                    else ("High thermal load" if temp_val >= 85 else "Active thermal load")
                )
            else:
                self.cpu_temp_val.setText("--")
                self.cpu_gauge.set_value(None)
                self.cpu_status_pill.setText("—")
                self.cpu_status_pill.set_tone("neutral")
                self.cpu_temp_sub.setText("Monitoring")

            # Fans
            if fan1_rpm is None:
                self.fan1_rpm_val.setText("--")
            else:
                self.fan1_rpm_val.setText(f"{fan1_rpm} RPM")

            if fan2_rpm is None:
                self.fan2_rpm_val.setText("--")
            else:
                self.fan2_rpm_val.setText(f"{fan2_rpm} RPM")

            if duty_total is not None:
                self.fan_duty_val.setText(f"{duty_total}%")
            else:
                self.fan_duty_val.setText("--")
            self.fan_spin_icon.set_rpm(fan1_rpm, color=self._accent_hex)
        else:
            self.cpu_tile.setVisible(False)
            self.dgpu_thermal_tile.setVisible(False)
            self.cpu_power_tile.setVisible(False)
            self.dgpu_power_tile.setVisible(False)
            self.fans_card.setVisible(False)
            self.budget_grid.setVisible(False)

            is_gigabyte = bool(caps.get("is_gigabyte_laptop", False))
            self.acpi_warning_box.setVisible(True)
            if is_gigabyte:
                self.acpi_warning_box.set_tone("warning", "warning")
                self.wb_title.setText("ACPI Kernel Driver (gigamate_acpi) Not Loaded")
                self.wb_desc.setText(
                    "Hardware fan profiles and live telemetry require the gigamate_acpi kernel module. "
                    "Reinstall gigamate-dkms (it rebuilds the module for every kernel), or try: sudo modprobe gigamate_acpi."
                )
            else:
                self.acpi_warning_box.set_tone("info", "info")
                self.wb_title.setText("Non-Gigabyte Hardware Detected")
                self.wb_desc.setText(
                    "Hardware thermal profiles and Embedded Controller sensor telemetry are only available "
                    "on supported Gigabyte Aero / AORUS laptops."
                )

            for btn in self._profile_buttons.values():
                btn.setEnabled(False)

        # Update profile buttons & active pill
        if current_prof_id is None and cfg.get("acpi_profile") is not None:
            try:
                current_prof_id = int(cfg["acpi_profile"])
            except (TypeError, ValueError):
                current_prof_id = None

        for pid, btn in self._profile_buttons.items():
            btn.setChecked(current_prof_id == pid)
        self._apply_profile_rgb_dots(cfg)

        if current_prof_id is not None:
            prof_name = self._profile_base_labels.get(current_prof_id, f"Profile {current_prof_id}")
            self.active_profile_pill.setText(prof_name)
            if current_prof_id != self._last_emitted_profile:
                self._last_emitted_profile = current_prof_id
                self.profile_accent_changed.emit(current_prof_id)
        else:
            self.active_profile_pill.setText("—")

        # GPU State & Quick Card
        dgpu = snap.get("dgpu") if isinstance(snap.get("dgpu"), dict) else {}
        perf = snap.get("perf") if isinstance(snap.get("perf"), dict) else {}
        ac_online = snap.get("ac_online")
        self._refresh_gpu_quick_card(dgpu, cfg, ac_online, perf)

        # Power Envelope & Limits
        self._update_power_limits_ui(
            active_prof_id=current_prof_id,
            usable=usable and acpi_available,
            dgpu=dgpu,
            cfg=cfg,
            discovered=profiles,
            perf=perf,
        )

        # Battery & Keyboard Quick Cards
        self._refresh_battery_quick_card(snap, caps, cfg)
        self._refresh_keyboard_quick_card(snap, caps, cfg)

    _DGPU_GATE_REASONS = {
        "active": "Live · keeps dGPU awake while open",
        "asleep": "No reads while asleep",
        "off_setting": "Live telemetry off in Settings",
        "not_foreground": "Paused · Overview not open",
        "on_battery": "Paused · battery",
        "unknown_profile": "Paused · unknown profile",
        "profile": "Paused · profile not allowed",
        "gated": "dGPU gated off",
        "absent": "dGPU not present",
    }

    def _style_live_val(self, lbl: QLabel, dim: bool) -> None:
        color = THEME.on_surface_muted if dim else THEME.on_surface
        lbl.setStyleSheet(
            f"color: {color}; font-size: 13px; font-weight: 700; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )

    def _set_live_pill(self, pill: M3StatusPill, text: str, tone: str) -> None:
        pill.setText(text)
        pill.set_tone(tone)

    def _meter_reason(self, perf: Dict[str, Any]) -> str:
        return {
            "off": "Live power off in Settings",
            "starting": "Starting…",
            "missing": "Helper not installed",
            "unauthorized": "Helper declined (polkit)",
            "error": "Helper error",
        }.get(str(perf.get("meter") or ""), "No RAPL counter")

    def _refresh_live_power_tiles(
        self,
        dgpu: Optional[Dict[str, Any]],
        perf: Optional[Dict[str, Any]],
        cap_cpu_w: Optional[int],
        cap_gpu_w: Optional[int],
    ) -> None:
        """Update the dGPU thermal, CPU package and dGPU power hero tiles."""
        perf = perf if isinstance(perf, dict) else {}
        dgpu = dgpu if isinstance(dgpu, dict) else {}
        runtime_status = str(dgpu.get("runtime_status") or "").lower()
        gate = str(perf.get("dgpu_gate") or "")
        stale = bool(perf.get("stale", False))
        gate_reason = self._DGPU_GATE_REASONS.get(gate, "")
        cpu_w = perf.get("cpu_w")
        dgpu_temp = perf.get("dgpu_temp_c")
        dgpu_w = perf.get("dgpu_w")

        # CPU package watts (RAPL; no wake cost, no dGPU gating).
        if cpu_w is not None:
            try:
                cpu_f = float(cpu_w)
                self.cpu_power_val.setText(f"Package {cpu_f:.0f} W")
                self.cpu_power_sparkline.push(cpu_f)
                self.cpu_power_gauge.set_value(cpu_f)
            except (TypeError, ValueError):
                cpu_f = -1.0
                self.cpu_power_val.setText("--")
                self.cpu_power_gauge.set_value(None)
            self._style_live_val(self.cpu_power_val, dim=stale)
            self.cpu_power_sub.setText(
                f"cap {cap_cpu_w} W" if cap_cpu_w else "measured · no cap exposed"
            )
            self._set_live_pill(self.cpu_power_pill, "LIVE", "success" if not stale else "neutral")
        else:
            self.cpu_power_val.setText("--")
            self._style_live_val(self.cpu_power_val, dim=True)
            self.cpu_power_gauge.set_value(None)
            self.cpu_power_sub.setText(self._meter_reason(perf))
            meter = str(perf.get("meter") or "")
            tone = "error" if meter in ("missing", "unauthorized", "error") else "neutral"
            self._set_live_pill(self.cpu_power_pill, "ERR" if tone == "error" else "OFF", tone)

        # Shared dGPU state for both gated tiles.
        present = bool(dgpu.get("present"))
        gated = bool(dgpu.get("gated"))
        temp_f: Optional[float] = None
        power_f: Optional[float] = None
        if present and not gated and runtime_status == "active":
            if dgpu_temp is not None:
                try:
                    temp_f = float(dgpu_temp)
                    self.dgpu_thermal_sparkline.push(temp_f)
                except (TypeError, ValueError):
                    temp_f = None
            if dgpu_w is not None:
                try:
                    power_f = float(dgpu_w)
                    self.dgpu_power_sparkline.push(power_f)
                except (TypeError, ValueError):
                    power_f = None

        if not present:
            state, reason = "absent", "iGPU only"
        elif gated:
            state, reason = "gated", "0 W rail"
        elif runtime_status == "suspended":
            state, reason = "asleep", gate_reason or "No reads while asleep"
        elif temp_f is not None or power_f is not None:
            state, reason = "live", gate_reason or "Live · gated reads on"
        else:
            # Awake but the gate closed the reads (battery, profile, setting).
            state, reason = "paused", gate_reason or "Live telemetry off"

        pill_map = {
            "absent": ("—", "neutral"),
            "gated": ("GATED", "neutral"),
            "asleep": ("ASLEEP", "success"),
            "live": ("LIVE", "warning"),
            "paused": ("PAUSED", "neutral"),
        }
        pill_text, pill_tone = pill_map[state]
        self._set_live_pill(self.dgpu_thermal_pill, pill_text, pill_tone)
        self._set_live_pill(self.dgpu_power_pill, pill_text, pill_tone)
        dim = stale or state != "live"

        if temp_f is not None:
            self.dgpu_thermal_val.setText(f"Core {temp_f:.0f}°C")
            self.dgpu_thermal_gauge.set_value(temp_f)
        else:
            self.dgpu_thermal_val.setText(
                {
                    "asleep": "Asleep (D3cold)",
                    "gated": "Gated Off",
                    "absent": "Not Present",
                }.get(state, "--")
            )
            self.dgpu_thermal_gauge.set_value(None)
        self._style_live_val(self.dgpu_thermal_val, dim=dim)
        thermal_sub = (
            f"{power_f:.0f} W draw" if (state == "live" and power_f is not None) else reason
        )
        self.dgpu_thermal_sub.setText(thermal_sub)

        if power_f is not None:
            self.dgpu_power_val.setText(f"Draw {power_f:.0f} W")
            self.dgpu_power_gauge.set_value(power_f)
        else:
            self.dgpu_power_val.setText(
                {
                    "asleep": "Asleep (D3cold)",
                    "gated": "—",
                    "absent": "—",
                }.get(state, "--")
            )
            self.dgpu_power_gauge.set_value(None)
        self._style_live_val(self.dgpu_power_val, dim=dim)
        power_sub = (
            f"cap {cap_gpu_w} W" if (state == "live" and power_f is not None and cap_gpu_w) else reason
        )
        self.dgpu_power_sub.setText(power_sub)

    def _refresh_gpu_quick_card(
        self,
        dgpu: Dict[str, Any],
        cfg: Dict[str, Any],
        ac_online: Optional[bool],
        perf: Optional[Dict[str, Any]] = None,
    ) -> None:
        auto_on = str(cfg.get("dgpu_power_mode", DGPU_MODE_OPTIMUS)).lower() == DGPU_MODE_AUTO
        self.gpu_auto_link_pill.setText(f"Auto: {'ON' if auto_on else 'OFF'} ↗")

        if not dgpu.get("present"):
            self.gpu_status_val.setText("Not Present (iGPU)")
            self.gpu_status_val.setStyleSheet(
                f"color: {THEME.on_surface_muted}; font-size: 16px; font-weight: 700; background: transparent;"
            )
            self.btn_gpu_on.setEnabled(False)
            self.btn_gpu_off.setEnabled(False)
            return

        on_ac = bool(ac_online) if ac_online is not None else True
        gated = bool(dgpu.get("gated", False))
        runtime_status = str(dgpu.get("runtime_status") or "").lower()

        # Live temperature/power suffix from the gated meter. Only ever read
        # while the dGPU is already awake; anything else keeps the stock text.
        perf = perf if isinstance(perf, dict) else {}
        live_bits: List[str] = []
        dgpu_temp = perf.get("dgpu_temp_c")
        dgpu_w = perf.get("dgpu_w")
        if runtime_status == "active" and dgpu_temp is not None:
            try:
                live_bits.append(f"{int(dgpu_temp)} °C")
            except (TypeError, ValueError):
                pass
        if runtime_status == "active" and dgpu_w is not None:
            try:
                live_bits.append(f"{float(dgpu_w):.0f} W")
            except (TypeError, ValueError):
                pass
        live_suffix = f" · {' · '.join(live_bits)}" if live_bits else ""
        live_muted = bool(perf.get("stale", False)) and bool(live_bits)

        if gated:
            self.gpu_status_val.setText("Off (0 W · Gated)")
            color = THEME.gated
        elif runtime_status == "suspended":
            self.gpu_status_val.setText("Asleep (D3cold)")
            color = THEME.success
        else:
            self.gpu_status_val.setText(f"Active (D0){live_suffix}")
            color = THEME.on_surface_muted if live_muted else THEME.warning
        self.gpu_status_val.setStyleSheet(
            f"color: {color}; font-size: 16px; font-weight: 700; background: transparent;"
        )

        self.btn_gpu_on.blockSignals(True)
        self.btn_gpu_off.blockSignals(True)
        self.btn_gpu_on.setChecked(not gated)
        self.btn_gpu_off.setChecked(gated)
        self.btn_gpu_on.blockSignals(False)
        self.btn_gpu_off.blockSignals(False)

        self.btn_gpu_on.setEnabled(True)
        if on_ac and not gated:
            self.btn_gpu_off.setEnabled(False)
            self.btn_gpu_off.setToolTip("Battery only")
        else:
            self.btn_gpu_off.setEnabled(True)
            self.btn_gpu_off.setToolTip("")

    def _on_dgpu_toggle(self, power_off: bool) -> None:
        snap = ipc_client.snapshot()
        cfg = snap.get("config") if snap.get("ok") and isinstance(snap.get("config"), dict) else self._config()
        if power_off:
            if snap.get("ok") and snap.get("ac_online") is True:
                self._refresh_telemetry()
                return
            if not cfg.get("dgpu_gate_disclaimer_accepted"):
                reply = QMessageBox.warning(
                    self,
                    DGPU_DISCLAIMER_TITLE,
                    DGPU_DISCLAIMER_TEXT,
                    QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.Cancel,
                    QMessageBox.StandardButton.Cancel,
                )
                if reply != QMessageBox.StandardButton.Yes:
                    self._refresh_telemetry()
                    return
                ipc_client.patch_config({"dgpu_gate_disclaimer_accepted": True})

            prev_mode = str(cfg.get("dgpu_power_mode", DGPU_MODE_OPTIMUS))
            ipc_client.patch_config({"dgpu_power_mode": DGPU_MODE_ECO})
            res = ipc_client.gpu_gate_off(force=False)
            if not res.get("ok"):
                ipc_client.patch_config({"dgpu_power_mode": prev_mode})
                err = str(res.get("error") or "Failed to power off discrete GPU.")
                QMessageBox.warning(self, "dGPU Power Gate", err)
        else:
            ipc_client.patch_config({"dgpu_power_mode": DGPU_MODE_OPTIMUS})
            res = ipc_client.gpu_gate_on()
            if not res.get("ok") and res.get("error"):
                QMessageBox.warning(self, "dGPU Power Gate", str(res["error"]))
        self._refresh_telemetry()

    def _refresh_battery_quick_card(
        self,
        snap: Optional[Dict[str, Any]] = None,
        caps: Optional[Dict[str, Any]] = None,
        cfg: Optional[Dict[str, Any]] = None,
    ) -> None:
        snap_d = snap if isinstance(snap, dict) else self._last_snapshot
        caps_d = caps if isinstance(caps, dict) else self._last_caps
        cfg_d = cfg if isinstance(cfg, dict) else self._config(snap_d)

        bat = snap_d.get("battery") if isinstance(snap_d.get("battery"), dict) else {}
        battery_present = bool(bat.get("present", caps_d.get("battery_present", False)))
        if not battery_present:
            self.battery_quick_card.setVisible(False)
            return
        self.battery_quick_card.setVisible(True)
        try:
            pct = bat.get("capacity")
            if pct is not None:
                pct_int = max(0, min(100, int(pct)))
                self.bat_pct_lbl.setText(f"{pct_int}%")
                self.bat_bar.setValue(pct_int)
            else:
                self.bat_pct_lbl.setText("--%")
                self.bat_bar.setValue(0)
            health_pct = bat.get("health_percent")
            health = f"{float(health_pct):.0f}%" if health_pct is not None else "--"
            self.bat_health_lbl.setText(f"Health {health}")
            cap = bat.get("limit") if bat.get("limit") is not None else cfg_d.get("charge_limit", 80)
            self.bat_cap_lbl.setText(f"Cap: {int(cap)}%")
            topup = bool(bat.get("topup_active", cfg_d.get("charge_topup_active", False)))
            self.btn_bat_topup.setText("Cancel" if topup else "100% Once")
        except Exception:
            self.bat_pct_lbl.setText("--%")

    def _on_bat_topup_clicked(self) -> None:
        cfg = self._config()
        if cfg.get("charge_topup_active"):
            ipc_client.cancel_topup()
        else:
            ipc_client.start_topup()
        self._refresh_telemetry()

    def _refresh_keyboard_quick_card(
        self,
        snap: Optional[Dict[str, Any]] = None,
        caps: Optional[Dict[str, Any]] = None,
        cfg: Optional[Dict[str, Any]] = None,
    ) -> None:
        snap_d = snap if isinstance(snap, dict) else self._last_snapshot
        caps_d = caps if isinstance(caps, dict) else self._last_caps
        cfg_d = cfg if isinstance(cfg, dict) else self._config(snap_d)

        if caps_d and not (caps_d.get("keyboard_detected") or caps_d.get("has_rgb")):
            self.keyboard_quick_card.setVisible(False)
            return
        self.keyboard_quick_card.setVisible(True)

        rgb = snap_d.get("rgb") if isinstance(snap_d.get("rgb"), dict) else {}
        hex_col = str(rgb.get("hex") or effective_rgb_hex(cfg_d))
        raw_bright = rgb.get("pct")
        if raw_bright is None:
            raw_bright = cfg_d.get("brightness_pct") or effective_brightness_pct(cfg_d) or 100
        try:
            bright = max(5, min(100, int(raw_bright)))
        except (TypeError, ValueError):
            bright = 100
        enabled = bool(rgb.get("on")) if "on" in rgb else is_rgb_enabled(cfg_d)

        self.kb_icon_lbl.setPixmap(icons.render_icon_pixmap("keyboard", color=hex_col, size=22))
        self.kb_readout_lbl.setText(f"{hex_col.upper()} · {bright}%")
        self.btn_kb_toggle.blockSignals(True)
        self.btn_kb_toggle.setChecked(enabled)
        self.btn_kb_toggle.setText("ON" if enabled else "OFF")
        self.btn_kb_toggle.blockSignals(False)
        self.kb_brightness_slider.blockSignals(True)
        self.kb_brightness_slider.setValue(bright)
        self.kb_brightness_slider.blockSignals(False)

    def _on_kb_toggle_clicked(self) -> None:
        enabled = self.btn_kb_toggle.isChecked()
        cfg = self._config()
        bright = max(5, int(cfg.get("brightness_pct") or effective_brightness_pct(cfg) or 100))
        hex_col = effective_rgb_hex(cfg)
        ipc_client.patch_config(
            {
                "rgb_enabled": enabled,
                "brightness": pct_to_legacy_brightness(bright) if enabled else 0,
            }
        )
        if enabled:
            ipc_client.set_rgb(hex_col, bright)
        else:
            ipc_client.set_rgb_off()
        self._refresh_telemetry()

    def _on_kb_brightness_changed(self, value: int) -> None:
        val = max(5, min(100, int(value)))
        cfg = self._config()
        hex_col = effective_rgb_hex(cfg)
        ipc_client.patch_config(
            {
                "rgb_enabled": True,
                "brightness_pct": val,
                "brightness": pct_to_legacy_brightness(val),
            }
        )
        ipc_client.set_rgb(hex_col, val)
        self.kb_readout_lbl.setText(f"{hex_col.upper()} · {val}%")

    def _update_power_limits_ui(
        self,
        active_prof_id: Optional[int],
        usable: bool = True,
        dgpu: Optional[Dict[str, Any]] = None,
        cfg: Optional[Dict[str, Any]] = None,
        discovered: Optional[Dict[int, Dict[str, Any]]] = None,
        perf: Optional[Dict[str, Any]] = None,
    ) -> None:
        """Update PowerEnvelopeBarWidget and the always-visible power comparison matrix."""
        if not usable:
            self.power_card.setVisible(False)
            self._battery_notice_row.setVisible(False)
            self.power_battery_notice.setVisible(False)
            self.power_limits_container.setVisible(False)
            self.power_envelope_bar.set_measured(None, None)
            self.power_measured_lbl.setVisible(False)
            self._refresh_live_power_tiles(dgpu, perf, None, None)
            return

        limits = ipc_client.get_power_limits()
        raw_profiles = limits.get("profiles") if limits.get("ok") else None
        prof_list: List[Dict[str, Any]] = [
            r for r in (raw_profiles or []) if isinstance(r, dict) and "id" in r
        ]

        has_any_limit = any(
            r.get(k) is not None
            for r in prof_list
            for k in ("combined_w", "cpu_shared_w", "cpu_sustained_w", "cpu_burst_w", "gpu_fixed_w", "gpu_boost_w")
        )
        if not prof_list or not has_any_limit:
            self.power_card.setVisible(False)
            self._battery_notice_row.setVisible(False)
            self.power_battery_notice.setVisible(False)
            self.power_limits_container.setVisible(False)
            self.power_envelope_bar.set_measured(None, None)
            self.power_measured_lbl.setVisible(False)
            self._refresh_live_power_tiles(dgpu, perf, None, None)
            return

        on_battery = bool(limits.get("on_battery", False))
        self.power_card.setVisible(True)
        self.power_limits_container.setVisible(True)
        self.power_mode_lbl.setText("BAT" if on_battery else "AC")

        # Update PowerEnvelopeBarWidget for active profile
        active_row = next((r for r in prof_list if r.get("id") == active_prof_id), None)
        combined_w: Optional[int] = None
        gated = bool(isinstance(dgpu, dict) and dgpu.get("gated"))
        max_w = max(
            (
                int(
                    r.get("combined_w")
                    or ((r.get("cpu_shared_w") or r.get("cpu_sustained_w") or 0) + (r.get("gpu_fixed_w") or 0))
                )
                for r in prof_list
            ),
            default=120,
        )
        if active_row is not None:
            cpu_solo = int(active_row.get("cpu_sustained_w") or 0)
            cpu_shared = int(active_row.get("cpu_shared_w") or active_row.get("cpu_sustained_w") or 0)
            gpu_w = 0 if gated else int(active_row.get("gpu_fixed_w") or 0)
            bar_cpu_w = cpu_solo if gated else cpu_shared
            combined_w = cpu_solo if gated else int(active_row.get("combined_w") or (cpu_shared + gpu_w))
            accent_hex = PROFILE_ACCENTS.get(active_prof_id, THEME.primary)
            self.power_envelope_bar.set_budget(
                bar_cpu_w,
                gpu_w,
                combined_w,
                max_w=max(1, max_w),
                accent_hex=accent_hex,
                gated=gated,
            )
            # Live measured draw overlays the cap bar at the same scale, and
            # the hero tiles pick up the active profile's caps.
            perf_d = perf if isinstance(perf, dict) else {}
            measured_cpu = perf_d.get("cpu_w")
            measured_gpu = None if gated else perf_d.get("dgpu_w")
            self.power_envelope_bar.set_measured(measured_cpu, measured_gpu)
            self._refresh_live_power_tiles(dgpu, perf, bar_cpu_w, gpu_w)
            if gated:
                self.power_envelope_sub.setText(f"CPU-only {cpu_solo} W · dGPU Off (0 W)")
            else:
                self.power_envelope_sub.setText(
                    f"Shared {cpu_shared} W CPU + {gpu_w} W GPU = {combined_w} W cap (CPU-only {cpu_solo} W)"
                )

        if active_row is None:
            self.power_envelope_bar.set_measured(None, None)
            self._refresh_live_power_tiles(dgpu, perf, None, None)

        self._update_power_measured_row(perf, gated=gated, combined_w=combined_w if active_row is not None else None)
        self._battery_notice_row.setVisible(on_battery)
        self.power_battery_notice.setVisible(on_battery)

        cfg_d = cfg if isinstance(cfg, dict) else self._config()
        disc = discovered if isinstance(discovered, dict) and discovered else self._discovered_profiles()
        if disc:
            enabled_map = enabled_acpi_profiles(disc, cfg_d)
            enabled_ids = tuple(sorted(int(k) for k in enabled_map.keys()))
            filtered_profiles = [r for r in prof_list if int(r["id"]) in enabled_map]
        else:
            disabled_ids = {int(x) for x in (cfg_d.get("disabled_profiles") or []) if not isinstance(x, bool)}
            filtered_profiles = [r for r in prof_list if int(r["id"]) not in disabled_ids]
            enabled_ids = tuple(sorted(int(r["id"]) for r in filtered_profiles))
        structure_key = (
            on_battery,
            gated,
            enabled_ids,
            tuple(
                (
                    r.get("id"),
                    r.get("combined_w"),
                    r.get("cpu_sustained_w"),
                    r.get("cpu_burst_w"),
                    r.get("gpu_fixed_w"),
                    r.get("gpu_boost_w"),
                )
                for r in prof_list
            ),
        )
        if structure_key != self._last_limits_key:
            self._last_limits_key = structure_key
            self._last_matrix_active_key = None
            if filtered_profiles:
                self._rebuild_compare_matrix(filtered_profiles, active_prof_id, gpu_gated=gated)
        else:
            self._style_compare_matrix(active_prof_id)

    def _update_power_measured_row(
        self,
        perf: Optional[Dict[str, Any]],
        gated: bool,
        combined_w: Optional[int] = None,
    ) -> None:
        """Show measured live watts from the gated meter, or hide the row."""
        perf = perf if isinstance(perf, dict) else {}
        cpu_w = perf.get("cpu_w")
        dgpu_w = perf.get("dgpu_w")
        cpu_val: Optional[float] = None
        gpu_val: Optional[float] = None
        bits: List[str] = []
        if cpu_w is not None:
            try:
                cpu_val = float(cpu_w)
                bits.append(f"Pkg {cpu_val:.0f} W")
            except (TypeError, ValueError):
                pass
        if dgpu_w is not None and not gated:
            try:
                gpu_val = float(dgpu_w)
                bits.append(f"dGPU {gpu_val:.0f} W")
            except (TypeError, ValueError):
                pass
        if not bits:
            self.power_measured_lbl.setVisible(False)
            return
        if combined_w and cpu_val is not None and gpu_val is not None:
            bits.append(f"{cpu_val + gpu_val:.0f} W of {combined_w} W")
        stale = bool(perf.get("stale", False))
        self.power_measured_lbl.setText(f"Measured · {' · '.join(bits)}")
        color = THEME.on_surface_muted if stale else THEME.on_surface_variant
        self.power_measured_lbl.setStyleSheet(
            f"color: {color}; font-size: 11px; "
            f"font-family: {THEME.mono_family}; background: transparent;"
        )
        self.power_measured_lbl.setVisible(True)

    def _style_compare_matrix(self, active_prof_id: Optional[int]) -> None:
        """Update active-row highlight in place without rebuilding any widgets."""
        active_key = (active_prof_id, self._accent_hex)
        if active_key == self._last_matrix_active_key:
            return
        self._last_matrix_active_key = active_key
        for pid, cells in self._compare_row_labels.items():
            is_active = pid == active_prof_id
            color = self._accent_hex if is_active else THEME.on_surface_variant
            weight = "700" if is_active else "500"
            for lbl, is_mono in cells:
                if is_mono:
                    lbl.setStyleSheet(
                        f"color: {color}; font-size: 12px; font-weight: {weight}; "
                        f"font-family: {THEME.mono_family}; background: transparent;"
                    )
                else:
                    lbl.setStyleSheet(
                        f"color: {color}; font-size: 12px; font-weight: {weight}; background: transparent;"
                    )

    def _rebuild_compare_matrix(
        self,
        profiles: list,
        active_prof_id: Optional[int],
        *,
        gpu_gated: bool = False,
    ) -> None:
        """Populate the power comparison matrix (only when structure/values change)."""
        self._compare_row_labels = {}
        while self.compare_grid.count():
            item = self.compare_grid.takeAt(0)
            w = item.widget() if item is not None else None
            if w is not None:
                w.hide()
                w.setParent(None)
                w.deleteLater()

        has_combined = any(r.get("combined_w") is not None for r in profiles)
        has_cpu_sustained = any(r.get("cpu_sustained_w") is not None for r in profiles)
        has_cpu_boost = any(r.get("cpu_burst_w") is not None for r in profiles)
        has_gpu_tgp = any(r.get("gpu_fixed_w") is not None for r in profiles)
        has_gpu_boost = any(r.get("gpu_boost_w") is not None for r in profiles)

        headers = ["Profile"]
        if has_combined:
            headers.append("Combined")
        if has_cpu_sustained:
            headers.append("CPU Sustained")
        if has_cpu_boost:
            headers.append("CPU Boost")
        if has_gpu_tgp:
            headers.append("GPU TGP")
        if has_gpu_boost:
            headers.append("GPU Dynamic Boost")

        for col, h_text in enumerate(headers):
            lbl = QLabel(h_text)
            lbl.setStyleSheet(
                f"color: {THEME.on_surface_muted}; font-size: 11px; font-weight: 700; "
                f"background: transparent; padding-bottom: 2px;"
            )
            self.compare_grid.addWidget(lbl, 0, col)

        for row_idx, r in enumerate(profiles, start=1):
            pid = int(r["id"])
            row_cells: List[tuple] = []
            col_idx = 0

            _default_names = {0: "Quiet", 1: "Balanced", 2: "Performance", 3: "Gaming"}
            prof_name = self._profile_base_labels.get(
                pid,
                str(r.get("name") or _default_names.get(pid, f"Profile {pid}")),
            )
            name_lbl = QLabel(prof_name)
            self.compare_grid.addWidget(name_lbl, row_idx, col_idx)
            row_cells.append((name_lbl, False))
            col_idx += 1

            def _add_val(val: Optional[int], gated_off: bool = False, prefix: str = "") -> None:
                nonlocal col_idx
                txt = "Off (0 W)" if gated_off else (f"{prefix}{val} W" if val is not None else "—")
                v_lbl = QLabel(txt)
                self.compare_grid.addWidget(v_lbl, row_idx, col_idx)
                row_cells.append((v_lbl, True))
                col_idx += 1

            if has_combined:
                _add_val(r.get("combined_w"))
            if has_cpu_sustained:
                _add_val(r.get("cpu_sustained_w"))
            if has_cpu_boost:
                _add_val(r.get("cpu_burst_w"))
            if has_gpu_tgp:
                _add_val(r.get("gpu_fixed_w"), gated_off=gpu_gated)
            if has_gpu_boost:
                _add_val(r.get("gpu_boost_w"), gated_off=gpu_gated, prefix="Up to ")

            self._compare_row_labels[pid] = row_cells

        self._style_compare_matrix(active_prof_id)
