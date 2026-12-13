//! Read-only deep-idle telemetry for the System Power tab and `gigamate power
//! status`. Everything degrades to `null` / `unavailable` when debugfs is
//! restricted or the platform does not expose the counters.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gigamate_common::json::JsonValue;
use gigamate_common::world;

use crate::knobs;
use crate::policy::PowerPolicy;

/// Cumulative microsecond residency per C-state name across all online CPUs,
/// used to compute live delta percentages between reconcile ticks.
#[derive(Debug, Default, Clone)]
pub struct CpuIdleSnapshot {
    pub states_us: BTreeMap<String, u64>,
    pub rapl_energy_uj: Option<(std::time::Instant, u64)>,
    pub last_cpu_pkg_w: Option<f64>,
}

fn read_rapl_energy_uj() -> Option<(u64, u64)> {
    let base = Path::new("/sys/class/powercap/intel-rapl:0");
    let energy = read_trim(&base.join("energy_uj"))?.parse::<u64>().ok()?;
    let max_range = read_trim(&base.join("max_energy_range_uj"))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(u64::MAX);
    Some((energy, max_range))
}

fn sample_cpu_pkg_w(prev: &mut Option<CpuIdleSnapshot>) -> Option<f64> {
    let (energy, max_range) = read_rapl_energy_uj()?;
    let now = std::time::Instant::now();
    let snap = prev.get_or_insert_with(CpuIdleSnapshot::default);
    if let Some((prev_ts, prev_uj)) = snap.rapl_energy_uj {
        let dt = now.duration_since(prev_ts).as_secs_f64();
        if dt >= 0.4 {
            let delta = if energy >= prev_uj {
                energy - prev_uj
            } else {
                max_range.saturating_sub(prev_uj).saturating_add(energy)
            };
            let watts = (delta as f64) / (dt * 1_000_000.0);
            if watts.is_finite() && (0.0..=300.0).contains(&watts) {
                snap.last_cpu_pkg_w = Some((watts * 10.0).round() / 10.0);
            }
            snap.rapl_energy_uj = Some((now, energy));
        }
    } else {
        snap.rapl_energy_uj = Some((now, energy));
    }
    snap.last_cpu_pkg_w
}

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

fn suspend_success_count() -> i64 {
    read_trim(Path::new("/sys/power/suspend_stats/success"))
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0)
}

/// Last hardware sleep residency in milliseconds. The kernel reports
/// `last_hw_sleep` in microseconds.
fn last_s0ix_residency_ms() -> Option<i64> {
    read_trim(Path::new("/sys/power/suspend_stats/last_hw_sleep"))
        .and_then(|v| v.parse::<i64>().ok())
        .map(|us| us / 1000)
        .filter(|ms| *ms >= 0)
}

fn cpu_vendor() -> &'static str {
    if let Some(info) = read_trim(Path::new("/proc/cpuinfo")) {
        for line in info.lines().take(20) {
            if line.contains("AuthenticAMD") {
                return "amd";
            }
            if line.contains("GenuineIntel") {
                return "intel";
            }
        }
    }
    "other"
}

/// Read total microsecond residency per enabled C-state across all CPUs.
fn sample_cpuidle() -> (Vec<String>, BTreeMap<String, u64>) {
    let mut order: Vec<(u64, String)> = Vec::new();
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    let Ok(cpus) = std::fs::read_dir("/sys/devices/system/cpu") else {
        return (Vec::new(), totals);
    };
    for cpu in cpus.flatten() {
        let cname = cpu.file_name().to_string_lossy().to_string();
        let Some(rest) = cname.strip_prefix("cpu") else {
            continue;
        };
        if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let idle_dir = cpu.path().join("cpuidle");
        let Ok(states) = std::fs::read_dir(&idle_dir) else {
            continue;
        };
        for st in states.flatten() {
            let sname = st.file_name().to_string_lossy().to_string();
            let Some(idx) = sname.strip_prefix("state").and_then(|n| n.parse::<u64>().ok()) else {
                continue;
            };
            let spath = st.path();
            if read_trim(&spath.join("disable")).as_deref() == Some("1") {
                continue;
            }
            let Some(label) = read_trim(&spath.join("name")) else {
                continue;
            };
            let us = read_trim(&spath.join("time"))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            *totals.entry(label.clone()).or_insert(0) += us;
            if !order.iter().any(|(_, n)| n == &label) {
                order.push((idx, label));
            }
        }
    }
    order.sort_by_key(|(idx, _)| *idx);
    (order.into_iter().map(|(_, n)| n).collect(), totals)
}

