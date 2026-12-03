"""Pure UI constants and path helpers for GigaMate Center (zero hardware/backend imports)."""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path
import re
import shutil
import subprocess
from typing import Any, Dict, List, Optional, Tuple

from .. import __version__ as VERSION

CONFIG_DIR: Path = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "gigamate"
CONFIG_FILE: Path = CONFIG_DIR / "config.json"
LEGACY_CONFIG_FILE: Path = (
    Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config"))
    / "gigabyte-keyboard-rgb"
    / "config.json"
)


def get_runtime_dir() -> Path:
    """Return a private per-user runtime directory."""
    candidates: List[Path] = []
    env = os.environ.get("XDG_RUNTIME_DIR")
    if env:
        candidates.append(Path(env))
    candidates.append(Path(f"/run/user/{os.getuid()}"))
    for candidate in candidates:
        if candidate.is_dir() and os.access(candidate, os.W_OK):
            return candidate

    fallback = Path(f"/tmp/gigamate-{os.getuid()}")
    try:
        fallback.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(fallback, 0o700)
    except OSError:
        return Path("/tmp")
    return fallback


def get_center_socket_path() -> str:
    """Return the fixed unix socket path used by the single Center GUI instance."""
    return str(get_runtime_dir() / f"gigamate-center-{os.getuid()}.sock")


def get_center_ipc_paths() -> Tuple[str, str]:
    """Return the fixed (socket, lock) paths used by the single Center GUI instance."""
    runtime_dir = get_runtime_dir()
    sock_path = str(runtime_dir / f"gigamate-center-{os.getuid()}.sock")
    lock_path = str(runtime_dir / f"gigamate-center-{os.getuid()}.lock")
    return sock_path, lock_path


def resolve_icon(name: str) -> str:
    """Resolve an icon name to an SVG file path, falling back to theme icon name."""
    here = Path(__file__).resolve()
    candidates = [
        here.parent.parent.parent.parent / "data" / f"{name}.svg",
        Path.home() / ".local" / "share" / "icons" / "hicolor" / "scalable" / "apps" / f"{name}.svg",
        Path(f"/usr/share/icons/hicolor/scalable/apps/{name}.svg"),
    ]
    for path in candidates:
        if path.exists():
            return str(path)
    return name


ICON_NAMES: Tuple[str, ...] = (
    "gigamate",
    "gigamate-nvidia",
    "gigamate-amd",
    "gigamate-update",
    "gigamate-nvidia-update",
    "gigamate-amd-update",
)
ICON_PATHS: Dict[str, str] = {name: resolve_icon(name) for name in ICON_NAMES}


# Keyboard backlight idle-timeout steps (0 = Off).
IDLE_STEP_OFF: int = 0
IDLE_TIMEOUT_STEPS: List[Tuple[int, str]] = [
    (IDLE_STEP_OFF, "Off"),
    (10, "10 seconds"),
    (30, "30 seconds"),
    (60, "1 minute"),
    (120, "2 minutes"),
    (300, "5 minutes"),
    (900, "15 minutes"),
]


def idle_step_label(step: int) -> str:
    """Human label for a keyboard idle timeout step."""
    for secs, label in IDLE_TIMEOUT_STEPS:
        if secs == step:
            return label
    return f"{step} seconds"


def nearest_idle_step(seconds: int) -> int:
    """Map an arbitrary stored timeout (seconds) to the closest selectable step."""
    best = IDLE_TIMEOUT_STEPS[1][0]
    best_diff = abs(seconds - best)
    for secs, _label in IDLE_TIMEOUT_STEPS[1:]:
        diff = abs(seconds - secs)
        if diff < best_diff:
            best, best_diff = secs, diff
    return best


# Named keyboard palette colours (matches HID LampArray palette).
PALETTE_HEX: Dict[str, str] = {
    "red": "#ff0000",
    "green": "#00ff00",
    "yellow": "#ffff00",
    "blue": "#0000ff",
    "orange": "#ff8000",
    "dark_yellow": "#808000",
    "purple": "#8000ff",
    "light_purple": "#c080ff",
    "white": "#ffffff",
    "light_blue": "#80c0ff",
    "blush_pink": "#ff80c0",
}
COLOR_HEX: Dict[str, str] = PALETTE_HEX

# Quick colour swatch presets for Keyboard Studio.
RGB_PRESETS: Tuple[str, ...] = (
    "#FFFFFF",
    "#14B8A6",
    "#38BDF8",
    "#3B82F6",
    "#8B5CF6",
    "#FF6B2B",
    "#F59E0B",
    "#EF4444",
)

