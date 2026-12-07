## Summary

<!-- Describe your changes cleanly and concisely. -->

## Related Issue / Motivation

<!-- Link any related issue or explain why this change is needed. -->

## Hardware Tested (if applicable)

- **Laptop model:**
- **Distro & Desktop / Compositor:**
- **Kernel (`uname -r`):**

## Checklist

- [ ] `cargo test --manifest-path rust/Cargo.toml --workspace` passes
- [ ] `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` passes
- [ ] `python3 -m pytest tests/ -q` passes (packaging/ACPI source tests)
- [ ] `bash -n uninstall.sh` passes (if the retained uninstall script or packaging scripts were modified)
- [ ] Relevant documentation updated (`README.md`, `docs/`)
- [ ] Version bumps touch every synced copy (`VERSION`, `rust/Cargo.toml`, `src/gigamate_acpi/dkms.conf`, `src/gigamate_acpi/gigamate_acpi.c`)
- [ ] Changes stay focused and scoped without adding hardcoded per-laptop JSON profiles
