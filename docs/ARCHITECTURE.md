# GigaMate — Architecture & State Ownership

**Status:** living document. The single-owner Rust port is complete and shipped
in **GigaMate 6.0.0**. Update the matrices whenever ownership changes.

## 1. Actors

GigaMate runs as several OS processes that all touch the same hardware and the
same config file. This is the fact every bug in §3 grows from.

| Actor | Process | Polls | Writes hardware? | Writes config? |
|---|---|---|---|---|
| Core daemon | `gigamate.service` (`gigamate-core`, Rust) | 5 s AC / 15 s battery / 2 s USB-C / 2 s dGPU | yes (ACPI profiles, backlight, battery care, USB-C budget, dGPU gate & NVML tuning, hotkeys, OSD) | yes |
| GigaMate Center | separate PyQt6 JSON-RPC client (`gigamate center`) | 1 s config-mtime check while open | through the daemon IPC | through the daemon IPC |
| CLI / helpers | Rust `gigamate`; privileged `pkexec` helpers (`gigamate-dgpu-gate`, `gigamate-dgpu-nvml`, `gigamate-repair`) | — | through the daemon IPC or helpers | through the daemon IPC |
| Kernel module | `gigamate_acpi` (C DKMS) | — | exposes ACPI/sysfs attributes only | no |

Before the Rust port, the Python backend measured 68 `update_config()` call
sites, 17 ACPI `set_profile()` call sites, and 36 backlight write call sites
across four actors; shared writers were the source of repeated state-machine
bugs. In 6.0.0, `gigamate-core` is the only long-lived owner and serves
JSON-RPC on `$XDG_RUNTIME_DIR/gigamate-core.sock`; Center and CLI mutate intent
through IPC, and the GUI has zero direct hardware imports.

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
  `gigamate state dump`. No new bare `except Exception: pass`.
- **P6 Events first, polling as a safety net.** Anything an event can deliver
  (inotify, udev touch-file, config mtime, IPC) arrives as an event; a fixed
  poll only backstops it with a named cadence, and correctness never depends
  on the event arriving.
- **P7 A quiet tick is O(stat).** A reconcile tick with nothing due performs no
  config parse, no sysfs/ACPI/hidraw read and no disk write.
- **P8 Every periodic write is bounded and named.** Any recurring file or HID
  write states which external process it defends against and its cap.

## 3. Ownership matrix

| Resource | 6.0.0 owner | Client path |
|---|---|---|
| ACPI power profile | `ProfileController` in the core daemon | Center dashboard/settings, CLI, dGPU policy step-down, and USB-C budget restore all go through IPC |
| Keyboard backlight | `BacklightController` in the core daemon | Center RGB page/dashboard, CLI, hotkeys, profile colours, and idle auto-off |
| dGPU rail | `dgpu_gate` executor called by the core rail controller | Center GPU page, CLI, and the confirmation dialog |
| Charge thresholds / top-up | charge controller in the core daemon | battery page, CLI, and periodic BMS calibration |
| `config.json` | user intent only | observed state lives in the runtime snapshot |
| `/run/gigamate-dgpu-gate.json`, `…-gate-ui.json`, `…-transition.json` | `dgpu_gate` + privileged helpers | unchanged — already owned |

The core daemon routes all out-of-band policy writers (high-power profile
step-down and USB-C budget restore) through the single owner.

## 4. Efficiency budget (always-on code)

`gigamate-core` and (when open) Center run 24/7 on battery. Steady-state costs
measured before the refactor:

- Every automation tick re-reads and re-parses `config.json`, although the same
  tick already performed an mtime-guarded reload.
- `get_discovered_profiles()` re-reads the `wmbd_aml` sysfs blob and re-parses
  AML bytecode on every call — several times per tick — although it is static
  firmware (cached per ACPI-controller lifetime from Stage 1).
- The idle re-assert writes HID every idle timeout while idle (8 640 writes/day
  at the default 10 s), backing off to ≤60 s in Stage 3b (≈1 440/day).
- The core dGPU policy tick wakes every 2 s even when it is a no-op.

Rules: one config read per tick (passed down in `ReconcileContext`); reconcile
is due-gated (events + a 30 s safety deadline), display ticks do not carry
automation work; published state is change-detected; static firmware is cached.

Forbidden "optimizations": caching `is_transition_in_progress()` /
`is_gated_off()` across ticks (correctness-critical locks), lengthening the
core display cadence, or lazy-import tricks that break the CI import check.

## 5. Timing constants need a reason

A timer may only bound an **external physical process**, and must name the state
that replaces the guess. When a named state exists, delete the timer. Current
inventory after the 6.0.0 port:

| Constant | Bounds | Fate |
|---|---|---|
| `_AC_PROFILE_DEFER_SEC` (daemon) | dGPU rail wake before applying an AC profile | deleted in Stage 2b (blocked/retry state) |
| `_profile_sync_until` (daemon) | async `tlp-pd` `Set(ActiveProfile)` settle | keep (external process) |
| `TRANSITION_STALE_SEC` (dgpu_gate) | stale transition records from killed helpers | keep until Stage 4 |
| `_RETRY_BACKOFF_SEC`, `_TRANSITION_LOCK_WAIT_SEC` (dgpu_gate) | helper failure / cross-process lock waits | keep |
| `ATTACH_SETTLE_SEC` / `ATTACH_REASSERT_SEC` (usbc_power) | USB-C PD contract settlement | keep |
| `boot_settle_remaining` | firmware power handshake after boot | candidate: explicit gate state (Stage 4) |

## 6. Testing model

- Rust unit tests (`cargo test --workspace`) cover the ACPI/EC controller,
  automation, backlight, dGPU policy, USB-C budget, and update checks.
- Python tests cover the PyQt6 UI, UI purity/layering, packaging invariants,
  the ACPI module source, the retained uninstall script, and the version sync
  enforced by `tests/test_acpi_module_source.py` (root `VERSION` vs.
  `src/gigamate/__init__.py`, `rust/Cargo.toml`, `dkms.conf`, and
  `gigamate_acpi.c`).
- `tests/test_layering.py` is a ratchet: UI modules may only talk to hardware
  through `gigamate.ui.ipc_client`, and the allowlist stays empty.

## 7. Release workflow

The port shipped in **6.0.0**. Changes land on `main`, are built locally with
`packaging/build-local-arch.sh` (or `packaging/stage.sh <version> <out-dir>`),
and are installed with `pacman -U` for a soak period before a release. Tags and
releases are the maintainer's decision. Full procedure: [docs/RELEASE.md](RELEASE.md).