# Canonical ACPI fan/power profile display names.
PROFILE_NAMES: Tuple[Tuple[int, str], ...] = (
    (0, "Quiet"),
    (1, "Balanced"),
    (2, "Performance"),
    (3, "Gaming"),
)

# Pure UI helpers for RGB lighting config interpretation (no hardware/backend imports).
_HEX_COLOR_RE = re.compile(r"^#?([0-9a-fA-F]{6})$")
MIN_BRIGHTNESS_PCT: int = 5
LEGACY_BRIGHTNESS_TO_PCT: Dict[int, int] = {0: 0, 1: 25, 2: 100}


def pct_to_legacy_brightness(pct: int) -> int:
    """Map continuous 0..100% brightness to legacy 0/1/2 levels."""
    p = max(0, min(100, int(pct)))
    if p <= 0:
        return 0
    if p <= 60:
        return 1
    return 2


def sanitize_rgb_hex(val: Any) -> Optional[str]:
    """Normalize a 6-digit hex colour string to '#rrggbb', or return None."""
    if not isinstance(val, str):
        return None
    m = _HEX_COLOR_RE.match(val.strip())
    if not m:
        return None
    return f"#{m.group(1).lower()}"


def effective_brightness_pct(cfg: Dict[str, Any]) -> int:
    """Return clamped 0..100 brightness_pct from cfg, or map legacy brightness."""
    if not isinstance(cfg, dict):
        return 100
    val = cfg.get("brightness_pct")
    if val is not None and not isinstance(val, bool):
        try:
            pct = max(0, min(100, int(val)))
            if 0 < pct < MIN_BRIGHTNESS_PCT:
                pct = MIN_BRIGHTNESS_PCT
            return pct
        except (TypeError, ValueError):
            pass
    try:
        legacy = int(cfg.get("brightness", 2))
    except (TypeError, ValueError):
        legacy = 2
    return LEGACY_BRIGHTNESS_TO_PCT.get(legacy, 100)


def is_rgb_enabled(cfg: Dict[str, Any]) -> bool:
    """Return False when RGB lighting is explicitly disabled or brightness is 0."""
    if not isinstance(cfg, dict):
        return True
    if cfg.get("rgb_enabled") is False:
        return False
    if cfg.get("brightness_pct") == 0:
        return False
    if cfg.get("brightness_pct") is None:
        try:
            if int(cfg.get("brightness", 2)) == 0:
                return False
        except (TypeError, ValueError):
            pass
    return True


def effective_rgb_hex(cfg: Dict[str, Any]) -> str:
    """Return normalized '#rrggbb' from cfg['rgb_hex'], or fallback to PALETTE_HEX."""
    if not isinstance(cfg, dict):
        return "#ffffff"
    norm = sanitize_rgb_hex(cfg.get("rgb_hex"))
    if norm is not None:
        return norm
    return PALETTE_HEX.get(str(cfg.get("colour", "white") or "white"), "#ffffff")


# Discrete GPU power-gate modes and hardware disclaimer (pure UI constants).
DGPU_MODE_OPTIMUS: str = "optimus"
DGPU_MODE_ECO: str = "eco"
DGPU_MODE_AUTO: str = "auto"
DGPU_VALID_MODES: Tuple[str, ...] = (DGPU_MODE_OPTIMUS, DGPU_MODE_ECO, DGPU_MODE_AUTO)

DGPU_DISCLAIMER_TITLE: str = "dGPU Power Gate — Hardware Notice"
DGPU_DISCLAIMER_TEXT: str = (
    "dGPU Power Gate cuts the discrete GPU PCIe power rail via auto-discovered ACPI "
    "(_OFF/_PS3) and removes its PCI device (~0 W idle draw).\n\n"
    "• Optimus is always the safe default.\n"
    "• ECO / Auto rail gating is firmware-dependent (verified on Gigabyte AERO X16 1VH "
    "AMD + NVIDIA; untested models may hit ACPI wake timeouts or require a reboot to recover).\n"
    "• HDMI/DisplayPort outputs wired directly to the dGPU stop working while gated off, "
    "and desktop audio pauses briefly (~0.5 s) while detaching HDMI audio.\n"
    "• Active apps holding the dGPU must close or suspend before cutting power.\n\n"
    "Continue with hardware rail gating?"
)

