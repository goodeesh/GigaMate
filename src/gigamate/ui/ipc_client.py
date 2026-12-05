"""Thin JSON-RPC IPC client for GigaMate Center (PyQt6 UI) -> gigamate-core."""

from __future__ import annotations

import copy
import json
import os
from pathlib import Path
import socket
import threading
import time
from typing import Any, Dict, Optional, Tuple


_CACHE_LOCK = threading.Lock()
_CACHE: Dict[str, Tuple[float, Dict[str, Any]]] = {}

_READ_ONLY_CMDS = frozenset(
    {
        "snapshot",
        "state.dump",
        "config.get",
        "capabilities.get",
        "power_limits.get",
        "system_power.status",
        "lamparray.diagnose",
        "doctor.run",
        "updates.status",
        "repair.status",
    }
)


def invalidate_cache() -> None:
    """Clear client-side read caches (called automatically on mutating RPCs)."""
    with _CACHE_LOCK:
        _CACHE.clear()


def _cached_rpc(
    key: str,
    ttl_sec: float,
    cmd: str,
    timeout: float = 3.0,
    bypass_cache: bool = False,
    **kwargs: Any,
) -> Dict[str, Any]:
    now = time.monotonic()
    if not bypass_cache:
        with _CACHE_LOCK:
            entry = _CACHE.get(key)
            if entry is not None and (now - entry[0]) < ttl_sec:
                return copy.deepcopy(entry[1])
    res = rpc(cmd, timeout=timeout, **kwargs)
    if res.get("ok"):
        with _CACHE_LOCK:
            _CACHE[key] = (time.monotonic(), copy.deepcopy(res))
    return res


def runtime_dir() -> Path:
    rt = os.environ.get("XDG_RUNTIME_DIR")
    if rt and os.path.isdir(rt):
        return Path(rt)
    p = Path(f"/run/user/{os.getuid()}")
    if p.is_dir():
        return p
    return Path(f"/tmp/gigamate-{os.getuid()}")


def core_socket_path() -> Path:
    return runtime_dir() / f"gigamate-core-{os.getuid()}.sock"


def rpc(cmd: str, timeout: float = 3.0, **kwargs: Any) -> Dict[str, Any]:
    """Send a JSON-RPC request to gigamate-core and return the parsed response."""
    if cmd not in _READ_ONLY_CMDS:
        invalidate_cache()
    payload = {"cmd": cmd, **kwargs}
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(float(timeout))
            s.connect(str(core_socket_path()))
            s.sendall((json.dumps(payload) + "\n").encode("utf-8"))
            chunks = []
            while True:
                data = s.recv(4096)
                if not data:
                    break
                chunks.append(data)
                if b"\n" in data:
                    break
        raw = b"".join(chunks).decode("utf-8", errors="replace").strip()
        if not raw:
            return {"ok": False, "error": "empty_response"}
        res = json.loads(raw.splitlines()[0])
        return res if isinstance(res, dict) else {"ok": False, "error": "invalid_response"}
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def is_daemon_running() -> bool:
    """Return True if gigamate-core's IPC socket exists and responds."""
    if not core_socket_path().exists():
        return False
    res = rpc("config.get", timeout=1.0)
    return bool(res.get("ok"))


# ── Read & Discovery Endpoints (Part 1) ──


def snapshot(overview: Optional[bool] = None) -> Dict[str, Any]:
    """Fetch the live snapshot.

    `overview` reports the dashboard's foreground state to the core daemon so
    it can gate the live power/thermal meter; it is omitted entirely when the
    caller has no opinion (core then keeps the last lease).
    """
    extra: Dict[str, Any] = {}
    if overview is not None:
        extra["overview"] = bool(overview)
    return rpc("snapshot", timeout=5.0, **extra)


def state_dump() -> Dict[str, Any]:
    return rpc("state.dump", timeout=3.0)


def get_config(refresh: bool = False) -> Dict[str, Any]:
    return _cached_rpc("config.get", 0.25, "config.get", timeout=3.0, bypass_cache=refresh)


def patch_config(patch: Dict[str, Any]) -> Dict[str, Any]:
    return rpc("config.patch", timeout=3.0, patch=patch)


def get_capabilities(refresh: bool = False) -> Dict[str, Any]:
    extra = {"refresh": True} if refresh else {}
    return _cached_rpc(
        "capabilities.get",
        10.0,
        "capabilities.get",
        timeout=5.0,
        bypass_cache=refresh,
        **extra,
    )


