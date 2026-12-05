"""GigaMate Center — Automation Page (Unified Trigger -> Action Hub).

Allows configuring:
- ON AC / BATTERY: Power source & dGPU Auto-Gate rules
- ON PROFILE SWITCH: Profile-linked keyboard lighting & Linux system power sync
- ON PROCESS: Process-triggered Performance / Gaming profiles
- ON INACTIVITY: Keyboard idle sleep timeout & AC keep-alive
- ON BOOT & SCHEDULE: Startup apply, GPU tuning auto-apply & periodic BMS calibration
"""

import time
from typing import Any, Dict, List, Optional, Tuple

from PyQt6.QtCore import QSize, Qt, QThread, pyqtSignal
from PyQt6.QtGui import QColor, QIcon
from PyQt6.QtWidgets import (
    QColorDialog,
    QDialog,
    QFrame,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QListWidget,
    QListWidgetItem,
    QMessageBox,
    QPushButton,
    QStyle,
    QVBoxLayout,
    QWidget,
)

from .. import ipc_client
from ..desktop_entries import (
    DesktopEntry,
    scan_desktop_entries,
    steam_app_id_from_exec,
)
from ..steam_library import SteamGame, scan_steam_games, steam_header_path
from ..constants import (
    DEFAULT_PROFILE_RGB_MAP,
    DGPU_DISCLAIMER_TEXT,
    DGPU_DISCLAIMER_TITLE,
    DGPU_MODE_AUTO,
    DGPU_MODE_OPTIMUS,
    IDLE_TIMEOUT_STEPS,
    PROFILE_NAMES,
    effective_brightness_pct,
    enabled_acpi_profiles,
    nearest_idle_step,
    profile_rgb_for,
)
from ..styles import dialog_stylesheet
from ..theme import THEME
from ..widgets import (
    M3Banner,
    M3ResponsiveGrid,
    M3Card,
    M3ComboBox,
    M3IconHelpButton,
    M3PageHeader,
    M3SegmentedBar,
    M3SwitchRow,
)

_PROFILE_NAMES = PROFILE_NAMES

_AC_MODES = (
    (
        "off",
        "Off",
        "Manual control only",
        "GigaMate will not automatically change your power profile when plugging or unplugging AC. "
        "Use this if you prefer to switch profiles manually or let TLP / KDE / GNOME manage power "
        "without GigaMate mirroring or overriding them.",
    ),
    (
        "follow_system",
        "Follow System",
        "Mirror TLP / KDE / GNOME",
        "GigaMate watches your OS power manager (TLP, KDE PowerDevil, or GNOME power-profiles-daemon) "
        "and mirrors its AC/Battery profile changes into Gigabyte EC & keyboard RGB. "
        "Manual switches in GigaMate still apply until the next plug/unplug.",
    ),
    (
        "switch",
        "GigaMate-Driven",
        "GigaMate owns AC / Battery",
        "GigaMate takes full control of AC and Battery profile switching, updating both Gigabyte EC "
        "(including Gaming on AC) and your OS power backend automatically on plug/unplug. "
        "Best when no conflicting external AC switcher is active.",
    ),
)


class _AcModeCard(QFrame):
    """Clickable Material 3 card representing one AC / Battery power profile mode."""

    clicked = pyqtSignal()

    def __init__(
        self,
        mode_key: str,
        title: str,
        subtitle: str,
        tooltip: str,
        parent: Optional[QWidget] = None,
    ) -> None:
        super().__init__(parent)
        self.mode_key = mode_key
        self._selected = False
        self._recommended = False

        self.setObjectName(f"AcModeCard_{mode_key}")
        self.setCursor(Qt.CursorShape.PointingHandCursor)
        self.setToolTip(tooltip)

        layout = QVBoxLayout(self)
        layout.setContentsMargins(12, 10, 12, 10)
        layout.setSpacing(4)

        top_row = QHBoxLayout()
        top_row.setSpacing(6)

        self.title_lbl = QLabel(title)
        top_row.addWidget(self.title_lbl)

        self.recommended_lbl = QLabel("Recommended")
        self.recommended_lbl.setStyleSheet(
            f"color: {THEME.primary}; background-color: {THEME.primary_container}; "
            f"border-radius: 6px; padding: 1px 6px; font-size: 10px; font-weight: 600;"
        )
        self.recommended_lbl.setVisible(False)
        top_row.addWidget(self.recommended_lbl)

        top_row.addStretch()

        self.info_badge = QLabel("i")
        self.info_badge.setFixedSize(18, 18)
        self.info_badge.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self.info_badge.setCursor(Qt.CursorShape.PointingHandCursor)
        self.info_badge.setToolTip(tooltip)
        self.info_badge.setStyleSheet(
            f"color: {THEME.on_surface_variant}; border: 1px solid {THEME.outline_variant}; "
            "border-radius: 9px; font-size: 11px; font-weight: 600; background: transparent;"
        )
        top_row.addWidget(self.info_badge)

        layout.addLayout(top_row)

        self.subtitle_lbl = QLabel(subtitle)
        self.subtitle_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 11px; background: transparent;"
        )
        layout.addWidget(self.subtitle_lbl)

        self._apply_style()

    def set_selected(self, selected: bool) -> None:
        self._selected = bool(selected)
        self._apply_style()

    def is_selected(self) -> bool:
        return self._selected

    def set_recommended(self, recommended: bool) -> None:
        self._recommended = bool(recommended)
        self.recommended_lbl.setVisible(self._recommended)

    def mousePressEvent(self, event) -> None:  # type: ignore[override]
        if event.button() == Qt.MouseButton.LeftButton:
            self.clicked.emit()
            event.accept()
            return
        super().mousePressEvent(event)

    def _apply_style(self) -> None:
        if self._selected:
            border = f"2px solid {THEME.primary}"
            bg = THEME.surface_container_high
            title_color = THEME.primary
        else:
            border = f"1px solid {THEME.outline_variant}"
            bg = THEME.surface_container
            title_color = THEME.on_surface

        self.setStyleSheet(
            f"QFrame#AcModeCard_{self.mode_key} {{ "
            f"background-color: {bg}; border: {border}; border-radius: 10px; }}"
        )
        self.title_lbl.setStyleSheet(
            f"color: {title_color}; font-size: 13px; font-weight: 600; background: transparent;"
        )


