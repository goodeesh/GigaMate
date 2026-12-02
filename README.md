# GigaMate 6.0.0

**Zero-profile automatic hardware discovery and control center for modern Gigabyte & AORUS laptops on Linux.**

GigaMate 6.0.0 discovers your laptop's ACPI power profiles, per-profile Watt limits, 24-bit HID LampArray keyboard lighting, discrete GPU power gate, hardware hotkeys, and battery charge thresholds directly from live firmware and Linux sysfs at startup — **with zero static laptop JSON files, zero manual calibration wizards, zero `pyusb` driver detaching, and a completed Rust backend (`gigamate-core` + `gigamate` CLI + `pkexec` helpers) behind a thin PyQt6 control center (no GTK3 or AppIndicator3 dependencies)**.

---

## Live Control Center (Aero Instrument UI)

GigaMate Center automatically follows your desktop's **Dark & Light color scheme** (or lets you choose **System / Dark / Light** in Settings) and accents the UI to match your active thermal profile.

| Dark Mode | Light Mode |
| :---: | :---: |
| ![GigaMate Center Overview — Dark Mode](docs/screenshots/overview-dark.png) | ![GigaMate Center Overview — Light Mode](docs/screenshots/overview-light.png) |

<details>
<summary><strong>More Screenshots — GPU Power Gate & V/F Tuning, Keyboard RGB Studio, Automation Hub, Battery Care & Settings</strong></summary>

#### Discrete GPU Power Gate & Sleep-Aware V/F Curve Tuning
![GigaMate Center GPU Page](docs/screenshots/gpu-tuning-dark.png)

#### 24-Bit HID LampArray Keyboard Studio
![GigaMate Center Keyboard RGB Page](docs/screenshots/keyboard-dark.png)

#### Automation Hub — AC/Battery Rules, Profile Lighting, Idle Sleep & BMS Calibration
![GigaMate Center Automation Hub](docs/screenshots/automation-dark.png)

#### Battery Care & Limiter Tank
![GigaMate Center Battery Page](docs/screenshots/battery-dark.png)

#### Settings, Appearance, Hotkeys & Hardware Diagnostics (Light Mode)
![GigaMate Center Settings Page](docs/screenshots/settings-light.png)

</details>

---

## Important Compatibility & Safety Notices

> [!IMPORTANT]
> ### `install.sh` Is Retired
> The legacy **`install.sh` script installer is retired and no longer supported**. It receives no fixes and must not be used to install GigaMate 6.0.0. Install a native package below, or build from the verified release source tarball. `uninstall.sh` remains available for one release so systems installed by the old script can be removed cleanly.
> The only exception is the **pinned `v4.5.3` rollback command** in the next notice, which installs that legacy release and not GigaMate 6.0.0.

