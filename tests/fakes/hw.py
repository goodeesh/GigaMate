"""In-memory fakes for scenario tests. No real files, threads, or hardware."""

from __future__ import annotations


class _FakeFanProfile:
    def __init__(self, value: int):
        self.value = value


class FakeAcpi:
    """Stands in for :class:`gigamate.acpi.AcpiController`."""

    available = True

    def __init__(self):
        self.profile = 1  # FanProfile.BALANCED
        self.calls: list[tuple] = []
        self.fail_next_set = False

    def get_profile(self):
        self.calls.append(("get",))
        return _FakeFanProfile(self.profile)

    def set_profile(self, fp) -> bool:
        if self.fail_next_set:
            self.fail_next_set = False
            raise OSError("fake EC busy")
        self.calls.append(("set", fp.value))
        self.profile = fp.value
        return True

    def writes(self) -> list[int]:
        return [value for kind, value in self.calls if kind == "set"]


class FakeKeyboard:
    """Stands in for the HID LampArray device."""

    def __init__(self):
        self.writes: list[tuple[int, int, int, int]] = []

    def lamp_count(self) -> int:
        return 4

    def set_rgb(self, r: int, g: int, b: int, pct: int) -> bool:
        self.writes.append((r, g, b, pct))
        return True


class _FakeBatteryInfo:
    def __init__(self, ac_online: bool, capacity: int):
        self.present = True
        self.ac_online = ac_online
        self.capacity = capacity


class FakeBatteryManager:
    def __init__(self, ac_online: bool = True, capacity: int = 80):
        self.ac_online = ac_online
        self.capacity = capacity

    def is_ac_online(self) -> bool:
        return self.ac_online

    def get_battery_info(self):
        return _FakeBatteryInfo(self.ac_online, self.capacity)


class FakeGate:
    """Stands in for the dgpu_gate module surface the daemon uses."""

    MODE_OPTIMUS = "optimus"
    MODE_ECO = "eco"
    MODE_AUTO = "auto"
    VALID_MODES = (MODE_OPTIMUS, MODE_ECO, MODE_AUTO)

    def __init__(
        self,
        *,
        gated: bool = False,
        allowed: bool = True,
        transitioning: bool = False,
        mode: str = "auto",
    ):
        self.gated = gated
        self.allowed = allowed
        self.transitioning = transitioning
        self.mode = mode
        self.calls: list[str] = []

    def is_transition_in_progress(self) -> bool:
        self.calls.append("transition?")
        return self.transitioning

    def high_power_profiles_allowed(self) -> bool:
        self.calls.append("allowed?")
        return self.allowed

    def configured_mode(self) -> str:
        return self.mode

    def is_gated_off(self) -> bool:
        return self.gated


class FakeClock:
    """Deterministic monotonic time. Bind with :meth:`bind`."""

    def __init__(self, start: float = 1000.0):
        self.now = start

    def advance(self, sec: float) -> None:
        self.now += sec

    def monotonic(self) -> float:
        return self.now

    def wall(self) -> float:
        return 1_700_000_000.0 + self.now

    def bind(self, monkeypatch, *modules) -> None:
        """Rebind ``module.time`` in each module with a fake namespace.

        ``daemon.py`` and ``idle.py`` each do ``import time`` and call
        ``time.monotonic()``, so patching the attribute *in that module* is
        enough and does not touch the global ``time`` module.
        """
        import types

        fake_time = types.SimpleNamespace(
            monotonic=self.monotonic,
            perf_counter=self.monotonic,
            time=self.wall,
            sleep=lambda _sec: None,
        )
        for module in modules:
            monkeypatch.setattr(module, "time", fake_time)
