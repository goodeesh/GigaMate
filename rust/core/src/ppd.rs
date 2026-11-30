//! system power profile bridge (port of `system_power.py`'s PPD paths).
//!
//! Uses `powerprofilesctl` (the power-profiles-daemon CLI) and the sysfs
//! `platform_profile` fallback — no D-Bus library needed.

use std::process::{Command, Stdio};
use std::time::Duration;

pub const PROFILES: [&str; 3] = ["power-saver", "balanced", "performance"];

/// GigaMate fan profile → system profile name.
pub fn name_for_fan_profile(profile_id: i64) -> &'static str {
    match profile_id {
        0 => "power-saver",
        1 => "balanced",
        _ => "performance",
    }
}

/// Reverse mapping used by follow-system mode: system → GigaMate profile.
pub fn fan_profile_for_name(name: &str) -> Option<i64> {
    match name.trim().to_lowercase().as_str() {
        "power-saver" | "low-power" => Some(0),
        "balanced" => Some(1),
        "performance" => Some(2),
        _ => None,
    }
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok().map(|s| s.trim().to_string())
}

fn platform_profile() -> Option<String> {
    std::fs::read_to_string("/sys/firmware/acpi/platform_profile")
        .ok()
        .map(|s| s.trim().to_string())
}

/// Current system profile (`power-saver` / `balanced` / `performance`).
pub fn active_profile() -> Option<String> {
    if let Some(v) = run("powerprofilesctl", &["get"]) {
        let v = v.to_lowercase();
        if PROFILES.contains(&v.as_str()) {
            return Some(v);
        }
    }
    match platform_profile().as_deref() {
        Some("low-power") => Some("power-saver".into()),
        Some("balanced") => Some("balanced".into()),
        Some("performance") => Some("performance".into()),
        _ => None,
    }
}

/// Set the system profile. Returns false when no backend accepted it.
pub fn set_profile(name: &str) -> bool {
    if !PROFILES.contains(&name) {
        return false;
    }
    if run("powerprofilesctl", &["set", name]).is_some() {
        return true;
    }
    let sysfs = std::path::Path::new("/sys/firmware/acpi/platform_profile");
    if sysfs.exists() {
        let mapped = match name {
            "power-saver" => "low-power",
            other => other,
        };
        return crate::world::write_value(sysfs, mapped).is_ok();
    }
    false
}

/// Follow-system decision: the system profile mapped to a GigaMate id.
pub fn follow_system_profile() -> Option<i64> {
    active_profile().and_then(|n| fan_profile_for_name(&n))
}

/// External power managers that re-enable AC auto-switching (subset of the
/// Python detector: the services that actually conflict in practice).
/// One `systemctl is-active a b c` call, not one process per service.
pub fn conflicts() -> (Vec<String>, bool) {
    const UNITS: [&str; 3] = ["tlp.service", "tlp-pd.service", "auto-cpufreq.service"];
    let out = Command::new("systemctl")
        .arg("is-active")
        .args(UNITS)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let mut found = Vec::new();
    if let Ok(out) = out {
        let text = String::from_utf8_lossy(&out.stdout);
        for (unit, state) in UNITS.iter().zip(text.lines()) {
            if state.trim() == "active" {
                found.push(unit.trim_end_matches(".service").to_string());
            }
        }
    }
    let external_ac = found.iter().any(|id| id == "tlp" || id == "tlp-pd");
    (found, external_ac)
}

/// Sleep helper so callers can rate-limit detection.
pub fn detect_backoff() -> Duration {
    Duration::from_secs(5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mappings_are_symmetric() {
        for (id, name) in [(0, "power-saver"), (1, "balanced"), (2, "performance"), (3, "performance")] {
            assert_eq!(name_for_fan_profile(id), name);
        }
        assert_eq!(fan_profile_for_name("power-saver"), Some(0));
        assert_eq!(fan_profile_for_name("low-power"), Some(0));
        assert_eq!(fan_profile_for_name("performance"), Some(2));
        assert_eq!(fan_profile_for_name("unknown"), None);
    }

    #[test]
    fn rejects_unknown_profiles() {
        assert!(!set_profile("turbo"));
    }
}
