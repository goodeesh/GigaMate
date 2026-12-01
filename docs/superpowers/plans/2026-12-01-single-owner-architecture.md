# GigaMate Single-Owner Rust Architecture Implementation Plan

> **For agentic workers:** Implement deliverables sequentially (Deliverable 1 → Deliverable 15). Each deliverable is self-contained and must compile and pass its verification commands before moving to the next. Always run Cargo commands from `rust/` with `--release --offline` (debug `zbus` builds time out).

**Goal:** Achieve a true single-owner Rust architecture where `gigamate-core` is the sole daemon and hardware/automation authority (merging `gigamate-dgpu-watch`), PyQt6 Center is a pure UI talking exclusively over JSON-RPC, and zero Python backend code or legacy Python privileged helpers remain in the repository.

**Architecture:** `gigamate-core` owns all hardware access (ACPI sysfs, HID RGB, battery limits/top-up, USB-C PD budget, dGPU gate/NVML tuning via Rust `pkexec` helpers, hotkeys, idle, sleep, tray, and D-Bus PPD). Shared Rust plumbing (`json`, `world`, `config_store`, `WakePipe`, `inotify`) lives in `rust/common`. Both `gigamate` (Rust CLI) and GigaMate Center (PyQt6 UI) communicate exclusively with `gigamate-core` over `~/.run` Unix socket JSON-RPC (`gigamate-core-<uid>.sock`).

**Architecture Diagram:**

```mermaid
flowchart TD
    UI["PyQt6 Center (src/gigamate/ui/)\nPure View/Controller — 0 sysfs, 0 HID, 0 pkexec, 0 config.json writes"]
    CLI["gigamate CLI (rust/cli)"]
    EV["Events: inotify (AC/config/gate), Hotkeys, Idle, Sleep, D-Bus PPD, Tray"]

    UI -->|"JSON-RPC (gigamate-core-UID.sock)"| RPC
    CLI -->|"JSON-RPC (gigamate-core-UID.sock)"| RPC
    EV --> LOOP

    subgraph CORE["gigamate-core (Single Control Plane)"]
        RPC["rpc.rs (JSON-RPC Server)"]
        LOOP["main.rs (poll(2) Event Loop)"]
        CFG["common::config_store (single writer, config.lock + .bak)"]
        WORLD["common::world (sysfs, paths, dgpu_displays, transition_running)"]
        AUTO["automation.rs + usbc.rs + ppd.rs (zbus)"]
        HW["acpi.rs + backlight.rs + hid.rs + battery.rs"]
        DGPU["dgpu/{policy,tuning,gate_actions}.rs"]
        RPC --> LOOP
        LOOP --> CFG
        LOOP --> WORLD
        LOOP --> AUTO
        LOOP --> HW
        LOOP --> DGPU
    end

    DGPU -->|"pkexec"| GATE["gate-helper (Rust)"]
    DGPU -->|"pkexec"| NVML["nvml-helper (Rust)"]
    RPC -->|"pkexec"| REPAIR["repair-helper (Rust)"]
    HW -->|"sysfs / hidraw"| KERNEL["Linux Kernel / gigamate_acpi"]
```

**Tech Stack:** Rust (`std`, `gigamate-common`, `zbus` blocking + `ksni` in `core` only), Python 3 + PyQt6 (UI only), Linux `poll(2)` + `inotify(7)` + `flock(2)` + Unix domain sockets.

## Global Constraints

- **Offline release builds only:** Always run `cargo test --release --offline` and `cargo build --release --offline` from `/home/adriansc/Projects/GigaMate/rust`.
- **Zero-dependency crates:** `common`, `gate-helper`, `nvml-helper`, `repair-helper`, and `cli` MUST NOT add external crates beyond `std` and `gigamate-common`.
- **No `sudo` in automated tasks:** Never run `sudo` commands; installation into `/usr/bin` is left for the user or final review.
- **No Python backend outside `src/gigamate/ui/`:** After Deliverable 13, `src/gigamate/` may only contain `__init__.py`, `__main__.py`, and `ui/`.
- **Single config writer:** Only `gigamate-core` writes `~/.config/gigamate/config.json` (via `gigamate_common::config_store`, `config.lock`, atomic `.tmp`, `0o600`, `.bak` fallback).

---

## Deliverables

### Deliverable 1: Unify `rust/common` (`json`, `world`, `wake_pipe`)