/// Compute per-state % of idle time using delta since `prev` (or cumulative on
/// first sample), skipping `POLL` unless it accounts for >= 1%.
fn compute_cstate_residency(
    prev: &mut Option<CpuIdleSnapshot>,
) -> Vec<(String, f64)> {
    let (order, cur) = sample_cpuidle();
    if order.is_empty() {
        return Vec::new();
    }
    let deltas: BTreeMap<String, u64> = if let Some(p) = prev.as_ref() {
        cur.iter()
            .map(|(k, v)| {
                let old = p.states_us.get(k).copied().unwrap_or(0);
                (k.clone(), v.saturating_sub(old))
            })
            .collect()
    } else {
        cur.clone()
    };
    let snap = prev.get_or_insert_with(CpuIdleSnapshot::default);
    snap.states_us = cur.clone();
    let sum_delta: u64 = deltas.values().sum();
    let source = if sum_delta > 0 { &deltas } else { &cur };
    let total: u64 = source.values().sum();
    if total == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for name in order {
        let us = source.get(&name).copied().unwrap_or(0);
        let pct = (us as f64 / total as f64) * 100.0;
        if name.eq_ignore_ascii_case("POLL") && pct < 1.0 {
            continue;
        }
        out.push((name, (pct * 10.0).round() / 10.0));
    }
    out
}

fn cstate_verdict(
    vendor: &str,
    deepest: Option<&str>,
    residency: &[(String, f64)],
) -> (Option<String>, &'static str) {
    let Some(deep) = deepest else {
        return (None, "neutral");
    };
    let deep_pct = residency
        .iter()
        .find(|(n, _)| n == deep)
        .map(|(_, p)| *p)
        .unwrap_or(0.0);
    match vendor {
        "amd" => {
            if deep == "C3" {
                if deep_pct >= 60.0 || residency.is_empty() {
                    (Some("Optimal".into()), "ok")
                } else {
                    (Some("Shallow".into()), "warning")
                }
            } else {
                (Some("Limited".into()), "warning")
            }
        }
        "intel" => {
            let depth_num: u32 = deep
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap_or(0);
            if depth_num >= 8 && deep_pct >= 50.0 {
                (Some("Optimal".into()), "ok")
            } else if depth_num >= 6 {
                (Some("Good".into()), "ok")
            } else {
                (Some("Shallow".into()), "warning")
            }
        }
        _ => (None, "neutral"),
    }
}

fn format_pci_blocker(path: &Path, bdf: &str) -> String {
    if let Ok(target) = std::fs::read_link(path.join("driver")) {
        if let Some(drv) = target.file_name().and_then(|n| n.to_str()) {
            return format!("{bdf} ({drv})");
        }
    }
    bdf.to_string()
}

fn format_usb_blocker(path: &Path, bus_id: &str, vid: &str, pid: &str) -> String {
    let product = read_trim(&path.join("product")).unwrap_or_default();
    let mfg = read_trim(&path.join("manufacturer")).unwrap_or_default();
    let label = match (mfg.is_empty(), product.is_empty()) {
        (false, false) if !product.to_ascii_lowercase().starts_with(&mfg.to_ascii_lowercase()) => {
            format!("{mfg} {product}")
        }
        (_, false) => product,
        (false, true) => mfg,
        (true, true) => bus_id.to_string(),
    };
    format!("{label} ({bus_id}, {vid}:{pid})")
}

