//! Per-profile CPU power limits (STAPM / Slow PPT / Fast PPT) and
//! efficiency-core preference controller (`systemctl --user set-property`).

use std::path::Path;
use std::process::{Command, Stdio};

use gigamate_common::world;

use crate::cpu_topology::CpuTopology;
use crate::json::JsonValue;

pub const CPU_PPT_MIN_W: u32 = 5;
pub const CPU_PPT_MAX_W: u32 = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuProfilePowerConfig {
    pub enabled: bool,
    pub unified_w: u32,
    pub advanced: bool,
    pub stapm_w: u32,
    pub slow_ppt_w: u32,
    pub fast_ppt_w: u32,
    /// Prefer efficiency cores under this profile (`None` = fall back to the
    /// legacy global `prefer_ecores_manual` / `prefer_ecores_on_battery`).
    pub prefer_efficiency_cores: Option<bool>,
}

impl Default for CpuProfilePowerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            unified_w: 35,
            advanced: false,
            stapm_w: 35,
            slow_ppt_w: 45,
            fast_ppt_w: 55,
            prefer_efficiency_cores: None,
        }
    }
}

/// Explicit per-profile e-core preference when the key is present.
pub fn profile_ecores_pref(cfg: &JsonValue, profile_id: i64) -> Option<bool> {
    let entry = cfg
        .get("cpu_power_profiles")?
        .get(&profile_id.to_string())?;
    entry
        .get_bool("prefer_efficiency_cores")
        .or_else(|| entry.get_bool("prefer_ecores"))
}

impl CpuProfilePowerConfig {
    /// Parse a single profile's CPU power config from the root config JSON
    /// (`cpu_power_profiles.<profile_id>`).
    pub fn from_cfg(cfg: &JsonValue, profile_id: i64) -> Self {
        let key = profile_id.to_string();
        let Some(profiles) = cfg.get("cpu_power_profiles") else {
            return Self::default();
        };
        let Some(entry) = profiles.get(&key) else {
            return Self::default();
        };
        let def = Self::default();
        Self {
            enabled: entry.get_bool("enabled").unwrap_or(def.enabled),
            unified_w: entry
                .get_i64("unified_w")
                .map(|v| clamp_w(v as u32))
                .unwrap_or(def.unified_w),
            advanced: entry.get_bool("advanced").unwrap_or(def.advanced),
            stapm_w: entry
                .get_i64("stapm_w")
                .map(|v| clamp_w(v as u32))
                .unwrap_or(def.stapm_w),
            slow_ppt_w: entry
                .get_i64("slow_ppt_w")
                .map(|v| clamp_w(v as u32))
                .unwrap_or(def.slow_ppt_w),
            fast_ppt_w: entry
                .get_i64("fast_ppt_w")
                .map(|v| clamp_w(v as u32))
                .unwrap_or(def.fast_ppt_w),
            prefer_efficiency_cores: entry
                .get_bool("prefer_efficiency_cores")
                .or_else(|| entry.get_bool("prefer_ecores")),
        }
    }

    /// Resolve effective `(stapm_w, slow_ppt_w, fast_ppt_w)` for this profile,
    /// clamping to `usbc_budget_w` when USB-C PD budgeting is active.
    /// Returns `None` if custom CPU power limits are disabled for this profile.
    pub fn effective_watts(&self, usbc_budget_w: Option<u32>) -> Option<(u32, u32, u32)> {
        if !self.enabled {
            return None;
        }
        let (raw_stapm, raw_slow, raw_fast) = if self.advanced {
            // The SMU expects Fast >= Slow >= STAPM. Clamp each step so a
            // stored config with an inverted ladder cannot reach the hardware.
            let stapm = clamp_w(self.stapm_w);
            let slow = clamp_w(self.slow_ppt_w).max(stapm);
            let fast = clamp_w(self.fast_ppt_w).max(slow);
            (stapm, slow, fast)
        } else {
            (self.unified_w, self.unified_w, self.unified_w)
        };
        let cap = |w: u32| -> u32 {
            let clamped = clamp_w(w);
            match usbc_budget_w {
                Some(budget) => clamped.min(clamp_w(budget)),
                None => clamped,
            }
        };
        Some((cap(raw_stapm), cap(raw_slow), cap(raw_fast)))
    }
}

fn clamp_w(w: u32) -> u32 {
    w.clamp(CPU_PPT_MIN_W, CPU_PPT_MAX_W)
}

/// Check whether `gigamate_acpi` exposes CPU PPT sysfs attributes.
pub fn cpu_ppt_supported(acpi_base: &Path) -> bool {
    ["cpu_stapm_w", "cpu_slow_ppt_w", "cpu_fast_ppt_w"]
        .iter()
        .all(|name| acpi_base.join(name).exists())
}

