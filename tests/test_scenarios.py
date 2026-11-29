"""Scenario tests: real daemon logic against in-memory fakes.

These pin behaviour that spans several features (AC/DC automation, dGPU rail
blocking, idle backlight). They are written against the *current* entry point
and are updated only by the stages that intentionally change it
(see the execution plan, §12/§13).
"""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from gigamate import daemon as daemon_module
from fakes.hw import (
    FakeAcpi,
    FakeBatteryManager,
    FakeClock,
    FakeGate,
    FakeKeyboard,
)

PROFILES = {0: {}, 1: {}, 2: {}, 3: {}}

CFG = {
    "ac_profile_mode": "switch",
    "ac_profile_id": 2,
    "battery_profile_id": 0,
    "disabled_profiles": [],
    "profile_rgb_enabled": False,
    "profile_rgb_map": {"0": "#ffffff", "1": "#ff0000", "2": "#00aa00", "3": "#ff0000"},
    "acpi_profile": 1,
    "dgpu_power_mode": "auto",
    "idle_off_enabled": True,
    "idle_timeout_sec": 10,
    "idle_internal_only": True,
    "rgb_enabled": True,
    "brightness_pct": 15,
    "rgb_hex": "#00aa00",
    "sync_system_power": True,
    "usbc_power_budget_enabled": False,
}


def make_daemon(monkeypatch, *, cfg=None, ac_online=True, gate=None, clock=None,
                tmp_path=None):
    """Build a daemon wired to fakes; returns a simple handle object."""
    merged = dict(CFG, **(cfg or {}))
    monkeypatch.setattr(daemon_module, "load_config", lambda: dict(merged))
    monkeypatch.setattr(daemon_module, "power_config_mtime_token", lambda: 1)
    monkeypatch.setattr(
        daemon_module,
        "detect_power_managers",
        lambda: {"conflicts": [], "has_external_ac_switching": False},
    )
    if tmp_path is not None:
        import gigamate.paths as paths_mod

        monkeypatch.setattr(
            paths_mod, "state_file_path", lambda: tmp_path / "gigamate-state.json"
        )

    d = daemon_module.GigaMateDaemon()

    clock = clock or FakeClock()
    clock.bind(monkeypatch, daemon_module)

    keyboard = FakeKeyboard()
    battery = FakeBatteryManager(ac_online=ac_online)
    gate = gate or FakeGate()
    applied: list[int] = []

    monkeypatch.setattr(daemon_module, "dgpu_gate", gate)
    monkeypatch.setattr(daemon_module, "get_battery_manager", lambda: battery)
    monkeypatch.setattr(daemon_module, "evaluate_calibration_state", lambda *a, **k: {})
    monkeypatch.setattr(
        daemon_module, "get_gpu_state", lambda: SimpleNamespace(present=False)
    )
    monkeypatch.setattr(d, "tray_icon_key", lambda gpu=None: "gigamate")
    monkeypatch.setattr(d, "sync_from_external_config", lambda: False)
    monkeypatch.setattr(d, "_ensure_acpi_controller", lambda: False)
    monkeypatch.setattr(d, "_maybe_retry_keyboard", lambda: None)
    monkeypatch.setattr(d, "get_discovered_profiles", lambda: dict(PROFILES))
    monkeypatch.setattr(d, "_get_keyboard", lambda: keyboard)
    # conftest replaces these with inert doubles; route them to the fake panel
    # so backlight assertions observe real writes.
    monkeypatch.setattr(daemon_module, "set_off", lambda dev: dev.set_rgb(0, 0, 0, 0))
    monkeypatch.setattr(d._usbc_power, "tick", lambda *a, **k: {})
    monkeypatch.setattr(
        daemon_module.hardware,
        "apply_profile",
        lambda pid, **kw: (applied.append(pid), True)[1],
    )

    return SimpleNamespace(
        d=d, battery=battery, gate=gate, clock=clock, keyboard=keyboard,
        applied=applied,
    )


def test_sc01_ac_plug_while_gated_defers_then_applies(monkeypatch):
    gate = FakeGate(gated=True, allowed=False)
    h = make_daemon(monkeypatch, ac_online=True, gate=gate)
    h.d._last_ac_online = False
    h.d._current_acpi_profile = 0

    h.d.poll_tick()
    assert h.applied == []
    assert h.d._pending_ac_profile_target is not None

    h.clock.advance(5)
    gate.allowed = True  # rail settled
    h.d.poll_tick()

    assert h.applied == [2]
    assert h.d._pending_ac_profile_target is None


def test_sc02_ac_unplug_clamps_high_power_battery_profile(monkeypatch):
    cfg = {"battery_profile_id": 3}
    gate = FakeGate(mode="auto")
    h = make_daemon(monkeypatch, cfg=cfg, ac_online=False, gate=gate)
    h.d._last_ac_online = True
    h.d._current_acpi_profile = 2

    h.d.poll_tick()

    assert h.applied == [0]


def test_sc03_profile_switch_while_dimmed_keeps_panel_dark(monkeypatch):
    cfg = {"profile_rgb_enabled": True}
    h = make_daemon(monkeypatch, cfg=cfg, ac_online=True)
    h.d._last_ac_online = False
    h.d._current_acpi_profile = 0
    h.d._idle_dimmed = True

    h.d.poll_tick()

    assert h.applied == [2]
    assert h.keyboard.writes, "expected the idle re-assert to write to the panel"
    assert h.keyboard.writes[-1] == (0, 0, 0, 0)
    assert h.d._idle_dimmed is True


@pytest.fixture(autouse=True)
def _no_real_sleep(monkeypatch):
    yield


def test_sc07_snapshot_never_mutates_automation_state(monkeypatch, tmp_path):
    """The invariant Stage 1 exists for: display reads cannot consume an edge."""
    h = make_daemon(monkeypatch, ac_online=True, tmp_path=tmp_path)
    h.d._last_ac_online = True
    h.d._current_acpi_profile = 1

    h.battery.ac_online = False  # an edge happens between ticks
    for _ in range(3):
        h.d.snapshot()

    assert h.applied == []
    assert h.d._last_ac_online is True
    assert h.d._pending_ac_profile_target is None

    h.d.poll_tick()

    assert h.d._last_ac_online is False
    assert h.applied == [0]  # battery clamp


def test_sc04_display_ticks_during_transition_keep_the_deferral(monkeypatch, tmp_path):
    gate = FakeGate(gated=True, allowed=False)
    h = make_daemon(monkeypatch, ac_online=True, gate=gate, tmp_path=tmp_path)
    h.d._last_ac_online = False
    h.d._current_acpi_profile = 0

    h.d.poll_tick()  # AC edge while gated -> parked
    assert h.d._pending_ac_profile_target is not None

    gate.transitioning = True
    for _ in range(10):  # 60 s of wall time inside the transition
        h.clock.advance(6)
        h.d.snapshot()

    assert h.d._pending_ac_profile_target is not None  # held, not expired

    gate.transitioning = False
    gate.allowed = True
    h.d.poll_tick()

    assert h.applied == [2]
    assert h.d._pending_ac_profile_target is None
