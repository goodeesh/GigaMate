# Contributing to GigaMate

Thank you for helping improve GigaMate!

GigaMate uses **zero-profile automatic hardware discovery** — there are no static laptop model JSON files (`profile_data/*.json`), no `gigamate calibrate` wizard, and no `"experimental"` profile locks. GigaMate is now 100% native Rust: `gigamate-core` (daemon + tray + OSD), `gigamate` (CLI), `gigamate-center` (`rust/center-gpui`, native GPUI desktop app using Vulkan/Wayland/X11), and 4 privileged helpers (`gigamate-dgpu-gate`, `gigamate-dgpu-nvml`, `gigamate-repair`, `gigamate-telemetry`). Contributions focus on automatic hardware discovery, the `gigamate_acpi` kernel driver, safe dGPU power gating, the native GPUI GigaMate Center, the Rust core daemon & SNI tray, and tests.

---

## Reporting Bugs & Hardware Issues

When opening an issue for hardware detection, power profiles, RGB, dGPU power-gating, or sensors at <https://github.com/goodeesh/GigaMate/issues>, please include:

1. **System & Kernel Info:** Laptop model, BIOS version, Linux distribution, desktop/compositor (KDE/GNOME/Wayland/X11), and `uname -r`.
2. **`gigamate doctor` Output:** Run `gigamate doctor` and paste the full output (this includes `diagnose_lamparray`, `gigamate_acpi` status, `wmbd_aml`, `NPCF`, udev ACLs, and sysfs checks).
3. **Hardware Discovery Report:** Include `gigamate profile report` (and `gigamate gpu status` if reporting discrete GPU power-gating behavior).
4. **Daemon Logs (if applicable):**
   ```sh
   journalctl --user -u gigamate.service -n 100 --no-pager
   ```

---

## Development Setup & Running Tests

1. Clone the repository, install a Rust toolchain, and install the GPUI build dependencies (Debian/Ubuntu: `pkg-config libdbus-1-dev libudev-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libfontconfig1-dev libfreetype-dev libwayland-dev`; Arch: `pkgconf libxcb libxkbcommon libxkbcommon-x11 fontconfig freetype2 wayland`; runtime requires `libvulkan1` / `vulkan-icd-loader`):
   ```sh
   git clone https://github.com/goodeesh/GigaMate.git
   cd GigaMate
   ```
2. Run the Rust workspace tests, clippy, and the packaging/ACPI source tests (including kernel module compilation check if headers for `$(uname -r)` are installed):
   ```sh
   cargo test --manifest-path rust/Cargo.toml --workspace
   cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
   python3 -m pytest tests/ -q
   ```
3. **Local Development Loop (avoid reinstalling system packages while iterating):**
   - **UI (`gigamate-center`)**: Close any running `gigamate-center` window and run directly against your installed `gigamate-core` daemon (fast incremental build, no `sudo`, leaves your installed release intact):
     ```sh
     cargo run --manifest-path rust/Cargo.toml -p center-gpui
     ```
   - **Daemon (`gigamate-core`)**: Stop the user service, run the local build in a terminal for live logs, then restart the service when done:
     ```sh
     systemctl --user stop gigamate.service
     cargo run --manifest-path rust/Cargo.toml -p gigamate-core
     systemctl --user start gigamate.service
     ```
   - **Full Arch package (`packaging/build-local-arch.sh`)**: Reserve for pre-release verification or when changing `packaging/`, systemd units, or DKMS.
4. Validate the retained uninstall script:
   ```sh
   bash -n uninstall.sh
   ```
5. Keep changes focused and ensure all test suites pass with zero failures before opening a pull request. The version is sourced from the root `VERSION` file and enforced across `rust/Cargo.toml`, `src/gigamate_acpi/dkms.conf`, and `src/gigamate_acpi/gigamate_acpi.c` by `tests/test_acpi_module_source.py`; bump all of them together.

---

## Areas for Contribution

- **`gigamate_acpi` Kernel Driver:** Improving DSDT `WMBD(0xED)` parsing, `NPCF` handling, fan/thermal/battery sysfs attributes, and cross-kernel compatibility.
- **Automatic Hardware Discovery & Safety:** Enhancing HID LampArray (`Usage Page 0x59`) probing, safe dGPU ACPI `_OFF`/`_PS3` & PCIe link-width recovery, and battery charge-threshold sysfs support (see [docs/HARDWARE_DISCOVERY.md](docs/HARDWARE_DISCOVERY.md)).
- **UI, Daemon & Automation:** Improvements to the **Aero Instrument Center** (Dark & Light themes), Automation rules (AC/Battery 3-mode selector, TLP/PowerDevil hand-off), **Settings → Input & Desktop Shortcuts** hardware capture, and the Rust `gigamate-core` daemon + SNI tray.
- **Documentation & Tests:** Keeping docs accurate and expanding `pytest` coverage in the existing `tests/test_*.py` suites plus `cargo test` coverage in the Rust workspace.