fn stuck_devices(kind: &str, on_battery: bool, policy: &PowerPolicy) -> Vec<String> {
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
                let bdf = entry.file_name().to_string_lossy().to_string();
                // Skip intentionally excluded PCI devices (dGPU display .0, user excludes).
                if knobs::pci_excluded(&bdf, policy) {
                    continue;
                }
                if read_trim(&entry.path().join("power/control")).as_deref() == Some("on") {
                    out.push(format_pci_blocker(&entry.path(), &bdf));
                }
            }
        }
        "usb" => {
            let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else {
                return out;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.contains(':') {
                    continue;
                }
                let Some(vid) = read_trim(&path.join("idVendor")) else {
                    continue;
                };
                let pid = read_trim(&path.join("idProduct")).unwrap_or_default();
                // Skip hubs (class 09), HID input devices (class 03), Gigabyte
                // RGB/keyboard controllers, and user Keep-Awake exclusions —
                // those are intentionally kept awake, not unexpected blockers.
                if read_trim(&path.join("bDeviceClass")).as_deref() == Some("09") {
                    continue;
                }
                if knobs::usb_device_has_hid_interface(&name)
                    || knobs::usb_excluded(&vid, &pid, policy)
                {
                    continue;
                }
                if read_trim(&path.join("power/control")).as_deref() == Some("on") {
                    out.push(format_usb_blocker(&path, &name, &vid, &pid));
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
pub fn read_idle_diag(policy: &PowerPolicy, prev_idle: &mut Option<CpuIdleSnapshot>) -> JsonValue {
    let ac = world::ac_online();
    let on_battery = !ac;
    let stuck_pci = stuck_devices("pci", on_battery, policy);
    let stuck_usb = stuck_devices("usb", on_battery, policy);
    let stuck_count = (stuck_pci.len() + stuck_usb.len()) as i64;
    let deepest = deepest_cstate();
    let vendor = cpu_vendor();
    let cpu_pkg_w = sample_cpu_pkg_w(prev_idle);
    let residency = compute_cstate_residency(prev_idle);
    let (verdict, verdict_tone) = cstate_verdict(vendor, deepest.as_deref(), &residency);
    let opt_i64 = |v: Option<i64>| v.map(JsonValue::Int).unwrap_or(JsonValue::Null);
    let opt_f64 = |v: Option<f64>| v.map(JsonValue::Float).unwrap_or(JsonValue::Null);
    let opt_str = |v: Option<String>| v.map(JsonValue::Str).unwrap_or(JsonValue::Null);
    JsonValue::obj(vec![
        ("ac_online", JsonValue::Bool(ac)),
        ("cpu_vendor", JsonValue::Str(vendor.to_string())),
        ("s0ix_supported", JsonValue::Bool(s0ix_supported())),
        ("s2idle_available", JsonValue::Bool(s2idle_available())),
        (
            "last_s0ix_residency_ms",
            opt_i64(last_s0ix_residency_ms()),
        ),
        ("suspend_success_count", JsonValue::Int(suspend_success_count())),
        ("deepest_cstate", opt_str(deepest)),
        ("cpu_pkg_w", opt_f64(cpu_pkg_w)),
        ("cstate_verdict", opt_str(verdict)),
        ("cstate_verdict_tone", JsonValue::Str(verdict_tone.to_string())),
        (
            "cstate_residency",
            JsonValue::Array(
                residency
                    .into_iter()
                    .map(|(name, pct)| {
                        JsonValue::obj(vec![
                            ("name", JsonValue::Str(name)),
                            ("pct", JsonValue::Float(pct)),
                        ])
                    })
                    .collect(),
            ),
        ),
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