> [!IMPORTANT]
> ### Pre-2025 Legacy Models — Use GigaMate `v4.5.x`
> GigaMate 5.0.0 dropped the legacy pre-2025 vendor `0x08` RGB protocol and static model JSON files (`profile_data/*.json`) in favor of pure automatic firmware/HID discovery.
> If your laptop uses a pre-LampArray keyboard or a legacy BIOS without `WMBD(0xED)`, install or roll back to the final **`v4.5.x`** release (`v4.5.3`) using the installer published with that release:
> ```sh
> curl -fsSL https://raw.githubusercontent.com/goodeesh/GigaMate/v4.5.3/install.sh | bash -s -- --tag v4.5.3
> ```
> See [Upgrading from v4.5.x & Rolling Back](docs/FAQ.md#2-upgrading-from-v45x--rolling-back) before upgrading.

> [!WARNING]
> ### Discrete GPU Power Gate (`ECO` / `Auto`) — Firmware-Dependent Hardware Notice
> **Optimus** is always the default and safest mode (leaving runtime D3cold to your kernel and NVIDIA/AMD drivers).
>
> **ECO** and **Auto** cut the discrete GPU PCIe power rail via auto-discovered ACPI methods (`_OFF`/`_PS3`) and remove the PCI device (`remove_before_off`) for ~0 W idle draw:
> - **Hardware testing scope:** Extensively verified on **GIGABYTE AERO X16 1VH** (AMD Strix Point + NVIDIA Blackwell RTX 5060 Max-Q). Other Gigabyte/AORUS models may behave differently depending on motherboard DSDT/EC firmware and PCIe bridge topology.
> - **Cross-laptop kernel & bridge guards:** Model-specific EC timeout recovery (`EC0.DSMD`) in `gigamate_acpi` is strictly gated by DMI (`GIGABYTE` + `AERO X16`) + ACPI handle verification (`\_SB.PCI0.SBRG.EC0.DSMD`), and PCIe Secondary Bus Reset (`reset_subordinate`) only runs when the root port hosts **no bound drivers** and **no non-dGPU sibling devices**.
> - **Expected hardware effects while gated off:** External HDMI/DisplayPort outputs wired directly to the dGPU stop working until restored; desktop audio pauses briefly (~0.5 s) while PipeWire/WirePlumber temporarily detaches the GPU HDMI audio node; Performance and Gaming profiles lock on battery because Dynamic Boost requires the dGPU.
> - **Recovery:** On rare firmware hangs, a normal reboot restores the discrete GPU cleanly. See the [dGPU Power Gate Safety FAQ](docs/FAQ.md#3-dgpu-power-gate-safety--troubleshooting) for details.

---

## What's New in 6.0.0

- **Rust backend port complete:** `gigamate-core` is now the single owner of hardware and policy — ACPI/firmware discovery, power profiles, keyboard backlight, AC/battery automation, battery care and calibration, USB-C PD budgeting, the dGPU gate and NVML tuning, idle handling, hotkeys, OSD via KDE/D-Bus, and a StatusNotifierItem tray via `ksni`. It serves JSON-RPC over `$XDG_RUNTIME_DIR/gigamate-core.sock`; GigaMate Center is a thin PyQt6 JSON-RPC client with zero direct hardware imports.
- **All-native executables:** `gigamate` (CLI), `gigamate-core` (daemon), and the privileged `pkexec` helpers `gigamate-dgpu-gate`, `gigamate-dgpu-nvml`, and `gigamate-repair` are Rust binaries. `gigamate_acpi` remains the live C DKMS kernel module (v6.0.0).
- **`install.sh` retired:** the legacy script installer is no longer supported. Use a native package or the verified release source tarball; `uninstall.sh` is retained for one release for legacy script installs, and the pinned `v4.5.3` installer remains only as the rollback path for pre-LampArray / non-WMBD hardware.
- **`x86_64` native packages:** prebuilt `apt`, `dnf`, `zypper`, and `pacman` packages target `x86_64` (`amd64` for `.deb`, `x86_64` for Fedora/openSUSE RPM and Arch) and are built on a **Debian 12 (glibc 2.36) baseline** for deb/rpm and on `archlinux:base-devel` for Arch. `gigamate-dkms` remains architecture-independent (`all` / `noarch` / `any`).
- **One `VERSION` file:** `6.0.0` is sourced from the root `VERSION` file and kept in sync across `src/gigamate/__init__.py`, `rust/Cargo.toml`, `src/gigamate_acpi/dkms.conf`, and `src/gigamate_acpi/gigamate_acpi.c`.

## What's New in 5.2.x

- **Rust core daemon (`gigamate-core`):** the always-on backend now lives in a single Rust process that owns AC/battery automation, idle backlight, hardware hotkeys, dGPU rail policy and NVML tuning, battery calibration, USB-C PD budgeting, the IPC socket, and a StatusNotifierItem tray (via `ksni`). GigaMate Center remains a PyQt6 client.
- **Native CLI and helpers:** `gigamate`, `gigamate-dgpu-gate`, `gigamate-dgpu-nvml`, and `gigamate-repair` are Rust binaries; `gigamate state dump` exposes desired, observed, and gate state as JSON.
- **Parity and reliability fixes:** the USB-C budget no longer takes over the fan profile, charge-cap enforcement only runs while enabled, resume/AC-return re-asserts correctly, and profile cycling matches the previous behavior.

## What's New in 5.1.x

- **Keyboard backlight idle timeout keeps working after a profile switch:** an AC/DC profile change repaints the keyboard in the new profile colour without any user input, which used to leave the idle monitor latched in its "idle" state — the panel stayed lit until the next keypress. The monitor now re-asserts the off state once per idle timeout, and an automatic profile switch while the panel is idle-dimmed keeps it dark instead of flashing on.

## What's New in 5.1.0

- **AC profile switching after a gated dGPU wakes up:** plugging in AC while the dGPU rail was gated off no longer leaves the laptop on the battery profile. The deferred AC profile now waits out the rail-on transition (10-45 s) instead of expiring on a fixed 20 s wall clock, and a missed switch is logged instead of failing silently.
- **Display refreshes can no longer eat an AC edge:** tray/menu refreshes that do not run automation leave the AC state shadow untouched, so a background repaint between two polls can no longer hide a plug event from the profile automation.

## What's New in 5.0.1

- **Auto-mode confirmation window opens reliably:** the standalone dGPU power-off dialog now launches with the correct module path in native installs, reports a visible failure reason instead of staying silent, and the GPU page offers the force-close action when the prompt cannot be shown.
- **AC reconnect no longer freezes GigaMate Center:** waking the dGPU from a gated-off state takes 10-45 s (cold `PG00._ON`, PCI rescan, driver rebind). A full-window overlay now explains the switch with a live elapsed timer, blocks interaction, and reports failures until dismissed. The tray shows `Switching dGPU power…` instead of freezing.
- **Hardware polling stands down during the switch:** dashboard telemetry, battery, GPU, automation and config-driven reloads pause while a transition owns the ACPI/EC, so the window keeps repainting instead of blocking for the whole wake.
- **No more privileged NVML probe on wake:** wake-time probing goes through the sleep-aware gate, and the wedged-GPU `systemctl` check moved off the Qt thread with a short cache.
- **Diagnostics:** UI-thread stalls over 250 ms are logged by component, and the overlay logs any event-loop gap so future freezes are attributable.

## What's New in 5.0.0

- **Zero-Profile Firmware & HID Discovery:** Inspects `WMBD(0xED)` AML bytecode and `\_SB.NPCF` via `gigamate_acpi` (`wmbd_aml`), validates BIOS support automatically, and discovers 2, 3, or 4 firmware profiles plus per-profile CPU sustained/burst, GPU TGP, Dynamic Boost, and combined Watt limits.
- **Aero Instrument UI with Dark & Light Modes:** Responsive Material-inspired interface with circular thermal arc gauges, thermal sparklines, interactive Power Envelope budget bars, live V/F curve plots, Battery Tank meter, and automatic KDE/GNOME **Dark & Light** theme following.
- **Pure-Python Daemon & Stateless PyQt6 System Tray:** Replaced the legacy GTK3 / `AppIndicator3` monolith with `gigamate.daemon` + Qt6 `QSystemTrayIcon` (zero `PyGObject` or GTK3 dependency required).
- **dGPU Power Gate & Recovery (`Optimus` / `ECO` / `Auto`):**
  - Wakes suspended NVIDIA GPUs cleanly before stopping `nvidia-powerd`, verifies zero open `/dev/nvidia*` or ALSA holders, removes PCI functions before cutting ACPI power, and supports interactive holder confirmation (`DgpuGateConfirmDialog`).
  - Restores full PCIe link width (up to Gen4 `x8` / `x16`) on wake via autoprobe pause + unbound-only SBR/LNKCTL retrain + AERO X16 `PG00._ON` timeout recovery.
- **Sleep-Aware NVIDIA V/F Tuning:** Core V/F curve offset (`0..+255 MHz`), Boost clock cap flattening, and VRAM clock offset (`-1000..+2000 MHz`) applied only while the dGPU is awake and paused cleanly when sleeping or gated off.
- **Opt-In USB-C PD Power Budget:** Safely overrides NVIDIA's 30 W "Undersized Power Source" cap on `>= 90 W` USB-C PD chargers with a configurable `15%–25%` system safety buffer (default `25%`), bounded CPU <-> GPU power split, closed-loop battery drain auto-trim, and stock restoration on unplug.
- **Hardware Hotkeys & Native Multi-Distro Packages:** Built-in Fn keyboard backlight cycling (`Off` / `15%` / `50%` / `100%`) with OSD feedback, plus GPG-signed native `apt`, `dnf`, `zypper`, and `pacman` repositories with transparent migration from `install.sh`.
- **Automation Hub & Wayland Idle Intelligence:**
  - **Off / Follow System / GigaMate-Driven** AC/Battery rule engine with locked system power sync in GigaMate-Driven mode and reversible TLP / KDE PowerDevil / `power-profiles-daemon` hand-off.
  - **Built-in keyboard & touchpad only** idle mode (plus `/dev/hidraw*` `input0` bypass for **Toshy** / `xwaykeyz`) so docked external keyboards don't unexpectedly trigger laptop backlight wake.
  - **Profile-Linked RGB Lighting** (with auto-unlink on manual colour pick) and **Periodic BMS Full-Charge Calibration**.

---

## Installation & Upgrading

GigaMate 6.0.0 is distributed as prebuilt native packages for Arch, Debian/Ubuntu, Fedora, and openSUSE, plus a release source tarball for distributions without a native package (Void, Gentoo, NixOS, aarch64) or users who prefer to build from source. Both paths install the same components — GigaMate Center, the `gigamate` CLI, the `gigamate-core` daemon, the `pkexec` helpers, `gigamate-dkms`, udev/polkit rules, desktop entries, and user services.

> [!NOTE]
> Prebuilt native packages are **`x86_64` only** (`amd64` for Debian/Ubuntu `.deb`, `x86_64` for Fedora and openSUSE RPM, and `x86_64` for Arch). The deb/rpm packages are built on a **Debian 12 (glibc 2.36) baseline**, and Arch packages are built in `archlinux:base-devel`. `gigamate-dkms` is architecture-independent (`all` / `noarch` / `any`). On **aarch64** or any distro without a native package, use the source-tarball path below.

| | **Native package (recommended)** | **`install.sh` (from source)** |
| :-- | :-- | :-- |
| Install | one command per distro below | one `curl \| bash` command |
| Updates | your distro's package manager | `gigamate update` |
| Adds a repository | yes — releases arrive with system updates | no |

### Option 1 — Native packages (recommended)

Each command adds the GPG-signed GigaMate repository and installs `gigamate`, which pulls in `gigamate-dkms` automatically.

#### Arch Linux / CachyOS / EndeavourOS

```sh
KEY=$(mktemp) && curl -fsSL https://goodeesh.github.io/GigaMate/repo/gigamate.asc -o "$KEY" && sudo pacman-key --add "$KEY" && FPR=$(gpg --show-keys --with-colons "$KEY" | awk -F: '/^fpr:/{print $10;exit}') && rm -f "$KEY" && sudo pacman-key --lsign-key "$FPR" && { grep -qxF '[gigamate]' /etc/pacman.conf || printf '\n[gigamate]\nSigLevel = Required DatabaseOptional\nServer = https://goodeesh.github.io/GigaMate/repo/arch/any\n' | sudo tee -a /etc/pacman.conf >/dev/null; } && sudo pacman -Syu gigamate
```

#### Debian / Ubuntu / Pop!_OS / Linux Mint

```sh
curl -fsSL https://goodeesh.github.io/GigaMate/repo/gigamate.gpg | sudo tee /usr/share/keyrings/gigamate.gpg >/dev/null && echo "deb [arch=all signed-by=/usr/share/keyrings/gigamate.gpg] https://goodeesh.github.io/GigaMate/repo/apt stable main" | sudo tee /etc/apt/sources.list.d/gigamate.list >/dev/null && sudo apt update && sudo apt install -y gigamate
```
*(The APT repository publishes both `amd64` and `all`. Upgrading from an older setup that used `arch=all`? Re-run the command above so `/etc/apt/sources.list.d/gigamate.list` uses `arch=amd64`.)*

#### Fedora

```sh
sudo sh -c 'printf "[gigamate]\nname=GigaMate Repository\nbaseurl=https://goodeesh.github.io/GigaMate/repo/rpm/fedora\nenabled=1\ngpgcheck=1\nrepo_gpgcheck=1\ngpgkey=https://goodeesh.github.io/GigaMate/repo/gigamate.asc\n" > /etc/yum.repos.d/gigamate.repo' && sudo dnf install -y gigamate
```

#### openSUSE Leap / Tumbleweed

```sh
sudo rpm --import https://goodeesh.github.io/GigaMate/repo/gigamate.asc && sudo zypper --non-interactive addrepo -f https://goodeesh.github.io/GigaMate/repo/rpm/opensuse gigamate && sudo zypper --non-interactive --gpg-auto-import-keys refresh && sudo zypper --non-interactive install gigamate
```

> [!TIP]
> **Migrating from `install.sh`?** Just install the native `gigamate` package above. The package post-install hook automatically cleans up legacy `install.sh` files (`~/.local/bin/gigamate*` including `pipx` symlinks, user systemd units, udev/polkit rules, and old DKMS entries) while **preserving `~/.config/gigamate/`** intact. On Arch/CachyOS, pass `--overwrite '/usr/lib/gigamate/*,/usr/share/polkit-1/actions/org.gigamate.*,/usr/src/gigamate_acpi-*/*'` to `pacman` on the first migration so it cleanly takes ownership of the files previously placed by `install.sh`.

### Option 2 — One-line installer (`install.sh`)

For unsupported distros or source checkouts. It fetches the latest stable release tarball (verifying the published checksum), installs distro dependencies with `sudo`, installs GigaMate via `pipx`, builds the DKMS module, installs udev/polkit rules, desktop entries and the dGPU helpers, then enables and starts the user services.

It does **not** add a native package repository. Updates are handled by:

```sh
VERSION=6.0.0
curl -fL -o gigamate.tar.gz "https://github.com/goodeesh/GigaMate/archive/refs/tags/v${VERSION}.tar.gz"
curl -fsSL -o gigamate.tar.gz.sha256 "https://github.com/goodeesh/GigaMate/releases/download/v${VERSION}/gigamate.tar.gz.sha256"
sha256sum -c gigamate.tar.gz.sha256
tar xf gigamate.tar.gz
cd "GigaMate-${VERSION}"

# Build the app and DKMS trees into a staging directory
# Usage: packaging/stage.sh <version> <out-dir>
./packaging/stage.sh "${VERSION}" /tmp/gigamate-stage
```

Install with:

```sh
curl -fsSL https://raw.githubusercontent.com/goodeesh/GigaMate/main/install.sh | bash
```

<details>
<summary><strong>Prefer to clone and inspect the script first?</strong></summary>

```sh
git clone https://github.com/goodeesh/GigaMate.git
cd GigaMate
./install.sh
```

</details>

> [!NOTE]
> Run `install.sh` as your **normal desktop user** (never with `sudo ./install.sh`). The script installs Python packages and systemd user units in user space, and only invokes `sudo` for system dependencies, DKMS module build, `/etc/udev/rules.d/`, and `/usr/lib/gigamate/` helpers.

### Updating

- **Native packages:** update through your distro's package manager (`sudo pacman -Syu`, `sudo apt update && sudo apt upgrade`, `sudo dnf upgrade gigamate gigamate-dkms`, or `sudo zypper update gigamate gigamate-dkms`). When a new release is available, the GigaMate tray shows the exact command for your install method.
- **`install.sh` installs:** run `gigamate update`, or from a local checkout `git pull && ./install.sh --update`.

### Upgrading from `v4.5.x` → `v6.0.0`

Upgrading (by installing a native `v6.0.0` package over your existing setup, or by rebuilding from the source tarball) preserves `~/.config/gigamate/config.json` (your colour, brightness, charge threshold, GPU offsets, and idle settings) and leaves your old `~/.config/gigamate/profiles/` folder untouched on disk in case you ever decide to roll back.

**What changes automatically during the upgrade:**
1. The always-on backend is the Rust `gigamate-core` daemon (single owner of automation, profiles, backlight, dGPU policy, and the SNI tray), with a thin PyQt6 GigaMate Center as its JSON-RPC client (native installs clean up legacy script-installer user/system files).
2. `gigamate_acpi` rebuilds via DKMS for every installed kernel (running kernel first) and prunes stale unreferenced DKMS versions.
3. If the daemon detects a **pre-LampArray keyboard** or a **non-`WMBD(0xED)` BIOS**, it prints a compatibility notice with the exact `v4.5.3` rollback command.

### Rolling Back to `v4.5.3`

If you own a pre-2025 laptop or prefer `v4.5.x`, roll back cleanly at any time:

```sh
curl -fsSL https://raw.githubusercontent.com/goodeesh/GigaMate/v4.5.3/install.sh | bash -s -- --tag v4.5.3
```

Because GigaMate 6.x preserves unknown `v4.x` keys on disk inside `config.json` and never deletes `~/.config/gigamate/profiles/`, rolling back restores your `v4.5.3` configuration automatically.

### Secure Boot Systems

DKMS signs `gigamate_acpi.ko` using the system DKMS Machine Owner Key (MOK). On Secure Boot laptops, enroll the key once so the driver loads after reboot:

```sh
sudo mokutil --import /var/lib/dkms/mok.pub
```

Reboot and choose **Enroll MOK** in the EFI prompt. After kernel upgrades, if the module ever fails to load, click **Repair Driver** in Settings or run `gigamate repair`.

### Uninstalling

- **Native packages:** Remove `gigamate` and `gigamate-dkms` with your package manager (e.g. `sudo pacman -Rns gigamate gigamate-dkms`, `sudo apt remove gigamate gigamate-dkms`, `sudo dnf remove gigamate gigamate-dkms`, or `sudo zypper rm gigamate gigamate-dkms`).
- **`install.sh` installs:**
  ```sh
  systemctl --user disable --now gigamate.service 2>/dev/null || true
  sudo dkms remove -m gigamate_acpi -v 6.0.0 --all
  sudo rm -rf /usr/lib/gigamate /usr/src/gigamate_acpi-6.0.0
  sudo rm -f /usr/bin/gigamate /usr/bin/gigamate-core /usr/bin/gigamate-center \
    /usr/lib/systemd/user/gigamate.service /usr/lib/modules-load.d/gigamate_acpi.conf \
    /usr/lib/udev/rules.d/70-gigamate.rules /usr/lib/udev/rules.d/99-gigamate-dgpu-ac.rules \
    /usr/lib/udev/rules.d/99-gigamate-smartshift.rules \
    /usr/share/polkit-1/actions/org.gigamate.*.policy \
    /usr/share/polkit-1/rules.d/50-gigamate.rules \
    /usr/share/applications/gigamate*.desktop
  sudo rm -f /usr/share/icons/hicolor/scalable/apps/gigamate*.svg \
    /usr/share/icons/hicolor/scalable/apps/checkbox-checked.svg
  sudo udevadm control --reload-rules && sudo udevadm trigger
  systemctl --user daemon-reload
  ```
- **Legacy script installs:** run `./uninstall.sh` from the release that installed it. It is retained for one release only; `install.sh` is retired and no longer supported.

Remove remaining user configuration (optional):

```sh
rm -rf ~/.config/gigamate ~/.config/gigabyte-keyboard-rgb
```

---

## CLI Reference

Run `gigamate --help` or `gigamate <subcommand> --help` for full options.

| Command | Description |
| :--- | :--- |
| `gigamate center` *(or `gigamate gui`)* | Launch **GigaMate Center** GUI |
| `gigamate tray` | Start the PyQt6 system tray & automation daemon |
| `gigamate status` | Show model, keyboard RGB, ACPI temperatures/fans, active profile, Watt limits & dGPU state |
| `gigamate doctor` | Run full diagnostics (`gigamate_acpi`, `wmbd_aml`, `diagnose_lamparray`, udev ACLs, polkit, services) |
| `gigamate detect [--acpi]` | Detect keyboard HID and probe ACPI interfaces |
| `gigamate profile [NAME \| set NAME \| cycle \| report]` | Show, set (`quiet`/`balanced`/`performance`/`gaming`), cycle, or print hardware discovery report |
| `gigamate rgb static <COLOUR\|#RRGGBB> [5..100]` | Set 24-bit keyboard colour and brightness percentage (`0` turns off) |
| `gigamate rgb off` | Turn keyboard backlight off |
| `gigamate rgb detect` / `gigamate rgb cycle` | Scan for LampArray keyboards or cycle palette colours |
| `gigamate rgb brightness-cycle` | Cycle keyboard backlight brightness (`Off` / `15%` / `50%` / `100%`) with OSD |
| `gigamate rgb idle <off\|10\|30\|60\|120\|300\|900>` | Configure keyboard idle auto-off timeout in seconds |
| `gigamate gpu status` | Show discrete GPU state, runtime PM, power gate & Dynamic Boost / SmartShift |
| `gigamate gpu power <status\|optimus\|eco\|auto\|off\|on\|probe\|sync>` | Manage dGPU power gate (`--live-test` with `probe`; `--force-close` with `off`/`eco`/`auto`) |
| `gigamate gpu usbc-budget [status\|on\|off\|set W\|buffer PCT]` | Manage opt-in USB-C PD power budget (`30–150 W` GPU target, `15–25%` buffer) |
| `gigamate gpu undervolt [0..255\|off\|status]` | Configure sleep-aware NVIDIA Core V/F offset (`--probe`, `--auto`, `--no-auto`) |
| `gigamate gpu maxclock [MHz\|off\|status]` | Configure sleep-aware NVIDIA boost clock cap (`--probe`) |
| `gigamate gpu memoffset [-1000..2000\|off\|status]` | Configure sleep-aware NVIDIA VRAM V/F offset (`--probe`) |
| `gigamate battery [--limit 40..100] [--topup \| --cancel-topup]` | View battery health, set charge cap, run 100% top-up, or configure `--auto-topup on\|off` |
| `gigamate hotkeys [list \| watch]` | Inspect hardware hotkey signatures or stream raw HID events |
| `gigamate repair [--status]` | Rebuild and reload `gigamate_acpi` for the running kernel via polkit helper |
| `gigamate update [--check] [--yes]` | Check for or apply updates from GitHub releases |

---

## Documentation

- **[User Guide](docs/USER_GUIDE.md)** — Walkthrough of every page, setting, tray menu action, and workflow.
- **[Frequently Asked Questions (FAQ)](docs/FAQ.md)** — Hardware support, `v4.5.x` upgrades, dGPU Power Gate safety, Wayland/Toshy idle detection, TLP/PowerDevil sync, and troubleshooting.
- **[Hardware Discovery Architecture](docs/HARDWARE_DISCOVERY.md)** — Deep dive into `WMBD(0xED)` AML parsing, `NPCF`, HID LampArray, dGPU PCIe/ACPI topology, and safety guards.
- **[RGB Protocol Notes](docs/RGB_PROTOCOL.md)** — HID LampArray `Usage Page 0x59` report layout, udev `uaccess` permissions, and historical `0x08` reference.
- **[Contributing](CONTRIBUTING.md)** — Bug report requirements (`gigamate doctor` + `gigamate profile report`), local dev environment, and running `pytest`.
- **[Release & Packaging Runbook](docs/RELEASE.md)** — Maintainer guide for GPG signing setup, dry-run testing, cutting releases, and rollback procedures.