/// Apply `(stapm_w, slow_ppt_w, fast_ppt_w)` to `gigamate_acpi` sysfs.
pub fn apply_cpu_ppt_watts(
    acpi_base: &Path,
    stapm_w: u32,
    slow_ppt_w: u32,
    fast_ppt_w: u32,
) -> bool {
    if !cpu_ppt_supported(acpi_base) {
        return false;
    }
    let s = clamp_w(stapm_w).to_string();
    let sl = clamp_w(slow_ppt_w).to_string();
    let f = clamp_w(fast_ppt_w).to_string();
    world::write_value(&acpi_base.join("cpu_stapm_w"), &s).is_ok()
        && world::write_value(&acpi_base.join("cpu_slow_ppt_w"), &sl).is_ok()
        && world::write_value(&acpi_base.join("cpu_fast_ppt_w"), &f).is_ok()
}

/// Apply the configured CPU power limits for `profile_id` if enabled and
/// supported, clamping to `usbc_budget_w` when USB-C PD budgeting is active.
pub fn apply_for_profile(
    acpi_base: &Path,
    cfg: &JsonValue,
    profile_id: i64,
    usbc_budget_w: Option<u32>,
) -> bool {
    let prof = CpuProfilePowerConfig::from_cfg(cfg, profile_id);
    let Some((stapm, slow, fast)) = prof.effective_watts(usbc_budget_w) else {
        return false;
    };
    apply_cpu_ppt_watts(acpi_base, stapm, slow, fast)
}

/// Pure decision function for whether efficiency-core pinning should be active.
pub fn should_enable_ecores(hybrid_supported: bool, cfg: &JsonValue, on_battery: bool) -> bool {
    if !hybrid_supported {
        return false;
    }
    let manual = cfg.get_bool("prefer_ecores_manual").unwrap_or(false);
    let on_bat_cfg = cfg.get_bool("prefer_ecores_on_battery").unwrap_or(false);
    manual || (on_bat_cfg && on_battery)
}

/// Per-profile decision: an explicit `cpu_power_profiles.<id>
/// .prefer_efficiency_cores` wins; otherwise the legacy global keys apply.
pub fn should_enable_ecores_for_profile(
    hybrid_supported: bool,
    cfg: &JsonValue,
    profile_id: Option<i64>,
    on_battery: bool,
) -> bool {
    if !hybrid_supported {
        return false;
    }
    if let Some(id) = profile_id {
        if let Some(pref) = profile_ecores_pref(cfg, id) {
            return pref;
        }
    }
    should_enable_ecores(hybrid_supported, cfg, on_battery)
}

/// Manages `AllowedCPUs=` on `app.slice` and `background.slice` via
/// `systemctl --user set-property --runtime` (no root/polkit required).
pub struct EfficiencyCoreController {
    topology: CpuTopology,
    active: bool,
}