**Files:**
- Modify: `rust/common/src/lib.rs`
- Create: `rust/common/src/json.rs`
- Create: `rust/common/src/world.rs`
- Create: `rust/common/src/wake_pipe.rs`
- Modify: `rust/core/src/main.rs`, `rust/core/src/world.rs`, `rust/core/src/json.rs` (re-export or replace with `gigamate_common`)
- Modify: `rust/watcher/src/world.rs`, `rust/watcher/src/main.rs`

**Interfaces:**
- Produces in `gigamate_common`:
  - `pub mod json` (`JsonValue` with `parse`, `get`, `get_str`, `get_i64`, `get_f64`, `get_bool`, `get_array`, `as_object`, `render`, etc. — moved from `rust/core/src/json.rs`)
  - `pub mod world` (`uid()`, `runtime_dir()`, `config_dir()`, `config_path()`, `config_lock_path()`, `ac_event_path()`, `transition_lock_path()`, `transition_state_path()`, `transition_running()`, `dgpu_displays()`, `dgpu_sysfs_pci()`, `is_ac_online()`)
  - `pub mod wake_pipe` (`WakePipe` using `pipe2(O_CLOEXEC | O_NONBLOCK)` with `new()`, `read_fd()`, `wake()`, `drain()`)
- Consumes: Existing `rust/core/src/json.rs`, `rust/core/src/world.rs`, `rust/watcher/src/world.rs`.

**Steps:**
- [ ] Move `rust/core/src/json.rs` into `rust/common/src/json.rs` (keeping `Json` + `json_escape` + `emit` + `usage_error` in `rust/common/src/lib.rs` intact for helpers/cli).
- [ ] Create `rust/common/src/world.rs` containing the unified path helpers, `transition_running()` (with `flock` + 150 s staleness check), and `dgpu_displays()` (with `device/device` canonicalization).
- [ ] Create `rust/common/src/wake_pipe.rs` with `WakePipe` (`pipe2(O_CLOEXEC | O_NONBLOCK)` + full drain loop) and unit tests.
- [ ] Replace duplicated code in `rust/core/src/json.rs`, `rust/core/src/world.rs`, `rust/core/src/main.rs`, and `rust/watcher/src/world.rs` with imports/re-exports from `gigamate_common`.
- [ ] Verify: `cd rust && cargo test --release --offline` (all existing tests + new `common` tests pass).

---

### Deliverable 2: Single `config_store` in `rust/common`

**Files:**
- Create: `rust/common/src/config_store.rs`
- Modify: `rust/common/src/lib.rs`
- Modify: `rust/core/src/main.rs`
- Modify: `rust/watcher/src/main.rs`

**Interfaces:**
- Produces in `gigamate_common::config_store`:
  - `pub fn load_config_at(path: &Path) -> JsonValue` (falls back to `<path>.bak` if primary is missing/corrupt, returns empty JSON object if neither exists)
  - `pub fn load_config() -> JsonValue`
  - `pub fn update_config_at<F>(path: &Path, lock_path: &Path, mutator: F) -> Result<JsonValue, String> where F: FnOnce(&mut JsonValue)` (acquires `flock(LOCK_EX)` on `lock_path`, loads current JSON, applies `mutator`, writes `<path>.tmp` with `0o600`, copies existing `<path>` to `<path>.bak`, atomically renames `.tmp` -> `<path>`)
  - `pub fn update_config<F>(mutator: F) -> Result<JsonValue, String>`
  - `pub fn patch_config(patch: &JsonValue) -> Result<JsonValue, String>` (shallow-merges object keys from `patch` into config)

**Steps:**
- [ ] Implement `rust/common/src/config_store.rs` with unit tests in `#[cfg(test)]` using `std::env::temp_dir()` covering: atomic write + `0o600` mode, `.bak` recovery on corrupted primary file, and `patch_config` merging.
- [ ] Replace ad-hoc `update_config` / config-reading helpers in `rust/core/src/main.rs` and `rust/watcher/src/main.rs` with `gigamate_common::config_store`.
- [ ] Verify: `cd rust && cargo test --release --offline`.

---

### Deliverable 3: Event-Driven `inotify(7)` Wakeups

**Files:**
- Create: `rust/common/src/inotify.rs`
- Modify: `rust/common/src/lib.rs`
- Modify: `rust/core/src/main.rs`

