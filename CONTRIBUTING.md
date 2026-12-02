# Contributing to GigaMate

Thank you for helping improve GigaMate!

GigaMate 6.0.0 uses **zero-profile automatic hardware discovery** — there are no static laptop model JSON files (`profile_data/*.json`), no `gigamate calibrate` wizard, and no `"experimental"` profile locks. The Rust backend port is complete: `gigamate-core` is the single owner of hardware and automation, `gigamate` plus the `pkexec` helpers are Rust binaries, and GigaMate Center is a thin PyQt6 JSON-RPC client. Contributions focus on automatic hardware discovery, the `gigamate_acpi` kernel driver, safe dGPU power gating, the Aero Instrument UI, the Rust core daemon & SNI tray, and tests.

---

## Reporting Bugs & Hardware Issues

When opening an issue for hardware detection, power profiles, RGB, dGPU power-gating, or sensors at <https://github.com/goodeesh/GigaMate/issues>, please include:

1. **System & Kernel Info:** Laptop model, BIOS version, Linux distribution, desktop/compositor (KDE/GNOME/Wayland/X11), and `uname -r`.
2. **`gigamate doctor` Output:** Run `gigamate doctor` and paste the full output (this includes `diagnose_lamparray`, `gigamate_acpi` status, `wmbd_aml`, `NPCF`, udev ACLs, and sysfs checks).
3. **Hardware Discovery Report:** Include `gigamate profile report` (and `gigamate gpu status` if reporting discrete GPU power-gating behavior).
4. **Daemon Logs (if applicable):**
   ```sh
   journalctl --user -u gigamate.service -u gigamate-dgpu.service -n 100 --no-pager
   ```

---

## Development Setup & Running Tests

1. Clone the repository, install a Rust toolchain, and create a virtual environment (giving access to system PyQt6/evdev if installed natively, or installing from PyPI):
   ```sh
   git clone https://github.com/goodeesh/GigaMate.git
   cd GigaMate
   python -m venv --system-site-packages .venv
   source .venv/bin/activate
   pip install -e .
   pip install pytest
   ```
2. Run the full headless Python test suite (including kernel module compilation check if headers for `$(uname -r)` are installed) and the Rust workspace tests:
   ```sh
   QT_QPA_PLATFORM=offscreen pytest -q
   cargo test --manifest-path rust/Cargo.toml --workspace
   ```
3. Validate installer scripts:
   ```sh
   bash -n install.sh uninstall.sh
   ```
4. Keep changes focused and ensure both test suites pass with zero failures before opening a pull request. The version is sourced from the root `VERSION` file and enforced across `src/gigamate/__init__.py`, `rust/Cargo.toml`, `src/gigamate_acpi/dkms.conf`, and `src/gigamate_acpi/gigamate_acpi.c` by `tests/test_acpi_module_source.py`; bump all of them together.

---

## Areas for Contribution

- **`gigamate_acpi` Kernel Driver:** Improving DSDT `WMBD(0xED)` parsing, `NPCF` handling, fan/thermal/battery sysfs attributes, and cross-kernel compatibility.
- **Automatic Hardware Discovery & Safety:** Enhancing HID LampArray (`Usage Page 0x59`) probing, safe dGPU ACPI `_OFF`/`_PS3` & PCIe link-width recovery, and battery charge-threshold sysfs support (see [docs/HARDWARE_DISCOVERY.md](docs/HARDWARE_DISCOVERY.md)).
- **UI, Daemon & Automation:** Improvements to the **Aero Instrument Center** (Dark & Light themes), Automation rules (AC/Battery 3-mode selector, TLP/PowerDevil hand-off), **Settings → Input & Desktop Shortcuts** hardware capture, and the Rust `gigamate-core` daemon + SNI tray.
- **Documentation & Tests:** Keeping docs accurate and expanding `pytest` coverage in the existing `tests/test_*.py` suites plus `cargo test` coverage in the Rust workspace.
