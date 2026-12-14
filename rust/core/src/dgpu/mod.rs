//! dGPU power service, holder resolution, gate actions and NVML tuning.
//!
//! The daemon-owned [`service::DgpuService`] runs all blocking dGPU work off
//! the core main loop and publishes an immutable [`power_view`] snapshot.

pub mod gate_actions;
pub mod hdmi_audio;
pub mod holders;
pub mod power_view;
pub mod powerd_orch;
pub mod service;
pub mod tuning;
pub mod window_open;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gigamate_common::config_store;
use gigamate_common::json::JsonValue;
use gigamate_common::world;

use crate::acpi::Acpi as AcpiController;

pub(super) const GATE_HELPER: &str = "/usr/lib/gigamate/gigamate-dgpu-gate";
pub(super) const NVML_HELPER: &str = "/usr/lib/gigamate/gigamate-dgpu-nvml";

pub fn policy_path() -> PathBuf {
    world::runtime_dir().join("gigamate-dgpu-gate-ui.json")
}

pub fn tuning_state_path() -> PathBuf {
    world::runtime_dir().join("gigamate-dgpu.json")
}

pub fn pci_runtime_status(bdf: &str) -> Option<String> {
    world::read_text(
        &Path::new("/sys/bus/pci/devices")
            .join(bdf)
            .join("power/runtime_status"),
    )
    .map(|s| s.trim().to_string())
}

/// Default seconds after boot to defer automatic dGPU gate-off so the
/// NVIDIA driver (`nvidia-modeset` / `nvidia-powerd` <-> SBIOS handshake)
/// finishes initializing before any PCI removal is attempted.
const DEFAULT_BOOT_SETTLE_SEC: f64 = 45.0;

pub(crate) fn boot_settle_remaining() -> f64 {
    use std::sync::atomic::{AtomicBool, Ordering};
    static SETTLED: AtomicBool = AtomicBool::new(false);
    if SETTLED.load(Ordering::Relaxed) {
        return 0.0;
    }
    let settle = std::env::var("GIGAMATE_GATE_SETTLE_SEC")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(DEFAULT_BOOT_SETTLE_SEC);
    if settle <= 0.0 {
        SETTLED.store(true, Ordering::Relaxed);
        return 0.0;
    }
    let uptime = world::read_text(Path::new("/proc/uptime"))
        .and_then(|t| {
            t.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        })
        .unwrap_or(0.0);
    let rem = (settle - uptime).max(0.0);
    if rem == 0.0 {
        SETTLED.store(true, Ordering::Relaxed);
    }
    rem
}

/// Python `has_discrete_gpu`: gate state present, or a discrete PCI display
/// controller (NVIDIA, or AMD with boot_vga == 0).
pub fn has_discrete_gpu() -> bool {
    if world::gate_state_path().exists() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let class = world::read_text(&p.join("class")).unwrap_or_default();
        let class = class.trim();
        if class != "0x030000" && class != "0x030200" {
            continue;
        }
        let vendor = world::read_text(&p.join("vendor")).unwrap_or_default();
        let vendor = vendor.trim();
        if vendor == "0x10de" {
            return true;
        }
        if vendor == "0x1002" {
            let boot_vga = world::read_text(&p.join("boot_vga")).unwrap_or_default();
            if boot_vga.trim() == "0" {
                return true;
            }
        }
    }
    false
}

/// Conservative wedged check: PCI says active but no driver is bound.
fn gpu_wedged(bdf: &str) -> bool {
    let dev = Path::new("/sys/bus/pci/devices").join(bdf);
    let active = pci_runtime_status(bdf).as_deref() == Some("active");
    active && !dev.join("driver").exists()
}

pub(crate) fn gpu_wedged_pub(bdf: &str) -> bool {
    gpu_wedged(bdf)
}

/// Run a privileged helper (direct when root, via pkexec otherwise) and parse
/// the last JSON line of stdout, mirroring `dgpu_gate._run_helper`.
pub(super) fn run_helper_result(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<JsonValue, &'static str> {
    let mut cmd = if world::is_root() {
        Command::new(program)
    } else {
        let mut c = Command::new("pkexec");
        c.arg(program);
        c
    };
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| "helper_unavailable")?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let reap_deadline = Instant::now() + Duration::from_secs(1);
                while Instant::now() < reap_deadline {
                    if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                return Err("helper_timeout");
            }
        }
    }
    let out = child.wait_with_output().map_err(|_| "helper_unavailable")?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines().rev() {
        let line = line.trim();
        if line.starts_with('{') {
            if let Some(parsed) = JsonValue::parse(line) {
                return Ok(parsed);
            }
        }
    }
    Err("helper_unavailable")
}

pub(super) fn run_helper(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Option<JsonValue> {
    run_helper_result(program, args, timeout).ok()
}

pub(crate) fn step_down_high_power_profile(cfg: &JsonValue, acpi: &AcpiController) {
    if matches!(acpi.get_profile(), Some(2 | 3)) {
        let _ = acpi.set_profile(1);
    }
    if matches!(cfg.get_i64("acpi_profile"), Some(2 | 3)) {
        let _ = config_store::patch_config(&JsonValue::obj(vec![(
            "acpi_profile",
            JsonValue::Int(1),
        )]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_settle_uses_positive_default_constant() {
        const { assert!(DEFAULT_BOOT_SETTLE_SEC >= 30.0) };
    }
}