# Default per-profile keyboard RGB accent map.
DEFAULT_PROFILE_RGB_MAP: Dict[str, str] = {
    "0": "#2563eb",
    "1": "#00b4a0",
    "2": "#f59e0b",
    "3": "#ef4444",
}


def profile_rgb_for(cfg: Dict[str, Any], profile_id: int) -> str:
    """Return sanitized '#rrggbb' for profile_id from cfg['profile_rgb_map']."""
    key = str(profile_id)
    raw_map = cfg.get("profile_rgb_map") if isinstance(cfg, dict) else None
    if isinstance(raw_map, dict) and key in raw_map:
        sanitized = sanitize_rgb_hex(raw_map[key])
        if sanitized is not None:
            return sanitized
    fallback = DEFAULT_PROFILE_RGB_MAP.get(key)
    if fallback is not None:
        return fallback
    return "#ffffff"


def sanitize_disabled_profiles(value: Any) -> List[int]:
    """Return deduplicated list of integer profile IDs from a config value."""
    if value is None or isinstance(value, (str, bytes, dict)):
        return []
    try:
        it = iter(value)
    except TypeError:
        return []
    seen = set()
    out: List[int] = []
    for item in it:
        if isinstance(item, bool):
            continue
        try:
            pid = int(item)
        except (TypeError, ValueError):
            continue
        if pid not in seen:
            seen.add(pid)
            out.append(pid)
    return out


def enabled_acpi_profiles(
    discovered: Dict[Any, Any],
    cfg: Optional[Dict[str, Any]] = None,
) -> Dict[Any, Any]:
    """Filter discovered ACPI profiles by removing user-disabled IDs.

    Always keeps at least one profile active: if all discovered profiles
    would be filtered out, returns a shallow copy of ``discovered``.
    """
    if not isinstance(discovered, dict):
        return {}
    disabled = set(
        sanitize_disabled_profiles(
            cfg.get("disabled_profiles", []) if isinstance(cfg, dict) else []
        )
    )
    filtered = {pid: info for pid, info in discovered.items() if int(pid) not in disabled}
    if not filtered and discovered:
        return dict(discovered)
    return filtered


# Discrete GPU NVML tuning bounds & transition staleness (pure UI constants).
DGPU_MAX_OFFSET_MHZ: int = 255
DGPU_MAX_CLOCK_MHZ: int = 4000
DGPU_MAX_CLOCK_HEADROOM: int = 300
DGPU_MAX_CLOCK_SPAN: int = 800
DGPU_MEM_OFFSET_MIN_MHZ: int = -1000
DGPU_MEM_OFFSET_MAX_MHZ: int = 2000
DGPU_TRANSITION_STALE_SEC: float = 150.0


def format_gpu_status_text(
    present: bool,
    gated_off: bool,
    status: Optional[str],
    power_state: Optional[str] = None,
) -> str:
    """Human-readable GPU power status suitable for UI display."""
    if not present:
        return "Not present"
    if gated_off or status == "gated_off":
        return "Off (gated)"
    if status == "suspended":
        return f"Asleep ({power_state})" if power_state else "Asleep"
    if status == "active":
        return f"Awake ({power_state})" if power_state else "Awake"
    if status in ("suspending", "resuming"):
        label = status.capitalize()
        return f"{label} ({power_state})" if power_state else label
    if power_state:
        return f"Unknown ({power_state})"
    return "Unknown"


# USB-C PD power budget geometry, disclaimer & pure envelope math (zero I/O).
USBC_MIN_PD_WATTS: int = 90
USBC_MIN_CPU_WATTS: int = 15
USBC_MAX_CTGP_OFFSET_W: int = 10
USBC_MIN_BUFFER_PCT: int = 15
USBC_MAX_BUFFER_PCT: int = 25
USBC_DEFAULT_BUFFER_PCT: int = 25
USBC_MIN_BUFFER_W: int = 15

USBC_DISCLAIMER_TITLE: str = "Enable USB-C PD Power Budget?"
USBC_DISCLAIMER_TEXT: str = (
    "USB-C PD Power Budget overrides NVIDIA's 30 W \"Undersized Power Source\" cap "
    "when connected to a >= 90 W USB-C PD charger.\n\n"
    "• Safety buffer: GigaMate reserves 15%–25% of the detected charger capacity (default 25%, minimum 15 W) "
    "for display, chassis electronics, and VRM conversion losses, and clamps CPU + GPU limits "
    "to fit inside the remaining silicon budget.\n"
    "• Battery drain guard: If sustained battery drain exceeds 3 W for 5 seconds (or battery "
    "drops below 15%), GigaMate automatically trims CPU, then GPU power, and steps back toward "
    "30 W / 20 W.\n"
    "• Firmware & charger note: Under sudden combined spikes, some third-party USB-C bricks or "
    "cables can trip charger over-current protection. Lower the GPU split or turn this off if "
    "your charger resets."
)


