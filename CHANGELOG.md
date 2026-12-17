# Changelog

All notable changes to GigaMate are documented here.

## [7.1.2] - 2026-12-17

### Fixed

- **dGPU power rail silently re-powering while gated off:** `gigamate-powerd`
  now excludes the dGPU's parent PCIe root port (`bridge_bdf`, e.g.
  `0000:00:03.1`) from `pci_runtime_pm` and `idle_diag`. Previously,
  `gigamate-powerd` only excluded the dGPU slot (`0000:64:00.*`) and overwrote
  the empty root port's `power/control` back from `on` to `auto` on battery,
  allowing Linux PCI runtime PM to bounce the bridge `D3cold -> D0` and invoke
  `PG00._ON` behind our back while `/run/gigamate-dgpu-gate.json` still
  reported `gated: true`.
- **Gate-helper root-port hardening:** `gigamate-dgpu-gate reapply-off` now
  re-locks `bridge_bdf/power/control` to `on` before checking/re-cutting the
  rail, and `gate-on` preserves `bridge_bdf` in `/run/gigamate-dgpu-gate.json`.

## [7.1.1] - 2026-12-16

### Fixed

- **Silent battery auto-gate with passive DRM clients (`Xwayland`):** DRM-only
  holders (processes holding only a `/dev/dri/cardN` fd with no `/dev/nvidia*`
  device-node evidence) no longer trigger an immediate Protected-application
  prompt or abort `WaitRelease` during transient post-boot, post-resume, or
  post-close `active` states. GigaMate now keeps NVML/USB-C quiesced and routes
  DRM-only active states through the normal settle window so the dGPU can enter
  `D3cold` and silently gate off, while still surfacing genuine DRM wake
  holders if the GPU stays stuck active past the settle timeout.

## [7.1.0] - 2026-12-15

### Added

- **Native system power engine (`gigamate-powerd`):** a dedicated
  `org.gigamate.Power1` D-Bus service with a profile-first per-AC/battery policy
  schema, 11 managed kernel/device knobs, hardware capability probing,
  drift-guard reconciliation, safe PPD coexist/ownership takeover, startup
  hydration, and `gigamate power status`.
- **Rebuilt System Power page:** profile selector with separate AC/Battery
  tuning, CPU EPP/governor/boost/frequency controls, per-profile efficiency-core
  preference, probed internal eDP refresh-rate selection, AMDGPU ABM, PCI/radio
  knobs, USB keep-awake devices, deep-idle/C-state diagnostics, drift overlays,
  and instant apply.
- **Dedicated Discrete GPU Power window:** resizable, single-instance window
  with complete grouped application/process holders, exact PID + start-time
  closing, protected/system blockers, per-app close, force-close-and-power-off,
  live operation steps, persistent result/retry states, and AC/mode cancellation.
- **Automatic dGPU gating on battery:** in `auto`/`eco`, GigaMate now waits for
  10 continuous seconds of D3cold with no holders or display blockers, then cuts
  the rail silently without a prompt. The transient firmware wake on AC removal
  is ignored while settling; NVML tuning and USB-C GPU writes are quiesced
  during the wait; `nvidia-powerd` is stopped directly via systemd without the
  waking `prepare-off` path; and the cut re-verifies D3cold, powerd state and
  AC/mode state before proceeding.
- **dGPU power-session runtime:** non-blocking off-main-loop dGPU service with a
  cached `gpu.power.view` fast IPC path, granular holder resolver, target
  revalidation, new-holder return-to-prompt, failure fence, battery-cycle
  Keep-On deferral, and clean cancellation/restore ordering.
- **Zero-downtime NVIDIA HDMI audio release and automatic WirePlumber disable**
  when no dGPU display is attached, plus a `plasma-kded6` refresh after
  PipeWire resume to keep KDE volume keys synchronized.
- **USB-C Power Budget Auto-Balance v2:** closed-loop GPU/CPU budget sharing,
  up to 75 W GPU budget boost, sub-50 W GPU clock-cap zero-drain trimming, and
  automatic ownership of the budget while Auto-Balance is enabled.
- **Telemetry improvements:** always-warm CPU package power samples from
  `gigamate-powerd`, battery rate and ETA in the tray tooltip, and battery ETA
  spike stabilization.
- **Wayland/GPUI input and refresh improvements:** vendored `gpui-pre-linux`
  fixes for touchpad gesture cancellation and axis handling, a rewritten smooth
  scrolling path, and native full refresh rate for focused windows on battery.

### Changed

- **System Power** is now tab 2 (`Overview / System Power / GPU / Battery /
  Keyboard / Automation / Settings`); CPU power/overclocking controls moved from
  the GPU page to System Power, and Automation now links to the consolidated
  takeover controls instead of duplicating them.
- **dGPU power UI** replaces the old in-Center confirmation modal and blocking
  transition scrim with the dedicated power window. The old
  `gigamate-center --gate-confirm` flag was removed; use
  `--dgpu-power-window`. The CLI `gigamate gpu gate` exposes `off` and `on`.
- **Packaging and install lifecycle:** `gigamate-powerd.service`, new udev
  power-event rules, D-Bus policy and NetworkManager Wi-Fi powersave config are
  installed and enabled; Arch install hooks restart `gigamate-powerd`; ownership
  preservation and `/` + `/usr` 0:0 checks were hardened.
- **UI polish:** C-state/Deep-Idle cards were decluttered, the GPU page was
  renamed and streamlined, and profile/C-state status chips were aligned.

### Fixed

- **dGPU gate reliability:** verify D3cold and powerd state before every cut,
  prevent active-GPU cuts, stop `nvidia-powerd` without a waking `prepare-off`,
  wait for a suspending GPU before removal, restore `power/control=auto`, and
  surface structured audio-busy errors.
- **Wake/drain issues:** fixed USB-C auxiliary-power wake loops/backoff,
  dGPU sibling RTD3 blockers, and profile/AC-edge races that could leave the
  battery profile unapplied or restore stock limits while the GPU was asleep.
- **Power policy correctness:** per-core maximum-frequency clamping with
  hardware-ranged sliders, accurate per-profile eDP mode probing, false udev
  drift conflicts when the desired value already matches, PPD/D-Bus startup and
  retry races, and C-state residency/verdict reporting.
- **DRM wake-reference visibility:** when a gate-on hotplug leaves the dGPU
  active with no NVIDIA device-node holders, DRM-only clients such as
  `kwin_wayland`/`Xwayland` are now reported as protected wake holders instead
  of an empty list; a FAQ note documents the KDE Plasma 6.7+ `KWIN_RENDER_NODES`
  workaround and that re-login releases the references.
- **Keyboard/backlight tests:** isolated unit tests from the real hardware
  backlight device so running the test suite no longer changes keyboard
  lighting state.

## Upgrade notes

- Existing `~/.config/gigamate/config.json` and profiles are preserved. New
  per-profile `system_power` settings fall back to legacy keys where present.
- `gigamate-powerd` starts in safe coexist mode when another power manager owns
  `org.freedesktop.UPower.PowerProfiles`; takeover remains an explicit action in
  System Power.
- `gigamate_acpi` remains version-matched to `7.1.0` via DKMS. No kernel ABI
  changes are introduced in this release.
- The initial firmware/EC wake when unplugging AC is hardware behavior and may
  still briefly occur; GigaMate ignores it as a blocker, suppresses tuning while
  auto-off settles, and cuts only after the dGPU has stayed in D3cold for 10 s.