**Interfaces:**
- Produces in `gigamate_common::inotify`:
  - `pub struct InotifyWatcher` with `new() -> io::Result<Self>`, `watch_dir(&mut self, dir: &Path) -> io::Result<i32>`, `fd(&self) -> RawFd`, `drain_events(&self) -> Vec<String>` (returns changed filenames without blocking, draining all queued `inotify_event` structs).
  - Uses raw Linux syscalls (`inotify_init1(IN_NONBLOCK | IN_CLOEXEC)`, `inotify_add_watch(fd, path, IN_CLOSE_WRITE | IN_MOVED_TO | IN_ATTRIB | IN_CREATE | IN_DELETE)`), zero external crates.

**Steps:**
- [ ] Implement `rust/common/src/inotify.rs` with unit test creating a temp dir, writing a file, and asserting `drain_events()` returns the filename.
- [ ] Register `InotifyWatcher` in `gigamate-core`'s `poll(2)` loop watching:
  1. `/run/gigamate` (triggers immediate AC/automation/USB-C evaluation when `ac-event` changes),
  2. `config_dir()` (triggers immediate config reload when `config.json` changes),
  3. `runtime_dir()` (triggers immediate state refresh when `gigamate-dgpu-transition.lock` or `gigamate-dgpu-gate.json` changes).
- [ ] Verify: `cd rust && cargo test --release --offline`.

---

### Deliverable 4: Zero-Fork D-Bus PPD Integration (`ppd.rs`)

**Files:**
- Modify: `rust/core/src/ppd.rs`
- Modify: `rust/core/src/main.rs` (optional D-Bus `PropertiesChanged` wakeup thread or zero-fork read/write)

**Interfaces:**
- Keeps existing public API of `rust/core/src/ppd.rs` (`read_system_profile`, `set_system_profile`, `detect_power_managers`, etc.) so callers don't break.
- Replaces `Command::new("powerprofilesctl")` with `zbus::blocking::Connection::system()` calling `org.freedesktop.UPower.PowerProfiles` (`/org/freedesktop/UPower/PowerProfiles`, property `ActiveProfile` get/set) with automatic fallback to `powerprofilesctl` only if D-Bus call fails.
- Replaces `systemctl is-active` polling with D-Bus `org.freedesktop.systemd1.Manager.GetUnit` / `ActiveState` (or fast `/run/systemd` / D-Bus check), avoiding 30 s subprocess forks.
- Adds a lightweight background D-Bus signal listener (using `WakePipe`) for `ActiveProfile` `PropertiesChanged` so `follow_system` reacts immediately instead of polling every 5 s.

**Steps:**
- [ ] Update `rust/core/src/ppd.rs` to use `zbus::blocking` for `UPower.PowerProfiles` and `systemd1` unit state checks.
- [ ] Add signal subscription helper `spawn_ppd_watcher(wake: WakePipe, stop: Arc<AtomicBool>)` and wire it in `core/src/main.rs`.
- [ ] Verify: `cd rust && cargo test --release --offline`.

---

### Deliverable 5: Decompose `rust/core/src/main.rs` Monolith

**Files:**
- Create: `rust/core/src/usbc_sysfs.rs`
- Create: `rust/core/src/rpc.rs`
- Modify: `rust/core/src/main.rs`

**Interfaces:**
- `usbc_sysfs.rs`: `detect_power_source()`, `CoreUsbcIo`, and all USB-C / barrel AC / battery sysfs helpers extracted cleanly from `main.rs`.
- `rpc.rs`: `handle_rpc(daemon: &mut Daemon, cmd: &str, payload: &JsonValue) -> String` (currently handling all existing RPC commands: `state.dump`, `snapshot`, `profile.set`, `profile.next`, `rgb.set`, `rgb.off`, `rgb.cycle`, `battery.limit.set`, `config.get`, `config.patch`, `activate`, `quit`).
- `main.rs`: Slimmed down to `Daemon` struct, initialization, and the `poll(2)` event loop.

**Steps:**
- [ ] Extract USB-C sysfs detection and `CoreUsbcIo` into `rust/core/src/usbc_sysfs.rs`.
- [ ] Extract RPC dispatch into `rust/core/src/rpc.rs`.
- [ ] Update `rust/core/src/main.rs` to declare `mod rpc; mod usbc_sysfs;` and delegate cleanly.
- [ ] Verify: `cd rust && cargo test --release --offline` (zero regressions, all tests pass).

---