@dataclass(frozen=True)
class UsbcBudgetEnvelope:
    """Computed safe power envelope for a given charger & GPU hardware capability set."""

    supported: bool
    reason: str
    detected_charger_w: Optional[int]
    buffer_w: int
    silicon_budget_w: int
    gpu_min_w: int
    gpu_max_w: int
    default_gpu_w: int
    cpu_floor_w: int
    has_ctgp_ctrl: bool = False
    has_cpu_ppt_ctrl: bool = False
    has_dyn_boost_ctrl: bool = False
    buffer_pct: int = USBC_DEFAULT_BUFFER_PCT


def compute_usbc_budget_envelope(
    detected_w: Optional[int],
    default_tgp_w: Optional[int],
    max_constraint_w: Optional[int],
    *,
    has_ctgp_ctrl: bool,
    has_cpu_ppt_ctrl: bool,
    has_dyn_boost_ctrl: bool,
    has_nvidia_gpu: bool = True,
    buffer_pct: int = USBC_DEFAULT_BUFFER_PCT,
) -> UsbcBudgetEnvelope:
    """Compute a safe USB-C PD power envelope and valid GPU split range."""
    pct = max(USBC_MIN_BUFFER_PCT, min(USBC_MAX_BUFFER_PCT, int(buffer_pct)))
    base_kwargs: Dict[str, Any] = {
        "detected_charger_w": detected_w,
        "has_ctgp_ctrl": bool(has_ctgp_ctrl),
        "has_cpu_ppt_ctrl": bool(has_cpu_ppt_ctrl),
        "has_dyn_boost_ctrl": bool(has_dyn_boost_ctrl),
        "cpu_floor_w": USBC_MIN_CPU_WATTS,
        "buffer_pct": pct,
    }

    if not has_nvidia_gpu:
        return UsbcBudgetEnvelope(
            supported=False,
            reason="no_nvidia_gpu",
            buffer_w=0,
            silicon_budget_w=0,
            gpu_min_w=0,
            gpu_max_w=0,
            default_gpu_w=0,
            **base_kwargs,
        )

    if detected_w is None:
        tgp_val = int(default_tgp_w or 0)
        return UsbcBudgetEnvelope(
            supported=False,
            reason="unknown_charger_wattage",
            buffer_w=0,
            silicon_budget_w=0,
            gpu_min_w=tgp_val,
            gpu_max_w=tgp_val,
            default_gpu_w=tgp_val,
            **base_kwargs,
        )

    if detected_w < USBC_MIN_PD_WATTS:
        buf = (
            max(USBC_MIN_BUFFER_W, int(round(detected_w * (pct / 100.0))))
            if detected_w > USBC_MIN_BUFFER_W
            else 0
        )
        tgp_val = int(default_tgp_w or 0)
        return UsbcBudgetEnvelope(
            supported=False,
            reason="charger_too_small",
            buffer_w=buf,
            silicon_budget_w=max(0, detected_w - buf),
            gpu_min_w=tgp_val,
            gpu_max_w=tgp_val,
            default_gpu_w=tgp_val,
            **base_kwargs,
        )

    buffer_w = max(USBC_MIN_BUFFER_W, int(round(detected_w * (pct / 100.0))))
    silicon_budget_w = max(0, int(detected_w) - buffer_w)

    if default_tgp_w is None:
        return UsbcBudgetEnvelope(
            supported=False,
            reason="gpu_tgp_unknown",
            buffer_w=buffer_w,
            silicon_budget_w=silicon_budget_w,
            gpu_min_w=0,
            gpu_max_w=0,
            default_gpu_w=0,
            **base_kwargs,
        )

    gpu_min_w = int(default_tgp_w)
    max_safe_gpu_w = silicon_budget_w - USBC_MIN_CPU_WATTS
    if gpu_min_w > max_safe_gpu_w:
        return UsbcBudgetEnvelope(
            supported=False,
            reason="gpu_tgp_exceeds_budget",
            buffer_w=buffer_w,
            silicon_budget_w=silicon_budget_w,
            gpu_min_w=gpu_min_w,
            gpu_max_w=gpu_min_w,
            default_gpu_w=gpu_min_w,
            **base_kwargs,
        )

    ctgp_span = USBC_MAX_CTGP_OFFSET_W if has_ctgp_ctrl else 0
    vbios_cap = int(max_constraint_w) if max_constraint_w is not None else (gpu_min_w + ctgp_span)
    gpu_max_w = max(gpu_min_w, min(gpu_min_w + ctgp_span, vbios_cap, max_safe_gpu_w))
    default_gpu_w = min(gpu_max_w, max(gpu_min_w, gpu_min_w + (gpu_max_w - gpu_min_w) // 2))

    return UsbcBudgetEnvelope(
        supported=True,
        reason="ok",
        buffer_w=buffer_w,
        silicon_budget_w=silicon_budget_w,
        gpu_min_w=gpu_min_w,
        gpu_max_w=gpu_max_w,
        default_gpu_w=default_gpu_w,
        **base_kwargs,
    )


def clamp_usbc_split(desired_gpu_w: int, env: UsbcBudgetEnvelope) -> Tuple[int, int]:
    """Clamp desired GPU target inside ``env`` and return ``(gpu_w, cpu_w)``."""
    gpu_w = max(env.gpu_min_w, min(env.gpu_max_w, int(desired_gpu_w)))
    cpu_w = max(env.cpu_floor_w, env.silicon_budget_w - gpu_w)
    return gpu_w, cpu_w


# Hardware hotkey action identifiers and desktop shortcut helpers (pure UI/desktop).
ACTION_MODE_SWITCH: str = "mode_switch"
ACTION_OPEN_CENTER: str = "open_center"
ACTION_BACKLIGHT_CYCLE: str = "backlight_cycle"
KNOWN_HOTKEY_ACTIONS: Tuple[str, ...] = (
    ACTION_MODE_SWITCH,
    ACTION_OPEN_CENTER,
    ACTION_BACKLIGHT_CYCLE,
)


def desktop_shortcut_command(action: str) -> str:
    """Return the CLI command string for a desktop shortcut action."""
    commands = {
        ACTION_OPEN_CENTER: "gigamate center",
        ACTION_MODE_SWITCH: "gigamate profile next",
        ACTION_BACKLIGHT_CYCLE: "gigamate rgb brightness-cycle",
    }
    if action not in commands:
        raise ValueError(f"Unknown hotkey action: {action!r}")
    return commands[action]


def register_desktop_shortcut(action: str, shortcut: str) -> Tuple[bool, str]:
    """Register a desktop environment global shortcut when supported."""
    cmd = desktop_shortcut_command(action)
    desktop = os.environ.get("XDG_CURRENT_DESKTOP", "").upper()

    kwrite = shutil.which("kwriteconfig6") or shutil.which("kwriteconfig5")
    if kwrite and "KDE" in desktop:
        try:
            subprocess.run(
                [
                    kwrite,
                    "--file",
                    "kglobalshortcutsrc",
                    "--group",
                    f"gigamate-{action}.desktop",
                    "--key",
                    "_launch",
                    f"{shortcut},none,{cmd}",
                ],
                check=True,
            )
            return True, f"Registered KDE shortcut {shortcut} for {cmd}"
        except (subprocess.SubprocessError, OSError) as exc:
            return False, str(exc)

    gsettings = shutil.which("gsettings")
    if gsettings and "GNOME" in desktop:
        base_schema = "org.gnome.settings-daemon.plugins.media-keys"
        binding_path = (
            f"/org/gnome/settings-daemon/plugins/media-keys/"
            f"custom-keybindings/gigamate-{action}/"
        )
        schema = f"{base_schema}.custom-keybinding:{binding_path}"
        try:
            subprocess.run(
                [gsettings, "set", schema, "name", f"GigaMate {action}"],
                check=True,
            )
            subprocess.run(
                [gsettings, "set", schema, "command", cmd],
                check=True,
            )
            subprocess.run(
                [gsettings, "set", schema, "binding", shortcut],
                check=True,
            )
            return True, f"Registered GNOME shortcut {shortcut} for {cmd}"
        except (subprocess.SubprocessError, OSError) as exc:
            return False, str(exc)

    return (
        False,
        "Copy the command above and bind it in your desktop environment's Shortcuts settings.",
    )
