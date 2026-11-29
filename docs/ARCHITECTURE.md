# GigaMate — Architecture & State Ownership

**Status:** living document. Introduced with the single-owner reconcile refactor
(`refactor/single-owner`). Update the matrices at the end of every stage.

## 1. Actors

GigaMate runs as several OS processes that all touch the same hardware and the
same config file. This is the fact every bug in §3 grows from.

| Actor | Process | Polls | Writes hardware? | Writes config? |
|---|---|---|---|---|
| Tray daemon | `gigamate.service` (`gigamate-tray`) | 5 s AC / 15 s battery / 2 s USB-C active | yes (profile automation, idle backlight, hotkeys, USB-C budget) | yes |
| GigaMate Center | child of the tray (`gigamate center`) | 1 s config-mtime check while open | yes (dashboard profile, RGB page, charge page, onboarding) | yes |
| dGPU watcher | `gigamate-dgpu.service` (`gigamate-dgpu-watch`) | 2 s active / 5 s suspended | yes (rail gate, NVML tuning, high-power profile step-down) | yes |
| CLI / helpers | one-shot, pkexec-root helpers | — | yes | yes |

Measured today: 68 `update_config()` call sites, 17 ACPI `set_profile()` call
sites, 36 backlight write call sites across these four actors. 44 of 153
commits are `fix(...)`, and the last three shipped bugs all came from one actor
writing behind another actor's state machine.

## 2. Principles

- **P1 Level, not edge.** Desired state is recomputed every reconcile tick. A
  missed detection delays work; it never loses it.
- **P2 Desired ≠ observed.** `config.json` stores what the user wants. What was
  last applied, what is blocked, and the last error live in a runtime snapshot
  (`$XDG_RUNTIME_DIR/gigamate-state-*.json`) that nobody reads back to decide.
- **P3 Preconditions, not blind windows.** A controller that cannot act records
  `blocked_reason` and retries next tick. It never expires user intent.
- **P4 One writer per resource.** After Stage 3 the daemon is the only process
  writing profile and backlight; Center/CLI become IPC clients in Stage 4.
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

| Resource | Current writers | Target owner |
|---|---|---|
| ACPI power profile | daemon automation, daemon user actions, Center dashboard/settings, CLI, watcher `_step_down_high_power_profile`, `usbc_power._restore_stock`, `apply_hardware_settings` (tray **and** Center) | `ProfileController` in the daemon (Stage 2) |
| Keyboard backlight | daemon idle auto-off, daemon brightness actions, `hardware.apply_profile` profile colours, Center RGB page/dashboard, CLI, onboarding | `BacklightController` in the daemon (Stage 3) |
| dGPU rail | watcher policy, tray menu, Center GPU page, CLI, confirmation dialog, resume reconcile | `dgpu_gate` executor called by the daemon's rail controller (Stage 4) |
| Charge thresholds / top-up | battery page, CLI, calibration | charge controller (Stage 5) |
| `config.json` | 68 sites; user intent and observed state mixed in one store | intent only; observed moves to the runtime snapshot (Stages 2–3) |
| `/run/gigamate-dgpu-gate.json`, `…-gate-ui.json`, `…-transition.json` | `dgpu_gate` + privileged helpers | unchanged — already owned |

Known out-of-band writers (documented, not yet fixed): the watcher's
`_step_down_high_power_profile` and `usbc_power._restore_stock` write the EC
profile directly. Stage 4 routes them through the owner.

## 4. Efficiency budget (always-on code)

The tray, the watcher, and (when open) Center run 24/7 on battery. Steady-state
costs measured before the refactor:

- Every automation tick re-reads and re-parses `config.json`, although the same
  tick already performed an mtime-guarded reload.
- `get_discovered_profiles()` re-reads the `wmbd_aml` sysfs blob and re-parses
  AML bytecode on every call — several times per tick — although it is static
  firmware (cached per ACPI-controller lifetime from Stage 1).
- The idle re-assert writes HID every idle timeout while idle (8 640 writes/day
  at the default 10 s), backing off to ≤60 s in Stage 3b (≈1 440/day).
- The dGPU watcher wakes every 2 s even when its policy tick is a no-op.

Rules: one config read per tick (passed down in `ReconcileContext`); reconcile
is due-gated (events + a 30 s safety deadline), display ticks do not carry
automation work; published state is change-detected; static firmware is cached.

Forbidden "optimizations": caching `is_transition_in_progress()` /
`is_gated_off()` across ticks (correctness-critical locks), lengthening the
tray display cadence, or lazy-import tricks that break the CI import check.

## 5. Timing constants need a reason

A timer may only bound an **external physical process**, and must name the state
that replaces the guess. When a named state exists, delete the timer. Current
inventory (delete/keep decisions tracked stage by stage):

| Constant | Bounds | Fate |
|---|---|---|
| `_AC_PROFILE_DEFER_SEC` (daemon) | dGPU rail wake before applying an AC profile | deleted in Stage 2b (blocked/retry state) |
| `_profile_sync_until` (daemon) | async `tlp-pd` `Set(ActiveProfile)` settle | keep (external process) |
| `TRANSITION_STALE_SEC` (dgpu_gate) | stale transition records from killed helpers | keep until Stage 4 |
| `_RETRY_BACKOFF_SEC`, `_TRANSITION_LOCK_WAIT_SEC` (dgpu_gate) | helper failure / cross-process lock waits | keep |
| `ATTACH_SETTLE_SEC` / `ATTACH_REASSERT_SEC` (usbc_power) | USB-C PD contract settlement | keep |
| `boot_settle_remaining` | firmware power handshake after boot | candidate: explicit gate state (Stage 4) |

## 6. Testing model

- Unit tests mock at the function boundary; they verify wiring, not outcomes.
- Scenario tests (`tests/test_scenarios.py`) drive the real daemon against
  in-memory fakes (`tests/fakes/`) with a deterministic `FakeClock`. Every
  historical power/backlight bug is pinned there (SC-01 … SC-16).
- `tests/test_layering.py` is a ratchet: UI modules may only shrink their
  allowlist of direct hardware imports.

## 7. Release workflow

All refactor work lands on `refactor/single-owner`, is built locally
(`packaging/build-local-arch.sh`) and installed with `pacman -U` for a 3-day
soak per stage. `main` moves only when the human approves; tags/releases are
the human's decision. Full procedure: the execution plan
`gigamate-single-owner-architecture-2026-11-29.md` (§5).