class DesktopAppPickerDialog(QDialog):
    """Searchable multi-select picker for installed desktop applications."""

    def __init__(
        self,
        entries: List[DesktopEntry],
        existing_names: List[str],
        parent: Optional[QWidget] = None,
        steam_games: Optional[List[SteamGame]] = None,
    ) -> None:
        super().__init__(parent)
        desktop_entries = [
            entry for entry in entries if steam_app_id_from_exec(entry.exec_line) is None
        ]
        discovered_games = scan_steam_games() if steam_games is None else steam_games
        self._entries: List[DesktopEntry | SteamGame] = sorted(
            [*desktop_entries, *discovered_games], key=lambda entry: entry.name.casefold()
        )
        self.setWindowTitle("GigaMate — Add installed apps")
        self.setMinimumSize(520, 480)
        self.resize(580, 560)
        self.setStyleSheet(dialog_stylesheet())

        root = QVBoxLayout(self)
        root.setContentsMargins(24, 24, 24, 24)
        root.setSpacing(12)

        title = QLabel("Add installed apps")
        title.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 18px; font-weight: 700; background: transparent;"
        )
        root.addWidget(title)

        subtitle = QLabel(
            "Select desktop apps and Steam games to add to the per-process profile. "
            "Each app is matched by its process name; Steam games use their app ids."
        )
        subtitle.setWordWrap(True)
        subtitle.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: {THEME.text_body}px; background: transparent;"
        )
        root.addWidget(subtitle)

        self.search_input = QLineEdit()
        self.search_input.setPlaceholderText("Search installed apps…")
        self.search_input.setClearButtonEnabled(True)
        self.search_input.textChanged.connect(self._filter_items)
        root.addWidget(self.search_input)

        self.list_widget = QListWidget()
        self.list_widget.setIconSize(QSize(72, 40))
        self.list_widget.setSpacing(3)
        self.list_widget.setSelectionMode(QListWidget.SelectionMode.MultiSelection)
        self.list_widget.setEditTriggers(QListWidget.EditTrigger.NoEditTriggers)
        self.list_widget.setStyleSheet(
            f"QListWidget {{ background-color: {THEME.surface_container_low}; "
            f"color: {THEME.on_surface}; border: 1px solid {THEME.outline_variant}; "
            "border-radius: 10px; padding: 4px; }"
            f"QListWidget::item:selected {{ background-color: {THEME.primary_container}; "
            f"color: {THEME.on_primary_container}; border-radius: 8px; }}"
        )
        root.addWidget(self.list_widget, stretch=1)

        self.empty_lbl = QLabel("No installed apps match your search.")
        self.empty_lbl.setAlignment(Qt.AlignmentFlag.AlignCenter)
        self.empty_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        self.empty_lbl.setVisible(False)
        root.addWidget(self.empty_lbl)

        button_row = QHBoxLayout()
        button_row.setSpacing(10)
        button_row.addStretch()
        self.cancel_button = QPushButton("Cancel")
        self.cancel_button.setProperty("class", "OutlinedButton")
        self.cancel_button.setCursor(Qt.CursorShape.PointingHandCursor)
        self.cancel_button.clicked.connect(self.reject)
        button_row.addWidget(self.cancel_button)

        self.add_button = QPushButton("Add selected")
        self.add_button.setProperty("class", "TonalButton")
        self.add_button.setCursor(Qt.CursorShape.PointingHandCursor)
        self.add_button.setEnabled(False)
        self.add_button.clicked.connect(self._accept_selected)
        button_row.addWidget(self.add_button)
        root.addLayout(button_row)

        self._populate_entries(existing_names)
        self.list_widget.itemSelectionChanged.connect(self._sync_add_button)

    def _populate_entries(self, existing_names: List[str]) -> None:
        existing = {name.strip().casefold() for name in existing_names if name.strip()}
        existing.update(
            name[:15].casefold() for name in tuple(existing) if not name.startswith("steam:")
        )
        for entry in self._entries:
            if isinstance(entry, SteamGame):
                already_added = entry.stored_value.casefold() in existing
                detail = "Steam game"
                tooltip = f"{entry.name}\nSteam"
            else:
                already_added = entry.match_name.casefold() in existing
                detail = f"Process: {entry.match_name}"
                tooltip = f"{entry.name}\nExec: {entry.exec_line}\nProcess: {entry.process_name}"
            if already_added:
                detail += " · already added"

            item = QListWidgetItem(self._entry_icon(entry), f"{entry.name}\n{detail}")
            item.setData(Qt.ItemDataRole.UserRole, entry)
            item.setToolTip(tooltip)
            item.setSizeHint(QSize(0, 58))
            if already_added:
                item.setFlags(item.flags() & ~Qt.ItemFlag.ItemIsEnabled)
            self.list_widget.addItem(item)

    def _entry_icon(self, entry: DesktopEntry | SteamGame) -> QIcon:
        if isinstance(entry, SteamGame):
            header = steam_header_path(entry.appid)
            icon = QIcon(str(header)) if header else QIcon.fromTheme("applications-games")
        else:
            icon = QIcon.fromTheme(entry.icon) if entry.icon else QIcon()
        if icon.isNull():
            icon = QIcon.fromTheme("application-x-executable")
        if icon.isNull():
            icon = self.style().standardIcon(QStyle.StandardPixmap.SP_FileIcon)
        return icon

    def _filter_items(self, text: str) -> None:
        query = text.strip().casefold()
        visible_count = 0
        for row in range(self.list_widget.count()):
            item = self.list_widget.item(row)
            entry = item.data(Qt.ItemDataRole.UserRole)
            if isinstance(entry, SteamGame):
                haystack = f"{entry.name} {entry.appid} {entry.stored_value} steam".casefold()
            else:
                haystack = " ".join(
                    (entry.name, entry.process_name, entry.desktop_id, *entry.categories)
                ).casefold()
            hidden = bool(query) and query not in haystack
            item.setHidden(hidden)
            visible_count += int(not hidden)
        self.empty_lbl.setVisible(visible_count == 0)

    def _sync_add_button(self, _item: Optional[QListWidgetItem] = None) -> None:
        self.add_button.setEnabled(bool(self.selected_entries()))

    def selected_entries(self) -> List[DesktopEntry | SteamGame]:
        selected: List[DesktopEntry | SteamGame] = []
        for row in range(self.list_widget.count()):
            item = self.list_widget.item(row)
            entry = item.data(Qt.ItemDataRole.UserRole)
            if item.isSelected() and item.flags() & Qt.ItemFlag.ItemIsEnabled:
                selected.append(entry)
        return selected

    def _accept_selected(self) -> None:
        if self.selected_entries():
            self.accept()


class _PowerActionThread(QThread):
    """Run privileged AC conflict deactivation / restoration off the UI thread."""

    finished_result = pyqtSignal(bool, str)

    def __init__(self, fn, *args, parent=None) -> None:
        super().__init__(parent)
        self._fn = fn
        self._args = args

    def run(self) -> None:
        try:
            ok, msg = self._fn(*self._args)
        except Exception as exc:
            ok, msg = False, str(exc)
        self.finished_result.emit(bool(ok), str(msg))


