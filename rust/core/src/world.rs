//! System plumbing for the GigaMate Rust core (re-exports shared helpers from `gigamate_common::world`).

use std::path::{Path, PathBuf};

#[allow(unused_imports)]
pub use gigamate_common::world::{
    ac_event_path, ac_online, config_dir, config_lock_path, config_path, dgpu_displays,
    dgpu_sysfs_pci, file_mtime, gate_gated, gate_state_path, is_ac_online, now_monotonic,
    read_json, read_text, read_trim, runtime_dir, transition_lock_path, transition_running,
    transition_state_path, uid, write_atomic, write_value,
};

pub fn state_path() -> PathBuf {
    runtime_dir().join(format!("gigamate-state-{}.json", uid()))
}

// Retained for the upcoming UI/IPC GPU status surface.
#[allow(dead_code)]
pub fn gpu_bdf() -> Option<String> {
    let entries = std::fs::read_dir("/sys/bus/pci/devices").ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        let class = read_trim(&p.join("class")).unwrap_or_default();
        if class != "0x030000" && class != "0x030200" {
            continue;
        }
        if read_trim(&p.join("vendor")).as_deref() == Some("0x10de") {
            return p.file_name().and_then(|n| n.to_str()).map(|s| s.to_string());
        }
    }
    None
}

// Retained for the upcoming UI/IPC GPU status surface.
#[allow(dead_code)]
pub fn gpu_runtime_status() -> Option<String> {
    let bdf = gpu_bdf()?;
    read_trim(&Path::new("/sys/bus/pci/devices").join(bdf).join("power/runtime_status"))
}

/// Discrete-GPU snapshot for the tray tooltip and icon variants
/// (`gpu.get_gpu_state` without waking the rail).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuInfo {
    pub present: bool,
    /// "nvidia", "amd", or empty when unknown.
    pub vendor: String,
    /// sysfs `power/runtime_status`, or "gated_off".
    pub status: String,
}

impl GpuInfo {
    pub fn gated_off(&self) -> bool {
        self.status == "gated_off"
    }

    /// `gpu.gpu_short_status_text`.
    pub fn short_status(&self) -> &'static str {
        if !self.present {
            return "Not present";
        }
        if self.gated_off() {
            return "Off (gated)";
        }
        match self.status.as_str() {
            "suspended" => "Asleep",
            "active" => "Awake",
            "suspending" => "Suspending",
            "resuming" => "Resuming",
            _ => "Unknown",
        }
    }

    /// `gpu.gpu_icon_key`.
    pub fn icon_key(&self) -> &'static str {
        if !self.present || self.gated_off() || self.status != "active" {
            return "gigamate";
        }
        match self.vendor.as_str() {
            "nvidia" => "gigamate-nvidia",
            "amd" => "gigamate-amd",
            _ => "gigamate",
        }
    }
}

/// `gate_state` vendor hint, used while the gated device is off the bus.
fn gated_vendor() -> String {
    read_text(&gate_state_path())
        .and_then(|text| {
            text.split("\"vendor\": \"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .map(|s| s.to_string())
        })
        .filter(|v| v == "nvidia" || v == "amd")
        .unwrap_or_else(|| "nvidia".to_string())
}

pub fn gpu_info() -> GpuInfo {
    let dir = Path::new("/sys/bus/pci/devices");
    let mut found: Option<(String, String, bool)> = None; // (vendor, bdf, amd_ok)
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let class = read_trim(&p.join("class")).unwrap_or_default();
            if !(class.starts_with("0x0300") || class.starts_with("0x0302")) {
                continue;
            }
            let vendor = read_trim(&p.join("vendor")).unwrap_or_default();
            let bdf = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            if vendor == "0x10de" {
                found = Some(("nvidia".into(), bdf, false));
                break;
            }
            if vendor == "0x1002" && found.is_none() {
                // Only discrete AMD GPUs: integrated ones share the vendor id
                // but never sleep, so require boot_vga=0 or a 3D controller.
                let boot = read_trim(&p.join("boot_vga")).unwrap_or_default();
                let amd_ok = boot == "0" || class.starts_with("0x0302");
                found = Some(("amd".into(), bdf, amd_ok));
            }
        }
    }

    if let Some((vendor, bdf, amd_ok)) = found {
        let status = read_trim(&dir.join(&bdf).join("power/runtime_status"))
            .unwrap_or_else(|| "unknown".into());
        if vendor == "amd" && !amd_ok {
            return GpuInfo::default();
        }
        return GpuInfo {
            present: true,
            vendor,
            status,
        };
    }

    if gate_gated() {
        return GpuInfo {
            present: true,
            vendor: gated_vendor(),
            status: "gated_off".into(),
        };
    }
    GpuInfo::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute() {
        assert!(config_path().is_absolute());
        assert!(state_path().is_absolute());
    }

    #[test]
    fn ac_online_does_not_panic() {
        let _ = ac_online();
    }

    #[test]
    fn write_value_uses_one_write() {
        let path = std::env::temp_dir().join(format!(
            "gigamate-write-value-{}.txt",
            std::process::id()
        ));
        std::fs::write(&path, "old").unwrap();
        write_value(&path, "75").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "75\n");
        let _ = std::fs::remove_file(path);
    }
}