### Deliverable 6: Merge `gigamate-dgpu-watch` into `gigamate-core`

**Files:**
- Create: `rust/core/src/dgpu/mod.rs`
- Create: `rust/core/src/dgpu/policy.rs` (ported from `rust/watcher/src/policy.rs`)
- Create: `rust/core/src/dgpu/tuning.rs` (ported from `rust/watcher/src/tuning.rs`)
- Create: `rust/core/src/dgpu/gate_actions.rs` (ported from `rust/watcher/src/gate_actions.rs`)
- Modify: `rust/core/src/main.rs` (own `DgpuCoordinator` inside `Daemon`, tick on `inotify` AC/config events + 2 s timer, write `/run/user/<uid>/gigamate-dgpu.json` and `gigamate-dgpu-gate-ui.json`, step down profiles `2/3 -> 1` on `GateOff` directly via `self.acpi`, update `eco -> optimus` directly via `config_store`)

**Interfaces:**
- `core::dgpu::DgpuCoordinator`:
  - `new() -> Self`
  - `tick(&mut self, cfg: &JsonValue, acpi: &AcpiController, now_mono: f64)`
  - `request_gate_off(&mut self, force: bool) -> Result<JsonValue, String>`
  - `request_gate_on(&mut self) -> Result<JsonValue, String>`
  - `request_gate_cancel(&mut self) -> Result<JsonValue, String>`
  - `apply_tuning(&mut self, cfg: &JsonValue) -> Result<JsonValue, String>`
  - `reset_tuning(&mut self) -> Result<JsonValue, String>`
  - `status_json(&self) -> JsonValue`

**Steps:**
- [ ] Move `policy.rs`, `tuning.rs`, and `gate_actions.rs` into `rust/core/src/dgpu/` using `gigamate_common::{json, world, config_store}`.
- [ ] Implement `DgpuCoordinator` in `rust/core/src/dgpu/mod.rs` integrating policy evaluation, `gate_actions` execution, and NVML `tuning` with `Daemon`.
- [ ] Wire `DgpuCoordinator` into `Daemon` in `rust/core/src/main.rs` (respecting `transition_running()`, sleep/resume hooks, and instant `inotify` AC wakeups).
- [ ] Verify: `cd rust && cargo test --release --offline` (all watcher unit tests now run inside `gigamate-core` and pass).

---

### Deliverable 7: Expand `gigamate-core` JSON-RPC — Part 1 (Read & Discovery Endpoints)

**Files:**
- Create: `rust/core/src/discovery.rs` (capabilities, power limits, system_power conflict status, lamparray diagnostics, doctor checks, updates status)
- Modify: `rust/core/src/rpc.rs`
- Modify: `rust/core/src/main.rs`

**Interfaces:**
New JSON-RPC commands in `rpc.rs` (all return `{"ok": true, ...}` or `{"ok": false, "error": "..."}`):
- `snapshot` — full live UI state object: `acpi_profile`, `fans` (CPU/GPU RPM, temps), `ac_online`, `power_source`, `usbc` (budget/mode/watts/active), `battery` (capacity, status, limit, limit_enabled, topup_active, power_uw), `rgb` (hex, pct, on, idle_dimmed), `dgpu` (gate state, pci present, mode, displays, transition, tuning/clocks/temp/power/vram), `automation` (active rules, ppd_profile), `config`.
- `capabilities.get` — hardware capability flags (`has_acpi`, `acpi_profiles`, `has_rgb`, `has_lamparray`, `has_battery_limit`, `has_dgpu`, `has_usbc_pd`, `has_ctgp_ctrl`, `has_nvml`).
- `power_limits.get` — discovered ACPI profiles & CPU/GPU power limits (matching `src/gigamate/power_limits.py` fields used by `dashboard_page.py`, `automation_page.py`, `settings_page.py`).
- `system_power.status` — detected external power managers (PPD, TLP, PowerDevil, auto-cpufreq), conflict flags, and active PPD profile.
- `lamparray.diagnose` — HID LampArray diagnostic summary (matching `src/gigamate/lamparray.py::diagnose_lamparray`).
- `doctor.run` — structured health checks (DKMS module, sysfs permissions, udev rules, helpers, HID device, daemon status, dGPU state).
- `updates.status` — current version + cached latest release check from `updates.rs`.