impl EfficiencyCoreController {
    pub fn new(topology: CpuTopology) -> Self {
        Self {
            topology,
            active: false,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn topology(&self) -> &CpuTopology {
        &self.topology
    }

    /// Reconcile for an explicit profile id (per-profile e-core preference).
    pub fn sync_for_profile(
        &mut self,
        cfg: &JsonValue,
        profile_id: Option<i64>,
        on_battery: bool,
    ) -> bool {
        let want = should_enable_ecores_for_profile(
            self.topology.hybrid_supported,
            cfg,
            profile_id,
            on_battery,
        );
        self.reconcile_to(want)
    }

    /// Reconcile the user systemd slice `AllowedCPUs` with current config and
    /// power state. Returns `true` if `AllowedCPUs` is currently restricted.
    /// The profile comes from `cfg["acpi_profile"]` so profile switches that
    /// call `sync` pick up that profile's e-core preference.
    pub fn sync(&mut self, cfg: &JsonValue, on_battery: bool) -> bool {
        self.sync_for_profile(cfg, cfg.get_i64("acpi_profile"), on_battery)
    }

    fn reconcile_to(&mut self, want: bool) -> bool {
        if want == self.active {
            return self.active;
        }
        if want {
            if !self.topology.efficiency_cpus.is_empty()
                && set_user_slice_allowed_cpus(&self.topology.efficiency_cpus)
            {
                self.active = true;
            }
        } else {
            let _ = set_user_slice_allowed_cpus("");
            self.active = false;
        }
        self.active
    }

    /// Restore all CPUs on daemon shutdown.
    pub fn cleanup(&mut self) {
        if self.active {
            let _ = set_user_slice_allowed_cpus("");
            self.active = false;
        }
    }
}

fn set_user_slice_allowed_cpus(cpu_list: &str) -> bool {
    let prop = format!("AllowedCPUs={cpu_list}");
    Command::new("systemctl")
        .args([
            "--user",
            "set-property",
            "--runtime",
            "app.slice",
            "background.slice",
            &prop,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn resolves_unified_and_advanced_profile_configs() {
        let cfg = JsonValue::parse(
            r#"{
                "cpu_power_profiles": {
                    "0": { "enabled": true, "unified_w": 18, "advanced": false },
                    "2": { "enabled": true, "unified_w": 55, "advanced": true, "stapm_w": 45, "slow_ppt_w": 55, "fast_ppt_w": 65 },
                    "3": { "enabled": false, "unified_w": 80 }
                }
            }"#,
        )
        .unwrap();

        let p0 = CpuProfilePowerConfig::from_cfg(&cfg, 0);
        assert_eq!(p0.effective_watts(None), Some((18, 18, 18)));

        let p2 = CpuProfilePowerConfig::from_cfg(&cfg, 2);
        assert_eq!(p2.effective_watts(None), Some((45, 55, 65)));

        let p3 = CpuProfilePowerConfig::from_cfg(&cfg, 3);
        assert_eq!(p3.effective_watts(None), None);

        // Unconfigured profile defaults to disabled
        let p1 = CpuProfilePowerConfig::from_cfg(&cfg, 1);
        assert_eq!(p1.effective_watts(None), None);
    }

    #[test]
    fn usbc_pd_budget_clamps_profile_limits() {
        let cfg = JsonValue::parse(
            r#"{
                "cpu_power_profiles": {
                    "2": { "enabled": true, "advanced": true, "stapm_w": 45, "slow_ppt_w": 55, "fast_ppt_w": 65 },
                    "0": { "enabled": true, "unified_w": 12, "advanced": false }
                }
            }"#,
        )
        .unwrap();

        let p2 = CpuProfilePowerConfig::from_cfg(&cfg, 2);
        // Clamped down to USB-C 30W budget
        assert_eq!(p2.effective_watts(Some(30)), Some((30, 30, 30)));

        // Lower user cap (12W) is preserved under 30W USB-C budget
        let p0 = CpuProfilePowerConfig::from_cfg(&cfg, 0);
        assert_eq!(p0.effective_watts(Some(30)), Some((12, 12, 12)));

        // Floor clamp at 5W
        assert_eq!(p0.effective_watts(Some(2)), Some((5, 5, 5)));
    }

    #[test]
    fn writes_sysfs_files_when_supported() {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gigamate-cpu-power-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cpu_stapm_w"), "30\n").unwrap();
        fs::write(dir.join("cpu_slow_ppt_w"), "40\n").unwrap();
        fs::write(dir.join("cpu_fast_ppt_w"), "50\n").unwrap();

        let cfg = JsonValue::parse(
            r#"{
                "cpu_power_profiles": {
                    "1": { "enabled": true, "advanced": true, "stapm_w": 25, "slow_ppt_w": 35, "fast_ppt_w": 45 }
                }
            }"#,
        )
        .unwrap();

        assert!(apply_for_profile(&dir, &cfg, 1, Some(30)));
        assert_eq!(fs::read_to_string(dir.join("cpu_stapm_w")).unwrap().trim(), "25");
        assert_eq!(fs::read_to_string(dir.join("cpu_slow_ppt_w")).unwrap().trim(), "30");
        assert_eq!(fs::read_to_string(dir.join("cpu_fast_ppt_w")).unwrap().trim(), "30");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn efficiency_core_policy_respects_hybrid_manual_and_battery() {
        let manual_cfg = JsonValue::parse(r#"{"prefer_ecores_manual": true}"#).unwrap();
        let bat_cfg = JsonValue::parse(r#"{"prefer_ecores_on_battery": true}"#).unwrap();
        let off_cfg = JsonValue::parse(r#"{}"#).unwrap();

        assert!(should_enable_ecores(true, &manual_cfg, false));
        assert!(should_enable_ecores(true, &manual_cfg, true));
        assert!(!should_enable_ecores(false, &manual_cfg, true));

        assert!(!should_enable_ecores(true, &bat_cfg, false));
        assert!(should_enable_ecores(true, &bat_cfg, true));
        assert!(!should_enable_ecores(false, &bat_cfg, true));

        assert!(!should_enable_ecores(true, &off_cfg, true));

        // Per-profile preference wins over the legacy globals: profile 0
        // pins e-cores even on AC, profile 1 never does (even on battery).
        let prof_cfg = JsonValue::parse(
            r#"{"prefer_ecores_on_battery": true, "cpu_power_profiles": {
                "0": {"prefer_efficiency_cores": true},
                "1": {"prefer_efficiency_cores": false}
            }}"#,
        )
        .unwrap();
        assert!(should_enable_ecores_for_profile(true, &prof_cfg, Some(0), false));
        assert!(!should_enable_ecores_for_profile(true, &prof_cfg, Some(1), true));
        // Unconfigured profile falls back to the legacy battery rule.
        assert!(should_enable_ecores_for_profile(true, &prof_cfg, Some(2), true));
        assert!(!should_enable_ecores_for_profile(true, &prof_cfg, Some(2), false));
    }
}
