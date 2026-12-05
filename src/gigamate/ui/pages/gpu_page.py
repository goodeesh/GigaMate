"""GigaMate Center — Discrete GPU (NVIDIA) sleep-aware tuning.

The GPU tuning interface is organized into two primary cards:

* **Core Clock Tuning (Undervolt & Curve Flattening)**:
  - **V/F curve offset**: slider from 0 to +255 MHz (shifts the entire curve up).
  - **Max boost clock cap**: slider to cap the upper boost limit ("flatten above N MHz")
    preventing instability when running an aggressive undervolt.

* **Memory Clock (VRAM Overclock)**:
  - **Memory V/F offset**: slider from -1000 MHz to +2000 MHz (independent memory
    frequency tuning to increase VRAM bandwidth).

A single **Apply** button at the bottom commits all controls together in one go (one config
write, one helper call). Moving a slider only stages a value — nothing reaches
the hardware until Apply. Reset buttons beside each control take effect
immediately to return that specific control to stock.

This page shows what is *configured and applied*, never live hardware telemetry:
temperature, clocks, power and VRAM are MangoHud's and nvtop's job, and every
NVML read risks resuming a dGPU the kernel has powered down. The applied values
come from the state file the watcher service publishes, so a refresh is a file
read and can never wake the GPU; NVML is touched only for a probe, and only
while the dGPU is already awake.
"""

import queue
import threading
import time
import logging
from typing import Any, Dict, Optional