**Steps:**
- [ ] Inspect `capabilities.py`, `power_limits.py`, `system_power.py`, `lamparray.py`, `doctor.py`, and `updates.py` for the exact keys consumed by UI pages.
- [ ] Implement `rust/core/src/discovery.rs` producing those exact JSON shapes natively in Rust.
- [ ] Wire all 7 read/discovery commands in `rust/core/src/rpc.rs` with unit tests for JSON output shapes.
- [ ] Verify: `cd rust && cargo test --release --offline`.

---

### Deliverable 8: Expand `gigamate-core` JSON-RPC — Part 2 (Command Endpoints) + Python `ipc_client.py` & `constants.py`

**Files:**
- Modify: `rust/core/src/rpc.rs`
- Modify: `rust/core/src/ipc.rs` (allow longer read timeout e.g. 15 s for slow commands like `gpu.gate.*`, `doctor.run`, `repair.run`, `hotkeys.capture`)
- Modify: `src/gigamate/ui/ipc_client.py`
- Create: `src/gigamate/ui/constants.py`

**Interfaces:**
New JSON-RPC commands in `rpc.rs`:
- `battery.topup.start`, `battery.topup.cancel`
- `gpu.gate.off` (`force: bool`), `gpu.gate.on`, `gpu.gate.cancel`, `gpu.gate.confirm` (`action: "off"|"on"`)
- `gpu.tune.apply`, `gpu.tune.reset`
- `usbc.apply`
- `system_power.handoff` (`action: String`)
- `hotkeys.capture` (`timeout_ms: i64`)
- `hardware.apply_all`
- `repair.status`, `repair.run`

New Python helpers in `src/gigamate/ui/ipc_client.py`:
- `rpc(cmd, timeout=3.0, **kwargs)`
- Typed convenience functions for every Part 1 & Part 2 command (`snapshot()`, `get_config()`, `patch_config()`, `get_capabilities()`, `get_power_limits()`, `get_system_power_status()`, `system_power_handoff()`, `set_profile()`, `next_profile()`, `set_rgb()`, `set_rgb_off()`, `cycle_rgb()`, `diagnose_lamparray()`, `set_battery_limit()`, `start_topup()`, `cancel_topup()`, `gpu_gate_off()`, `gpu_gate_on()`, `gpu_gate_cancel()`, `gpu_tune_apply()`, `gpu_tune_reset()`, `usbc_apply()`, `capture_hotkey()`, `apply_hardware_settings()`, `run_doctor()`, `get_updates_status()`, `repair_status()`, `repair_run()`).

Static UI constants in `src/gigamate/ui/constants.py`:
- `VERSION`, `ICON_PATHS`, `resolve_icon()`, `IDLE_STEP_OFF`, `IDLE_TIMEOUT_STEPS`, `nearest_idle_step()`, `PALETTE_HEX`, `RGB_PRESETS`, `PROFILE_NAMES`, `get_center_socket_path()`.

**Steps:**
- [ ] Add all Part 2 RPC handlers to `rust/core/src/rpc.rs` (running blocking/slow helper calls on a worker thread or with appropriate timeout so the main loop stays responsive).
- [ ] Update `src/gigamate/ui/ipc_client.py` and create `src/gigamate/ui/constants.py`.
- [ ] Verify: `cd rust && cargo test --release --offline` and `python3 -m py_compile src/gigamate/ui/ipc_client.py src/gigamate/ui/constants.py`.

---

### Deliverable 9: Migrate UI Batch 1 (`battery_page.py`, `rgb_page.py`, `styles.py`)

**Files:**
- Modify: `src/gigamate/ui/styles.py`
- Modify: `src/gigamate/ui/pages/battery_page.py`
- Modify: `src/gigamate/ui/pages/rgb_page.py`

**Steps:**
- [ ] `styles.py`: replace `from ..paths import resolve_icon` with `from .constants import resolve_icon`.
- [ ] `battery_page.py`: remove `dgpu_gate`, `battery`, and `config` imports; read state via `ipc_client.snapshot()` / `ipc_client.get_config()`, mutate via `ipc_client.set_battery_limit()`, `start_topup()`, `cancel_topup()`, `patch_config()`.
- [ ] `rgb_page.py`: remove `capabilities`, `config`, `idle`, `lamparray`, and `protocol` imports; use `ipc_client` (`get_capabilities`, `get_config`, `patch_config`, `set_rgb`, `set_rgb_off`, `diagnose_lamparray`) and `constants` (`IDLE_STEP_OFF`, `IDLE_TIMEOUT_STEPS`, `nearest_idle_step`, `PALETTE_HEX`, `RGB_PRESETS`).
- [ ] Verify: `python3 -m py_compile src/gigamate/ui/styles.py src/gigamate/ui/pages/battery_page.py src/gigamate/ui/pages/rgb_page.py` and `grep -n "from \.\.\." src/gigamate/ui/pages/battery_page.py src/gigamate/ui/pages/rgb_page.py` returns empty.