class AutomationPage(QWidget):
    """Unified Trigger -> Action Automation Hub."""

    navigate_requested = pyqtSignal(str)

    def __init__(self) -> None:
        super().__init__()
        self.cfg: Dict[str, Any] = self._load_config()
        self._power_info: Dict[str, Any] = self._fetch_power_info()
        self._power_action_thread: Optional[_PowerActionThread] = None
        self._swatch_buttons: Dict[int, QPushButton] = {}
        self._profile_color_rows: Dict[int, tuple[QLabel, QPushButton, str]] = {}
        self.interval_buttons: Dict[int, QPushButton] = {}
        self._init_ui()

    @staticmethod
    def _load_config() -> Dict[str, Any]:
        res = ipc_client.get_config()
        if res.get("ok") and isinstance(res.get("config"), dict):
            return dict(res["config"])
        return {}

    def _patch_config(self, patch: Dict[str, Any]) -> Dict[str, Any]:
        self.cfg.update(patch)
        try:
            res = ipc_client.patch_config(patch)
        except Exception as exc:  # noqa: BLE001
            return {"ok": False, "error": str(exc)}
        return res if isinstance(res, dict) else {"ok": False, "error": "invalid_response"}

    @staticmethod
    def _fetch_power_info() -> Dict[str, Any]:
        res = ipc_client.get_system_power_status()
        return res if res.get("ok") else {}

    def _has_handoff_to_restore(self) -> bool:
        return bool(
            self._power_info.get("tlp_handoff_installed")
            or self._power_info.get("has_user_backup")
        )

    @staticmethod
    def _run_handoff(action: str) -> Tuple[bool, str]:
        res = ipc_client.system_power_handoff(action)
        ok = bool(res.get("ok"))
        msg = str(
            res.get("message")
            or res.get("error")
            or ("Done." if ok else "Failed to contact gigamate-core.")
        )
        return ok, msg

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
                "Automation",
                "Unified trigger → action rules for power, lighting, idle & boot",
            )
        )

        # ── Card 1: ON AC / BATTERY — Power Source & dGPU Rules ──
        ac_card = M3Card()
        ac_layout = QVBoxLayout(ac_card)
        ac_layout.setContentsMargins(20, 18, 20, 18)
        ac_layout.setSpacing(10)
        ac_layout.addLayout(
            self._make_card_header(
                "ON AC / BATTERY — Power Source, Sync & dGPU Rules",
                "Automate EC fan/power profiles, Linux system power sync, and discrete GPU power gating on AC/battery.",
            )
        )

        self.power_managers_lbl = QLabel(self._format_power_managers_text(self._power_info))
        self.power_managers_lbl.setWordWrap(True)
        self.power_managers_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        ac_layout.addWidget(self.power_managers_lbl)

        self.auto_gate_switch = M3SwitchRow(
            "Auto-gate dGPU off on battery",
            "Cuts discrete GPU power rail when unplugged to maximize battery life.",
            checked=str(self.cfg.get("dgpu_power_mode", "optimus")) == "auto",
        )
        self.auto_gate_switch.switch.toggled.connect(self._on_auto_gate_toggled)
        self.auto_gate_switch.setVisible(False)
        ac_layout.addWidget(self.auto_gate_switch)

        ac_layout.addWidget(self._make_divider())

        mode_lbl = QLabel("Power Profile Mode")
        mode_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; font-weight: 500; background: transparent;"
        )
        ac_layout.addWidget(mode_lbl)

        self._ac_mode_cards: Dict[str, _AcModeCard] = {}
        self._ac_mode_grid = M3ResponsiveGrid(
            wide_cols=3, narrow_cols=1, breakpoint=760,
            tiers=[(1200, 3), (760, 2), (0, 1)],
        )
        for key, title, subtitle, tooltip in _AC_MODES:
            card = _AcModeCard(key, title, subtitle, tooltip)
            card.clicked.connect(lambda k=key: self._set_ac_mode(k, persist=True))
            self._ac_mode_cards[key] = card
            self._ac_mode_grid.addWidget(card)
        ac_layout.addWidget(self._ac_mode_grid)

        self.ac_mode_desc_lbl = QLabel("")
        self.ac_mode_desc_lbl.setWordWrap(True)
        self.ac_mode_desc_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        ac_layout.addWidget(self.ac_mode_desc_lbl)

        current_mode = str(self.cfg.get("ac_profile_mode", "off"))
        self._ac_profile_mode: str = current_mode if current_mode in self._ac_mode_cards else "off"
        for key, card in self._ac_mode_cards.items():
            card.set_selected(key == self._ac_profile_mode)

        self.gigamate_sole_banner = M3Banner(
            title="GigaMate is the sole AC/Battery controller",
            body="Other power managers are paused or absent; GigaMate manages AC and Battery transitions directly.",
            tone="info",
            compact=True,
        )
        self.gigamate_sole_banner.setVisible(False)
        ac_layout.addWidget(self.gigamate_sole_banner)

        self.tlp_warning_banner = M3Banner(
            title="External AC/battery switching detected",
            body="",
            tone="warning",
            compact=True,
        )
        self.tlp_warning_banner.setVisible(False)
        ac_layout.addWidget(self.tlp_warning_banner)

        self.conflict_actions_widget = QWidget()
        conflict_actions_layout = QHBoxLayout(self.conflict_actions_widget)
        conflict_actions_layout.setContentsMargins(0, 2, 0, 2)
        conflict_actions_layout.setSpacing(8)

        self.btn_deactivate_conflicts = QPushButton("Deactivate Conflicts (Take Over)")
        self.btn_deactivate_conflicts.setProperty("class", "TonalButton")
        self.btn_deactivate_conflicts.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_deactivate_conflicts.clicked.connect(self._on_deactivate_conflicts_clicked)
        conflict_actions_layout.addWidget(self.btn_deactivate_conflicts)

        self.btn_fallback_follow = QPushButton("Switch to Follow System")
        self.btn_fallback_follow.setProperty("class", "OutlinedButton")
        self.btn_fallback_follow.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_fallback_follow.clicked.connect(self._on_fallback_follow_clicked)
        conflict_actions_layout.addWidget(self.btn_fallback_follow)
        conflict_actions_layout.addStretch()

        self.conflict_actions_widget.setVisible(False)
        ac_layout.addWidget(self.conflict_actions_widget)

        self.btn_restore_handoff = QPushButton("Restore Paused Power Managers")
        self.btn_restore_handoff.setProperty("class", "OutlinedButton")
        self.btn_restore_handoff.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_restore_handoff.clicked.connect(self._on_restore_handoff_clicked)
        self.btn_restore_handoff.setVisible(False)
        ac_layout.addWidget(self.btn_restore_handoff, alignment=Qt.AlignmentFlag.AlignLeft)

        self.ac_action_status_lbl = QLabel("")
        self.ac_action_status_lbl.setWordWrap(True)
        self.ac_action_status_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        ac_layout.addWidget(self.ac_action_status_lbl)

        self.dgpu_battery_guard_banner = M3Banner(
            title="Battery profile guard active",
            body=(
                "Performance & Gaming are locked for On Battery while dGPU Auto-Gate is active "
                "(they require NVIDIA Dynamic Boost). On AC Power, the dGPU wakes first and then "
                "applies your AC target."
            ),
            tone="warning",
            compact=True,
        )
        self.dgpu_battery_guard_banner.setVisible(False)
        ac_layout.addWidget(self.dgpu_battery_guard_banner)

        self.ac_selectors_widget = QWidget()
        sel_layout = QVBoxLayout(self.ac_selectors_widget)
        sel_layout.setContentsMargins(0, 4, 0, 0)
        sel_layout.setSpacing(8)

        ac_row = QHBoxLayout()
        ac_lbl = QLabel("On AC Power")
        ac_lbl.setStyleSheet(f"color: {THEME.on_surface}; font-size: 13px; background: transparent;")
        ac_row.addWidget(ac_lbl)
        ac_row.addStretch()
        self.ac_profile_combo = M3ComboBox()
        self.ac_profile_combo.currentIndexChanged.connect(self._on_ac_profile_changed)
        ac_row.addWidget(self.ac_profile_combo)
        sel_layout.addLayout(ac_row)

        bat_row = QHBoxLayout()
        bat_lbl = QLabel("On Battery")
        bat_lbl.setStyleSheet(f"color: {THEME.on_surface}; font-size: 13px; background: transparent;")
        bat_row.addWidget(bat_lbl)
        bat_row.addStretch()
        self.battery_profile_combo = M3ComboBox()
        self.battery_profile_combo.currentIndexChanged.connect(self._on_battery_profile_changed)
        bat_row.addWidget(self.battery_profile_combo)
        sel_layout.addLayout(bat_row)

        ac_layout.addWidget(self.ac_selectors_widget)
        ac_layout.addWidget(self._make_divider())

        self.chk_sync_power = M3SwitchRow(
            "Synchronize system power profile with fan profile",
            "Aligns Linux power-profiles-daemon and NVIDIA/AMD Dynamic Boost with your active fan mode.",
            checked=bool(self.cfg.get("sync_system_power", False)),
        )
        self.chk_sync_power.switch.toggled.connect(self._on_sync_power_toggled)
        ac_layout.addWidget(self.chk_sync_power)

        self.prefer_ecores_battery_switch = M3SwitchRow(
            "Prefer Efficiency Cores on Battery",
            "Restricts background and user apps to efficiency cores while running on battery power.",
            checked=bool(self.cfg.get("prefer_ecores_on_battery", False)),
        )
        self.prefer_ecores_battery_switch.switch.toggled.connect(
            self._on_prefer_ecores_battery_toggled
        )
        self.prefer_ecores_battery_switch.setVisible(False)
        ac_layout.addWidget(self.prefer_ecores_battery_switch)
        layout.addWidget(ac_card)

        # ── Card 2: ON PROFILE SWITCH — Keyboard Lighting ──
        rgb_card = M3Card()
        rgb_layout = QVBoxLayout(rgb_card)
        rgb_layout.setContentsMargins(20, 18, 20, 18)
        rgb_layout.setSpacing(10)
        rgb_layout.addLayout(
            self._make_card_header(
                "ON PROFILE SWITCH — Keyboard Lighting",
                "Link keyboard backlight colours to EC power profile changes.",
            )
        )

        self.profile_rgb_switch = M3SwitchRow(
            "Link keyboard colour to Power Profile",
            "Automatically switch keyboard backlight colour when changing power profiles",
            checked=bool(self.cfg.get("profile_rgb_enabled", False)),
        )
        self.profile_rgb_switch.switch.toggled.connect(self._on_profile_rgb_toggled)
        rgb_layout.addWidget(self.profile_rgb_switch)
        rgb_layout.addWidget(self._make_divider())

        for pid, name in self._all_discovered_profiles():
            row = QHBoxLayout()
            row.setContentsMargins(0, 4, 0, 4)
            row.setSpacing(12)

            lbl = QLabel(name)
            row.addWidget(lbl)
            row.addStretch()

            swatch = QPushButton()
            swatch.setFixedSize(92, 28)
            swatch.setCursor(Qt.CursorShape.PointingHandCursor)
            swatch.clicked.connect(lambda _checked=False, p=pid: self._pick_profile_color(p))
            self._swatch_buttons[pid] = swatch
            self._profile_color_rows[pid] = (lbl, swatch, name)
            self._update_swatch_style(pid, profile_rgb_for(self.cfg, pid))
            row.addWidget(swatch)

            rgb_layout.addLayout(row)

        reset_row = QHBoxLayout()
        reset_row.addStretch()
        self.btn_reset_profile_rgb = QPushButton("Reset Defaults")
        self.btn_reset_profile_rgb.setProperty("class", "TonalButton")
        self.btn_reset_profile_rgb.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_reset_profile_rgb.clicked.connect(self._reset_profile_rgb_defaults)
        reset_row.addWidget(self.btn_reset_profile_rgb)
        rgb_layout.addLayout(reset_row)

        layout.addWidget(rgb_card)

        # ── Card 3: ON PROCESS — Process-Triggered Power Profile ──
        games_card = M3Card()
        games_layout = QVBoxLayout(games_card)
        games_layout.setContentsMargins(20, 18, 20, 18)
        games_layout.setSpacing(10)
        games_layout.addLayout(
            self._make_card_header(
                "ON PROCESS — Per-process power profile",
                "Switch to Performance or Gaming while a listed process runs, then restore the previous profile on exit.",
            )
        )

        self.game_mode_switch = M3SwitchRow(
            "Enable per-process profile",
            "Automatically switch power profile when a listed process starts. Works only while on AC.",
            checked=bool(self.cfg.get("game_mode_enabled", False)),
        )
        self.game_mode_switch.switch.toggled.connect(self._on_game_mode_toggled)
        games_layout.addWidget(self.game_mode_switch)

        games_layout.addWidget(self._make_divider())

        game_mode_row = QHBoxLayout()
        game_mode_lbl = QLabel("Process power profile")
        game_mode_lbl.setStyleSheet(
            f"color: {THEME.on_surface}; font-size: 13px; background: transparent;"
        )
        game_mode_row.addWidget(game_mode_lbl)
        game_mode_row.addStretch()
        self.game_mode_combo = M3ComboBox()
        self.game_mode_combo.currentIndexChanged.connect(self._on_game_mode_changed)
        game_mode_row.addWidget(self.game_mode_combo)
        games_layout.addLayout(game_mode_row)

        game_actions_row = QHBoxLayout()
        game_actions_row.setSpacing(8)
        self.btn_add_game_apps = QPushButton("Add apps…")
        self.btn_add_game_apps.setProperty("class", "TonalButton")
        self.btn_add_game_apps.setCursor(Qt.CursorShape.PointingHandCursor)
        self.btn_add_game_apps.clicked.connect(self._open_game_app_picker)
        game_actions_row.addWidget(self.btn_add_game_apps)
        game_actions_row.addStretch()
        games_layout.addLayout(game_actions_row)

        game_hint_lbl = QLabel(
            "Pick installed apps or Steam games. The selected profile applies while a listed process runs, only while on AC."
        )
        game_hint_lbl.setWordWrap(True)
        game_hint_lbl.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        games_layout.addWidget(game_hint_lbl)

        self.game_feedback_banner = M3Banner(tone="warning", compact=True)
        self.game_feedback_banner.setVisible(False)
        games_layout.addWidget(self.game_feedback_banner)

        self.game_names_widget = QWidget()
        self.game_names_layout = QVBoxLayout(self.game_names_widget)
        self.game_names_layout.setContentsMargins(0, 0, 0, 0)
        self.game_names_layout.setSpacing(4)
        games_layout.addWidget(self.game_names_widget)

        layout.addWidget(games_card)

        # ── Card 4: ON INACTIVITY — Keyboard Idle Sleep ──
        self.idle_card = M3Card()
        idle_layout = QVBoxLayout(self.idle_card)
        idle_layout.setContentsMargins(20, 18, 20, 18)
        idle_layout.setSpacing(10)
        idle_layout.addLayout(
            self._make_card_header(
                "ON INACTIVITY — Keyboard Idle Sleep",
                "Turn off keyboard backlight after a period without input and restore it on activity.",
            )
        )

        idle_row = QHBoxLayout()
        idle_lbl = QLabel("Idle timeout")
        idle_lbl.setStyleSheet(f"color: {THEME.on_surface}; font-size: 13px; background: transparent;")
        idle_row.addWidget(idle_lbl)
        idle_row.addStretch()

        self.idle_options = list(IDLE_TIMEOUT_STEPS)
        self.idle_combo = M3ComboBox()
        for secs, label in self.idle_options:
            self.idle_combo.addItem(label, secs)
        self.idle_combo.currentIndexChanged.connect(self._on_idle_timeout_changed)
        idle_row.addWidget(self.idle_combo)
        idle_layout.addLayout(idle_row)

        self.keep_on_ac_row = M3SwitchRow(
            "Keep backlight on while plugged into AC",
            "Only sleep the keyboard backlight when running on battery.",
            checked=bool(self.cfg.get("idle_keep_on_ac", False)),
        )
        self.keep_on_ac_row.switch.toggled.connect(self._on_idle_keep_ac_toggled)
        idle_layout.addWidget(self.keep_on_ac_row)

        self.internal_only_row = M3SwitchRow(
            "Built-in keyboard & touchpad only",
            "Ignore external USB/Bluetooth keyboards and mice so the backlight stays off while docked.",
            checked=bool(self.cfg.get("idle_internal_only", False)),
        )
        self.internal_only_row.switch.toggled.connect(self._on_idle_internal_only_toggled)
        idle_layout.addWidget(self.internal_only_row)

        self.lights_off_row = M3SwitchRow(
            "Daily lights-off window",
            "Dark at night while the laptop is unattended — the counterpart of the keep-on-AC rule. The backlight goes off after 4 min without input; touching the keyboard or touchpad lights it back up instantly, and a manual colour or brightness change wins until the window ends.",
            checked=bool(self.cfg.get("lights_off_enabled", False)),
        )
        self.lights_off_row.switch.toggled.connect(self._on_lights_off_toggled)
        idle_layout.addWidget(self.lights_off_row)

        self.lights_off_times_widget = QWidget()
        lights_off_time_row = QHBoxLayout(self.lights_off_times_widget)
        lights_off_time_row.setContentsMargins(0, 0, 0, 0)
        lights_off_time_row.setSpacing(8)
        self.lights_off_start_hour_combo = M3ComboBox()
        self.lights_off_start_minute_combo = M3ComboBox()
        self.lights_off_end_hour_combo = M3ComboBox()
        self.lights_off_end_minute_combo = M3ComboBox()
        for combo, count in (
            (self.lights_off_start_hour_combo, 24),
            (self.lights_off_start_minute_combo, 60),
            (self.lights_off_end_hour_combo, 24),
            (self.lights_off_end_minute_combo, 60),
        ):
            for value in range(count):
                combo.addItem(f"{value:02d}", value)
            combo.currentIndexChanged.connect(self._on_lights_off_time_changed)

        from_lbl = QLabel("From")
        until_lbl = QLabel("Until")
        for lbl in (from_lbl, until_lbl):
            lbl.setStyleSheet(
                f"color: {THEME.on_surface}; font-size: 13px; background: transparent;"
            )
        lights_off_time_row.addWidget(from_lbl)
        lights_off_time_row.addWidget(self.lights_off_start_hour_combo)
        lights_off_time_row.addWidget(self.lights_off_start_minute_combo)
        lights_off_time_row.addStretch()
        lights_off_time_row.addWidget(until_lbl)
        lights_off_time_row.addWidget(self.lights_off_end_hour_combo)
        lights_off_time_row.addWidget(self.lights_off_end_minute_combo)
        idle_layout.addWidget(self.lights_off_times_widget)

        layout.addWidget(self.idle_card)

        # ── Card 5: ON BOOT & SCHEDULE — Startup & Periodic BMS Calibration ──
        boot_card = M3Card()
        boot_layout = QVBoxLayout(boot_card)
        boot_layout.setContentsMargins(20, 18, 20, 18)
        boot_layout.setSpacing(10)
        boot_layout.addLayout(
            self._make_card_header(
                "ON BOOT & SCHEDULE — Startup & Periodic BMS Calibration",
                "Configure login restoration, GPU tuning persistence, and periodic battery calibration.",
            )
        )

        self.chk_startup_apply = M3SwitchRow(
            "Restore keyboard backlight on login",
            "Re-applies your saved keyboard backlight when you log in.",
            checked=bool(self.cfg.get("startup_apply", False)),
        )
        self.chk_startup_apply.switch.toggled.connect(self._on_startup_apply_toggled)
        boot_layout.addWidget(self.chk_startup_apply)

        boot_layout.addWidget(self._make_divider())

        self.chk_dgpu_auto = M3SwitchRow(
            "Auto-apply GPU tuning on boot and resume",
            "Applies saved dGPU undervolt / clock caps automatically on boot and resume.",
            checked=bool(self.cfg.get("dgpu_undervolt_auto", True)),
        )
        self.chk_dgpu_auto.switch.toggled.connect(self._on_dgpu_auto_toggled)
        boot_layout.addWidget(self.chk_dgpu_auto)

        self._bms_divider = self._make_divider()
        boot_layout.addWidget(self._bms_divider)

        self.auto_cal_chk = M3SwitchRow(
            "Periodic BMS full-charge calibration",
            "Periodically charges to 100% to keep the battery gauge accurate.",
            checked=bool(self.cfg.get("charge_calibration_auto", False)),
        )
        self.auto_cal_chk.switch.toggled.connect(self._on_auto_cal_toggled)
        boot_layout.addWidget(self.auto_cal_chk)

        self.interval_row_widget = QWidget()
        int_row = QHBoxLayout(self.interval_row_widget)
        int_row.setContentsMargins(0, 2, 0, 2)
        int_row.setSpacing(10)
        int_lbl = QLabel("Calibration interval")
        int_lbl.setStyleSheet(f"color: {THEME.on_surface}; font-size: 13px; background: transparent;")
        int_row.addWidget(int_lbl)
        int_row.addStretch()

        seg_bar = M3SegmentedBar()
        for days in (14, 30, 60):
            btn = seg_bar.add_segment(f"{days}d", tooltip=f"Calibrate every {days} days", min_height=34)
            btn.clicked.connect(lambda _checked=False, d=days: self._on_cal_interval_clicked(d))
            self.interval_buttons[days] = btn
        int_row.addWidget(seg_bar)
        boot_layout.addWidget(self.interval_row_widget)

        self.last_full_label = QLabel("")
        self.last_full_label.setStyleSheet(
            f"color: {THEME.on_surface_variant}; font-size: 12px; background: transparent;"
        )
        boot_layout.addWidget(self.last_full_label)

        layout.addWidget(boot_card)
        layout.addStretch()

        self._sections: Dict[str, QWidget] = {
            "dgpu_gate": self.auto_gate_switch,
            "profile_rgb": self.profile_rgb_switch,
            "idle_sleep": self.idle_card,
            "boot_apply": self.chk_dgpu_auto,
            "calibration": self.auto_cal_chk,
        }

        self.reload_from_config()

    def resolve_section(self, key: str) -> Optional[QWidget]:
        """Return the target setting widget for a deep-link section key."""
        return self._sections.get(key)

    @staticmethod
    def _contrast_text_color(hex_color: str) -> str:
        c = QColor(hex_color)
        if not c.isValid():
            return "#FAFAFA"
        luminance = (0.299 * c.redF()) + (0.587 * c.greenF()) + (0.114 * c.blueF())
        return "#09090B" if luminance > 0.45 else "#FAFAFA"

    def _update_swatch_style(self, pid: int, hex_color: str, *, disabled: bool = False) -> None:
        btn = self._swatch_buttons.get(pid)
        if btn is None:
            return
        if disabled:
            btn.setText("—")
            btn.setStyleSheet(
                f"QPushButton {{ background-color: {THEME.surface_container}; "
                f"color: {THEME.on_surface_muted}; "
                f"border: 1px solid {THEME.outline_variant}; border-radius: 7px; "
                f"font-family: {THEME.mono_family}; font-size: 11px; font-weight: 600; "
                f"padding: 0px 8px; min-height: 0px; }}"
            )
            return
        fg = self._contrast_text_color(hex_color)
        btn.setText(hex_color)
        btn.setStyleSheet(
            f"QPushButton {{ background-color: {hex_color}; color: {fg}; "
            f"border: 1px solid {THEME.outline}; border-radius: 7px; "
            f"font-family: {THEME.mono_family}; font-size: 11px; font-weight: 700; "
            f"padding: 0px 8px; min-height: 0px; }}"
        )

    def _apply_active_profile_rgb(self) -> None:
        """Apply the currently active profile's linked colour to the keyboard right away."""
        fresh_cfg = self._load_config()
        if not fresh_cfg.get("profile_rgb_enabled") or not fresh_cfg.get("rgb_enabled", True):
            return
        raw_pid = fresh_cfg.get("acpi_profile", 1)
        try:
            active_pid = int(raw_pid) if raw_pid is not None else 1
        except (TypeError, ValueError):
            active_pid = 1
        hex_color = profile_rgb_for(fresh_cfg, active_pid)
        self.cfg["rgb_hex"] = hex_color
        ipc_client.set_rgb(hex_color, effective_brightness_pct(fresh_cfg))

    def _on_profile_rgb_toggled(self, checked: bool) -> None:
        val = bool(checked)
        self._patch_config({"profile_rgb_enabled": val})
        self._refresh_profile_rgb_rows()
        if val:
            self._apply_active_profile_rgb()

    def _pick_profile_color(self, pid: int) -> None:
        current = QColor(profile_rgb_for(self.cfg, pid))
        chosen = QColorDialog.getColor(current, self, "Select Profile Colour")
        if not chosen.isValid():
            return
        hex_color = chosen.name().lower()
        fresh = self._load_config()
        rgb_map = dict(
            fresh.get("profile_rgb_map")
            or self.cfg.get("profile_rgb_map")
            or DEFAULT_PROFILE_RGB_MAP
        )
        rgb_map[str(pid)] = hex_color
        self._patch_config({"profile_rgb_map": rgb_map})
        self._update_swatch_style(pid, hex_color)
        raw_active = fresh.get("acpi_profile", 1)
        try:
            active_pid = int(raw_active) if raw_active is not None else 1
        except (TypeError, ValueError):
            active_pid = 1
        if fresh.get("profile_rgb_enabled") and active_pid == pid:
            self._apply_active_profile_rgb()

    def _reset_profile_rgb_defaults(self) -> None:
        defaults = dict(DEFAULT_PROFILE_RGB_MAP)
        self._patch_config({"profile_rgb_map": defaults})
        for pid, _name in self._all_discovered_profiles():
            self._update_swatch_style(pid, profile_rgb_for(self.cfg, pid))
        if self._load_config().get("profile_rgb_enabled"):
            self._apply_active_profile_rgb()

    def _configured_game_names(self) -> List[str]:
        raw_names = self.cfg.get("game_names", [])
        if not isinstance(raw_names, list):
            return []
        names: List[str] = []
        seen = set()
        for raw_name in raw_names:
            if not isinstance(raw_name, str):
                continue
            name = raw_name.strip()
            folded = name.casefold()
            if name and folded not in seen:
                names.append(name)
                seen.add(folded)
        return names

    def _game_display(self, stored: str) -> Tuple[str, QIcon]:
        """Resolve a stored process entry to its display name and icon."""
        if stored.startswith("steam:"):
            appid = stored.split(":", 1)[1]
            game = next((g for g in scan_steam_games() if g.appid == appid), None)
            header = steam_header_path(appid)
            icon = QIcon(str(header)) if header else self._generic_game_icon()
            return (game.name if game else "Steam game (not installed)"), icon
        key = stored.casefold()
        for entry in scan_desktop_entries():
            if entry.match_name.casefold() == key:
                icon = QIcon.fromTheme(entry.icon) if entry.icon else QIcon()
                return entry.name, (icon if not icon.isNull() else self._generic_game_icon())
        return stored, self._generic_game_icon()

    def _generic_game_icon(self) -> QIcon:
        icon = QIcon.fromTheme("applications-games")
        if icon.isNull():
            icon = QIcon.fromTheme("application-x-executable")
        if icon.isNull():
            icon = self.style().standardIcon(QStyle.StandardPixmap.SP_FileIcon)
        return icon

    def _refresh_game_name_rows(self) -> None:
        while self.game_names_layout.count():
            item = self.game_names_layout.takeAt(0)
            widget = item.widget()
            if widget is not None:
                widget.deleteLater()

        names = self._configured_game_names()
        self.game_names_widget.setVisible(bool(names))
        for name in names:
            display_name, icon = self._game_display(name)
            row_widget = QWidget()
            row = QHBoxLayout(row_widget)
            row.setContentsMargins(0, 2, 0, 2)
            row.setSpacing(12)
            icon_lbl = QLabel()
            icon_lbl.setPixmap(icon.pixmap(QSize(72, 40)))
            icon_lbl.setStyleSheet("background: transparent;")
            row.addWidget(icon_lbl)
            name_lbl = QLabel(display_name)
            name_lbl.setStyleSheet(
                f"color: {THEME.on_surface}; font-size: 13px; background: transparent;"
            )
            row.addWidget(name_lbl)
            row.addStretch()
            remove_btn = QPushButton("Remove")
            remove_btn.setProperty("class", "OutlinedButton")
            remove_btn.setCursor(Qt.CursorShape.PointingHandCursor)
            remove_btn.clicked.connect(
                lambda _checked=False, process_name=name: self._remove_game_name(process_name)
            )
            row.addWidget(remove_btn)
            self.game_names_layout.addWidget(row_widget)

    def _on_game_mode_toggled(self, checked: bool) -> None:
        self._patch_config({"game_mode_enabled": bool(checked)})

    def _on_game_mode_changed(self) -> None:
        mode_id = self.game_mode_combo.currentData()
        if mode_id is not None:
            self._patch_config({"game_mode_id": int(mode_id)})

    def _show_game_feedback(self, message: str, body: str = "", tone: str = "warning") -> None:
        self.game_feedback_banner.set_tone(tone)
        self.game_feedback_banner.set_content(message, body)
        self.game_feedback_banner.setVisible(True)

    def _save_game_names(self, names: List[str], previous_names: List[str]) -> bool:
        result = self._patch_config({"game_names": names})
        if not result.get("ok"):
            self.cfg["game_names"] = previous_names
            self._show_game_feedback(
                "Could not save: daemon not running",
                "The process list was not changed. Check that gigamate-core is running, then try again.",
                tone="error",
            )
            self._refresh_game_name_rows()
            return False
        self.game_feedback_banner.setVisible(False)
        self._refresh_game_name_rows()
        return True

    def _open_game_app_picker(self) -> None:
        dialog = DesktopAppPickerDialog(
            scan_desktop_entries(), self._configured_game_names(), parent=self
        )
        if dialog.exec() == QDialog.DialogCode.Accepted:
            self._add_selected_apps(dialog.selected_entries())

    def _add_selected_apps(self, entries: List[DesktopEntry | SteamGame]) -> None:
        previous_names = self._configured_game_names()
        names = list(previous_names)
        seen = {name.casefold() for name in names}
        for entry in entries:
            name = (
                entry.stored_value
                if isinstance(entry, SteamGame)
                else entry.match_name.strip()
            )
            if name and name.casefold() not in seen:
                names.append(name)
                seen.add(name.casefold())
        if names != previous_names:
            self._save_game_names(names, previous_names)

    def _remove_game_name(self, process_name: str) -> None:
        folded = process_name.casefold()
        previous_names = self._configured_game_names()
        names = [name for name in previous_names if name.casefold() != folded]
        self._save_game_names(names, previous_names)

    def _on_prefer_ecores_battery_toggled(self, checked: bool) -> None:
        val = bool(checked)
        try:
            ipc_client.set_cpu_ecores(on_battery=val)
        except Exception:  # noqa: BLE001
            self._patch_config({"prefer_ecores_on_battery": val})
        else:
            self.cfg = {**self.cfg, "prefer_ecores_on_battery": val}

    def _on_sync_power_toggled(self, checked: bool) -> None:
        val = bool(checked)
        if self.cfg.get("acpi_profile") is None:
            self._patch_config({"sync_system_power": val, "acpi_profile": 1})
        else:
            self._patch_config({"sync_system_power": val})
        if val:
            try:
                pid = int(self.cfg.get("acpi_profile") or 1)
            except (TypeError, ValueError):
                pid = 1
            ipc_client.set_profile(pid, quiet=True)

    def _on_auto_gate_toggled(self, checked: bool) -> None:
        if checked:
            fresh = self._load_config()
            if not fresh.get("dgpu_gate_disclaimer_accepted", False):
                res = QMessageBox.warning(
                    self,
                    DGPU_DISCLAIMER_TITLE,
                    DGPU_DISCLAIMER_TEXT,
                    QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.Cancel,
                    QMessageBox.StandardButton.Cancel,
                )
                if res != QMessageBox.StandardButton.Yes:
                    self.auto_gate_switch.switch.blockSignals(True)
                    self.auto_gate_switch.switch.setChecked(False)
                    self.auto_gate_switch.switch.blockSignals(False)
                    return
                self._patch_config({"dgpu_gate_disclaimer_accepted": True})

            self._patch_config({"dgpu_power_mode": DGPU_MODE_AUTO})

            # Coerce battery_profile_id if it was Performance (2) or Gaming (3)
            fresh_after = self._load_config()
            try:
                bat_pid = int(fresh_after.get("battery_profile_id", 0))
            except (TypeError, ValueError):
                bat_pid = 0
            if bat_pid in (2, 3):
                safe_rows = [p for p, _n in self._enabled_discovered_profiles(fresh_after) if p not in (2, 3)]
                fallback_pid = 0 if any(p == 0 for p in safe_rows) else (safe_rows[0] if safe_rows else 0)
                self._patch_config({"battery_profile_id": fallback_pid})
        else:
            self._patch_config({"dgpu_power_mode": DGPU_MODE_OPTIMUS})
            snap = ipc_client.snapshot()
            dgpu = snap.get("dgpu") if snap.get("ok") and isinstance(snap.get("dgpu"), dict) else {}
            if dgpu.get("gated"):
                ipc_client.gpu_gate_on()

        self.reload_from_config()

    @staticmethod
    def _format_power_managers_text(power_info: Dict[str, object]) -> str:
        managers = power_info.get("managers") or []
        managers_text = ", ".join(str(m) for m in managers) if managers else "None detected"
        tlp_summary = str(power_info.get("tlp_summary") or "").strip()
        if tlp_summary:
            return f"Detected power managers: {managers_text} — {tlp_summary}"
        return f"Detected power managers: {managers_text}"

    def _refresh_power_info(self) -> None:
        self._power_info = self._fetch_power_info()
        self.power_managers_lbl.setText(self._format_power_managers_text(self._power_info))

    def _update_ac_mode_description(self) -> None:
        desc_map = {
            "off": (
                "Manual only: GigaMate will not automatically change your power profile when plugging or unplugging AC."
            ),
            "follow_system": (
                "Mirroring system profile changes from TLP, KDE PowerDevil, or GNOME power-profiles-daemon "
                "into Gigabyte EC & keyboard RGB."
            ),
            "switch": (
                "GigaMate switches both Gigabyte EC (including Gaming on AC) and your OS power backend "
                "automatically on plug/unplug."
            ),
        }
        self.ac_mode_desc_lbl.setText(desc_map.get(self._ac_profile_mode, ""))

        recommended_mode = self._power_info.get("recommended_mode")
        for key, card in self._ac_mode_cards.items():
            card.set_recommended(key == recommended_mode)

    def _sync_ac_visibility(self) -> None:
        self._refresh_power_info()
        self._update_ac_mode_description()

        conflicts = list(self._power_info.get("conflicts") or [])
        has_conflicts = bool(conflicts) or bool(self._power_info.get("has_external_ac_switching", False))
        formatted_conflicts = []
        for c in conflicts:
            if isinstance(c, dict):
                name = str(c.get("name") or c.get("id") or "external")
                detail = str(c.get("detail") or "").strip()
                formatted_conflicts.append(f"{name} ({detail})" if detail else name)
            else:
                formatted_conflicts.append(str(c))
        conflict_list = ", ".join(formatted_conflicts) if formatted_conflicts else "an external power manager"

        is_switch = self._ac_profile_mode == "switch"
        self.ac_selectors_widget.setVisible(is_switch)

        # Lock system power sync ON whenever GigaMate-Driven mode is active
        if is_switch:
            self.chk_sync_power.switch.blockSignals(True)
            self.chk_sync_power.switch.setChecked(True)
            self.chk_sync_power.switch.blockSignals(False)
            self.chk_sync_power.setEnabled(False)
            self.chk_sync_power.subtitle_lbl.setText(
                "Always active in GigaMate-Driven mode — aligns Linux power-profiles-daemon & Dynamic Boost with your active fan mode."
            )
        else:
            self.chk_sync_power.setEnabled(True)
            self.chk_sync_power.subtitle_lbl.setText(
                "Aligns Linux power-profiles-daemon and NVIDIA/AMD Dynamic Boost with your active fan mode."
            )

        dgpu_mode = str(self.cfg.get("dgpu_power_mode", DGPU_MODE_OPTIMUS))
        self.dgpu_battery_guard_banner.setVisible(is_switch and dgpu_mode in ("auto", "eco"))

        if is_switch and has_conflicts:
            self.gigamate_sole_banner.setVisible(False)
            self.tlp_warning_banner.set_body(
                f"{conflict_list} also switches profiles on AC/battery. "
                "Deactivate conflicts so GigaMate owns AC/battery, or switch to Follow System."
            )
            self.tlp_warning_banner.setVisible(True)
            self.conflict_actions_widget.setVisible(True)
        elif is_switch and not has_conflicts:
            self.tlp_warning_banner.setVisible(False)
            self.conflict_actions_widget.setVisible(False)
            self.gigamate_sole_banner.setVisible(True)
        else:
            self.tlp_warning_banner.setVisible(False)
            self.conflict_actions_widget.setVisible(False)
            self.gigamate_sole_banner.setVisible(False)

        self.btn_restore_handoff.setVisible((not is_switch) and self._has_handoff_to_restore())

    def _set_ac_mode(self, mode: str, persist: bool = True) -> None:
        if mode not in self._ac_mode_cards:
            mode = "off"
        self._ac_profile_mode = mode
        for key, card in self._ac_mode_cards.items():
            card.set_selected(key == mode)
        if persist:
            self._patch_config({"ac_profile_mode": mode})
            if mode == "switch" and not self.chk_sync_power.switch.isChecked():
                self.chk_sync_power.switch.setChecked(True)
        if mode != "switch" and self._has_handoff_to_restore():
            self.ac_action_status_lbl.setText(
                "Previously paused power manager rules can be restored anytime using the button below."
            )
        self._sync_ac_visibility()

    def _on_fallback_follow_clicked(self) -> None:
        self._set_ac_mode("follow_system", persist=True)

    def _on_deactivate_conflicts_clicked(self) -> None:
        if self._power_action_thread is not None and self._power_action_thread.isRunning():
            return
        reply = QMessageBox.question(
            self,
            "Deactivate External AC Switchers?",
            "GigaMate will ask for administrator permission (pkexec) to pause "
            "conflicting AC/battery services (TLP / power-profiles-daemon / tuned) "
            "so GigaMate owns AC/battery switching cleanly.\n\n"
            "You can restore them anytime from this page.",
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
            QMessageBox.StandardButton.Yes,
        )
        if reply != QMessageBox.StandardButton.Yes:
            return
        self.btn_deactivate_conflicts.setEnabled(False)
        self.btn_fallback_follow.setEnabled(False)
        self.ac_action_status_lbl.setText("Deactivating conflicting power managers…")
        self._power_action_thread = _PowerActionThread(self._run_handoff, "deactivate", parent=self)
        self._power_action_thread.finished_result.connect(self._on_deactivate_conflicts_finished)
        self._power_action_thread.start()

    def _on_deactivate_conflicts_finished(self, ok: bool, msg: str) -> None:
        self.btn_deactivate_conflicts.setEnabled(True)
        self.btn_fallback_follow.setEnabled(True)
        self.ac_action_status_lbl.setText(msg)
        self._sync_ac_visibility()

    def _on_restore_handoff_clicked(self) -> None:
        if self._power_action_thread is not None and self._power_action_thread.isRunning():
            return
        self.btn_restore_handoff.setEnabled(False)
        self.ac_action_status_lbl.setText("Restoring paused power managers…")
        self._power_action_thread = _PowerActionThread(self._run_handoff, "restore", parent=self)
        self._power_action_thread.finished_result.connect(self._on_restore_handoff_finished)
        self._power_action_thread.start()

    def _on_restore_handoff_finished(self, ok: bool, msg: str) -> None:
        self.btn_restore_handoff.setEnabled(True)
        self.ac_action_status_lbl.setText(msg)
        self._sync_ac_visibility()

    def _on_ac_profile_changed(self) -> None:
        pid = self.ac_profile_combo.currentData()
        if pid is not None:
            self._patch_config({"ac_profile_id": int(pid)})

    def _on_battery_profile_changed(self) -> None:
        pid = self.battery_profile_combo.currentData()
        if pid is not None:
            self._patch_config({"battery_profile_id": int(pid)})

    def _on_idle_timeout_changed(self) -> None:
        secs = self.idle_combo.currentData()
        if secs is None:
            return
        secs_int = int(secs)
        enabled = secs_int != 0
        self.keep_on_ac_row.setEnabled(enabled)
        self.internal_only_row.setEnabled(enabled)
        if enabled:
            self._patch_config({"idle_off_enabled": True, "idle_timeout_sec": secs_int})
        else:
            self._patch_config({"idle_off_enabled": False})

    def _on_idle_keep_ac_toggled(self, checked: bool) -> None:
        self._patch_config({"idle_keep_on_ac": bool(checked)})

    def _on_idle_internal_only_toggled(self, checked: bool) -> None:
        self._patch_config({"idle_internal_only": bool(checked)})

    def _on_lights_off_toggled(self, checked: bool) -> None:
        self.lights_off_times_widget.setEnabled(checked)
        self._patch_config({"lights_off_enabled": bool(checked)})

    def _on_lights_off_time_changed(self) -> None:
        start = (
            f"{int(self.lights_off_start_hour_combo.currentData()):02d}:"
            f"{int(self.lights_off_start_minute_combo.currentData()):02d}"
        )
        end = (
            f"{int(self.lights_off_end_hour_combo.currentData()):02d}:"
            f"{int(self.lights_off_end_minute_combo.currentData()):02d}"
        )
        self._patch_config({"lights_off_start": start, "lights_off_end": end})

    def _on_startup_apply_toggled(self, checked: bool) -> None:
        self._patch_config({"startup_apply": bool(checked)})

    def _on_dgpu_auto_toggled(self, checked: bool) -> None:
        self._patch_config({"dgpu_undervolt_auto": bool(checked)})

    def _on_auto_cal_toggled(self, checked: bool) -> None:
        self._patch_config({"charge_calibration_auto": bool(checked)})

    def _on_cal_interval_clicked(self, days: int) -> None:
        self._patch_config({"charge_calibration_interval_days": days})
        for d, btn in self.interval_buttons.items():
            btn.blockSignals(True)
            btn.setChecked(d == days)
            btn.blockSignals(False)

    def _all_discovered_profiles(self) -> List[Tuple[int, str]]:
        res = ipc_client.get_power_limits()
        raw_list = res.get("profiles") if res.get("ok") else None
        if not isinstance(raw_list, list) or not raw_list:
            caps = ipc_client.get_capabilities()
            raw_list = caps.get("acpi_profiles") if caps.get("ok") else None
        if isinstance(raw_list, list) and raw_list:
            rows: List[Tuple[int, str]] = []
            for item in raw_list:
                if isinstance(item, dict) and "id" in item:
                    try:
                        pid = int(item["id"])
                    except (TypeError, ValueError):
                        continue
                    rows.append((pid, str(item.get("name") or f"Profile {pid}")))
            if rows:
                return sorted(rows, key=lambda pair: pair[0])
        return list(_PROFILE_NAMES)

    def _enabled_discovered_profiles(self, cfg: Optional[dict] = None) -> List[Tuple[int, str]]:
        all_rows = self._all_discovered_profiles()
        as_dict = {pid: {"name": name} for pid, name in all_rows}
        enabled = enabled_acpi_profiles(as_dict, cfg if cfg is not None else self.cfg)
        return [(int(pid), (meta or {}).get("name", f"Profile {pid}")) for pid, meta in sorted(enabled.items())]

    def _refresh_profile_rgb_rows(self) -> None:
        disabled_set = {
            int(x) for x in (self.cfg.get("disabled_profiles") or []) if not isinstance(x, bool)
        }
        rgb_on = bool(self.profile_rgb_switch.switch.isChecked())
        for pid, (lbl, swatch, base_name) in self._profile_color_rows.items():
            is_disabled = pid in disabled_set
            lbl.setText(f"{base_name} (Disabled in Settings)" if is_disabled else base_name)
            lbl_color = THEME.on_surface_muted if is_disabled else THEME.on_surface
            lbl.setStyleSheet(
                f"color: {lbl_color}; font-size: 13px; font-weight: 500; background: transparent;"
            )
            swatch.setEnabled(rgb_on and not is_disabled)
            swatch.setCursor(
                Qt.CursorShape.PointingHandCursor
                if (rgb_on and not is_disabled)
                else Qt.CursorShape.ArrowCursor
            )
            self._update_swatch_style(
                pid, profile_rgb_for(self.cfg, pid), disabled=is_disabled
            )

    def refresh_profiles(self) -> None:
        """Refresh disabled-profile state for colour swatches and profile combos."""
        self.cfg = self._load_config()
        self._refresh_profile_rgb_rows()

        enabled_rows = self._enabled_discovered_profiles(self.cfg)
        enabled_profile_ids = {pid for pid, _name in enabled_rows}
        self.game_mode_combo.blockSignals(True)
        self.game_mode_combo.clear()
        for pid, name in _PROFILE_NAMES:
            if pid in (2, 3) and pid in enabled_profile_ids:
                self.game_mode_combo.addItem(name, pid)
        self.game_mode_combo.blockSignals(False)

        dgpu_mode = str(self.cfg.get("dgpu_power_mode", DGPU_MODE_OPTIMUS))
        gate_active = dgpu_mode in ("auto", "eco")

        self.ac_profile_combo.blockSignals(True)
        self.ac_profile_combo.clear()
        for pid, name in enabled_rows:
            self.ac_profile_combo.addItem(name, pid)
        try:
            ac_target = int(self.cfg.get("ac_profile_id", 1))
        except (TypeError, ValueError):
            ac_target = 1
        ac_idx = self.ac_profile_combo.findData(ac_target)
        self.ac_profile_combo.setCurrentIndex(ac_idx if ac_idx >= 0 else 0)
        self.ac_profile_combo.blockSignals(False)

        self.battery_profile_combo.blockSignals(True)
        self.battery_profile_combo.clear()
        for pid, name in enabled_rows:
            if gate_active and pid in (2, 3):
                continue
            self.battery_profile_combo.addItem(name, pid)
        try:
            bat_target = int(self.cfg.get("battery_profile_id", 0))
        except (TypeError, ValueError):
            bat_target = 0
        bat_idx = self.battery_profile_combo.findData(bat_target)
        self.battery_profile_combo.setCurrentIndex(bat_idx if bat_idx >= 0 else 0)
        self.battery_profile_combo.blockSignals(False)

    def reload_from_config(self) -> None:
        """Reload and refresh all 5 cards cleanly without emitting spurious signals."""
        snap = ipc_client.snapshot()
        if snap.get("ok") and snap.get("transition_running"):
            return
        if snap.get("ok") and isinstance(snap.get("config"), dict):
            self.cfg = dict(snap["config"])
        else:
            self.cfg = self._load_config()

        caps = ipc_client.get_capabilities()
        caps_ok = bool(caps.get("ok"))

        # Card 1: AC / Battery & dGPU Auto-Gate
        dgpu_gate_supported = bool(caps.get("dgpu_gate_supported", False)) if caps_ok else False
        self.auto_gate_switch.setVisible(dgpu_gate_supported)
        self.auto_gate_switch.switch.blockSignals(True)
        self.auto_gate_switch.switch.setChecked(
            str(self.cfg.get("dgpu_power_mode", DGPU_MODE_OPTIMUS)) == DGPU_MODE_AUTO
        )
        self.auto_gate_switch.switch.blockSignals(False)

        hybrid_cpu_supported = bool(caps.get("hybrid_cpu_supported", False)) if caps_ok else False
        self.prefer_ecores_battery_switch.setVisible(hybrid_cpu_supported)
        self.prefer_ecores_battery_switch.switch.blockSignals(True)
        self.prefer_ecores_battery_switch.switch.setChecked(
            bool(self.cfg.get("prefer_ecores_on_battery", False))
        )
        self.prefer_ecores_battery_switch.switch.blockSignals(False)

        mode = str(self.cfg.get("ac_profile_mode", "off"))
        self._ac_profile_mode = mode if mode in self._ac_mode_cards else "off"
        for key, card in self._ac_mode_cards.items():
            card.set_selected(key == self._ac_profile_mode)
        self._sync_ac_visibility()

        # Card 2: Profile RGB & System Power Sync
        self.profile_rgb_switch.switch.blockSignals(True)
        self.profile_rgb_switch.switch.setChecked(bool(self.cfg.get("profile_rgb_enabled", False)))
        self.profile_rgb_switch.switch.blockSignals(False)
        self.refresh_profiles()

        self.chk_sync_power.switch.blockSignals(True)
        self.chk_sync_power.switch.setChecked(
            True if self._ac_profile_mode == "switch" else bool(self.cfg.get("sync_system_power", False))
        )
        self.chk_sync_power.switch.blockSignals(False)
        self._sync_ac_visibility()

        # Card 3: Process-Triggered Power Profile
        self.game_mode_switch.switch.blockSignals(True)
        self.game_mode_switch.switch.setChecked(bool(self.cfg.get("game_mode_enabled", False)))
        self.game_mode_switch.switch.blockSignals(False)

        try:
            game_mode_id = int(self.cfg.get("game_mode_id", 3))
        except (TypeError, ValueError):
            game_mode_id = 3
        self.game_mode_combo.blockSignals(True)
        game_mode_idx = self.game_mode_combo.findData(game_mode_id)
        self.game_mode_combo.setCurrentIndex(game_mode_idx if game_mode_idx >= 0 else 0)
        self.game_mode_combo.blockSignals(False)
        self._refresh_game_name_rows()

        # Card 4: Keyboard Idle Sleep
        idle_enabled = bool(self.cfg.get("idle_off_enabled", False))
        try:
            idle_sec_raw = int(self.cfg.get("idle_timeout_sec", 60))
        except (TypeError, ValueError):
            idle_sec_raw = 60
        timeout_sec = nearest_idle_step(idle_sec_raw) if idle_enabled else 0
        self.idle_combo.blockSignals(True)
        idx = self.idle_combo.findData(timeout_sec)
        self.idle_combo.setCurrentIndex(idx if idx >= 0 else 0)
        self.idle_combo.blockSignals(False)

        self.keep_on_ac_row.setEnabled(idle_enabled)
        self.keep_on_ac_row.switch.blockSignals(True)
        self.keep_on_ac_row.switch.setChecked(bool(self.cfg.get("idle_keep_on_ac", False)))
        self.keep_on_ac_row.switch.blockSignals(False)

        self.internal_only_row.setEnabled(idle_enabled)
        self.internal_only_row.switch.blockSignals(True)
        self.internal_only_row.switch.setChecked(bool(self.cfg.get("idle_internal_only", False)))
        self.internal_only_row.switch.blockSignals(False)

        lights_off_enabled = bool(self.cfg.get("lights_off_enabled", False))
        self.lights_off_row.switch.blockSignals(True)
        self.lights_off_row.switch.setChecked(lights_off_enabled)
        self.lights_off_row.switch.blockSignals(False)
        self.lights_off_times_widget.setEnabled(lights_off_enabled)
        for hour_combo, minute_combo, key, default in (
            (self.lights_off_start_hour_combo, self.lights_off_start_minute_combo, "lights_off_start", "23:00"),
            (self.lights_off_end_hour_combo, self.lights_off_end_minute_combo, "lights_off_end", "07:00"),
        ):
            try:
                hour_text, minute_text = str(self.cfg.get(key, default)).split(":")
                hour, minute = int(hour_text), int(minute_text)
                if not (0 <= hour < 24 and 0 <= minute < 60):
                    raise ValueError
            except (TypeError, ValueError):
                hour, minute = (int(part) for part in default.split(":"))
            for combo, value in ((hour_combo, hour), (minute_combo, minute)):
                combo.blockSignals(True)
                combo.setCurrentIndex(combo.findData(value))
                combo.blockSignals(False)

        # Card 5: Boot & BMS Calibration
        self.chk_startup_apply.switch.blockSignals(True)
        self.chk_startup_apply.switch.setChecked(bool(self.cfg.get("startup_apply", False)))
        self.chk_startup_apply.switch.blockSignals(False)

        self.chk_dgpu_auto.switch.blockSignals(True)
        self.chk_dgpu_auto.switch.setChecked(bool(self.cfg.get("dgpu_undervolt_auto", True)))
        self.chk_dgpu_auto.switch.blockSignals(False)

        bms_supported = bool(
            caps_ok and caps.get("battery_present", False) and caps.get("has_battery_limit", False)
        )
        self._bms_divider.setVisible(bms_supported)
        self.auto_cal_chk.setVisible(bms_supported)
        self.interval_row_widget.setVisible(bms_supported)
        self.last_full_label.setVisible(bms_supported)

        if bms_supported:
            self.auto_cal_chk.switch.blockSignals(True)
            self.auto_cal_chk.switch.setChecked(bool(self.cfg.get("charge_calibration_auto", False)))
            self.auto_cal_chk.switch.blockSignals(False)

            try:
                interval_days = int(self.cfg.get("charge_calibration_interval_days", 30))
            except (TypeError, ValueError):
                interval_days = 30
            for d, btn in self.interval_buttons.items():
                btn.blockSignals(True)
                btn.setChecked(d == interval_days)
                btn.blockSignals(False)

            try:
                last_full = int(self.cfg.get("last_full_charge_ts", 0) or 0)
            except (TypeError, ValueError):
                last_full = 0
            if last_full > 0:
                days_ago = max(0, int((time.time() - last_full) / 86400))
                if days_ago == 0:
                    age_str = "Today"
                elif days_ago == 1:
                    age_str = "Yesterday"
                else:
                    age_str = f"{days_ago} days ago"
                self.last_full_label.setText(f"Last full charge calibration: {age_str}")
            else:
                self.last_full_label.setText("Last full charge calibration: Never recorded")

    def showEvent(self, event) -> None:  # type: ignore[override]
        super().showEvent(event)
        self.reload_from_config()