from PyQt6.QtCore import QSize, Qt, QTimer, pyqtSignal
from PyQt6.QtWidgets import (
    QButtonGroup,
    QComboBox,
    QFrame,
    QHBoxLayout,
    QLabel,
    QMessageBox,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from gigamate.ui import icons, ipc_client
from ..constants import (
    DGPU_DISCLAIMER_TEXT,
    DGPU_DISCLAIMER_TITLE,
    DGPU_MAX_CLOCK_MHZ,
    DGPU_MAX_CLOCK_SPAN,
    DGPU_MAX_OFFSET_MHZ,
    DGPU_MEM_OFFSET_MAX_MHZ,
    DGPU_MEM_OFFSET_MIN_MHZ,
    DGPU_MODE_AUTO,
    DGPU_MODE_ECO,
    DGPU_MODE_OPTIMUS,
    DGPU_TRANSITION_STALE_SEC,
    DGPU_VALID_MODES,
    USBC_DEFAULT_BUFFER_PCT,
    USBC_DISCLAIMER_TEXT,
    USBC_DISCLAIMER_TITLE,
    USBC_MAX_BUFFER_PCT,
    USBC_MIN_BUFFER_PCT,
    USBC_MIN_PD_WATTS,
    UsbcBudgetEnvelope,
    clamp_usbc_split,
    compute_usbc_budget_envelope,
    format_gpu_status_text,
)
from ..flow_layout import FlowContainer
from ..theme import THEME
from ..widgets import (
    LinkPillButton,
    M3Card,
    M3IconHelpButton,
    M3PageHeader,
    M3ResponsiveGrid,
    M3SegmentButton,
    M3SegmentedBar,
    M3Slider,
    M3StatusPill,
    M3Switch,
    UsbcBudgetBarWidget,
    VfCurveWidget,
)

logger = logging.getLogger(__name__)


class GpuPage(QWidget):
    """dGPU undervolt, max-clock and memory-clock controls (apply only awake)."""

    navigate_requested = pyqtSignal(str)
    _POLL_TICKS = 8  # refresh tuning bounds roughly every ~12 s (8 * 1.5 s)
    _CAPS_TTL_SEC = 15.0

    def __init__(self, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self._accent_hex = THEME.primary
        self._woke_from_auto = False
        self._tick_count = 0
        self._last_snapshot: Dict[str, Any] = {}
        self._last_caps: Dict[str, Any] = {}
        self._caps_fetched_at: float = 0.0
        self._cfg: Dict[str, Any] = {}
        self._hw: Dict[str, Any] = {}
        self._observed_ceiling = 0
        self._normal_max = DGPU_MAX_CLOCK_MHZ
        self._normal_min = max(300, DGPU_MAX_CLOCK_MHZ - DGPU_MAX_CLOCK_SPAN)
        # Config values currently mirrored into the widgets. Sliders are only
        # repositioned when this changes (and never mid-drag), so a background
        # refresh never yanks a handle out from under the user.
        self._uv_cfg_key = None
        self._max_cfg_key = None
        self._mem_offset_cfg_key = None
        self._usbc_cfg_key = None
        self._usbc_buf_cfg_key = None
        self._usbc_env: Optional[UsbcBudgetEnvelope] = None
        self._usbc_preview_total_w: int = 100
        self._usbc_preview_mode: bool = False
        self._gpu_awake = False
        self._holders: list[str] = []
        self._gate_supported: Optional[bool] = None
        self._gate_buttons: dict[str, QPushButton] = {}
        self._gate_results: queue.Queue = queue.Queue()
        self._gate_busy = False
        self._controls_enabled: bool = False
        self._mem_controls_enabled: bool = False
        self._is_gated: bool = False
        self._gate_timer = QTimer(self)
        self._gate_timer.setInterval(100)
        self._gate_timer.timeout.connect(self._collect_gate_result)
        self._usbc_save_timer = QTimer(self)
        self._usbc_save_timer.setSingleShot(True)
        self._usbc_save_timer.setInterval(300)
        self._usbc_save_timer.timeout.connect(self._commit_usbc_settings)

        # Prime cached snapshot/capabilities before building UI so cards have
        # initial state without touching hardware directly.
        self._fetch_capabilities(force=True)
        self._fetch_snapshot()
        self._init_ui()

        self.timer = QTimer(self)
        self.timer.timeout.connect(self._on_tick)
        self.timer.start(1500)

    # ── IPC state helpers ──
    def _fetch_snapshot(self) -> Dict[str, Any]:
        try:
            snap = ipc_client.snapshot()
        except Exception:  # noqa: BLE001
            snap = {}
        if isinstance(snap, dict) and snap.get("ok"):
            self._last_snapshot = snap
            cfg = snap.get("config")
            if isinstance(cfg, dict):
                self._cfg = cfg
            dgpu = snap.get("dgpu")
            if isinstance(dgpu, dict):
                tuning = dgpu.get("tuning")
                self._hw = tuning if isinstance(tuning, dict) else {}
            else:
                self._hw = {}
            return snap
        return self._last_snapshot

    def _fetch_capabilities(self, force: bool = False) -> Dict[str, Any]:
        now = time.monotonic()
        if (
            not force
            and self._last_caps
            and (now - self._caps_fetched_at) < self._CAPS_TTL_SEC
        ):
            return self._last_caps
        try:
            caps = ipc_client.get_capabilities()
        except Exception:  # noqa: BLE001
            caps = {}
        if isinstance(caps, dict) and caps.get("ok"):
            self._last_caps = caps
            self._caps_fetched_at = now
        return self._last_caps

    def _get_config(self) -> Dict[str, Any]:
        if isinstance(self._cfg, dict) and self._cfg:
            return self._cfg
        try:
            res = ipc_client.get_config()
        except Exception:  # noqa: BLE001
            res = {}
        if isinstance(res, dict) and res.get("ok") and isinstance(res.get("config"), dict):
            self._cfg = res["config"]
        return self._cfg

    def _patch_config(self, patch: Dict[str, Any]) -> Dict[str, Any]:
        try:
            res = ipc_client.patch_config(patch)
        except Exception as exc:  # noqa: BLE001
            return {"ok": False, "error": str(exc)}
        if isinstance(res, dict) and res.get("ok"):
            self._cfg = {**self._cfg, **patch}
        return res if isinstance(res, dict) else {"ok": False, "error": "invalid_response"}

    def _gpu_info(self) -> Dict[str, Any]:
        snap = self._last_snapshot if isinstance(self._last_snapshot, dict) else {}
        caps = self._last_caps if isinstance(self._last_caps, dict) else {}
        dgpu = snap.get("dgpu") if isinstance(snap.get("dgpu"), dict) else {}
        tuning = dgpu.get("tuning") if isinstance(dgpu.get("tuning"), dict) else {}
        policy = dgpu.get("policy") if isinstance(dgpu.get("policy"), dict) else {}
        transition = dgpu.get("transition") if isinstance(dgpu.get("transition"), dict) else {}

        present = bool(dgpu.get("present", caps.get("has_dgpu", False)))
        vendor = str(caps.get("gpu_vendor") or ("nvidia" if present else "")).lower()
        gated = bool(dgpu.get("gated", False))
        rstatus = dgpu.get("runtime_status")
        if gated:
            status = "gated_off"
        elif isinstance(rstatus, str) and rstatus:
            status = rstatus
        else:
            status = "unknown"
        power_state = tuning.get("power_state")
        if not isinstance(power_state, str):
            power_state = None
        bdf = str(dgpu.get("bdf") or "")
        wedged = bool(policy.get("last_reason") == "gpu_wedged")
        transition_running = bool(
            snap.get("transition_running")
            or dgpu.get("transition_running")
            or transition.get("running")
        )
        ac_online = snap.get("ac_online")
        if not isinstance(ac_online, bool):
            bat = snap.get("battery") if isinstance(snap.get("battery"), dict) else {}
            ac_online = bat.get("ac_online") if isinstance(bat.get("ac_online"), bool) else True

        return {
            "present": present,
            "vendor": vendor,
            "gated": gated,
            "status": status,
            "power_state": power_state,
            "bdf": bdf,
            "wedged": wedged,
            "policy": policy,
            "transition": transition,
            "transition_running": transition_running,
            "tuning": tuning,
            "ac_online": ac_online,
            "displays": dgpu.get("displays") if isinstance(dgpu.get("displays"), list) else [],
        }

    # ── lifecycle ──
    def reload_from_config(self) -> None:
        """Re-mirror config and live daemon snapshot into the controls."""
        self._uv_cfg_key = None
        self._max_cfg_key = None
        self._mem_offset_cfg_key = None
        self._usbc_cfg_key = None
        self._usbc_buf_cfg_key = None
        self._gate_supported = None
        self._fetch_capabilities(force=True)
        self._read_published()
        self._refresh(recheck_gate=True)
        QTimer.singleShot(0, self._refresh_acpi_pg00_warning)

    def _refresh_acpi_pg00_warning(self) -> None:
        """Show clickable warning banner when BIOS PG00._ON AE_AML_LOOP_TIMEOUT is detected."""
        btn = getattr(self, "acpi_pg00_warn_btn", None)
        if btn is None:
            return
        try:
            res = ipc_client.repair_acpi_pg00_status()
        except Exception:
            btn.setVisible(False)
            return
        affected = bool(isinstance(res, dict) and res.get("affected"))
        patched = bool(isinstance(res, dict) and res.get("patched"))
        staged_this_boot = bool(isinstance(res, dict) and res.get("staged_this_boot"))
        btn.setVisible(affected and not patched and not staged_this_boot)

    def _read_published(self, force_probe: bool = False) -> None:
        """Refresh the cached daemon snapshot and recompute tuning bounds."""
        _ = force_probe
        self._fetch_snapshot()
        self._recompute_normal_max()

    def _recompute_normal_max(self, force: bool = False) -> None:
        """Track the highest reported GPU max clock; stock is the slider maximum."""
        _ = force
        prev_range = (self._normal_min, self._normal_max)
        ceiling = (
            self._hw.get("gpu_max_clock_mhz")
            or self._hw.get("max_clock_mhz")
            or 0
        )
        try:
            ceiling_int = int(ceiling)
        except (TypeError, ValueError):
            ceiling_int = 0
        if ceiling_int > 0:
            self._observed_ceiling = max(self._observed_ceiling, ceiling_int)
        if self._observed_ceiling <= 0:
            self._observed_ceiling = 3000  # sensible fallback if unreadable
        # Stock (unlocked) is the far end of the slider; caps occupy the
        # range below the observed ceiling. Saved caps above it still widen
        # the effective maximum in `_read_published`.
        new_max = self._observed_ceiling
        new_min = max(300, self._observed_ceiling - DGPU_MAX_CLOCK_SPAN)
        if (new_min, new_max) == prev_range:
            return
        if hasattr(self, "max_slider") and self.max_slider.isSliderDown():
            # A probe that changes the observed ceiling mid-drag must not
            # move the handle or commit the range; the next tick applies it
            # on release.
            return
        self._normal_min, self._normal_max = new_min, new_max
        if hasattr(self, "max_slider"):
            # Saved caps above the new ceiling still widen the effective
            # maximum in `_read_published`.
            self.max_slider.setRange(new_min, new_max)
            self._max_cfg_key = None

    def _mem_offset(self) -> int:
        """The memory-clock V/F offset (signed MHz) the slider points at."""
        return int(self.mem_slider.value())

    def _on_tick(self) -> None:
        if not self.isVisible():
            return
        self._fetch_snapshot()
        if self._gpu_info().get("transition_running"):
            self._sync_power_gate_card(recheck_supported=False)
            return
        self._tick_count += 1
        if self._tick_count % self._POLL_TICKS == 0:
            self._recompute_normal_max()
        self._refresh(fetch=False)

    def set_accent(self, accent_hex: str) -> None:
        self._accent_hex = accent_hex
        self._update_vf_curve()
        if hasattr(self, "apply_bar"):
            self._update_apply_bar_style(dirty=bool(self._staged_controls()) and not self._is_gated)
        if hasattr(self, "usbc_budget_card"):
            self._sync_usbc_budget_card()

    def _update_vf_curve(self) -> None:
        if not hasattr(self, "vf_curve"):
            return
        max_clk = (
            self.max_slider.value()
            if self.max_slider.value() < self._observed_ceiling
            else None
        )
        self.vf_curve.set_curve(
            self.uv_slider.value(),
            max_clk,
            self._observed_ceiling,
            self._accent_hex,
        )

    # ── UI ──
    def _init_ui(self) -> None:
        layout = QVBoxLayout(self)
        layout.setContentsMargins(24, 16, 24, 16)
        layout.setSpacing(12)

        header = M3PageHeader(
            "CPU & GPU",
            "CPU power limits, efficiency cores, power gate & NVIDIA V/F tuning",
        )
        pills_box = QWidget()
        pills_row = QHBoxLayout(pills_box)
        pills_row.setContentsMargins(0, 0, 0, 0)
        pills_row.setSpacing(8)
        self.auto_gate_link_pill = LinkPillButton("Battery Auto-Gate: OFF ↗", "automation:dgpu_gate")
        self.auto_gate_link_pill.navigate_requested.connect(self.navigate_requested.emit)
        self.boot_apply_link_pill = LinkPillButton("Boot Apply: ON ↗", "automation:boot_apply")
        self.boot_apply_link_pill.navigate_requested.connect(self.navigate_requested.emit)
        pills_row.addWidget(self.auto_gate_link_pill)
        pills_row.addWidget(self.boot_apply_link_pill)
        header.set_trailing_widget(pills_box)
        layout.addWidget(header)

        layout.addWidget(self._build_cpu_power_card())
        layout.addWidget(self._build_power_gate_card())
        layout.addWidget(self._build_usbc_budget_card())
        layout.addWidget(self._build_core_clock_card())
        layout.addWidget(self._build_apply_bar())
        layout.addStretch()

    def _build_cpu_power_card(self) -> M3Card:
        card = M3Card()
        self.cpu_power_card = card
        box = QVBoxLayout(card)
        box.setContentsMargins(18, 16, 18, 16)
        box.setSpacing(10)

        hdr = QHBoxLayout()
        hdr.setSpacing(8)
        cpu_icon = QLabel()
        cpu_icon.setFixedSize(18, 18)
        cpu_icon.setPixmap(icons.render_icon_pixmap("bolt", color=THEME.primary, size=18))
        cpu_icon.setStyleSheet("background: transparent;")
        hdr.addWidget(cpu_icon)
        cpu_title = QLabel("CPU POWER & EFFICIENCY")
        cpu_title.setProperty("class", "SectionLabel")
        hdr.addWidget(cpu_title)
        hdr.addStretch()
        box.addLayout(hdr)

        cpu_sub = QLabel("Per-profile wattage caps and hybrid efficiency-core preference")
        cpu_sub.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_caption}px; background: transparent;"
        )
        box.addWidget(cpu_sub)
        self._cpu_syncing = False
        self._cpu_power_dirty = False
        self._cpu_apply_error = False
        self._cpu_ppt_min_w = 5
        self._cpu_ppt_max_w = 80
        self._cpu_profiles_list: list[tuple[int, str]] = [
            (0, "Quiet"),
            (1, "Balanced"),
            (2, "Performance"),
            (3, "Gaming"),
        ]

        # ── CPU Power Limits section ──
        self.cpu_ppt_section = QWidget()
        ppt_lay = QVBoxLayout(self.cpu_ppt_section)
        ppt_lay.setContentsMargins(0, 0, 0, 0)
        ppt_lay.setSpacing(10)

        top_row = QHBoxLayout()
        top_row.setSpacing(10)
        prof_lbl = QLabel("Profile")
        prof_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_body}px; font-weight: 600; background: transparent;"
        )
        top_row.addWidget(prof_lbl)
        self.cpu_profile_combo = QComboBox()
        for pid, pname in self._cpu_profiles_list:
            self.cpu_profile_combo.addItem(pname, pid)
        self.cpu_profile_combo.currentIndexChanged.connect(self._on_cpu_profile_selected)
        top_row.addWidget(self.cpu_profile_combo)
        top_row.addStretch()

        enable_lbl = QLabel("Custom Power Cap")
        enable_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_body}px; font-weight: 600; background: transparent;"
        )
        top_row.addWidget(enable_lbl)
        self.cpu_ppt_enable_switch = M3Switch()
        self.cpu_ppt_enable_switch.toggled.connect(self._on_cpu_power_edited)
        top_row.addWidget(self.cpu_ppt_enable_switch)
        ppt_lay.addLayout(top_row)

        # Unified slider
        self.cpu_unified_row = QWidget()
        u_lay = QHBoxLayout(self.cpu_unified_row)
        u_lay.setContentsMargins(0, 0, 0, 0)
        u_lay.setSpacing(10)
        u_lbl = QLabel("CPU Power Cap (W)")
        u_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_body}px; background: transparent;"
        )
        u_lay.addWidget(u_lbl)
        self.cpu_unified_slider = M3Slider(Qt.Orientation.Horizontal)
        self.cpu_unified_slider.setRange(5, 80)
        self.cpu_unified_slider.setValue(35)
        self.cpu_unified_slider.valueChanged.connect(
            lambda v: self.cpu_unified_val_lbl.setText(f"{v} W")
        )
        self.cpu_unified_slider.valueChanged.connect(self._on_cpu_unified_changed)
        self.cpu_unified_slider.valueChanged.connect(self._on_cpu_power_edited)
        u_lay.addWidget(self.cpu_unified_slider, 1)
        self.cpu_unified_val_lbl = QLabel("35 W")
        self.cpu_unified_val_lbl.setMinimumWidth(48)
        self.cpu_unified_val_lbl.setAlignment(Qt.AlignmentFlag.AlignRight | Qt.AlignmentFlag.AlignVCenter)
        self.cpu_unified_val_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_body}px; font-weight: 700; background: transparent;"
        )
        u_lay.addWidget(self.cpu_unified_val_lbl)
        ppt_lay.addWidget(self.cpu_unified_row)

        # Advanced toggle
        adv_row = QHBoxLayout()
        adv_lbl = QLabel("Advanced (STAPM / Slow PPT / Fast PPT)")
        adv_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_caption}px; font-weight: 600; background: transparent;"
        )
        adv_row.addWidget(adv_lbl)
        adv_row.addStretch()
        self.cpu_adv_switch = M3Switch()
        self.cpu_adv_switch.toggled.connect(self._on_cpu_adv_toggled)
        adv_row.addWidget(self.cpu_adv_switch)
        ppt_lay.addLayout(adv_row)

        # 3 Advanced sliders
        self.cpu_adv_container = QWidget()
        adv_lay = QVBoxLayout(self.cpu_adv_container)
        adv_lay.setContentsMargins(0, 0, 0, 0)
        adv_lay.setSpacing(6)

        def _make_ppt_row(label: str, default_w: int):
            row = QHBoxLayout()
            row.setSpacing(10)
            lbl = QLabel(label)
            lbl.setMinimumWidth(110)
            lbl.setStyleSheet(
                f"color: {THEME.on_surface_muted}; font-size: {THEME.text_caption}px; background: transparent;"
            )
            row.addWidget(lbl)
            slider = M3Slider(Qt.Orientation.Horizontal)
            slider.setRange(5, 80)
            slider.setValue(default_w)
            val_lbl = QLabel(f"{default_w} W")
            val_lbl.setMinimumWidth(48)
            val_lbl.setAlignment(Qt.AlignmentFlag.AlignRight | Qt.AlignmentFlag.AlignVCenter)
            val_lbl.setStyleSheet(
                f"color: {THEME.on_surface}; font-size: {THEME.text_caption}px; font-weight: 700; background: transparent;"
            )
            slider.valueChanged.connect(lambda v, out=val_lbl: out.setText(f"{v} W"))
            slider.valueChanged.connect(self._on_cpu_power_edited)
            row.addWidget(slider, 1)
            row.addWidget(val_lbl)
            adv_lay.addLayout(row)
            return slider, val_lbl

        self.cpu_stapm_slider, self.cpu_stapm_val_lbl = _make_ppt_row("STAPM (Sustained)", 35)
        self.cpu_slow_slider, self.cpu_slow_val_lbl = _make_ppt_row("Slow PPT", 45)
        self.cpu_fast_slider, self.cpu_fast_val_lbl = _make_ppt_row("Fast PPT (Boost)", 55)
        self.cpu_adv_container.setVisible(False)
        ppt_lay.addWidget(self.cpu_adv_container)

        self.cpu_usbc_clamp_lbl = QLabel("")
        self.cpu_usbc_clamp_lbl.setStyleSheet(
            f"color: {THEME.warning}; font-size: {THEME.text_caption}px; background: transparent;"
        )
        self.cpu_usbc_clamp_lbl.setVisible(False)
        ppt_lay.addWidget(self.cpu_usbc_clamp_lbl)

        # Staged edits: moving a slider only stages a value. Apply commits the
        # whole CPU power form, Discard reloads the saved profile. This also
        # keeps the periodic refresh from overwriting a slider mid-drag.
        cpu_apply_row = QHBoxLayout()
        cpu_apply_row.setSpacing(10)
        self.cpu_apply_btn = QPushButton("Apply")
        self.cpu_apply_btn.setProperty("class", "PrimaryButton")
        self.cpu_apply_btn.setMinimumHeight(36)
        self.cpu_apply_btn.setIcon(icons.make_icon("check", color=THEME.on_accent_cta, size=16))
        self.cpu_apply_btn.setIconSize(QSize(16, 16))
        self.cpu_apply_btn.setToolTip("Apply these CPU power limits to the selected profile")
        self.cpu_apply_btn.setEnabled(False)
        self.cpu_apply_btn.clicked.connect(self._apply_cpu_power)
        cpu_apply_row.addWidget(self.cpu_apply_btn)

        self.cpu_discard_btn = QPushButton("Discard")
        self.cpu_discard_btn.setProperty("class", "OutlinedButton")
        self.cpu_discard_btn.setMinimumHeight(36)
        self.cpu_discard_btn.setToolTip("Reload the saved CPU power limits for this profile")
        self.cpu_discard_btn.setVisible(False)
        self.cpu_discard_btn.clicked.connect(self._discard_cpu_power)
        cpu_apply_row.addWidget(self.cpu_discard_btn)

        self.cpu_apply_hint_lbl = QLabel("Changes apply only when you press Apply.")
        self.cpu_apply_hint_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_overline}px; "
            f"font-weight: 500; background: transparent;"
        )
        self.cpu_apply_hint_lbl.setWordWrap(True)
        cpu_apply_row.addWidget(self.cpu_apply_hint_lbl, 1)
        ppt_lay.addLayout(cpu_apply_row)

        box.addWidget(self.cpu_ppt_section)

        # ── Efficiency Cores section ──
        self.cpu_ecores_section = QWidget()
        ec_lay = QHBoxLayout(self.cpu_ecores_section)
        ec_lay.setContentsMargins(0, 6, 0, 0)
        ec_lay.setSpacing(10)
        ec_lbl = QLabel("Prefer Efficiency Cores")
        ec_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_body}px; font-weight: 600; background: transparent;"
        )
        ec_lay.addWidget(ec_lbl)
        self.cpu_ecores_badge = M3StatusPill("", tone="neutral")
        ec_lay.addWidget(self.cpu_ecores_badge)
        ec_lay.addStretch()
        self.cpu_ecores_switch = M3Switch()
        self.cpu_ecores_switch.toggled.connect(self._on_cpu_ecores_toggled)
        ec_lay.addWidget(self.cpu_ecores_switch)
        box.addWidget(self.cpu_ecores_section)

        card.setVisible(False)
        return card

    def _selected_cpu_profile_id(self) -> int:
        data = self.cpu_profile_combo.currentData()
        return int(data) if data is not None else 0

    def _on_cpu_profile_selected(self, _idx: int) -> None:
        if not self._cpu_syncing:
            self._sync_cpu_power_card()

    def _on_cpu_adv_toggled(self, checked: bool) -> None:
        self.cpu_adv_container.setVisible(bool(checked))
        self.cpu_unified_row.setVisible(not bool(checked))
        if not self._cpu_syncing:
            if not checked:
                # Switching to unified mode starts from the sustained limit,
                # preserving the hidden advanced ladder for a toggle back.
                stapm_w = int(self.cpu_stapm_slider.value())
                if self.cpu_unified_slider.value() != stapm_w:
                    self.cpu_unified_slider.blockSignals(True)
                    self.cpu_unified_slider.setValue(stapm_w)
                    self.cpu_unified_slider.blockSignals(False)
                self.cpu_unified_val_lbl.setText(f"{stapm_w} W")
            self._on_cpu_power_edited()

    def _cpu_power_settings(self) -> Dict[str, Any]:
        enabled = bool(self.cpu_ppt_enable_switch.isChecked())
        advanced = bool(self.cpu_adv_switch.isChecked())
        unified_w = int(self.cpu_unified_slider.value())
        stapm_w = int(self.cpu_stapm_slider.value())
        slow_w = int(self.cpu_slow_slider.value())
        fast_w = int(self.cpu_fast_slider.value())
        if advanced:
            # The SMU expects Fast >= Slow >= STAPM. Clamp the ladder before
            # saving so every intermediate write is valid.
            slow_w = max(slow_w, stapm_w)
            fast_w = max(fast_w, slow_w)
        else:
            stapm_w = slow_w = fast_w = unified_w
        return {
            "enabled": enabled,
            "unified_w": unified_w,
            "advanced": advanced,
            "stapm_w": stapm_w,
            "slow_ppt_w": slow_w,
            "fast_ppt_w": fast_w,
        }

    def _on_cpu_unified_changed(self, value: int) -> None:
        if self._cpu_syncing or self.cpu_adv_switch.isChecked():
            return
        # The advanced sliders are hidden in unified mode; keep them primed
        # from the current cap so toggling Advanced starts from this value.
        self.cpu_stapm_val_lbl.setText(f"{value} W")
        self.cpu_slow_val_lbl.setText(f"{value} W")
        self.cpu_fast_val_lbl.setText(f"{value} W")
        for slider in (
            self.cpu_stapm_slider,
            self.cpu_slow_slider,
            self.cpu_fast_slider,
        ):
            if slider.value() != value:
                slider.blockSignals(True)
                slider.setValue(value)
                slider.blockSignals(False)

    def _on_cpu_power_edited(self, *_args: Any) -> None:
        if self._cpu_syncing:
            return
        enabled = bool(self.cpu_ppt_enable_switch.isChecked())
        advanced = bool(self.cpu_adv_switch.isChecked())
        self.cpu_unified_slider.setEnabled(enabled)
        self.cpu_adv_switch.setEnabled(enabled)
        self.cpu_stapm_slider.setEnabled(enabled)
        self.cpu_slow_slider.setEnabled(enabled)
        self.cpu_fast_slider.setEnabled(enabled)

        if advanced:
            # Write corrected ladder values back so the form never shows an
            # invalid order, even before Apply is pressed.
            settings = self._cpu_power_settings()
            slow_w = int(settings["slow_ppt_w"])
            fast_w = int(settings["fast_ppt_w"])
            if slow_w != self.cpu_slow_slider.value():
                self.cpu_slow_slider.setValue(slow_w)
            if fast_w != self.cpu_fast_slider.value():
                self.cpu_fast_slider.setValue(fast_w)

        self._set_cpu_power_dirty(True)

    def _set_cpu_power_dirty(
        self,
        dirty: bool,
        message: str | None = None,
        error: bool = False,
    ) -> None:
        if (
            self._cpu_power_dirty == bool(dirty)
            and message is None
            and not error
            and not self._cpu_apply_error
        ):
            return
        self._cpu_power_dirty = bool(dirty)
        self._cpu_apply_error = bool(error)
        self.cpu_profile_combo.setEnabled(not dirty)
        self.cpu_profile_combo.setToolTip(
            "Apply or Discard changes before switching profiles." if dirty else ""
        )
        self._update_cpu_apply_bar(bool(dirty), message=message, error=error)

    def _update_cpu_apply_bar(
        self,
        dirty: bool,
        message: str | None = None,
        error: bool = False,
    ) -> None:
        if not hasattr(self, "cpu_apply_btn"):
            return
        self.cpu_apply_btn.setEnabled(dirty)
        self.cpu_discard_btn.setVisible(dirty)
        if error:
            color = THEME.error
        elif dirty:
            color = THEME.warning
        else:
            color = THEME.on_surface_variant
        weight = 600 if (dirty or error) else 500
        self.cpu_apply_hint_lbl.setStyleSheet(
            f"color: {color}; font-size: {THEME.text_overline}px; "
            f"font-weight: {weight}; background: transparent;"
        )
        if message is None:
            if dirty:
                name = self.cpu_profile_combo.currentText() or "this profile"
                message = (
                    f"Unapplied CPU power changes for {name}. "
                    "Apply or Discard to switch profiles."
                )
            else:
                message = "Changes apply only when you press Apply."
        self.cpu_apply_hint_lbl.setText(message)

    def _apply_cpu_power(self) -> None:
        if self._cpu_syncing or not self._cpu_power_dirty:
            return
        pid = self._selected_cpu_profile_id()
        settings = self._cpu_power_settings()
        try:
            res = ipc_client.set_cpu_power_profile(pid, settings)
        except Exception as exc:  # noqa: BLE001
            self._set_cpu_power_dirty(
                True,
                f"Could not save CPU power settings: {exc}",
                error=True,
            )
            return
        if not isinstance(res, dict) or not res.get("ok"):
            err = res.get("error") if isinstance(res, dict) else "no response"
            self._set_cpu_power_dirty(
                True,
                f"Could not save CPU power settings: {err}",
                error=True,
            )
            return

        profiles = dict(self._cfg.get("cpu_power_profiles") or {})
        profiles[str(pid)] = settings
        self._cfg = {**self._cfg, "cpu_power_profiles": profiles}
        self._set_cpu_power_dirty(False)
        self._sync_cpu_power_card()

    def _discard_cpu_power(self) -> None:
        if self._cpu_syncing:
            return
        self._set_cpu_power_dirty(False)
        self._sync_cpu_power_card()

    def _on_cpu_ecores_toggled(self, checked: bool) -> None:
        if self._cpu_syncing:
            return
        try:
            ipc_client.set_cpu_ecores(manual=bool(checked))
        except Exception:  # noqa: BLE001
            pass
        self._cfg = {**self._cfg, "prefer_ecores_manual": bool(checked)}

    def _sync_cpu_power_card(self) -> None:
        if not hasattr(self, "cpu_power_card"):
            return
        caps = self._last_caps if isinstance(self._last_caps, dict) else {}
        snap = self._last_snapshot if isinstance(self._last_snapshot, dict) else {}
        cpu_snap = snap.get("cpu_power") if isinstance(snap.get("cpu_power"), dict) else {}
        cfg = self._get_config()

        ppt_ok = bool(caps.get("cpu_ppt_supported", False))
        hybrid_ok = bool(caps.get("hybrid_cpu_supported", False) or cpu_snap.get("hybrid_supported", False))
        self.cpu_power_card.setVisible(ppt_ok or hybrid_ok)
        self.cpu_ppt_section.setVisible(ppt_ok)
        self.cpu_ecores_section.setVisible(hybrid_ok)

        self._cpu_syncing = True
        try:
            if ppt_ok:
                min_w = int(caps.get("cpu_ppt_min_w") or 5)
                max_w = int(caps.get("cpu_ppt_max_w") or 80)
                if (min_w, max_w) != (self._cpu_ppt_min_w, self._cpu_ppt_max_w):
                    self._cpu_ppt_min_w, self._cpu_ppt_max_w = min_w, max_w
                    for sl in (
                        self.cpu_unified_slider,
                        self.cpu_stapm_slider,
                        self.cpu_slow_slider,
                        self.cpu_fast_slider,
                    ):
                        sl.setRange(min_w, max_w)

                # Sync profile combo items from discovered profiles (excluding deactivated ones)
                disabled_ids = {
                    int(x)
                    for x in (cfg.get("disabled_profiles") or [])
                    if not isinstance(x, bool)
                }
                acpi_profs = caps.get("acpi_profiles")
                if isinstance(acpi_profs, list) and acpi_profs:
                    all_list = [
                        (int(p.get("id", i)), str(p.get("name") or p.get("label") or f"Profile {i}"))
                        for i, p in enumerate(acpi_profs)
                        if isinstance(p, dict)
                    ]
                else:
                    all_list = [
                        (0, "Quiet"),
                        (1, "Balanced"),
                        (2, "Performance"),
                        (3, "Gaming"),
                    ]
                new_list = [(pid, pname) for pid, pname in all_list if pid not in disabled_ids] or all_list
                if not self._cpu_power_dirty and new_list != self._cpu_profiles_list:
                    cur_pid = self._selected_cpu_profile_id()
                    self._cpu_profiles_list = new_list
                    self.cpu_profile_combo.clear()
                    for pid, pname in new_list:
                        self.cpu_profile_combo.addItem(pname, pid)
                    idx = self.cpu_profile_combo.findData(cur_pid)
                    if idx >= 0:
                        self.cpu_profile_combo.setCurrentIndex(idx)

                # Never overwrite controls while the user has unapplied edits;
                # the periodic refresh would make sliders jump mid-drag.
                if not self._cpu_power_dirty:
                    pid = self._selected_cpu_profile_id()
                    profiles_cfg = cfg.get("cpu_power_profiles")
                    entry = profiles_cfg.get(str(pid), {}) if isinstance(profiles_cfg, dict) else {}
                    if not isinstance(entry, dict):
                        entry = {}

                    enabled = bool(entry.get("enabled", False))
                    advanced = bool(entry.get("advanced", False))
                    unified_w = max(min_w, min(max_w, int(entry.get("unified_w", 35))))
                    if advanced:
                        stapm_w = max(min_w, min(max_w, int(entry.get("stapm_w", 35))))
                        slow_w = max(min_w, min(max_w, int(entry.get("slow_ppt_w", 45))))
                        fast_w = max(min_w, min(max_w, int(entry.get("fast_ppt_w", 55))))
                    else:
                        # Hidden while unified mode is active; prime for a safe Advanced toggle.
                        stapm_w = slow_w = fast_w = unified_w

                    self.cpu_ppt_enable_switch.setChecked(enabled)
                    self.cpu_adv_switch.setChecked(advanced)
                    self.cpu_adv_container.setVisible(advanced)
                    self.cpu_unified_row.setVisible(not advanced)
                    self.cpu_unified_slider.setValue(unified_w)
                    self.cpu_unified_val_lbl.setText(f"{unified_w} W")
                    self.cpu_stapm_slider.setValue(stapm_w)
                    self.cpu_stapm_val_lbl.setText(f"{stapm_w} W")
                    self.cpu_slow_slider.setValue(slow_w)
                    self.cpu_slow_val_lbl.setText(f"{slow_w} W")
                    self.cpu_fast_slider.setValue(fast_w)
                    self.cpu_fast_val_lbl.setText(f"{fast_w} W")

                    for w in (
                        self.cpu_unified_slider,
                        self.cpu_adv_switch,
                        self.cpu_stapm_slider,
                        self.cpu_slow_slider,
                        self.cpu_fast_slider,
                    ):
                        w.setEnabled(enabled)

                clamped_w = cpu_snap.get("usbc_clamped_w")
                if clamped_w is not None:
                    self.cpu_usbc_clamp_lbl.setText(
                        f"USB-C PD budget active: CPU power clamped to ≤ {clamped_w} W"
                    )
                    self.cpu_usbc_clamp_lbl.setVisible(True)
                else:
                    self.cpu_usbc_clamp_lbl.setVisible(False)

            if hybrid_ok:
                label = str(
                    caps.get("hybrid_cpu_label")
                    or cpu_snap.get("hybrid_label")
                    or "Hybrid Efficiency Cores"
                )
                self.cpu_ecores_badge.setText(label)
                manual = bool(cfg.get("prefer_ecores_manual", cpu_snap.get("prefer_ecores_manual", False)))
                self.cpu_ecores_switch.setChecked(manual)
        finally:
            self._cpu_syncing = False

    def _build_power_gate_card(self) -> M3Card:
        self.power_gate_card = M3Card()
        box = QVBoxLayout(self.power_gate_card)
        box.setContentsMargins(18, 16, 18, 16)
        box.setSpacing(10)

        hdr = QHBoxLayout()
        hdr.setSpacing(8)
        self._gpu_icon_lbl = QLabel()
        self._gpu_icon_lbl.setFixedSize(18, 18)
        self._gpu_icon_lbl.setPixmap(icons.render_icon_pixmap("gpu", color=THEME.primary, size=18))
        self._gpu_icon_lbl.setStyleSheet("background: transparent;")
        hdr.addWidget(self._gpu_icon_lbl)

        t = QLabel("DISCRETE GPU")
        t.setProperty("class", "SectionLabel")
        hdr.addWidget(t)

        self.gpu_state_lbl = QLabel("—")
        self.gpu_state_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_card_title}px; font-weight: 700; background: transparent;"
        )
        hdr.addWidget(self.gpu_state_lbl)

        self.gpu_meta_lbl = M3StatusPill("", tone="neutral")
        self.gpu_meta_lbl.setVisible(False)
        hdr.addWidget(self.gpu_meta_lbl)

        self.gate_exp_badge = M3StatusPill("Auto-discovered ACPI", tone="warning")
        self.gate_exp_badge.setToolTip(
            "Hardware rail gating is firmware-dependent (verified on Gigabyte AERO X16 1VH). "
            "Optimus is the safe default; reboot recovers if wake ever fails."
        )
        self.gate_exp_badge.setVisible(False)
        hdr.addWidget(self.gate_exp_badge)

        hdr.addStretch()
        self.gate_rail_pill = M3StatusPill("", tone="neutral")
        hdr.addWidget(self.gate_rail_pill)
        box.addLayout(hdr)

        self.gpu_holders_lbl = QLabel("")
        self.gpu_holders_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_overline}px; background: transparent;"
        )
        self.gpu_holders_lbl.setWordWrap(True)
        self.gpu_holders_lbl.setVisible(False)
        box.addWidget(self.gpu_holders_lbl)

        self.gate_bar = M3SegmentedBar()
        self.gate_btn_group = QButtonGroup(self)
        self.gate_btn_group.setExclusive(True)
        for mode_key, label, tip in (
            ("optimus", "dGPU On · Optimus", "Default: kernel RTD3 runtime PM manages D3cold"),
            ("eco", "dGPU Off · Battery Only (~0 W)", "Prompt & close GPU apps if needed, then cut power rail until switched back"),
        ):
            btn = self.gate_bar.add_segment(label, tooltip=tip, checkable=True, min_height=38)
            btn.clicked.connect(lambda _checked=False, m=mode_key: self._on_gate_mode_clicked(m))
            self.gate_btn_group.addButton(btn)
            self._gate_buttons[mode_key] = btn
        box.addWidget(self.gate_bar)

        self.gate_info_lbl = QLabel(
            "Optimus: runtime D3cold  ·  Battery Only: rail off (~0 W); saved tuning re-applies on wake"
        )
        self.gate_info_lbl.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_overline}px; background: transparent;"
        )
        self.gate_info_lbl.setWordWrap(True)
        box.addWidget(self.gate_info_lbl)

        self.gate_status_lbl = QLabel("")
        self.gate_status_lbl.setStyleSheet(
            f"color: {THEME.success}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
        )
        self.gate_status_lbl.setWordWrap(True)
        box.addWidget(self.gate_status_lbl)

        self.acpi_pg00_warn_btn = QPushButton(
            "BIOS ACPI timeout detected (PG00._ON) — may wedge dGPU on warm reboot. "
            "Open Background Daemon & Driver to fix →"
        )
        self.acpi_pg00_warn_btn.setCursor(Qt.CursorShape.PointingHandCursor)
        self.acpi_pg00_warn_btn.setStyleSheet(
            f"QPushButton {{ text-align: left; padding: 8px 12px; border-radius: 8px; "
            f"color: {THEME.warning}; background: rgba(245, 158, 11, 0.10); "
            f"border: 1px solid rgba(245, 158, 11, 0.45); font-size: {THEME.text_caption}px; font-weight: 600; }}"
            f"QPushButton:hover {{ background: rgba(245, 158, 11, 0.18); }}"
        )
        self.acpi_pg00_warn_btn.setVisible(False)
        self.acpi_pg00_warn_btn.clicked.connect(
            lambda: self.navigate_requested.emit("settings:daemon_driver")
        )
        box.addWidget(self.acpi_pg00_warn_btn)

        force_row = QHBoxLayout()
        self.gate_force_close_btn = QPushButton("Close Apps && Power Off")
        self.gate_force_close_btn.setProperty("class", "DangerTonalButton")
        self.gate_force_close_btn.setIcon(
            icons.make_icon("power_off", color=THEME.error, size=15)
        )
        self.gate_force_close_btn.setIconSize(QSize(15, 15))
        self.gate_force_close_btn.setToolTip(
            "Open confirmation dialog listing user apps/services currently holding the dGPU"
        )
        self.gate_force_close_btn.setCursor(Qt.CursorShape.PointingHandCursor)
        self.gate_force_close_btn.setVisible(False)
        self.gate_force_close_btn.clicked.connect(self._on_gate_force_close_clicked)
        force_row.addWidget(self.gate_force_close_btn)
        force_row.addStretch()
        box.addLayout(force_row)

        note_row = QHBoxLayout()
        note_row.setSpacing(6)
        note_icon = QLabel()
        note_icon.setFixedSize(14, 14)
        note_icon.setPixmap(icons.render_icon_pixmap("info", color=THEME.on_surface_muted, size=14))
        note_icon.setStyleSheet("background: transparent;")
        note_row.addWidget(note_icon, alignment=Qt.AlignmentFlag.AlignTop)
        note = QLabel(
            "Firmware-dependent (Optimus is always the safe default). HDMI/DisplayPort outputs "
            "wired directly to the dGPU stop working while gated off, and audio pauses briefly "
            "(~0.5 s) while detaching HDMI audio. Reboot recovers if wake ever fails."
        )
        note.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_overline}px; background: transparent;"
        )
        note.setWordWrap(True)
        note_row.addWidget(note, 1)
        box.addLayout(note_row)

        self._sync_power_gate_card(recheck_supported=True)
        return self.power_gate_card

    def _build_usbc_budget_card(self) -> M3Card:
        self.usbc_budget_card = M3Card()
        box = QVBoxLayout(self.usbc_budget_card)
        box.setContentsMargins(18, 16, 18, 16)
        box.setSpacing(10)

        hdr = QHBoxLayout()
        hdr.setSpacing(8)
        usbc_icon = QLabel()
        usbc_icon.setFixedSize(18, 18)
        usbc_icon.setPixmap(icons.render_icon_pixmap("bolt", color=THEME.primary, size=18))
        usbc_icon.setStyleSheet("background: transparent;")
        hdr.addWidget(usbc_icon)

        title = QLabel("USB-C POWER BUDGET")
        title.setProperty("class", "SectionLabel")
        hdr.addWidget(title)
        hdr.addWidget(
            M3IconHelpButton(
                "Opt-in USB-C PD power budget:\n"
                "• Overrides NVIDIA's 30 W \"Undersized Power Source\" cap when connected to a "
                ">= 90 W USB-C PD charger.\n"
                "• Charger wattage is detected read-only with a configurable 15%–25% safety buffer "
                "(default 25%, min 15 W).\n"
                "• Adjust the GPU <-> CPU split below; sustained battery drain (> 3 W for 5 s) "
                "automatically steps power down safely."
            )
        )
        hdr.addStretch()

        self.usbc_switch = M3Switch()
        self.usbc_switch.setToolTip(
            "Opt in to override NVIDIA's 30 W cap on >= 90 W USB-C PD chargers"
        )
        self.usbc_switch.toggled.connect(self._on_usbc_toggled)
        hdr.addWidget(self.usbc_switch)
        box.addLayout(hdr)

        pills = FlowContainer(spacing=8)
        self.usbc_charger_pill = M3StatusPill("Detected: Barrel AC", tone="neutral")
        self.usbc_state_pill = M3StatusPill("Off · Stock 30 W cap on USB-C", tone="neutral")
        pills.addWidget(self.usbc_charger_pill)
        pills.addWidget(self.usbc_state_pill)
        box.addWidget(pills)

        self.usbc_budget_bar = UsbcBudgetBarWidget()
        box.addWidget(self.usbc_budget_bar)

        split_hdr = QHBoxLayout()
        split_hdr.setSpacing(8)
        split_lbl = QLabel("GPU ↔ CPU Split")
        split_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_section}px; font-weight: 600; background: transparent;"
        )
        split_hdr.addWidget(split_lbl)
        self.usbc_split_val = QLabel("55 W GPU / 20 W CPU")
        self.usbc_split_val.setProperty("class", "ValueReadoutPill")
        self.usbc_split_val.setAlignment(Qt.AlignmentFlag.AlignCenter)
        split_hdr.addWidget(self.usbc_split_val)
        split_hdr.addStretch()
        box.addLayout(split_hdr)

        self.usbc_split_slider = M3Slider(Qt.Orientation.Horizontal, ignore_wheel=True)
        self.usbc_split_slider.setRange(50, 60)
        self.usbc_split_slider.setSingleStep(1)
        self.usbc_split_slider.setPageStep(5)
        self.usbc_split_slider.setValue(55)
        self.usbc_split_slider.valueChanged.connect(self._on_usbc_split_changed)
        self.usbc_split_slider.sliderReleased.connect(self._commit_usbc_settings)
        box.addWidget(self.usbc_split_slider)

        buf_hdr = QHBoxLayout()
        buf_hdr.setSpacing(8)
        buf_lbl = QLabel("Safety Buffer")
        buf_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_section}px; font-weight: 600; background: transparent;"
        )
        buf_hdr.addWidget(buf_lbl)
        self.usbc_buffer_val = QLabel("25% (25 W)")
        self.usbc_buffer_val.setProperty("class", "ValueReadoutPill")
        self.usbc_buffer_val.setAlignment(Qt.AlignmentFlag.AlignCenter)
        buf_hdr.addWidget(self.usbc_buffer_val)
        buf_hdr.addStretch()
        box.addLayout(buf_hdr)

        self.usbc_buffer_slider = M3Slider(Qt.Orientation.Horizontal, ignore_wheel=True)
        self.usbc_buffer_slider.setRange(USBC_MIN_BUFFER_PCT, USBC_MAX_BUFFER_PCT)
        self.usbc_buffer_slider.setSingleStep(1)
        self.usbc_buffer_slider.setPageStep(5)
        self.usbc_buffer_slider.setValue(USBC_DEFAULT_BUFFER_PCT)
        self.usbc_buffer_slider.valueChanged.connect(self._on_usbc_buffer_changed)
        self.usbc_buffer_slider.sliderReleased.connect(self._commit_usbc_settings)
        box.addWidget(self.usbc_buffer_slider)

        self.usbc_status_lbl = QLabel("")
        self.usbc_status_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
        )
        self.usbc_status_lbl.setWordWrap(True)
        box.addWidget(self.usbc_status_lbl)

        note_row = QHBoxLayout()
        note_row.setSpacing(6)
        note_icon = QLabel()
        note_icon.setFixedSize(14, 14)
        note_icon.setPixmap(icons.render_icon_pixmap("info", color=THEME.on_surface_muted, size=14))
        note_icon.setStyleSheet("background: transparent;")
        note_row.addWidget(note_icon, alignment=Qt.AlignmentFlag.AlignTop)
        usbc_note = QLabel(
            "Charger wattage is auto-detected read-only; adjust the safety buffer (15%–25%, "
            "default 25%), and sustained battery drain triggers automatic step-down."
        )
        usbc_note.setStyleSheet(
            f"color: {THEME.on_surface_muted}; font-size: {THEME.text_overline}px; background: transparent;"
        )
        usbc_note.setWordWrap(True)
        note_row.addWidget(usbc_note, 1)
        box.addLayout(note_row)

        self._usbc_hw_caps: tuple = (None, None, False, False, False)
        self._sync_usbc_budget_card()
        return self.usbc_budget_card

    def _on_usbc_toggled(self, checked: bool) -> None:
        cfg = self._get_config()
        if checked and not cfg.get("usbc_power_budget_disclaimer_accepted", False):
            reply = QMessageBox.warning(
                self,
                USBC_DISCLAIMER_TITLE,
                USBC_DISCLAIMER_TEXT,
                QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.Cancel,
                QMessageBox.StandardButton.Cancel,
            )
            if reply != QMessageBox.StandardButton.Yes:
                self.usbc_switch.blockSignals(True)
                self.usbc_switch.setChecked(False)
                self.usbc_switch.blockSignals(False)
                return
            self._patch_config(
                {
                    "usbc_power_budget_disclaimer_accepted": True,
                    "usbc_power_budget_enabled": True,
                }
            )
        else:
            self._patch_config({"usbc_power_budget_enabled": bool(checked)})
        try:
            ipc_client.usbc_apply()
        except Exception:  # noqa: BLE001
            pass
        self._fetch_snapshot()
        self._sync_usbc_budget_card()

    def _on_usbc_split_changed(self, value: int) -> None:
        if self._usbc_env is not None and self._usbc_env.supported:
            gpu_w, cpu_w = clamp_usbc_split(value, self._usbc_env)
            buf_w = self._usbc_env.buffer_w
            total_w = self._usbc_preview_total_w
        else:
            gpu_w = int(value)
            cpu_w = 0
            buf_w = 0
            total_w = 0
        self.usbc_split_val.setText(f"{gpu_w} W GPU / {cpu_w} W CPU")
        self.usbc_budget_bar.set_allocation(
            gpu_w,
            cpu_w,
            buf_w,
            total_w,
            accent_hex=self._accent_hex,
            dimmed=self._usbc_preview_mode or not self.usbc_switch.isChecked(),
        )
        self._usbc_save_timer.start()

    def _on_usbc_buffer_changed(self, value: int) -> None:
        pct = max(USBC_MIN_BUFFER_PCT, min(USBC_MAX_BUFFER_PCT, int(value)))
        tgp_w, max_w, has_ctgp, has_cpu_ppt, has_dyn_boost = self._usbc_hw_caps
        calc_w = self._usbc_preview_total_w if self._usbc_preview_total_w > 0 else None
        env = compute_usbc_budget_envelope(
            calc_w,
            tgp_w,
            max_w,
            has_ctgp_ctrl=has_ctgp,
            has_cpu_ppt_ctrl=has_cpu_ppt,
            has_dyn_boost_ctrl=has_dyn_boost,
            has_nvidia_gpu=True,
            buffer_pct=pct,
        )
        self._usbc_env = env
        self.usbc_buffer_val.setText(
            f"{env.buffer_pct}% ({env.buffer_w} W)" if env.buffer_w > 0 else f"{env.buffer_pct}%"
        )
        if env.supported:
            can_slide = env.gpu_max_w > env.gpu_min_w
            self.usbc_split_slider.setEnabled(can_slide)
            if not self.usbc_split_slider.isSliderDown():
                self.usbc_split_slider.blockSignals(True)
                self.usbc_split_slider.setRange(env.gpu_min_w, env.gpu_max_w)
                self.usbc_split_slider.blockSignals(False)
            gpu_w, cpu_w = clamp_usbc_split(self.usbc_split_slider.value(), env)
            total_w = int(calc_w or 0)
        else:
            self.usbc_split_slider.setEnabled(False)
            gpu_w = env.gpu_min_w
            cpu_w = max(0, env.silicon_budget_w - gpu_w) if env.silicon_budget_w else 0
            total_w = int(calc_w or 0) if env.buffer_w else 0
        self.usbc_split_val.setText(f"{gpu_w} W GPU / {cpu_w} W CPU")
        self.usbc_budget_bar.set_allocation(
            gpu_w,
            cpu_w,
            env.buffer_w,
            total_w,
            accent_hex=self._accent_hex,
            dimmed=self._usbc_preview_mode or not self.usbc_switch.isChecked(),
        )
        self._usbc_save_timer.start()

    def _commit_usbc_settings(self) -> None:
        if self._usbc_save_timer.isActive():
            self._usbc_save_timer.stop()
        val = int(self.usbc_split_slider.value())
        if self._usbc_env is not None and self._usbc_env.supported:
            val, _ = clamp_usbc_split(val, self._usbc_env)
        buf_pct = max(
            USBC_MIN_BUFFER_PCT,
            min(USBC_MAX_BUFFER_PCT, int(self.usbc_buffer_slider.value())),
        )
        self._patch_config({"usbc_gpu_budget_w": val, "usbc_buffer_pct": buf_pct})
        try:
            ipc_client.usbc_apply()
        except Exception:  # noqa: BLE001
            pass
        if self._usbc_env is not None and self._usbc_env.supported:
            self._usbc_cfg_key = (val, self._usbc_env.gpu_min_w, self._usbc_env.gpu_max_w)
        self._usbc_buf_cfg_key = buf_pct

    def _commit_usbc_split(self) -> None:
        self._commit_usbc_settings()

    def _sync_usbc_budget_card(self, gpu: Optional[Dict[str, Any]] = None) -> None:
        if not hasattr(self, "usbc_budget_card"):
            return
        gpu_info = gpu if isinstance(gpu, dict) else self._gpu_info()
        visible = bool(gpu_info.get("present") and gpu_info.get("vendor") == "nvidia")
        self.usbc_budget_card.setVisible(visible)
        if not visible:
            return

        cfg = self._get_config()
        snap = self._last_snapshot if isinstance(self._last_snapshot, dict) else {}
        caps = self._last_caps if isinstance(self._last_caps, dict) else {}
        st = snap.get("usbc") if isinstance(snap.get("usbc"), dict) else {}
        ps = snap.get("power_source") if isinstance(snap.get("power_source"), dict) else {}
        bat = snap.get("battery") if isinstance(snap.get("battery"), dict) else {}

        tgp_w = st.get("default_tgp_w")
        max_w = st.get("max_constraint_w")
        has_ctgp = bool(st.get("has_ctgp_ctrl", caps.get("has_ctgp_ctrl", False)))
        has_cpu_ppt = bool(st.get("has_cpu_ppt_ctrl", False))
        has_dyn_boost = bool(st.get("has_dyn_boost_ctrl", False))
        self._usbc_hw_caps = (tgp_w, max_w, has_ctgp, has_cpu_ppt, has_dyn_boost)

        enabled = bool(cfg.get("usbc_power_budget_enabled", False))
        self.usbc_switch.blockSignals(True)
        self.usbc_switch.setChecked(enabled)
        self.usbc_switch.blockSignals(False)

        saved_buf_pct = int(
            cfg.get("usbc_buffer_pct", USBC_DEFAULT_BUFFER_PCT) or USBC_DEFAULT_BUFFER_PCT
        )
        saved_buf_pct = max(
            USBC_MIN_BUFFER_PCT, min(USBC_MAX_BUFFER_PCT, saved_buf_pct)
        )
        if not self.usbc_buffer_slider.isSliderDown() and self._usbc_buf_cfg_key != saved_buf_pct:
            self.usbc_buffer_slider.blockSignals(True)
            self.usbc_buffer_slider.setValue(saved_buf_pct)
            self.usbc_buffer_slider.blockSignals(False)
            self._usbc_buf_cfg_key = saved_buf_pct

        src_kind = str(st.get("power_source") or ps.get("kind") or "barrel_ac")
        detected_w = st.get("detected_wattage_w")
        if detected_w is None and isinstance(ps.get("watts"), (int, float)) and ps["watts"] > 0:
            detected_w = int(ps["watts"])
        elif detected_w is not None:
            try:
                detected_w = int(detected_w)
            except (TypeError, ValueError):
                detected_w = None

        is_usbc_pd = src_kind == "usbc_pd"
        if is_usbc_pd:
            if detected_w is not None:
                if detected_w >= USBC_MIN_PD_WATTS:
                    self.usbc_charger_pill.setText(f"Detected: {detected_w} W USB-C PD")
                    self.usbc_charger_pill.set_tone("info")
                else:
                    self.usbc_charger_pill.setText(
                        f"Detected: {detected_w} W USB-C PD (<{USBC_MIN_PD_WATTS} W)"
                    )
                    self.usbc_charger_pill.set_tone("warning")
            else:
                self.usbc_charger_pill.setText("Detected: USB-C PD (unknown W)")
                self.usbc_charger_pill.set_tone("warning")
        elif src_kind == "barrel_ac":
            self.usbc_charger_pill.setText("Detected: Barrel AC")
            self.usbc_charger_pill.set_tone("neutral")
        else:
            self.usbc_charger_pill.setText("Detected: Battery")
            self.usbc_charger_pill.set_tone("neutral")

        preview_mode = not is_usbc_pd
        calc_w = detected_w if is_usbc_pd else 100
        active_buf_pct = int(self.usbc_buffer_slider.value())
        env = compute_usbc_budget_envelope(
            calc_w,
            tgp_w,
            max_w,
            has_ctgp_ctrl=has_ctgp,
            has_cpu_ppt_ctrl=has_cpu_ppt,
            has_dyn_boost_ctrl=has_dyn_boost,
            has_nvidia_gpu=True,
            buffer_pct=active_buf_pct,
        )
        self._usbc_env = env
        self._usbc_preview_mode = preview_mode
        self._usbc_preview_total_w = int(calc_w or 0)
        self.usbc_buffer_val.setText(
            f"{env.buffer_pct}% ({env.buffer_w} W)" if env.buffer_w > 0 else f"{env.buffer_pct}%"
        )

        saved_gpu_w = int(cfg.get("usbc_gpu_budget_w", env.default_gpu_w or 55) or 55)
        if env.supported:
            target_gpu_w, _ = clamp_usbc_split(saved_gpu_w, env)
            can_slide = env.gpu_max_w > env.gpu_min_w
            self.usbc_split_slider.setEnabled(can_slide)
            if not self.usbc_split_slider.isSliderDown():
                if (
                    self.usbc_split_slider.minimum() != env.gpu_min_w
                    or self.usbc_split_slider.maximum() != env.gpu_max_w
                ):
                    self.usbc_split_slider.blockSignals(True)
                    self.usbc_split_slider.setRange(env.gpu_min_w, env.gpu_max_w)
                    self.usbc_split_slider.blockSignals(False)
                if self._usbc_cfg_key != (target_gpu_w, env.gpu_min_w, env.gpu_max_w):
                    self.usbc_split_slider.blockSignals(True)
                    self.usbc_split_slider.setValue(target_gpu_w)
                    self.usbc_split_slider.blockSignals(False)
                    self._usbc_cfg_key = (target_gpu_w, env.gpu_min_w, env.gpu_max_w)
            disp_gpu_w, disp_cpu_w = clamp_usbc_split(self.usbc_split_slider.value(), env)
        else:
            self.usbc_split_slider.setEnabled(False)
            disp_gpu_w = env.gpu_min_w
            disp_cpu_w = max(0, env.silicon_budget_w - disp_gpu_w) if env.silicon_budget_w else 0

        self.usbc_split_val.setText(f"{disp_gpu_w} W GPU / {disp_cpu_w} W CPU")

        daemon_mode = str(st.get("mode") or "")
        trimmed = False
        bar_gpu_w = disp_gpu_w
        bar_cpu_w = disp_cpu_w
        dimmed = preview_mode or not enabled

        bat_present = bool(st.get("bat_present", bat.get("present", False)))
        bat_status = str(st.get("bat_status") or bat.get("status") or "")
        bat_power_w = st.get("bat_power_w")
        if bat_power_w is None:
            bat_power_w = bat.get("power_w")
        bat_note = ""
        if bat_present and isinstance(bat_power_w, (int, float)):
            bat_note = f"Battery: {bat_status} ({float(bat_power_w):+.1f} W)"

        gated_off = bool(gpu_info.get("gated"))
        if not enabled:
            self.usbc_state_pill.setText("Off · Stock 30 W cap on USB-C")
            self.usbc_state_pill.set_tone("neutral")
            self.usbc_status_lbl.setText(
                "Opt-in disabled — stock NVIDIA 30 W Undersized limit applies on USB-C PD."
            )
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif not env.supported and env.reason == "gpu_tgp_exceeds_budget":
            self.usbc_state_pill.setText("Incompatible GPU TGP")
            self.usbc_state_pill.set_tone("error")
            self.usbc_status_lbl.setText(
                f"Base GPU TGP ({tgp_w} W) exceeds the safe silicon budget "
                f"({env.silicon_budget_w - env.cpu_floor_w} W max GPU on {calc_w} W charger); "
                "stock 30 W safety cap kept."
            )
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.error}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif not env.supported and env.reason == "gpu_tgp_unknown":
            self.usbc_state_pill.setText("Wake dGPU once to read TGP")
            self.usbc_state_pill.set_tone("neutral")
            self.usbc_status_lbl.setText(
                "Base GPU TGP not cached yet — wakes cleanly next time the dGPU becomes active."
            )
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif is_usbc_pd and not env.supported:
            self.usbc_state_pill.setText(f"Charger < {USBC_MIN_PD_WATTS} W · Stock 30 W")
            self.usbc_state_pill.set_tone("warning")
            self.usbc_status_lbl.setText(
                f"Detected USB-C charger is below {USBC_MIN_PD_WATTS} W; keeping stock 30 W cap."
            )
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif is_usbc_pd and st.get("active") and daemon_mode == "auto_trimmed":
            trimmed = True
            dimmed = False
            if not self.usbc_split_slider.isSliderDown():
                bar_gpu_w = int(st.get("applied_gpu_w") or disp_gpu_w)
                bar_cpu_w = int(st.get("applied_cpu_w") or disp_cpu_w)
            aux_s = st.get("aux_state")
            self.usbc_state_pill.setText(f"Auto-Trimmed · {bar_gpu_w} W GPU (P{aux_s})")
            self.usbc_state_pill.set_tone("warning")
            self.usbc_status_lbl.setText(
                f"Battery drain protection stepped power down ({bar_gpu_w} W GPU + {bar_cpu_w} W CPU). "
                + (bat_note or "")
            )
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif is_usbc_pd and st.get("active") and daemon_mode == "active":
            dimmed = False
            if not self.usbc_split_slider.isSliderDown():
                bar_gpu_w = int(st.get("applied_gpu_w") or disp_gpu_w)
                bar_cpu_w = int(st.get("applied_cpu_w") or disp_cpu_w)
            self.usbc_state_pill.setText(f"Active · {bar_gpu_w} W GPU + {bar_cpu_w} W CPU")
            self.usbc_state_pill.set_tone("success")
            ctrl_note = "EC/NPCF limits enforced" if (has_ctgp and has_cpu_ppt) else "NVRM P0 + Profile 0"
            self.usbc_status_lbl.setText(
                f"Unlocked above 30 W cap ({ctrl_note}). " + (bat_note or "")
            )
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.success}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif is_usbc_pd and daemon_mode == "settling":
            self.usbc_state_pill.setText("Settling PD contract…")
            self.usbc_state_pill.set_tone("info")
            self.usbc_status_lbl.setText("Waiting for USB-C PD negotiation and EC events to settle.")
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.info}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif is_usbc_pd and gated_off:
            self.usbc_state_pill.setText("Standby · dGPU Gated Off")
            self.usbc_state_pill.set_tone("gated")
            self.usbc_status_lbl.setText("Engages automatically once the dGPU powers back on.")
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.gated}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif is_usbc_pd and not self._gpu_awake:
            self.usbc_state_pill.setText("Standby · Ready when dGPU wakes")
            self.usbc_state_pill.set_tone("neutral")
            self.usbc_status_lbl.setText(
                "Sleep-safe: waiting for the dGPU to wake before applying USB-C PD budget."
            )
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        elif is_usbc_pd and st.get("last_error"):
            self.usbc_state_pill.setText("Pending / Retry")
            self.usbc_state_pill.set_tone("warning")
            self.usbc_status_lbl.setText(f"Daemon retry pending: {st.get('last_error')}")
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
        else:
            src_label = "Barrel AC" if src_kind == "barrel_ac" else "Battery"
            self.usbc_state_pill.setText(f"Standby · On {src_label}")
            self.usbc_state_pill.set_tone("neutral")
            self.usbc_status_lbl.setText(
                f"Enabled for >= {USBC_MIN_PD_WATTS} W USB-C PD (showing 100 W preview while on {src_label})."
            )
            self.usbc_status_lbl.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )

        self.usbc_budget_bar.set_allocation(
            bar_gpu_w,
            bar_cpu_w,
            env.buffer_w,
            self._usbc_preview_total_w if env.supported else 0,
            accent_hex=self._accent_hex,
            dimmed=dimmed,
            trimmed=trimmed,
        )

    def _build_core_clock_card(self) -> M3Card:
        card = M3Card()
        box = QVBoxLayout(card)
        box.setContentsMargins(18, 13, 18, 13)
        box.setSpacing(8)
        box.setSpacing(10)

        hdr = QHBoxLayout()
        hdr.setSpacing(8)
        title = QLabel("V/F & Clock Tuning")
        title.setProperty("class", "CardTitle")
        hdr.addWidget(title)
        hdr.addStretch()
        hdr.addWidget(
            M3IconHelpButton(
                "How modern NVIDIA undervolting works:\n"
                "• Curve Offset (Overclock / Undervolt): Shifts the V/F curve upward so the core "
                "reaches higher clock speeds at lower voltages, reducing heat and power draw.\n"
                "• Boost Clock Cap (Flattening): Capping the max clock flattens the top of the "
                "curve, keeping efficiency gains while preventing peak-boost instability.\n"
                "• VRAM Clock: Independent memory frequency offset."
            )
        )
        box.addLayout(hdr)

        self.uv_support_lbl = QLabel("")
        self.uv_support_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_overline}px; background: transparent;"
        )
        self.uv_support_lbl.setWordWrap(True)
        box.addWidget(self.uv_support_lbl)

        self.vf_curve = VfCurveWidget()
        box.addWidget(self.vf_curve)

        grid = M3ResponsiveGrid(
            wide_cols=3, narrow_cols=1, breakpoint=560, h_spacing=12, v_spacing=12,
            tiers=[(1400, 3), (900, 2), (0, 1)],
        )

        # ── Column 1: V/F Curve Offset ──
        uv_col = QFrame()
        uv_col.setStyleSheet(
            f"QFrame {{ background-color: {THEME.surface_container_low}; "
            f"border: 1px solid {THEME.outline_variant}; border-radius: {THEME.radius_tile}px; }}"
        )
        uv_box = QVBoxLayout(uv_col)
        uv_box.setContentsMargins(12, 10, 12, 10)
        uv_box.setSpacing(6)
        uv_sub_title = QLabel("1. Core V/F Offset")
        uv_sub_title.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_section}px; font-weight: 600; "
            f"border: none; background: transparent;"
        )
        uv_box.addWidget(uv_sub_title)
        uv_val_row = QHBoxLayout()
        uv_val_row.setContentsMargins(0, 0, 0, 0)
        self.uv_val = QLabel("+0 MHz")
        self.uv_val.setProperty("class", "ValueReadoutPill")
        self.uv_val.setAlignment(Qt.AlignmentFlag.AlignCenter)
        uv_val_row.addWidget(self.uv_val)
        uv_val_row.addStretch()
        uv_box.addLayout(uv_val_row)

        self.uv_slider = M3Slider(Qt.Orientation.Horizontal, ignore_wheel=True)
        self.uv_slider.setMinimum(0)
        self.uv_slider.setMaximum(DGPU_MAX_OFFSET_MHZ)
        self.uv_slider.setSingleStep(5)
        self.uv_slider.setValue(0)
        self.uv_slider.valueChanged.connect(self._on_uv_slider)
        uv_box.addWidget(self.uv_slider)

        uv_foot = QHBoxLayout()
        self.uv_status_lbl = QLabel("")
        self.uv_status_lbl.setStyleSheet(
            f"color: {THEME.success}; font-size: {THEME.text_overline}px; font-weight: 500; border: none; background: transparent;"
        )
        self.uv_status_lbl.setWordWrap(True)
        uv_foot.addWidget(self.uv_status_lbl, 1)
        self.uv_reset_btn = QPushButton("Reset")
        self.uv_reset_btn.setProperty("class", "OutlinedButton")
        self.uv_reset_btn.setIcon(icons.make_icon("undo", color=THEME.on_surface_variant, size=14))
        self.uv_reset_btn.setIconSize(QSize(14, 14))
        self.uv_reset_btn.setToolTip("Return the V/F offset to stock (0 MHz) now")
        self.uv_reset_btn.clicked.connect(lambda: self._reset_uv())
        uv_foot.addWidget(self.uv_reset_btn)
        uv_box.addLayout(uv_foot)
        grid.addWidget(uv_col)

        # ── Column 2: Max Boost Clock Cap ──
        mc_col = QFrame()
        mc_col.setStyleSheet(
            f"QFrame {{ background-color: {THEME.surface_container_low}; "
            f"border: 1px solid {THEME.outline_variant}; border-radius: {THEME.radius_tile}px; }}"
        )
        mc_box = QVBoxLayout(mc_col)
        mc_box.setContentsMargins(12, 10, 12, 10)
        mc_box.setSpacing(6)
        mc_sub_title = QLabel("2. Max Boost Cap")
        mc_sub_title.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_section}px; font-weight: 600; "
            f"border: none; background: transparent;"
        )
        mc_box.addWidget(mc_sub_title)
        mc_val_row = QHBoxLayout()
        mc_val_row.setContentsMargins(0, 0, 0, 0)
        self.max_val = QLabel("Stock (unlocked)")
        self.max_val.setProperty("class", "ValueReadoutPill")
        self.max_val.setAlignment(Qt.AlignmentFlag.AlignCenter)
        mc_val_row.addWidget(self.max_val)
        mc_val_row.addStretch()
        mc_box.addLayout(mc_val_row)

        self.max_slider = M3Slider(Qt.Orientation.Horizontal, ignore_wheel=True)
        self.max_slider.setRange(self._normal_min, self._normal_max)
        self.max_slider.setSingleStep(25)
        self.max_slider.setValue(self._normal_max)
        self.max_slider.valueChanged.connect(self._on_max_slider)
        mc_box.addWidget(self.max_slider)

        mc_foot = QHBoxLayout()
        self.max_status_lbl = QLabel("")
        self.max_status_lbl.setStyleSheet(
            f"color: {THEME.success}; font-size: {THEME.text_overline}px; font-weight: 500; border: none; background: transparent;"
        )
        self.max_status_lbl.setWordWrap(True)
        mc_foot.addWidget(self.max_status_lbl, 1)
        self.max_reset_btn = QPushButton("Reset")
        self.max_reset_btn.setProperty("class", "OutlinedButton")
        self.max_reset_btn.setIcon(icons.make_icon("undo", color=THEME.on_surface_variant, size=14))
        self.max_reset_btn.setIconSize(QSize(14, 14))
        self.max_reset_btn.setToolTip("Unlock the boost clock now")
        self.max_reset_btn.clicked.connect(lambda: self._reset_max())
        mc_foot.addWidget(self.max_reset_btn)
        mc_box.addLayout(mc_foot)
        grid.addWidget(mc_col)

        # ── Column 3: Memory Clock (VRAM) ──
        grid.addWidget(self._build_mem_clock_card())

        box.addWidget(grid)
        return card

    def _build_mem_clock_card(self) -> QFrame:
        self.mem_card = QFrame()
        self.mem_card.setStyleSheet(
            f"QFrame {{ background-color: {THEME.surface_container_low}; "
            f"border: 1px solid {THEME.outline_variant}; border-radius: {THEME.radius_tile}px; }}"
        )
        box = QVBoxLayout(self.mem_card)
        box.setContentsMargins(12, 10, 12, 10)
        box.setSpacing(6)

        title = QLabel("3. VRAM Clock")
        title.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: {THEME.text_section}px; font-weight: 600; "
            f"border: none; background: transparent;"
        )
        box.addWidget(title)
        mem_val_row = QHBoxLayout()
        mem_val_row.setContentsMargins(0, 0, 0, 0)
        self.mem_val = QLabel("+0 MHz")
        self.mem_val.setProperty("class", "ValueReadoutPill")
        self.mem_val.setAlignment(Qt.AlignmentFlag.AlignCenter)
        mem_val_row.addWidget(self.mem_val)
        mem_val_row.addStretch()
        box.addLayout(mem_val_row)

        self.mem_slider = M3Slider(Qt.Orientation.Horizontal, ignore_wheel=True)
        self.mem_slider.setRange(DGPU_MEM_OFFSET_MIN_MHZ, DGPU_MEM_OFFSET_MAX_MHZ)
        self.mem_slider.setSingleStep(25)
        self.mem_slider.setPageStep(100)
        self.mem_slider.setValue(0)
        self.mem_slider.valueChanged.connect(self._on_mem_slider)
        box.addWidget(self.mem_slider)

        self.mem_support_lbl = QLabel("")
        self.mem_support_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_overline}px; border: none; background: transparent;"
        )
        self.mem_support_lbl.setWordWrap(True)
        self.mem_support_lbl.setVisible(False)
        box.addWidget(self.mem_support_lbl)

        foot = QHBoxLayout()
        self.mem_status_lbl = QLabel("")
        self.mem_status_lbl.setStyleSheet(
            f"color: {THEME.success}; font-size: {THEME.text_overline}px; font-weight: 500; border: none; background: transparent;"
        )
        self.mem_status_lbl.setWordWrap(True)
        foot.addWidget(self.mem_status_lbl, 1)
        self.mem_reset_btn = QPushButton("Reset")
        self.mem_reset_btn.setProperty("class", "OutlinedButton")
        self.mem_reset_btn.setIcon(icons.make_icon("undo", color=THEME.on_surface_variant, size=14))
        self.mem_reset_btn.setIconSize(QSize(14, 14))
        self.mem_reset_btn.setToolTip("Return the memory clock offset to stock now")
        self.mem_reset_btn.clicked.connect(lambda: self._reset_mem())
        foot.addWidget(self.mem_reset_btn)
        box.addLayout(foot)
        return self.mem_card

    def _build_apply_bar(self) -> QFrame:
        """The single commit point for all three controls."""
        self.apply_bar = QFrame()
        self._update_apply_bar_style(dirty=False)
        row = QHBoxLayout(self.apply_bar)
        row.setContentsMargins(16, 12, 16, 12)
        row.setSpacing(12)
        self.apply_btn = QPushButton("Apply Tuning")
        self.apply_btn.setProperty("class", "PrimaryButton")
        self.apply_btn.setIcon(
            icons.make_icon("check", color=THEME.on_accent_cta, size=16)
        )
        self.apply_btn.setIconSize(QSize(16, 16))
        self.apply_btn.setMinimumHeight(38)
        self.apply_btn.setToolTip("Apply the core offset, boost clock cap and memory offset together")
        self.apply_btn.clicked.connect(self._apply_all)
        row.addWidget(self.apply_btn)

        self.discard_btn = QPushButton("Discard")
        self.discard_btn.setProperty("class", "OutlinedButton")
        self.discard_btn.setMinimumHeight(38)
        self.discard_btn.setToolTip("Revert staged slider changes back to saved settings")
        self.discard_btn.setVisible(False)
        self.discard_btn.clicked.connect(self._discard_staged)
        row.addWidget(self.discard_btn)

        self.apply_hint_lbl = QLabel("")
        self.apply_hint_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_overline}px; "
            f"font-weight: 500; background: transparent;"
        )
        self.apply_hint_lbl.setWordWrap(True)
        row.addWidget(self.apply_hint_lbl, 1)
        return self.apply_bar

    def _update_apply_bar_style(self, dirty: bool) -> None:
        if not hasattr(self, "apply_bar"):
            return
        if dirty:
            self.apply_bar.setStyleSheet(
                f"QFrame {{ background-color: {THEME.surface_container_high}; "
                f"border-radius: 14px; border: 1px solid {self._accent_hex}; }}"
            )
        else:
            self.apply_bar.setStyleSheet(
                f"QFrame {{ background-color: {THEME.surface_container_high}; "
                f"border-radius: 14px; border: 1px solid {THEME.outline_variant}; }}"
            )

    def _discard_staged(self) -> None:
        if self._uv_cfg_key is not None:
            self.uv_slider.blockSignals(True)
            self.uv_slider.setValue(int(self._uv_cfg_key[1]))
            self.uv_slider.blockSignals(False)
            self.uv_val.setText(f"+{self.uv_slider.value()} MHz")
        if self._max_cfg_key is not None:
            saved_en, saved_val = self._max_cfg_key
            target = int(saved_val) if saved_en else self._normal_max
            self.max_slider.blockSignals(True)
            self.max_slider.setValue(target)
            self.max_slider.blockSignals(False)
            self._update_max_readout(target)
        if self._mem_offset_cfg_key is not None:
            self.mem_slider.blockSignals(True)
            self.mem_slider.setValue(int(self._mem_offset_cfg_key))
            self.mem_slider.blockSignals(False)
            self._update_mem_readout()
        self._update_vf_curve()
        self._sync_reset_buttons()
        self._update_apply_hint(gated=self._is_gated)

    # ── slider handlers ──
    def _on_uv_slider(self, value: int) -> None:
        self.uv_val.setText(f"+{value} MHz")
        self._update_vf_curve()
        self._sync_reset_buttons()
        self._update_apply_hint()

    def _on_max_slider(self, value: int) -> None:
        self._update_max_readout(value)
        self._update_vf_curve()
        self._sync_reset_buttons()
        self._update_apply_hint()

    def _on_mem_slider(self, _value: int) -> None:
        self._update_mem_readout()
        self._sync_reset_buttons()
        self._update_apply_hint()

    def _update_max_readout(self, value: int) -> None:
        if value >= self._observed_ceiling:
            self.max_val.setText("Stock (unlocked)")
        else:
            self.max_val.setText(f"Cap {value} MHz")

    def _update_mem_readout(self) -> None:
        offset = self._mem_offset()
        if offset:
            self.mem_val.setText(f"{offset:+d} MHz")
        else:
            self.mem_val.setText("+0 MHz (stock)")

    def _staged_controls(self) -> list[str]:
        staged: list[str] = []
        if self._uv_cfg_key is not None and self.uv_slider.value() != self._uv_cfg_key[1]:
            staged.append("undervolt")
        if self._max_cfg_key is not None:
            saved_en, saved_val = self._max_cfg_key
            cur_en = self.max_slider.value() < self._observed_ceiling
            cur_val = self.max_slider.value() if cur_en else 0
            if (cur_en, cur_val) != (bool(saved_en), int(saved_val) if saved_en else 0):
                staged.append("max clock")
        if self._mem_offset_cfg_key is not None and self._mem_offset() != self._mem_offset_cfg_key:
            staged.append("memory offset")
        return staged

    def _sync_reset_buttons(self) -> None:
        st = self._hw or {}
        uv_dirty_or_active = (
            (self.uv_slider.value() != 0)
            or bool(self._uv_cfg_key and self._uv_cfg_key[1] != 0)
            or (st.get("offset_mhz") not in (None, 0))
        )
        uv_can_reset = self._controls_enabled and not self._is_gated and uv_dirty_or_active
        self.uv_reset_btn.setEnabled(uv_can_reset)
        self.uv_reset_btn.setCursor(
            Qt.CursorShape.PointingHandCursor if uv_can_reset else Qt.CursorShape.ArrowCursor
        )
        self.uv_reset_btn.setToolTip(
            "Return the V/F offset to stock (0 MHz) now"
            if uv_can_reset
            else "Already at stock (0 MHz)"
        )

        max_dirty_or_active = (
            (self.max_slider.value() < self._observed_ceiling)
            or bool(self._max_cfg_key and self._max_cfg_key[0])
            or bool(st.get("applied_max"))
        )
        max_can_reset = self._controls_enabled and not self._is_gated and max_dirty_or_active
        self.max_reset_btn.setEnabled(max_can_reset)
        self.max_reset_btn.setCursor(
            Qt.CursorShape.PointingHandCursor if max_can_reset else Qt.CursorShape.ArrowCursor
        )
        self.max_reset_btn.setToolTip(
            "Unlock the boost clock now"
            if max_can_reset
            else "Already unlocked (stock)"
        )

        mem_dirty_or_active = (
            (self._mem_offset() != 0)
            or bool(self._mem_offset_cfg_key)
            or bool(st.get("applied_mem"))
        )
        mem_can_reset = self._mem_controls_enabled and not self._is_gated and mem_dirty_or_active
        self.mem_reset_btn.setEnabled(mem_can_reset)
        self.mem_reset_btn.setCursor(
            Qt.CursorShape.PointingHandCursor if mem_can_reset else Qt.CursorShape.ArrowCursor
        )
        self.mem_reset_btn.setToolTip(
            "Return the memory clock offset to stock now"
            if mem_can_reset
            else "Already at stock (0 MHz)"
        )

    def _update_apply_hint(self, gated: bool = False) -> None:
        """Tell the user when the sliders no longer match what is configured."""
        if gated:
            self.apply_hint_lbl.setStyleSheet(
                f"color: {THEME.gated}; font-size: {THEME.text_overline}px; "
                f"font-weight: 500; background: transparent;"
            )
            self.apply_hint_lbl.setText(
                "Tuning controls are read-only while dGPU is powered off (gated). "
                "Switch to Optimus to edit or apply."
            )
            self.apply_btn.setEnabled(False)
            self.apply_btn.setCursor(Qt.CursorShape.ArrowCursor)
            self.apply_btn.setToolTip("Read-only while dGPU is powered off (gated)")
            if hasattr(self, "discard_btn"):
                self.discard_btn.setVisible(False)
            self._update_apply_bar_style(dirty=False)
            return

        staged = self._staged_controls()
        needs_manual_reapply = False
        cfg = self._get_config()
        st = self._hw or {}
        if not bool(cfg.get("dgpu_undervolt_auto", st.get("auto", True))) and self._gpu_awake:
            uv_cfg = int(cfg.get("dgpu_undervolt_offset_mhz", 0) or 0) if cfg.get("dgpu_undervolt_enabled", False) else 0
            max_cfg = int(cfg.get("dgpu_max_clock_mhz", 0) or 0) if cfg.get("dgpu_max_clock_enabled", False) else 0
            mem_cfg = int(cfg.get("dgpu_mem_offset_mhz", 0) or 0) if cfg.get("dgpu_mem_offset_enabled", False) else 0
            if (
                (uv_cfg and st.get("offset_mhz") != uv_cfg)
                or (max_cfg and st.get("applied_max") != max_cfg)
                or (mem_cfg and st.get("applied_mem") != mem_cfg)
            ):
                needs_manual_reapply = True

        can_apply = bool(self._controls_enabled and not gated and (staged or needs_manual_reapply))
        self.apply_btn.setEnabled(can_apply)
        self.apply_btn.setCursor(
            Qt.CursorShape.PointingHandCursor if can_apply else Qt.CursorShape.ArrowCursor
        )
        if hasattr(self, "discard_btn"):
            self.discard_btn.setVisible(bool(staged))
        self._update_apply_bar_style(dirty=bool(staged))
        if staged:
            self.apply_btn.setToolTip("Apply staged tuning changes")
            self.apply_hint_lbl.setStyleSheet(
                f"color: {THEME.warning}; font-size: {THEME.text_overline}px; "
                f"font-weight: 600; background: transparent;"
            )
            self.apply_hint_lbl.setText(
                "Unapplied: " + ", ".join(staged) + " — press Apply to send them to the GPU.")
        else:
            self.apply_btn.setToolTip(
                "Re-apply saved tuning for this session"
                if needs_manual_reapply
                else "Sliders already match saved settings"
            )
            self.apply_hint_lbl.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: {THEME.text_overline}px; "
                f"font-weight: 500; background: transparent;"
            )
            self.apply_hint_lbl.setText(
                "Sliders match the saved settings. Tuning is applied while the dGPU "
                "is awake and in use; it pauses when the dGPU is idle or asleep.")

    # ── actions ──
    def _dispatch_tuning_rpc(self) -> None:
        cfg = self._get_config()
        any_enabled = (
            (bool(cfg.get("dgpu_undervolt_enabled")) and int(cfg.get("dgpu_undervolt_offset_mhz", 0) or 0) > 0)
            or (bool(cfg.get("dgpu_max_clock_enabled")) and int(cfg.get("dgpu_max_clock_mhz", 0) or 0) > 0)
            or (bool(cfg.get("dgpu_mem_offset_enabled")) and int(cfg.get("dgpu_mem_offset_mhz", 0) or 0) != 0)
        )
        try:
            if any_enabled:
                ipc_client.gpu_tune_apply()
            else:
                ipc_client.gpu_tune_reset()
        except Exception:  # noqa: BLE001
            pass

    def _apply_all(self) -> None:
        """Commit all three controls in a single apply (one config patch + one RPC)."""
        offset = max(0, min(DGPU_MAX_OFFSET_MHZ, int(self.uv_slider.value())))
        cap = max(
            self.max_slider.minimum(),
            min(self.max_slider.maximum(), int(self.max_slider.value())),
        )
        mem = self._mem_offset()
        cap_enabled = cap < self._observed_ceiling
        self._patch_config(
            {
                "dgpu_undervolt_enabled": offset > 0,
                "dgpu_undervolt_offset_mhz": offset,
                "dgpu_max_clock_enabled": cap_enabled,
                "dgpu_max_clock_mhz": cap if cap_enabled else 0,
                "dgpu_mem_offset_enabled": mem != 0,
                "dgpu_mem_offset_mhz": mem,
            }
        )
        self._dispatch_tuning_rpc()
        self._uv_cfg_key = None
        self._max_cfg_key = None
        self._mem_offset_cfg_key = None
        self._read_published()
        self._refresh(fetch=False)

    def _reset_uv(self) -> None:
        """Reset (stock) takes effect immediately, for this control only."""
        self._patch_config(
            {
                "dgpu_undervolt_enabled": False,
                "dgpu_undervolt_offset_mhz": 0,
            }
        )
        self._dispatch_tuning_rpc()
        self.uv_slider.blockSignals(True)
        self.uv_slider.setValue(0)
        self.uv_slider.blockSignals(False)
        self.uv_val.setText("+0 MHz")
        self._uv_cfg_key = None
        self._read_published()
        self._refresh(fetch=False)

    def _reset_max(self) -> None:
        self._patch_config(
            {
                "dgpu_max_clock_enabled": False,
                "dgpu_max_clock_mhz": 0,
            }
        )
        self._dispatch_tuning_rpc()
        self.max_slider.blockSignals(True)
        self.max_slider.setValue(self._normal_max)
        self.max_slider.blockSignals(False)
        self._update_max_readout(self.max_slider.value())
        self._max_cfg_key = None
        self._read_published()
        self._refresh(fetch=False)

    def _reset_mem(self) -> None:
        self._patch_config(
            {
                "dgpu_mem_offset_enabled": False,
                "dgpu_mem_offset_mhz": 0,
            }
        )
        self._dispatch_tuning_rpc()
        self.mem_slider.blockSignals(True)
        self.mem_slider.setValue(0)
        self.mem_slider.blockSignals(False)
        self.mem_val.setText("+0 MHz (stock)")
        self._mem_offset_cfg_key = None
        self._read_published()
        self._refresh(fetch=False)

    def _refresh_holders(self, gpu: Dict[str, Any]) -> None:
        """Mirror dGPU holders published in the daemon snapshot without touching /proc."""
        if not self.isVisible() or gpu.get("vendor") != "nvidia" or gpu.get("status") != "active":
            self._holders = []
            self.gpu_holders_lbl.setText("")
            self.gpu_holders_lbl.setVisible(False)
            return
        policy = gpu.get("policy") if isinstance(gpu.get("policy"), dict) else {}
        raw_holders = policy.get("holders") if isinstance(policy.get("holders"), list) else []
        holders = [str(h) for h in raw_holders if h]
        self._holders = holders
        self.gpu_holders_lbl.setText(
            "Awake held by: " + ", ".join(holders) if holders else ""
        )
        self.gpu_holders_lbl.setVisible(bool(holders))

    def _on_gate_mode_clicked(self, mode: str) -> None:
        if self._gate_busy:
            return
        self._fetch_snapshot()
        gpu = self._gpu_info()
        ac_online = bool(gpu.get("ac_online", True))
        if mode == DGPU_MODE_ECO and ac_online:
            self._sync_power_gate_card(recheck_supported=False)
            return

        cfg = self._get_config()
        current_mode = str(cfg.get("dgpu_power_mode", DGPU_MODE_OPTIMUS)).lower()
        self._woke_from_auto = (
            mode == DGPU_MODE_OPTIMUS and current_mode == DGPU_MODE_AUTO
        )
        if mode in (DGPU_MODE_ECO, DGPU_MODE_AUTO) and not cfg.get("dgpu_gate_disclaimer_accepted", False):
            reply = QMessageBox.warning(
                self,
                DGPU_DISCLAIMER_TITLE,
                DGPU_DISCLAIMER_TEXT,
                QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.Cancel,
                QMessageBox.StandardButton.Cancel,
            )
            if reply != QMessageBox.StandardButton.Yes:
                for key, btn in self._gate_buttons.items():
                    btn.blockSignals(True)
                    btn.setChecked(key == current_mode)
                    btn.blockSignals(False)
                return
            self._patch_config({"dgpu_gate_disclaimer_accepted": True})

        gated_now = bool(gpu.get("gated", False))
        policy = gpu.get("policy") if isinstance(gpu.get("policy"), dict) else {}
        if mode == current_mode:
            if (mode == DGPU_MODE_OPTIMUS and not gated_now) or (mode == DGPU_MODE_ECO and gated_now):
                if mode in self._gate_buttons:
                    self._gate_buttons[mode].setChecked(True)
                return
            if mode == DGPU_MODE_AUTO and not policy.get("pending_off"):
                if gated_now or ac_online:
                    if mode in self._gate_buttons:
                        self._gate_buttons[mode].setChecked(True)
                    return

        needs_confirm = False
        if not gated_now:
            if mode == DGPU_MODE_ECO:
                needs_confirm = True
            elif mode == DGPU_MODE_AUTO:
                needs_confirm = not ac_online

        if needs_confirm:
            from ..dgpu_gate_dialog import DgpuGateConfirmDialog

            dlg = DgpuGateConfirmDialog(
                trigger="eco" if mode == DGPU_MODE_ECO else "auto",
                target_mode=mode,
                prev_mode=current_mode,
                parent=self,
            )
            dlg.exec()
            self._refresh(recheck_gate=False)
            return

        self._gate_busy = True
        for btn in self._gate_buttons.values():
            btn.setEnabled(False)
        if hasattr(self, "gate_force_close_btn"):
            self.gate_force_close_btn.setEnabled(False)
        self.gate_status_lbl.setStyleSheet(
            f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
        )
        self.gate_status_lbl.setText(f"Switching dGPU power mode to {mode}…")

        def _worker() -> None:
            try:
                patch_res = ipc_client.patch_config({"dgpu_power_mode": mode})
                if not patch_res.get("ok"):
                    res = patch_res
                elif mode == DGPU_MODE_OPTIMUS and gated_now:
                    res = ipc_client.gpu_gate_on()
                elif mode == DGPU_MODE_OPTIMUS:
                    ipc_client.gpu_gate_cancel()
                    res = {"ok": True}
                else:
                    res = {"ok": True}
            except Exception as exc:  # noqa: BLE001
                res = {"ok": False, "error": str(exc)}
            self._gate_results.put((mode, res, [], False))

        threading.Thread(target=_worker, name="gigamate-gui-dgpu-gate", daemon=True).start()
        self._gate_timer.start()

    def _on_gate_force_close_clicked(self) -> None:
        if self._gate_busy:
            return
        from ..dgpu_gate_dialog import DgpuGateConfirmDialog

        cfg = self._get_config()
        mode = str(cfg.get("dgpu_power_mode", DGPU_MODE_ECO)).lower()
        if mode not in (DGPU_MODE_ECO, DGPU_MODE_AUTO):
            mode = DGPU_MODE_ECO

        dlg = DgpuGateConfirmDialog(
            trigger="eco" if mode == DGPU_MODE_ECO else "auto",
            target_mode=mode,
            prev_mode=mode,
            parent=self,
        )
        dlg.exec()
        self._refresh(recheck_gate=False)

    def _collect_gate_result(self) -> None:
        try:
            item = self._gate_results.get_nowait()
        except queue.Empty:
            return
        if len(item) == 4:
            mode, res, closable, prompt_allowed = item
        else:
            mode, res = item
            closable, prompt_allowed = [], False
        self._gate_busy = False
        self._controls_enabled = False
        self._mem_controls_enabled = False
        self._is_gated = False
        self._gate_timer.stop()
        for btn in self._gate_buttons.values():
            btn.setEnabled(True)
        if hasattr(self, "gate_force_close_btn"):
            self.gate_force_close_btn.setEnabled(True)
        self._fetch_snapshot()
        self._sync_power_gate_card(recheck_supported=False, override_result=(mode, res))
        self._refresh(recheck_gate=False, fetch=False)

        if (
            prompt_allowed
            and mode in (DGPU_MODE_ECO, DGPU_MODE_AUTO)
            and not res.get("ok")
            and res.get("reason") == "gpu_active"
            and closable
        ):
            from ..dgpu_gate_dialog import DgpuGateConfirmDialog

            dlg = DgpuGateConfirmDialog(
                trigger="eco" if mode == DGPU_MODE_ECO else "auto",
                target_mode=mode,
                prev_mode=mode,
                parent=self,
            )
            dlg.exec()
            self._refresh(recheck_gate=False)

    def _sync_power_gate_card(
        self,
        recheck_supported: bool = False,
        override_result: Optional[tuple] = None,
    ) -> None:
        if not hasattr(self, "power_gate_card"):
            return
        if recheck_supported or self._gate_supported is None:
            caps = self._fetch_capabilities(force=recheck_supported)
            self._gate_supported = bool(caps.get("dgpu_gate_supported", False))

        self.power_gate_card.setVisible(bool(self._gate_supported))
        if not self._gate_supported:
            return

        self.gate_exp_badge.setText("Auto-discovered ACPI")
        self.gate_exp_badge.set_tone("warning")
        self.gate_exp_badge.setToolTip(
            "Hardware rail gating is firmware-dependent (verified on Gigabyte AERO X16 1VH). "
            "Optimus is the safe default; reboot recovers if wake ever fails."
        )
        self.gate_exp_badge.setVisible(True)
        cfg = self._get_config()
        mode = str(cfg.get("dgpu_power_mode", DGPU_MODE_OPTIMUS)).lower()
        if mode not in DGPU_VALID_MODES:
            mode = DGPU_MODE_OPTIMUS

        if not self._gate_busy:
            for key, btn in self._gate_buttons.items():
                btn.blockSignals(True)
                btn.setChecked(key == mode)
                btn.blockSignals(False)

        if self._gate_busy:
            return

        gpu = self._gpu_info()
        gated = bool(gpu.get("gated") or gpu.get("status") == "gated_off")
        wedged = False if gated else bool(gpu.get("wedged", False))
        policy = gpu.get("policy") if isinstance(gpu.get("policy"), dict) else {}
        ac_online = bool(gpu.get("ac_online", True))

        eco_btn = self._gate_buttons.get(DGPU_MODE_ECO)
        if isinstance(eco_btn, M3SegmentButton):
            eco_btn.setText("dGPU Off · Battery Only (~0 W)")
            eco_btn.setLocked(
                ac_online,
                tooltip=(
                    "Battery only — use Automation → Auto-gate on battery"
                    if ac_online
                    else "Prompt & close GPU apps if needed, then cut power rail until switched back"
                ),
            )
        elif eco_btn is not None:
            eco_btn.setEnabled(not ac_online)
            eco_btn.setCursor(
                Qt.CursorShape.ForbiddenCursor if ac_online else Qt.CursorShape.PointingHandCursor
            )
            eco_btn.setText("dGPU Off · Battery Only (~0 W)")
            eco_btn.setToolTip(
                "Battery only — use Automation → Auto-gate on battery"
                if ac_online
                else "Prompt & close GPU apps if needed, then cut power rail until switched back"
            )
        pwr_txt = "AC" if ac_online else "Battery"
        if gated:
            self.gate_rail_pill.set_tone("gated")
            self.gate_rail_pill.setText(f"Rail: OFF (~0 W) · {pwr_txt}")
        else:
            self.gate_rail_pill.set_tone("neutral")
            self.gate_rail_pill.setText(f"Rail: ON · {pwr_txt}")

        gate_cfg = cfg.get("dgpu_gate") if isinstance(cfg.get("dgpu_gate"), dict) else None
        if gate_cfg and gate_cfg.get("path") and gate_cfg.get("method"):
            self.gate_info_lbl.setText(
                f"Target: {gate_cfg['path']}.{gate_cfg['method']}  ·  "
                "Optimus: runtime D3cold  ·  ECO: rail off  ·  Auto: prompt on unplug, restore on AC"
            )

        if override_result is not None:
            _m, res = override_result
            if not res.get("ok"):
                color = THEME.warning if res.get("reason") == "gpu_active" else THEME.error
                self.gate_status_lbl.setStyleSheet(
                    f"color: {color}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
                )
                self.gate_status_lbl.setText(str(res.get("error") or "Mode transition failed."))
                if hasattr(self, "gate_force_close_btn"):
                    self.gate_force_close_btn.setVisible(
                        res.get("reason") == "gpu_active"
                        and not gated
                        and mode in (DGPU_MODE_ECO, DGPU_MODE_AUTO)
                    )
                return

        if hasattr(self, "gate_force_close_btn"):
            show_force = (
                not gated
                and mode in (DGPU_MODE_ECO, DGPU_MODE_AUTO)
                and bool(policy.get("pending_off"))
                and policy.get("last_reason")
                in ("gpu_active", "awaiting_confirmation", "dialog_failed")
            )
            self.gate_force_close_btn.setVisible(show_force)

        transition = gpu.get("transition") if isinstance(gpu.get("transition"), dict) else {}
        try:
            transition_age = time.time() - float(transition.get("updated_at") or 0.0)
        except (TypeError, ValueError):
            transition_age = DGPU_TRANSITION_STALE_SEC * 4
        if transition.get("running") and transition_age < DGPU_TRANSITION_STALE_SEC * 4:
            self.gate_status_lbl.setStyleSheet(
                f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 600; background: transparent;"
            )
            self.gate_status_lbl.setText(
                str(
                    transition.get("detail")
                    or "dGPU power transition in progress…"
                )
            )
            return
        if transition.get("phase") == "failed" and transition.get("error"):
            self.gate_status_lbl.setStyleSheet(
                f"color: {THEME.error}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
            self.gate_status_lbl.setText(f"Last switch failed: {transition.get('error')}")
            return

        if gated:
            self.gate_status_lbl.setStyleSheet(
                f"color: {THEME.gated}; font-size: {THEME.text_caption}px; font-weight: 600; background: transparent;"
            )
            self.gate_status_lbl.setText("Off (gated) — dGPU power rail cut (~0 W).")
        elif wedged:
            self.gate_status_lbl.setStyleSheet(
                f"color: {THEME.error}; font-size: {THEME.text_caption}px; font-weight: 700; background: transparent;"
            )
            self.gate_status_lbl.setText(
                "GPU needs a reboot — NVIDIA driver reset required; dGPU power gating paused."
            )
        elif policy.get("pending_off") and mode in (DGPU_MODE_ECO, DGPU_MODE_AUTO):
            self.gate_status_lbl.setStyleSheet(
                f"color: {THEME.warning}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
            msg = policy.get("last_error") or "Waiting for dGPU to suspend before cutting power."
            self.gate_status_lbl.setText(f"Pending ({mode}): {msg}")
        elif mode == DGPU_MODE_OPTIMUS:
            if self._woke_from_auto:
                self.gate_status_lbl.setStyleSheet(
                    f"color: {THEME.success}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
                )
                self.gate_status_lbl.setText(
                    "dGPU woken on battery (Battery Auto-Gate turned off)"
                )
            else:
                self.gate_status_lbl.setStyleSheet(
                    f"color: {THEME.on_surface_variant}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
                )
                self.gate_status_lbl.setText("Optimus active — kernel runtime PM manages D3cold.")
        elif mode == DGPU_MODE_AUTO:
            self.gate_status_lbl.setStyleSheet(
                f"color: {THEME.success}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
            self.gate_status_lbl.setText("Auto active — AC connected; will prompt to power off on battery.")
        else:
            self.gate_status_lbl.setStyleSheet(
                f"color: {THEME.success}; font-size: {THEME.text_caption}px; font-weight: 500; background: transparent;"
            )
            self.gate_status_lbl.setText("ECO active.")

    # ── refresh ──
    def _refresh(self, recheck_gate: bool = False, fetch: bool = True) -> None:
        started_at = time.perf_counter()
        if fetch:
            self._fetch_snapshot()
        if recheck_gate:
            self._fetch_capabilities(force=True)
        else:
            self._fetch_capabilities(force=False)
        cfg = self._get_config()
        if hasattr(self, "auto_gate_link_pill"):
            auto_on = str(cfg.get("dgpu_power_mode", DGPU_MODE_OPTIMUS)).lower() == DGPU_MODE_AUTO
            self.auto_gate_link_pill.setText(f"Battery Auto-Gate: {'ON' if auto_on else 'OFF'} ↗")
        if hasattr(self, "boot_apply_link_pill"):
            boot_on = bool(cfg.get("dgpu_undervolt_auto", True))
            self.boot_apply_link_pill.setText(f"Boot Apply: {'ON' if boot_on else 'OFF'} ↗")
        self._update_vf_curve()
        self._sync_cpu_power_card()
        gpu = self._gpu_info()
        self._sync_power_gate_card(recheck_supported=recheck_gate)
        gated = bool(gpu.get("gated") or gpu.get("status") == "gated_off")
        wedged = False if gated else bool(gpu.get("wedged", False))
        present = bool(gpu.get("present", False))
        vendor = str(gpu.get("vendor") or "")
        status = str(gpu.get("status") or "unknown")
        power_state = gpu.get("power_state")
        self._gpu_awake = bool(present and not gated and status == "active")
        self._sync_usbc_budget_card(gpu=gpu)
        if not present:
            self.gpu_state_lbl.setText("Not present (iGPU only)")
            self.gpu_state_lbl.setStyleSheet(
                f"color: {THEME.on_surface_muted}; font-size: {THEME.text_card_title}px; font-weight: 700; background: transparent;"
            )
            self.gpu_meta_lbl.setVisible(False)
            self.gpu_holders_lbl.setText("")
            self.gpu_holders_lbl.setVisible(False)
        elif gated:
            self.gpu_state_lbl.setText("Off (gated)")
            self.gpu_state_lbl.setStyleSheet(
                f"color: {THEME.gated}; font-size: {THEME.text_card_title}px; font-weight: 700; background: transparent;"
            )
            vendor_name = (vendor or "NVIDIA").upper()
            bdf = str(gpu.get("bdf") or "")
            meta = f"{vendor_name} · {bdf} removed (~0 W)" if bdf else f"{vendor_name} · PCI removed (~0 W)"
            self.gpu_meta_lbl.setText(meta)
            self.gpu_meta_lbl.setVisible(True)
            self.gpu_holders_lbl.setText("")
            self.gpu_holders_lbl.setVisible(False)
        elif wedged:
            self.gpu_state_lbl.setText("Needs reboot (wedged)")
            self.gpu_state_lbl.setStyleSheet(
                f"color: {THEME.error}; font-size: {THEME.text_card_title}px; font-weight: 700; background: transparent;"
            )
            vendor_name = (vendor or "NVIDIA").upper()
            dev = str(self._hw.get("device") or "")
            meta = (
                f"{vendor_name} · {dev} — driver reset required"
                if dev
                else f"{vendor_name} — driver reset required"
            )
            self.gpu_meta_lbl.setText(meta)
            self.gpu_meta_lbl.setVisible(True)
            self.gpu_holders_lbl.setText("")
            self.gpu_holders_lbl.setVisible(False)
        else:
            self.gpu_state_lbl.setText(
                format_gpu_status_text(present, gated, status, power_state)
            )
            if status == "suspended":
                color = THEME.success
            elif status == "active":
                color = THEME.warning
            else:
                color = THEME.on_surface
            self.gpu_state_lbl.setStyleSheet(
                f"color: {color}; font-size: {THEME.text_card_title}px; font-weight: 700; background: transparent;"
            )
            vendor_name = (vendor or "Discrete").upper()
            dev = str(self._hw.get("device") or "")
            self.gpu_meta_lbl.setText(f"{vendor_name} · {dev}" if dev else f"{vendor_name} GPU")
            self.gpu_meta_lbl.setVisible(True)
            self._refresh_holders(gpu)

        caps = self._last_caps if isinstance(self._last_caps, dict) else {}
        supported = False
        show_saved = False
        if gated:
            show_saved = vendor in ("", "nvidia")
            self.uv_support_lbl.setStyleSheet(
                f"color: {THEME.gated}; font-size: {THEME.text_overline}px; font-weight: 500; background: transparent;"
            )
            self.uv_support_lbl.setText(
                "dGPU is powered off (gated) — your saved tuning profile is shown below and will "
                "automatically re-apply when the dGPU powers back on."
            )
        else:
            self.uv_support_lbl.setStyleSheet(
                f"color: {THEME.on_surface_variant}; font-size: {THEME.text_overline}px; background: transparent;"
            )
            hw_supported = self._hw.get("supported")
            if hw_supported is not None:
                supported = bool(hw_supported) and vendor == "nvidia"
            else:
                supported = bool(caps.get("has_nvml", False)) and vendor == "nvidia"

            if vendor != "nvidia":
                self.uv_support_lbl.setText("Tuning is only available for NVIDIA dGPUs.")
                supported = False
            elif supported:
                device_name = self._hw.get("device") or caps.get("gpu_name") or "NVIDIA GPU"
                asleep_suffix = " · asleep (D3cold)" if not self._gpu_awake else ""
                self.uv_support_lbl.setText(f"Supported on {device_name}{asleep_suffix}")
            else:
                err_txt = self._hw.get("last_error") or "unavailable"
                self.uv_support_lbl.setText(
                    f"Not supported by this GPU/driver: {err_txt}"
                )
            show_saved = supported

        controls_enabled = supported and not gated and not wedged
        self._is_gated = gated
        self._controls_enabled = controls_enabled
        self.uv_slider.setEnabled(controls_enabled)
        self.max_slider.setEnabled(controls_enabled)

        if show_saved:
            self._sync_uv_controls(gated=gated)
            self._sync_max_controls(gated=gated)
            self._sync_mem_controls(self._hw, gated=gated)
        else:
            self._mem_controls_enabled = False
            self.mem_slider.setEnabled(False)
            self.uv_status_lbl.setText("")
            self.max_status_lbl.setText("")
            self.mem_status_lbl.setText("")
        self._sync_reset_buttons()
        self._update_apply_hint(gated=gated)
        elapsed = time.perf_counter() - started_at
        if elapsed >= 0.25:
            logger.warning("GPU page refresh blocked the UI thread for %.2fs", elapsed)

    def _sync_uv_controls(self, gated: bool = False) -> None:
        cfg = self._get_config()
        enabled = bool(cfg.get("dgpu_undervolt_enabled", False))
        offset = int(cfg.get("dgpu_undervolt_offset_mhz", 0) or 0)
        hw_off = self._hw.get("offset_mhz")
        pos = offset if enabled else 0
        # Only mirror config into the slider when it changed, and never while the
        # user is dragging (otherwise the periodic refresh yanks the handle).
        if not self.uv_slider.isSliderDown() and (enabled, pos) != self._uv_cfg_key:
            self.uv_slider.blockSignals(True)
            self.uv_slider.setValue(pos)
            self.uv_slider.blockSignals(False)
            self.uv_val.setText(f"+{pos} MHz")
            self._uv_cfg_key = (enabled, pos)

        st = self._hw or {}
        idle_cleared = bool(st.get("idle_cleared"))
        auto = bool(cfg.get("dgpu_undervolt_auto", st.get("auto", True)))
        if gated:
            if enabled and offset > 0:
                if auto:
                    state = f"Saved: +{offset} MHz — auto-reapplies when dGPU powers on"
                else:
                    state = f"Saved: +{offset} MHz (auto-apply off)"
            else:
                state = "Off (stock)"
        elif enabled and offset > 0 and hw_off == offset:
            state = f"Applied: +{offset} MHz"
        elif enabled and offset > 0 and not self._gpu_awake:
            # The hardware reads 0 while the dGPU is asleep (D3cold wiped it), so
            # report what is configured rather than pretending it is off.
            state = f"Configured: +{offset} MHz — applies when the dGPU wakes"
        elif enabled and offset > 0 and idle_cleared:
            state = (f"Configured: +{offset} MHz — paused while the dGPU is idle "
                     "(re-applies under load)")
        elif enabled and offset > 0 and not auto:
            state = f"Configured: +{offset} MHz — pending (auto-apply off)"
        elif enabled and offset > 0:
            state = f"Configured: +{offset} MHz — pending apply"
        elif hw_off not in (None, 0):
            state = f"Stock requested; hardware still at +{hw_off} MHz"
        else:
            state = "Off (stock)"
        self.uv_status_lbl.setText(state)

    def _sync_max_controls(self, gated: bool = False) -> None:
        cfg = self._get_config()
        enabled = bool(cfg.get("dgpu_max_clock_enabled", False))
        wanted = int(cfg.get("dgpu_max_clock_mhz", 0) or 0)
        st = self._hw or {}
        applied_max = st.get("applied_max") or 0
        idle_cleared = bool(st.get("idle_cleared"))
        auto = bool(cfg.get("dgpu_undervolt_auto", st.get("auto", True)))

        if enabled and wanted > 0:
            # Widen the low end or upper end if a saved cap sits outside the probe range.
            eff_min = max(300, min(self._normal_min, wanted))
            eff_max = max(self._normal_max, wanted)
            pos = max(eff_min, min(eff_max, wanted))
        else:
            eff_min = self._normal_min
            eff_max = self._normal_max
            pos = self._normal_max
        # Keep the range current, but only move the handle when the config
        # actually changed and the user isn't dragging it right now.
        if not self.max_slider.isSliderDown():
            self.max_slider.setRange(eff_min, eff_max)
            if (enabled, wanted) != self._max_cfg_key:
                self.max_slider.blockSignals(True)
                self.max_slider.setValue(pos)
                self.max_slider.blockSignals(False)
                self._max_cfg_key = (enabled, wanted)
            if enabled and wanted > 0 and self._observed_ceiling <= wanted:
                self.max_val.setText(f"Cap {wanted} MHz")
            else:
                self._update_max_readout(self.max_slider.value())

        if gated:
            if enabled and wanted > 0:
                if auto:
                    state = f"Saved: cap {wanted} MHz — auto-reapplies when dGPU powers on"
                else:
                    state = f"Saved: cap {wanted} MHz (auto-apply off)"
            else:
                state = "Off (unlocked)"
        elif enabled and wanted > 0 and applied_max == wanted:
            state = f"Applied: cap {wanted} MHz"
        elif enabled and wanted > 0 and not self._gpu_awake:
            state = f"Configured: cap {wanted} MHz — applies when the dGPU wakes"
        elif enabled and wanted > 0 and idle_cleared:
            state = (f"Configured: cap {wanted} MHz — paused while the dGPU is idle "
                     "(re-applies under load)")
        elif enabled and wanted > 0 and not auto:
            state = f"Configured: cap {wanted} MHz — pending (auto-apply off)"
        elif enabled and wanted > 0:
            state = f"Configured: cap {wanted} MHz — pending apply"
        elif applied_max:
            state = f"Off requested; hardware still capped at {applied_max} MHz"
        else:
            state = "Off (unlocked)"
        self.max_status_lbl.setText(state)

    def _sync_mem_controls(
        self,
        probed_for_display: Optional[dict] = None,
        gated: bool = False,
    ) -> None:
        cfg = self._get_config()
        enabled = bool(cfg.get("dgpu_mem_offset_enabled", False))
        wanted = int(cfg.get("dgpu_mem_offset_mhz", 0) or 0)
        st = self._hw or {}
        applied = st.get("applied_mem") or 0
        idle_cleared = bool(st.get("idle_cleared"))
        auto = bool(cfg.get("dgpu_undervolt_auto", st.get("auto", True)))

        effective_probed = probed_for_display if isinstance(probed_for_display, dict) else st
        raw_mem_api = effective_probed.get("mem_offset_api")
        if raw_mem_api is None:
            raw_mem_api = st.get("mem_offset_api")
        if raw_mem_api is not None:
            offset_api = bool(raw_mem_api)
        else:
            offset_api = bool(
                self._controls_enabled
                or (bool(st.get("supported")) and (gated or not self._gpu_awake))
                or (gated and enabled and wanted != 0)
            )

        mem_supported = offset_api
        if not offset_api:
            self.mem_support_lbl.setText(
                "This GPU/driver does not support the memory-clock offset API."
            )
        else:
            self.mem_support_lbl.setText(
                f"Signed offset {DGPU_MEM_OFFSET_MIN_MHZ:+d}.."
                f"{DGPU_MEM_OFFSET_MAX_MHZ:+d} MHz "
                "(+ overclocks, − underclocks, 0 = stock)."
            )

        self._mem_controls_enabled = bool(mem_supported and not gated)
        self.mem_slider.setEnabled(self._mem_controls_enabled)

        # Mirror the configured offset into the slider.
        target = wanted if enabled else 0
        if target != self._mem_offset_cfg_key:
            if not self.mem_slider.isSliderDown():
                self.mem_slider.blockSignals(True)
                self.mem_slider.setValue(target)
                self.mem_slider.blockSignals(False)
                self._update_mem_readout()
            self._mem_offset_cfg_key = target

        if not mem_supported and not (gated and enabled and wanted != 0):
            self.mem_status_lbl.setText("")
            return
        if gated:
            if enabled and wanted != 0:
                if auto:
                    state = f"Saved: {wanted:+d} MHz — auto-reapplies when dGPU powers on"
                else:
                    state = f"Saved: {wanted:+d} MHz (auto-apply off)"
            else:
                state = "Off (stock)"
        elif enabled and wanted != 0 and applied == wanted:
            state = f"Applied: {wanted:+d} MHz"
        elif enabled and wanted != 0 and not self._gpu_awake:
            state = f"Configured: {wanted:+d} MHz — applies when the dGPU wakes"
        elif enabled and wanted != 0 and idle_cleared:
            state = (f"Configured: {wanted:+d} MHz — paused while the dGPU is idle "
                     "(re-applies under load)")
        elif enabled and wanted != 0 and not auto:
            state = f"Configured: {wanted:+d} MHz — pending (auto-apply off)"
        elif enabled and wanted != 0:
            state = f"Configured: {wanted:+d} MHz — pending apply"
        elif applied:
            state = f"Off requested; hardware still at {applied:+d} MHz"
        else:
            state = "Off (stock)"
        self.mem_status_lbl.setText(state)