---

### Deliverable 10: Migrate UI Batch 2 (`dashboard_page.py`, `automation_page.py`)

**Files:**
- Modify: `src/gigamate/ui/pages/dashboard_page.py`
- Modify: `src/gigamate/ui/pages/automation_page.py`

**Steps:**
- [ ] `dashboard_page.py`: remove all `from ...` imports (`dgpu_gate`, `hardware`, `acpi`, `capabilities`, `config`, `gpu`, `power_limits`, `battery`, `protocol`). Populate all dashboard cards from `ipc_client.snapshot()`, `get_capabilities()`, `get_power_limits()`, and dispatch all actions (`set_profile`, `set_rgb`, `set_rgb_off`, `start_topup`, `cancel_topup`, `gpu_gate_off`, `gpu_gate_on`, `apply_hardware_settings`) via `ipc_client`.
- [ ] `automation_page.py`: remove all `from ...` imports (`dgpu_gate`, `dgpu_tune`, `battery`, `capabilities`, `config`, `idle`, `system_power`, `protocol`, `power_limits`). Use `ipc_client` (`get_config`, `patch_config`, `get_capabilities`, `get_power_limits`, `get_system_power_status`, `system_power_handoff`, `snapshot`) and `constants`.
- [ ] Verify: `python3 -m py_compile src/gigamate/ui/pages/dashboard_page.py src/gigamate/ui/pages/automation_page.py` and `grep -n "from \.\.\." src/gigamate/ui/pages/dashboard_page.py src/gigamate/ui/pages/automation_page.py` returns empty.

---

### Deliverable 11: Migrate UI Batch 3 (`gpu_page.py`, `dgpu_gate_dialog.py`)

**Files:**
- Modify: `src/gigamate/ui/dgpu_gate_dialog.py`
- Modify: `src/gigamate/ui/pages/gpu_page.py`

**Steps:**
- [ ] `dgpu_gate_dialog.py`: remove `dgpu_gate` and `battery` imports; read dGPU gate/display/battery status from `ipc_client.snapshot()` and trigger gate off/on via `ipc_client.gpu_gate_off()` / `gpu_gate_on()`.
- [ ] `gpu_page.py`: remove all `from ...` imports (`dgpu_gate`, `dgpu_tune`, `usbc_power`, `acpi`, `battery`, `config`, `gpu`). Read all live GPU, dGPU gate, NVML tuning, and USB-C power budget state from `ipc_client.snapshot()` / `get_config()`, and dispatch all edits/actions via `ipc_client` (`patch_config`, `gpu_gate_off`, `gpu_gate_on`, `gpu_gate_cancel`, `gpu_tune_apply`, `gpu_tune_reset`, `usbc_apply`).
- [ ] Verify: `python3 -m py_compile src/gigamate/ui/dgpu_gate_dialog.py src/gigamate/ui/pages/gpu_page.py` and `grep -n "from \.\.\.\|from \.\. import\|from \.\.battery" src/gigamate/ui/dgpu_gate_dialog.py src/gigamate/ui/pages/gpu_page.py` returns empty.

---

### Deliverable 12: Migrate UI Batch 4 (`settings_page.py`, `onboarding.py`, `main_window.py`)

**Files:**
- Modify: `src/gigamate/ui/pages/settings_page.py`
- Modify: `src/gigamate/ui/onboarding.py`
- Modify: `src/gigamate/ui/main_window.py`

