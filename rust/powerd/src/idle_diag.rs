//! Read-only deep-idle telemetry for the System Power tab and `gigamate power
//! status`. Everything degrades to `null` / `unavailable` when debugfs is
//! restricted or the platform does not expose the counters.

use std::path::{Path, PathBuf};

use gigamate_common::json::JsonValue;
use gigamate_common::world;

fn read_trim(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

fn debugfs_available() -> bool {
    Path::new("/sys/kernel/debug").is_dir()
        && std::fs::read_dir("/sys/kernel/debug").is_ok()
}

/// Deepest enabled C-state on CPU0 (`state*/name` ordered by state index).
fn deepest_cstate() -> Option<String> {
    let base = Path::new("/sys/devices/system/cpu/cpu0/cpuidle");
    let entries = std::fs::read_dir(base).ok()?;
    let mut states: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let idx = name.strip_prefix("state")?.parse::<u64>().ok()?;
            Some((idx, e.path()))
        })
        .collect();
    states.sort_by_key(|(idx, _)| *idx);
    let mut deepest = None;
    for (_, path) in states {
        // `disable` exists on most kernels; missing means enabled.
        if read_trim(&path.join("disable")).as_deref() == Some("1") {
            continue;
        }
        if let Some(name) = read_trim(&path.join("name")) {
            deepest = Some(name);
        }
    }
    deepest
}

/// Parse a Package C-state percentage from `pmc_core/package_cstate_show`.
///
/// Kernels render either `Package C2: 93%` style lines or raw residency
/// counters; only an explicit percentage is turned into `pc_cstate_pct`.
pub fn parse_cstate_pct(text: &str) -> Option<f64> {
    let mut best: Option<(u32, f64)> = None;
    for line in text.lines() {
        let line = line.trim();
        let Some(pct_pos) = line.find('%') else { continue };
        let before = &line[..pct_pos];
        let num: String = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let Ok(pct) = num.parse::<f64>() else { continue };
        let depth = line
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|t| t.parse::<u32>().ok())
            .max()
            .unwrap_or(0);
        if best.map(|(d, _)| depth >= d).unwrap_or(true) {
            best = Some((depth, pct));
        }
    }
    best.map(|(_, pct)| pct)
}

fn pc_cstate_pct() -> Option<f64> {
    for path in [
        "/sys/kernel/debug/pmc_core/package_cstate_show",
        "/sys/kernel/debug/pmc_core/package_cstate",
    ] {
        if let Some(text) = read_trim(Path::new(path)) {
            if let Some(pct) = parse_cstate_pct(&text) {
                return Some(pct);
            }
        }
    }
    None
}

fn pmc_fw_version() -> Option<String> {
    read_trim(Path::new("/sys/kernel/debug/amd_pmc/smu_fw_info"))
        .and_then(|t| t.lines().next().map(|l| l.trim().to_string()))
        .filter(|l| !l.is_empty())
}

fn s2idle_available() -> bool {
    read_trim(Path::new("/sys/power/mem_sleep"))
        .map(|v| v.contains("s2idle"))
        .unwrap_or(false)
}

fn s0ix_supported() -> bool {
    s2idle_available()
        || Path::new("/sys/kernel/debug/amd_pmc").is_dir()
        || Path::new("/sys/power/suspend_stats").is_dir()
}

/// Last hardware sleep residency in milliseconds. The kernel reports
/// `last_hw_sleep` in microseconds.
fn last_s0ix_residency_ms() -> Option<i64> {
    read_trim(Path::new("/sys/power/suspend_stats/last_hw_sleep"))
        .and_then(|v| v.parse::<i64>().ok())
        .map(|us| us / 1000)
        .filter(|ms| *ms >= 0)
}

fn stuck_devices(kind: &str, on_battery: bool) -> Vec<String> {
    let mut out = Vec::new();
    if !on_battery {
        return out;
    }
    match kind {
        "pci" => {
            let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") else {
                return out;
            };
            for entry in entries.flatten() {
                if read_trim(&entry.path().join("power/control")).as_deref() == Some("on") {
                    out.push(entry.file_name().to_string_lossy().to_string());
                }
            }
        }
        "usb" => {
            let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else {
                return out;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.contains(':') {
                    continue;
                }
                if !entry.path().join("idVendor").exists() {
                    continue;
                }
                if read_trim(&entry.path().join("power/control")).as_deref() == Some("on") {
                    out.push(name);
                }
            }
        }
        _ => {}
    }
    out.sort();
    out.truncate(16);
    out
}

/// Full deep-idle summary as a JSON object for `GetStatus().idle_diag`.
pub fn read_idle_diag() -> JsonValue {
    let ac = world::ac_online();
    let on_battery = !ac;
    let stuck_pci = stuck_devices("pci", on_battery);
    let stuck_usb = stuck_devices("usb", on_battery);
    let stuck_count = (stuck_pci.len() + stuck_usb.len()) as i64;
    let opt_i64 = |v: Option<i64>| v.map(JsonValue::Int).unwrap_or(JsonValue::Null);
    let opt_f64 = |v: Option<f64>| v.map(JsonValue::Float).unwrap_or(JsonValue::Null);
    let opt_str = |v: Option<String>| v.map(JsonValue::Str).unwrap_or(JsonValue::Null);
    JsonValue::obj(vec![
        ("ac_online", JsonValue::Bool(ac)),
        ("s0ix_supported", JsonValue::Bool(s0ix_supported())),
        ("s2idle_available", JsonValue::Bool(s2idle_available())),
        (
            "last_s0ix_residency_ms",
            opt_i64(last_s0ix_residency_ms()),
        ),
        ("deepest_cstate", opt_str(deepest_cstate())),
        ("pc_cstate_pct", opt_f64(pc_cstate_pct())),
        ("pmc_fw_version", opt_str(pmc_fw_version())),
        ("debugfs_available", JsonValue::Bool(debugfs_available())),
        (
            "stuck_pci_devices",
            JsonValue::Array(stuck_pci.into_iter().map(JsonValue::Str).collect()),
        ),
        (
            "stuck_usb_devices",
            JsonValue::Array(stuck_usb.into_iter().map(JsonValue::Str).collect()),
        ),
        ("stuck_count", JsonValue::Int(stuck_count)),
    ])
}