def get_power_limits(refresh: bool = False) -> Dict[str, Any]:
    return _cached_rpc("power_limits.get", 0.5, "power_limits.get", timeout=5.0, bypass_cache=refresh)


def get_system_power_status() -> Dict[str, Any]:
    return rpc("system_power.status", timeout=5.0)


def diagnose_lamparray(refresh: bool = False) -> Dict[str, Any]:
    extra = {"refresh": True} if refresh else {}
    return _cached_rpc(
        "lamparray.diagnose",
        10.0,
        "lamparray.diagnose",
        timeout=5.0,
        bypass_cache=refresh,
        **extra,
    )


def run_doctor() -> Dict[str, Any]:
    return rpc("doctor.run", timeout=15.0)


def get_updates_status() -> Dict[str, Any]:
    return rpc("updates.status", timeout=5.0)


# ── Hardware & Action Command Endpoints (Part 1 + Part 2) ──


def set_profile(profile_id: int, quiet: bool = True) -> Dict[str, Any]:
    return rpc("profile.set", timeout=5.0, profile_id=int(profile_id), quiet=bool(quiet))


def next_profile() -> Dict[str, Any]:
    return rpc("profile.next", timeout=5.0)


def set_rgb(hex_color: str, pct: int) -> Dict[str, Any]:
    return rpc("rgb.set", timeout=3.0, hex=str(hex_color), pct=int(pct))


def set_rgb_off() -> Dict[str, Any]:
    return rpc("rgb.off", timeout=3.0)


def cycle_rgb() -> Dict[str, Any]:
    return rpc("rgb.cycle", timeout=3.0)


def set_battery_limit(limit: int, enabled: bool = True) -> Dict[str, Any]:
    return rpc("battery.limit.set", timeout=5.0, limit=int(limit), enabled=bool(enabled))


def start_topup() -> Dict[str, Any]:
    return rpc("battery.topup.start", timeout=5.0)


def cancel_topup() -> Dict[str, Any]:
    return rpc("battery.topup.cancel", timeout=5.0)


def gpu_gate_off(force: bool = False) -> Dict[str, Any]:
    return rpc("gpu.gate.off", timeout=30.0, force=bool(force))


def gpu_gate_on() -> Dict[str, Any]:
    return rpc("gpu.gate.on", timeout=30.0)


def gpu_gate_cancel() -> Dict[str, Any]:
    return rpc("gpu.gate.cancel", timeout=5.0)


def gpu_gate_confirm(action: str) -> Dict[str, Any]:
    return rpc("gpu.gate.confirm", timeout=30.0, action=str(action))


def gpu_tune_apply() -> Dict[str, Any]:
    return rpc("gpu.tune.apply", timeout=20.0)


def gpu_tune_reset() -> Dict[str, Any]:
    return rpc("gpu.tune.reset", timeout=20.0)


def usbc_apply() -> Dict[str, Any]:
    return rpc("usbc.apply", timeout=5.0)


def set_cpu_power_profile(profile_id: int, settings: Dict[str, Any]) -> Dict[str, Any]:
    return rpc(
        "cpu_power.set_profile",
        timeout=5.0,
        profile_id=int(profile_id),
        settings=dict(settings),
    )


def set_cpu_ecores(
    manual: Optional[bool] = None,
    on_battery: Optional[bool] = None,
) -> Dict[str, Any]:
    extra: Dict[str, Any] = {}
    if manual is not None:
        extra["manual"] = bool(manual)
    if on_battery is not None:
        extra["on_battery"] = bool(on_battery)
    return rpc("cpu_power.set_ecores", timeout=5.0, **extra)


def system_power_handoff(action: str) -> Dict[str, Any]:
    return rpc("system_power.handoff", timeout=30.0, action=str(action))


def capture_hotkey(timeout_ms: int = 5000) -> Dict[str, Any]:
    ms = int(timeout_ms)
    sock_timeout = max(30.0, (ms / 1000.0) + 5.0)
    return rpc("hotkeys.capture", timeout=sock_timeout, timeout_ms=ms)


def apply_hardware_settings() -> Dict[str, Any]:
    return rpc("hardware.apply_all", timeout=15.0)


def repair_status() -> Dict[str, Any]:
    return rpc("repair.status", timeout=10.0)


def repair_run() -> Dict[str, Any]:
    return rpc("repair.run", timeout=30.0)


def repair_acpi_pg00_status() -> Dict[str, Any]:
    return rpc("repair.acpi_pg00_status", timeout=10.0)


def repair_acpi_pg00_fix() -> Dict[str, Any]:
    return rpc("repair.acpi_pg00_fix", timeout=185.0)