**Steps:**
- [ ] `settings_page.py`: remove all `from ...` imports (`dgpu_gate`, `doctor`, `hardware`, `updates`, `capabilities`, `config`, `hotkeys`, `power_limits`). Use `ipc_client` (`get_config`, `patch_config`, `get_capabilities`, `get_power_limits`, `run_doctor`, `get_updates_status`, `capture_hotkey`, `apply_hardware_settings`, `repair_status`, `repair_run`) and `constants.VERSION`.
- [ ] `onboarding.py`: remove all `from ..` backend imports (`capabilities`, `config`, `hardware`, `idle`, `paths`, `lamparray`, `battery`); use `ipc_client` + `constants`.
- [ ] `main_window.py`: remove all `from ..` backend imports (`dgpu_gate`, `capabilities`, `config`, `paths`, `hardware`); use `ipc_client` + `constants`.
- [ ] Verify: `python3 -m py_compile src/gigamate/ui/pages/settings_page.py src/gigamate/ui/onboarding.py src/gigamate/ui/main_window.py` and `grep -rn "from \.\.\." src/gigamate/ui/` returns **0 matches** (and `grep -rn "from \.\." src/gigamate/ui/` only matches intra-`ui` relative imports).

---

### Deliverable 13: Delete Remaining Python Backend Modules & Legacy Python Helpers

**Files:**
- Delete (18 Python backend modules):
  - `src/gigamate/acpi.py`, `battery.py`, `capabilities.py`, `config.py`, `dgpu_gate.py`, `dgpu_tune.py`, `doctor.py`, `gpu.py`, `hardware.py`, `hotkeys.py`, `idle.py`, `lamparray.py`, `paths.py`, `power_limits.py`, `protocol.py`, `system_power.py`, `updates.py`, `usbc_power.py`
- Delete (3 legacy Python privileged helpers):
  - `data/gigamate-dgpu-gate`, `data/gigamate-dgpu-nvml`, `data/gigamate-repair`
- Modify: `src/gigamate/__init__.py` (keep only `__version__`)

**Steps:**
- [ ] Remove the 18 Python backend files and 3 legacy Python helper scripts.
- [ ] Verify `python3 -m py_compile` on every remaining `.py` file under `src/gigamate/`.
- [ ] Verify `PYTHONPATH=src python3 -c "import gigamate.ui.main_window"` succeeds cleanly (no `ModuleNotFoundError` for any deleted backend module).

---

### Deliverable 14: Complete Rust CLI Parity & Packaging Cleanup

**Files:**
- Modify: `rust/cli/src/main.rs`
- Modify: `rust/Cargo.toml` (remove deprecated `watcher` crate once cleanly superseded)
- Delete: `rust/watcher/` (only after confirming all tests live in `rust/core/src/dgpu/`)
- Modify: `data/gigamate.service` (point directly to `/usr/bin/gigamate-core`)
- Delete: `data/gigamate-dgpu.service` (now unified inside `gigamate-core`)
- Modify: `install.sh` (build/install Rust binaries `gigamate`, `gigamate-core`, `gate-helper`, `nvml-helper`, `repair-helper` + install UI-only `src/gigamate` Python package; remove references to `gigamate-tray` and `gigamate-dgpu.service`)

**Steps:**
- [ ] Expand `rust/cli/src/main.rs` with full command parity (`status`, `doctor`, `profile report`, `gpu status|mode|usbc-budget|gate off|gate on|tune apply|tune reset`, `battery limit|off|topup start|topup cancel`, `rgb set|off|brightness-cycle`, `repair`).
- [ ] Clean up `rust/Cargo.toml`, `data/gigamate.service`, `data/gigamate-dgpu.service`, and `install.sh`.
- [ ] Verify: `cd rust && cargo test --release --offline && cargo build --release --offline --workspace`.

---

### Deliverable 15: I/O Seam & Purity Integration Tests

**Files:**
- Create: `rust/common/tests/io_seams.rs` (fake-sysfs `dgpu_displays` symlink test, stale transition lock test, `config_store` concurrent lock + `.bak` recovery test, `inotify` wakeup test)
- Create: `rust/core/tests/rpc_roundtrip.rs` (JSON-RPC parsing + dispatch round-trip tests)
- Create: `tests/test_ui_purity.py` (verifies `src/gigamate/` contains only `__init__.py`, `__main__.py`, and `ui/`, and AST-scans `src/gigamate/ui/` to guarantee zero imports of deleted backend modules or `pkexec`/sysfs writes)

**Steps:**
- [ ] Write and run `rust/common/tests/io_seams.rs` and `rust/core/tests/rpc_roundtrip.rs`.
- [ ] Write and run `tests/test_ui_purity.py` with `python3 -m unittest tests/test_ui_purity.py`.
- [ ] Verify full workspace build + test suite: `cd rust && cargo test --release --offline && cargo build --release --offline --workspace`.
