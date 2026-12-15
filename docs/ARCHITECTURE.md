# GigaMate — Architecture & State Ownership

**Status:** living document. The single-owner Rust + GPUI port ships
in **GigaMate 7.1.0**. Update the matrices whenever ownership changes.

## 1. Actors

GigaMate runs as several OS processes that all touch the same hardware and the
same config file. This is the fact every bug in §3 grows from.

| Actor | Process | Polls | Writes hardware? | Writes config? |
|---|---|---|---|---|
| Core daemon | `gigamate.service` (`gigamate-core`, Rust) | 5 s AC / 15 s battery / 2 s USB-C / 2 s dGPU | yes (ACPI profiles, backlight, battery care, USB-C budget, dGPU gate & NVML tuning, hotkeys, OSD, display refresh rate) | yes |
| Native power daemon | `gigamate-powerd.service` (`gigamate-powerd`, Rust, root) | event-driven (udev / NM touch file, login1 resume) + 30 s safety verify | yes (per-ACPI-profile knobs: CPU EPP/governor/boost/max-freq, Wi-Fi power save, PCIe ASPM, PCI/USB runtime PM, audio power save, kernel VM/watchdog, AMDGPU ABM) | no — persists intent to `/var/lib/gigamate/power-policy.json` only |
| GigaMate Center | native Rust GPUI JSON-RPC client (`gigamate-center`, `rust/center-gpui`) | event-driven IPC + config refresh | through the daemon IPC | through the daemon IPC |
| CLI / helpers | Rust `gigamate`; privileged `pkexec` helpers (`gigamate-dgpu-gate`, `gigamate-dgpu-nvml`, `gigamate-repair`, `gigamate-telemetry`) | — | through the daemon IPC or helpers | through the daemon IPC |
| Kernel module | `gigamate_acpi` (C DKMS) | — | exposes ACPI/sysfs attributes only | no |

Before the Rust port, the Python backend measured 68 `update_config()` call
sites, 17 ACPI `set_profile()` call sites, and 36 backlight write call sites
across four actors; shared writers were the source of repeated state-machine
bugs. In 7.0.0+, `gigamate-core` is the only long-lived owner and serves
JSON-RPC on `$XDG_RUNTIME_DIR/gigamate-core.sock`; Center and CLI mutate intent
through IPC, and the GUI has zero direct hardware imports. `gigamate-powerd`
is the single writer for the system power knobs (P4), fed by core-pushed
intent over `org.gigamate.Power1`.

## 2. Principles

- **P1 Level, not edge.** Desired state is recomputed every reconcile tick. A
  missed detection delays work; it never loses it.
- **P2 Desired ≠ observed.** `config.json` stores what the user wants. What was
  last applied, what is blocked, and the last error live in a runtime snapshot
  (`$XDG_RUNTIME_DIR/gigamate-state-*.json`) that nobody reads back to decide.
- **P3 Preconditions, not blind windows.** A controller that cannot act records
  `blocked_reason` and retries next tick. It never expires user intent.
- **P4 One writer per resource.** `gigamate-core` is the only process writing
  profile and backlight; Center and the CLI are IPC clients.
- **P5 Errors are data.** Controller state carries `last_error`, surfaced by
  `gigamate state dump`. Avoid swallowing errors silently.
- **P6 Events first, polling as a safety net.** Anything an event can deliver
  (inotify, udev touch-file, config mtime, IPC) arrives as an event; a fixed
  poll only backstops it with a named cadence, and correctness never depends
  on the event arriving.
- **P7 A quiet tick is O(stat).** A reconcile tick with nothing due performs no
  config parse, no sysfs/ACPI/hidraw read and no disk write.
- **P8 Every periodic write is bounded and named.** Any recurring file or HID
  write states which external process it defends against and its cap.

## 3. Ownership matrix

| Resource | 7.1.0 owner | Client path |
|---|---|---|
| ACPI power profile | `ProfileController` in the core daemon | Center dashboard/settings, CLI, dGPU policy step-down, and USB-C budget restore all go through IPC |
| System power knobs (per-ACPI-profile, optional per-profile AC/DC split: CPU EPP/governor/boost/max-freq, Wi-Fi PS, PCIe ASPM, PCI/USB runtime PM, audio PS, kernel VM, AMDGPU ABM) | `gigamate-powerd` (single writer; drift guard caps writes) | `gigamate-core` pushes `config.json["system_power"]` (incl. `active_profile_id`) over `org.gigamate.Power1.ApplyPolicy`; Center/CLI use the core RPCs. Center tabs: Overview / System Power / GPU / Battery / Keyboard / Automation / Settings |
| `org.freedesktop.UPower.PowerProfiles` | `gigamate-powerd` when uncontested and `own_ppd_dbus`; otherwise the external owner (TLP/PPD/tuned) | KDE PowerDevil / GNOME / GameMode talk to the bus name; `ProfileRequested` drives the core profile |
| Internal display refresh rate (per-profile `display_hz`, internal eDP only) | `display_refresh` in the core daemon (user session) | Center System Power tab / CLI through IPC |
| Keyboard backlight | `BacklightController` in the core daemon | Center RGB page/dashboard, CLI, hotkeys, profile colours, and idle auto-off |
| dGPU rail | `dgpu_gate` executor called by the core power-session service | Center GPU page, CLI, and the dedicated Discrete GPU Power window |
| Charge thresholds / top-up | charge controller in the core daemon | battery page, CLI, and periodic BMS calibration |
| `config.json` | user intent only | observed state lives in the runtime snapshot |
| `/var/lib/gigamate/power-policy.json` | `gigamate-powerd` | merged from the core-pushed `system_power` intent; read at boot before login |
| `/run/gigamate-dgpu-gate.json`, `…-gate-ui.json`, `…-transition.json` | `dgpu_gate` + privileged helpers | unchanged — already owned |

