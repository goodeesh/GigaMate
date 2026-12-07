# GigaMate Troubleshooting

## dGPU Wedged After Warm Reboot on Battery (`PG00._ON` `AE_AML_LOOP_TIMEOUT` / `0xbadf4100`)

### Symptoms
- After a warm reboot on battery, GigaMate reports that the dGPU could not be powered off (`driver wedged, reset required`), or the dGPU stays stuck in `active / D0` and refuses to suspend.
- `journalctl -b 0 -k` shows both of the following at the same timestamp:
  ```text
  ACPI Error: Aborting method \_SB.PCI0.GPP9.PG00._ON due to previous error (AE_AML_LOOP_TIMEOUT)
  NVRM: kfspSendBootCommands_GH100: FSP boot cmds failed. RM cannot boot.
  NVRM: gpuHandleSanityCheckRegReadError_GH100: Possible bad register read: addr: 0x110040, regvalue: 0xbadf4100
  ```
- A full power-off (cold boot) temporarily recovers the GPU, whereas a warm reboot reproduces the wedge.

### Root Cause
On Gigabyte AMD + NVIDIA Optimus laptops (verified on **GIGABYTE AERO X16 1VH** with RTX 5060 Mobile / `OptRf2` `Opt2Tabl` SSDT), the BIOS ACPI methods `\_SB.PCI0.GPP9.PG00._ON` and `\_SB.PCI0.GPP9.PEGP.GC6O` contain an unbounded wait loop:

```asl
While ((\_SB.PCI0.GPP9.PEGP.NVID != 0x10DE))
{
    Sleep (One)
}
```

When `NVID` does not read `0x10DE` via `EBAS` under Linux ACPICA, the loop spins for 30 seconds and aborts with `AE_AML_LOOP_TIMEOUT`, skipping the remainder of `PG00._ON` (including `LREN`, `CEDR`, `SSSV`, `APGN()`, `EC0.DSMD = Zero`, and `\_SB.ALIB(0x18, 1)`). When Linux's own PCI runtime PM wakes the GPU from D3cold at boot, that unrecovered timeout hands an unready GPU to `nvidia`, wedging the Blackwell FSP (`0xbadf4100`).

### Automated Fix in GigaMate Center
GigaMate detects `PG00._ON` `AE_AML_LOOP_TIMEOUT` automatically and displays a clickable warning banner in **CPU & GPU → Discrete GPU**.

1. Click the warning banner (or go to **Settings → Background Daemon & Driver**).
2. Under **dGPU ACPI Timeout Fix (`PG00._ON`)**, click **Fix dGPU ACPI** (requires `acpica` / `acpica-tools`: `acpidump`, `acpixtract`, `iasl`).
3. GigaMate dumps **your own live BIOS SSDT**, bounds the `While (...NVID != 0x10DE)` loop(s) to 200 ms (`Local0 < 0xC8`), increments your table's `OEM Revision + 1`, compiles it with `iasl` (aborting safely on any error), backs up any existing override to `.bak`, and installs it:
   - **Arch / CachyOS (`limine-mkinitcpio` / `mkinitcpio` with `acpi_override` hook)**: installs to `/etc/initcpio/acpi_override/` and rebuilds initramfs automatically.
   - **Other distros**: compiles the `.aml` to `/var/lib/gigamate/acpi/gigamate-pg00-fix.aml` for manual initramfs inclusion.
4. Perform a **full power-off** (cold boot) to load the overridden table and reset the EC/FSP.

You can also check or run it from the terminal:
```bash
/usr/lib/gigamate/gigamate-repair acpi-pg00-status
pkexec /usr/lib/gigamate/gigamate-repair acpi-pg00-fix
```

### Manual Installation (Non-`mkinitcpio` Distros)
1. **Fedora / dracut**:
   - Copy `/var/lib/gigamate/acpi/gigamate-pg00-fix.aml` into `/usr/lib/firmware/acpi/` and enable `acpi_override="yes"` + `acpi_table_dir="/usr/lib/firmware/acpi"` in `/etc/dracut.conf.d/99-gigamate-acpi.conf`, then run `sudo dracut --regenerate-all --force`.
2. **Debian / Ubuntu / `initramfs-tools`**:
   - Bundle the `.aml` into an early uncompressed CPIO under `kernel/firmware/acpi/` prepended to your initrd (or load via GRUB's `acpi` directive).

### Verification & Rollback
- **Verify** after cold boot:
  ```bash
  journalctl -b 0 -k | grep -E "Table Upgrade|AE_AML_LOOP_TIMEOUT|0xbadf4100"
  ```
  You should see `ACPI: Table Upgrade: override [SSDT-OptRf2-Opt2Tabl]` and zero `AE_AML_LOOP_TIMEOUT` / `0xbadf4100` errors.
- **Rollback**:
  - If GigaMate replaced an existing override, restore the `.bak` file (e.g. `sudo mv /etc/initcpio/acpi_override/ssdt9-fix.aml.bak /etc/initcpio/acpi_override/ssdt9-fix.aml`) or remove `/etc/initcpio/acpi_override/gigamate-pg00-fix.aml`, then rebuild initramfs (`sudo limine-mkinitcpio` or `sudo mkinitcpio -P`).

---

## Suspend / Wake with a Gated dGPU (`gigamate-dgpu-sleep.service`)

If your laptop enters `s2idle` / `nvidia-suspend` while the dGPU is gated off, `data/gigamate-dgpu-sleep.service` automatically restores the gated dGPU onto the PCI bus before suspend so sleep/wake completes cleanly without `nvidia-suspend` or firmware hangs. Ensure the system unit is enabled (`systemctl is-enabled gigamate-dgpu-sleep.service`).