The core daemon routes all out-of-band policy writers (high-power profile
step-down and USB-C budget restore) through the single owner.

The dGPU rail-off sequence (core `gate_actions::gate_off` + `gigamate-dgpu-gate`)
is ordered so audio never has to stop for the hardware hand-off: holders are
closed first (user-unit stop → `SIGTERM` → `SIGKILL` escalation), then
`prepare-off` runs only when `nvidia-powerd.service` is active — it wakes the
GPU to `D0`, stops `nvidia-powerd`, drains holders, and immediately restores
`power/control=auto` so runtime PM re-enters D3cold while audio keeps playing.
Only once the GPU is `suspended` does core release the NVIDIA HDMI ALSA card
alone (`pactl set-card-profile alsa_card.pci-<audio BDF> off`, verified against
`/dev/snd/controlC<N>` holders); the full PipeWire pause (`pause_audio_units`)
is a post-D3cold fallback only, retried once if the helper reports
`audio_card_busy`. The interactive confirm modal lists live holders from
`dgpu.holders` and can terminate one non-protected user PID at a time via the
`gpu.gate.kill_holder` RPC, which re-verifies the PID is a current holder,
owned by the daemon's euid, and not protected before every signal.

## 4. Efficiency budget (always-on code)

`gigamate-core` and (when open) Center run 24/7 on battery. Steady-state costs
are kept minimal by design:

- `config.json` is reloaded at most once per reconcile tick (mtime-guarded).
- `wmbd_aml` firmware profile discovery is cached per ACPI-controller lifetime
  rather than re-parsed on every tick.
- Idle backlight re-assert backs off to ≤60 s while idle.
- The core dGPU policy tick is event-driven with a bounded safety deadline.

Rules: one config read per tick (passed down in `ReconcileContext`); reconcile
is due-gated (events + a 30 s safety deadline); display ticks do not carry
automation work; published state is change-detected; static firmware is cached.

`gigamate-powerd` follows the same rules: its loop blocks in `poll(2)` on the
event touch file and a login1 resume match, with a 30 s bounded verify tick
whose quiet path only re-reads sysfs knobs (O(stat)) and never writes when
desired == observed.

Forbidden "optimizations": caching transition-in-progress or gated-off state
across ticks (correctness-critical locks), or lengthening the core display cadence.

## 5. Timing constants need a reason

A timer may only bound an **external physical process**, and must name the state
that replaces the guess. When a named state exists, delete the timer. Current
inventory in `gigamate-core` / `gigamate-dgpu-gate`:

| Constant / Mechanism | Bounds | Fate |
|---|---|---|
| `profile_sync_until` | async `tlp-pd` `Set(ActiveProfile)` settle | keep (external process); **bypassed when `gigamate-powerd` owns PPD** because the native setter is synchronous in-process |
| `VERIFY_TICK` (30 s, `gigamate-powerd`) | missed udev/NM/login1 events | keep (P6 safety net; quiet tick is O(stat)) |
| Drift window (60 s, max 2 auto-heals per knob) | another actor rewriting a knob | keep (P8 write cap; third drift becomes `Conflict` and writes stop) |
| `TRANSITION_STALE_SEC` | stale transition records from killed helpers | keep |
| `RETRY_BACKOFF_SEC` / `TRANSITION_LOCK_WAIT_SEC` | helper failure / cross-process lock waits | keep |
| `ATTACH_SETTLE_SEC` / `ATTACH_REASSERT_SEC` | USB-C PD contract settlement | keep |
| `GIGAMATE_GATE_SETTLE_SEC` | firmware power handshake after boot (45 s default) | keep |
| `wait_for_dgpu_suspend` (12 s after holder close / 20 s after `prepare-off`) | dGPU D3cold entry after holders close and `nvidia-powerd` stops | keep (external runtime-PM process; actual state polled from sysfs, timeout only bounds the wait) |

## 6. Testing model

- Rust unit tests (`cargo test --manifest-path rust/Cargo.toml --workspace`) cover the ACPI/EC controller,
  automation, backlight, dGPU policy, USB-C budget, update checks, and GPUI Center.
- Python tests (`python3 -m pytest tests/ -q`) cover packaging invariants,
  the ACPI module source, the retained uninstall script, and the version sync
  enforced by `tests/test_acpi_module_source.py` (root `VERSION` vs.
  `rust/Cargo.toml`, `dkms.conf`, and `gigamate_acpi.c`).

## 7. Release workflow

The Rust + GPUI port ships in **7.1.0**. Changes land on `main`, are built locally with
`packaging/build-local-arch.sh` (or `packaging/stage.sh <version> <out-dir>`),
and are installed with `pacman -U` for a soak period before a release. Tags and
releases are the maintainer's decision. Full procedure: [docs/RELEASE.md](RELEASE.md).
