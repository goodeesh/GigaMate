//! USB-C PD, barrel AC, and battery sysfs detection plus the `CoreUsbcIo` adapter.

use std::path::{Path, PathBuf};

use gigamate_common::config_store;

use crate::acpi;
use crate::json::JsonValue;
use crate::monotonic;
use crate::nvrm;
use crate::usbc;
use crate::world;

/// `usbc_power.detect_power_source` snapshot, flattened into the `key=value`
/// lines the budget controller parses.
#[derive(Default)]
pub(crate) struct PowerSourceInfo {
    pub(crate) kind: String,
    pub(crate) watts: i64,
    pub(crate) detail: Vec<String>,
}

fn read_int(path: &Path) -> Option<i64> {
    world::read_trim(path).and_then(|v| v.parse::<i64>().ok())
}

/// `_extract_usbc_contract`: (is_pd, watts, wattage_source, current_a).
fn extract_usbc_contract(entry: &Path) -> (bool, Option<i64>, &'static str, Option<f64>) {
    let usb_type = world::read_trim(&entry.join("usb_type")).unwrap_or_default();
    let is_pd = usb_type.contains("[PD]") || usb_type.contains("[PD_PPS]");

    let v_max = read_int(&entry.join("voltage_max"));
    let i_max = read_int(&entry.join("current_max"));
    let v_now = read_int(&entry.join("voltage_now"));
    let i_now = read_int(&entry.join("current_now"));

    if let (Some(v), Some(i)) = (v_max, i_max) {
        if v > 0 && i > 0 {
            let watts = ((v as f64 * i as f64) / 1e12).round() as i64;
            return (is_pd, Some(watts), "exact", Some(i as f64 / 1e6));
        }
    }
    if let (Some(v), Some(i)) = (v_now, i_now) {
        if v > 0 && i > 0 {
            let watts = ((v as f64 * i as f64) / 1e12).round() as i64;
            return (is_pd, Some(watts), "exact", Some(i as f64 / 1e6));
        }
    }
    let curr = i_now.unwrap_or(0).max(i_max.unwrap_or(0));
    let curr_a = if curr > 0 {
        Some((curr as f64 / 1e6 * 100.0).round() / 100.0)
    } else {
        None
    };
    if is_pd {
        let watts = if curr >= 4_500_000 {
            100
        } else if curr >= 2_800_000 {
            60
        } else if curr > 0 {
            (20.0 * (curr as f64 / 1e6)).round().max(5.0) as i64
        } else {
            return (true, None, "unknown", None);
        };
        return (true, Some(watts), "pd_current_inferred", curr_a);
    }
    (false, None, "unknown", curr_a)
}

pub(crate) fn detect_power_source() -> PowerSourceInfo {
    let dir = Path::new("/sys/class/power_supply");
    let mut ac_online = false;
    let mut usbc_candidates: Vec<(i64, PathBuf)> = Vec::new();
    let mut battery: Option<PathBuf> = None;

    if let Ok(mut entries) = std::fs::read_dir(dir).map(|it| it.flatten().collect::<Vec<_>>()) {
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let ty = world::read_trim(&path.join("type")).unwrap_or_default();
            if name.starts_with("ucsi-source-psy-")
                || matches!(ty.as_str(), "USB" | "USB_PD" | "USB_TYPE_C")
            {
                if read_int(&path.join("online")) == Some(1) {
                    let curr = read_int(&path.join("current_now"))
                        .unwrap_or(0)
                        .max(read_int(&path.join("current_max")).unwrap_or(0));
                    usbc_candidates.push((curr, path.clone()));
                }
            } else if ty == "Mains" {
                if read_int(&path.join("online")) == Some(1) {
                    ac_online = true;
                }
            } else if ty == "Battery" && battery.is_none() {
                let scope = world::read_trim(&path.join("scope")).unwrap_or_default();
                if !scope.eq_ignore_ascii_case("device") {
                    battery = Some(path.clone());
                }
            }
        }
    }

    let usbc_online = !usbc_candidates.is_empty();
    let mut is_pd = false;
    let mut detected_w: Option<i64> = None;
    let mut wattage_source = "unknown".to_string();
    let mut negotiated_current_a: Option<f64> = None;
    if usbc_online {
        usbc_candidates.sort_by_key(|(curr, _)| std::cmp::Reverse(*curr));
        let (pd, watts, src, current) = extract_usbc_contract(&usbc_candidates[0].1);
        is_pd = pd;
        detected_w = watts;
        wattage_source = src.to_string();
        negotiated_current_a = current;
    }

    let fw_usbc = read_int(&Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("usbc_adapter"))
        .filter(|v| *v == 0 || *v == 1)
        .map(|v| v == 1);
    let kind = if ac_online && fw_usbc == Some(false) {
        "barrel_ac"
    } else if (usbc_online && (is_pd || fw_usbc == Some(true)))
        || (ac_online && fw_usbc == Some(true))
    {
        "usbc_pd"
    } else if ac_online {
        "barrel_ac"
    } else {
        "battery"
    }
    .to_string();

    let mut detail = vec![
        format!("ac_online={}", if ac_online { 1 } else { 0 }),
        format!("usbc_online={}", if usbc_online { 1 } else { 0 }),
        format!("wattage_source={wattage_source}"),
    ];
    if let Some(current) = negotiated_current_a {
        detail.push(format!("negotiated_current_a={current}"));
    }
    if let Some(bat) = battery {
        let mut status = world::read_trim(&bat.join("status")).unwrap_or_else(|| "Unknown".into());
        // Some Gigabyte ECs report `status=Charging` with unsigned `current_now`
        // whenever USB-C AC is attached, even while Hybrid Power Boost is
        // actively draining the battery. Confirm direction from `charge_now` /
        // `energy_now` deltas so drain trimming sees real discharge.
        if !status.eq_ignore_ascii_case("discharging")
            && detect_charge_direction(&bat) == Some(-1)
        {
            status = "Discharging".into();
        }
        let capacity = read_int(&bat.join("capacity"));
        let power_w = read_int(&bat.join("power_now"))
            .map(|p| (p as f64 / 1_000_000.0).abs())
            .or_else(|| {
                match (
                    read_int(&bat.join("voltage_now")),
                    read_int(&bat.join("current_now")),
                ) {
                    (Some(v), Some(i)) => Some((v as f64 * i as f64).abs() / 1e12),
                    _ => None,
                }
            })
            .map(|p| {
                let p = (p * 100.0).round() / 100.0;
                if status.eq_ignore_ascii_case("discharging") {
                    -p
                } else {
                    p
                }
            });
        detail.push("bat_present=1".to_string());
        detail.push(format!("bat_status={status}"));
        if let Some(capacity) = capacity {
            detail.push(format!("bat_capacity={capacity}"));
        }
        if let Some(power_w) = power_w {
            detail.push(format!("bat_power_w={power_w}"));
        }
    } else {
        detail.push("bat_present=0".to_string());
    }

    PowerSourceInfo {
        kind,
        watts: detected_w.unwrap_or(0),
        detail: {
            let mut detail = detail;
            detail.extend(gpu_caps_lines());
            detail.extend(acpi_control_lines());
            detail
        },
    }
}

/// `acpi.ModuleBackend.has_*_control`: sysfs presence determines which trim
/// setters the budget may use. With cTGP available the budget must not touch
/// the fan profile (Python only falls back to QUIET when it is absent).
fn acpi_control_lines() -> Vec<String> {
    let base = Path::new(acpi::GIGAMATE_ACPI_SYSFS);
    if !base.is_dir() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if ["cpu_stapm_w", "cpu_slow_ppt_w", "cpu_fast_ppt_w"]
        .iter()
        .all(|name| base.join(name).exists())
    {
        lines.push("has_cpu_ppt_ctrl=1".to_string());
    }
    if base.join("gpu_ctgp_offset_w").exists() {
        lines.push("has_ctgp_ctrl=1".to_string());
    }
    if base.join("gpu_dynamic_boost").exists() {
        lines.push("has_dyn_boost_ctrl=1".to_string());
    }
    lines
}

/// `power_limits.read_cached_gpu_caps_only`: the NVML helper's cached TGP and
/// VBIOS constraint, validated like the Python reader.
fn gpu_caps_lines() -> Vec<String> {
    let path = world::config_dir().join("gpu_power_caps.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Some(cfg) = JsonValue::parse(&text) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if let Some(v) = cfg
        .get_i64("default_tgp_w")
        .filter(|v| (25..=175).contains(v))
    {
        lines.push(format!("default_tgp_w={v}"));
    }
    if let Some(v) = cfg
        .get_i64("max_constraint_w")
        .filter(|v| (30..=220).contains(v))
    {
        lines.push(format!("max_constraint_w={v}"));
    }
    lines
}

pub(crate) struct CoreUsbcIo<'a> {
    pub(crate) source: PowerSourceInfo,
    pub(crate) acpi: &'a acpi::Acpi,
    pub(crate) cpu_pkg_w: Option<f64>,
}

impl<'a> usbc::UsbcIo for CoreUsbcIo<'a> {
    fn power_source(&mut self) -> (String, i64, Vec<String>) {
        (
            self.source.kind.clone(),
            self.source.watts,
            self.source.detail.clone(),
        )
    }
    fn gpu_state(&mut self) -> (bool, String) {
        let gpu = world::gpu_info();
        let status = if gpu.status.is_empty() {
            "unknown".to_string()
        } else {
            gpu.status
        };
        (gpu.present, status)
    }
    fn acpi_profile(&mut self) -> Option<i64> {
        self.acpi.get_profile()
    }
    fn set_acpi_profile(&mut self, id: i64) -> bool {
        self.acpi.set_profile(id)
    }
    fn set_cpu_ppt(&mut self, watts: i64) -> bool {
        self.set_cpu_ppt_burst(watts, watts)
    }
    fn set_cpu_ppt_burst(&mut self, stapm_w: i64, fast_w: i64) -> bool {
        let base = Path::new(acpi::GIGAMATE_ACPI_SYSFS);
        let s = stapm_w.clamp(5, 120);
        let f = fast_w.clamp(s, 120);
        let s_str = s.to_string();
        let f_str = f.to_string();
        world::write_value(&base.join("cpu_stapm_w"), &s_str).is_ok()
            && world::write_value(&base.join("cpu_slow_ppt_w"), &s_str).is_ok()
            && world::write_value(&base.join("cpu_fast_ppt_w"), &f_str).is_ok()
    }
    fn set_ctgp_offset(&mut self, offset_w: i64) -> bool {
        let path = Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("gpu_ctgp_offset_w");
        world::write_value(&path, &offset_w.clamp(0, 10).to_string()).is_ok()
    }
    fn set_dynamic_boost(&mut self, enabled: bool) -> bool {
        let path = Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("gpu_dynamic_boost");
        world::write_value(&path, if enabled { "1" } else { "0" }).is_ok()
    }
    fn npcf_ctgp_offset(&mut self) -> Option<i64> {
        let value = read_int(&Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("npcf_acbt"))?;
        Some(value / 8)
    }
    fn npcf_dynamic_boost(&mut self) -> Option<bool> {
        let value = read_int(&Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("npcf_dbac"))?;
        if value == 0 || value == 1 {
            Some(value == 0)
        } else {
            None
        }
    }
    fn set_aux(&mut self, state: i64) -> Result<(), String> {
        nvrm::set_aux_power_state(state)
    }
    fn set_gpu_power_limit(&mut self, watts: Option<i64>) -> bool {
        let mut cmd = std::process::Command::new("pkexec");
        cmd.arg("/usr/lib/gigamate/gigamate-dgpu-nvml");
        match watts {
            Some(w) => {
                cmd.arg("set-power-limit").arg(w.clamp(35, 100).to_string());
            }
            None => {
                cmd.arg("reset-power-limit");
            }
        }
        cmd.output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    }
    fn ensure_nvidia_powerd(&mut self, active: bool) {
        if active && !crate::dgpu::gate_actions::nvidia_powerd_is_active() {
            let _ = std::process::Command::new("systemctl")
                .args(["start", "nvidia-powerd.service"])
                .status();
        }
    }
    fn sample_load(&mut self) -> Option<usbc::LoadSample> {
        let out = std::process::Command::new("/usr/lib/gigamate/gigamate-dgpu-nvml")
            .arg("power-sample")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let json = JsonValue::parse(text.trim())?;
        let gpu_util_pct = json.get_f64("gpu_util")?;
        let gpu_w = json.get_f64("gpu_w").unwrap_or(0.0);
        let gpu_clock_mhz = json.get_i64("gpu_clock_mhz");
        let (cpu_busy_pct, cpu_top2_pct) = sample_cpu_usage().unwrap_or((0.0, 0.0));
        Some(usbc::LoadSample {
            gpu_util_pct,
            gpu_w,
            gpu_clock_mhz,
            cpu_busy_pct,
            cpu_top2_pct,
            cpu_w: self.cpu_pkg_w.unwrap_or(0.0),
        })
    }
    fn cfg(&mut self) -> JsonValue {
        config_store::load_config()
    }
    fn now(&mut self) -> f64 {
        monotonic()
    }
    fn log(&mut self, msg: &str) {
        eprintln!("gigamate-core: {msg}");
    }
}

fn detect_charge_direction(bat: &Path) -> Option<i8> {
    static PREV: std::sync::Mutex<Option<(i64, i8)>> = std::sync::Mutex::new(None);
    let cur = read_int(&bat.join("charge_now")).or_else(|| read_int(&bat.join("energy_now")))?;
    let mut guard = PREV.lock().ok()?;
    let dir = match *guard {
        Some((prev, last_dir)) => {
            if cur < prev {
                -1
            } else if cur > prev {
                1
            } else {
                last_dir
            }
        }
        None => 0,
    };
    *guard = Some((cur, dir));
    if dir == 0 {
        None
    } else {
        Some(dir)
    }
}

fn sample_cpu_usage() -> Option<(f64, f64)> {
    static PREV: std::sync::Mutex<Option<Vec<(u64, u64)>>> = std::sync::Mutex::new(None);
    let content = std::fs::read_to_string("/proc/stat").ok()?;
    let mut cur: Vec<(u64, u64)> = Vec::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(tag) = parts.next() else {
            continue;
        };
        if tag != "cpu" && !(tag.starts_with("cpu") && tag[3..].bytes().all(|b| b.is_ascii_digit()))
        {
            break;
        }
        let vals: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
        if vals.len() < 4 {
            continue;
        }
        let idle = vals[3].saturating_add(*vals.get(4).unwrap_or(&0));
        let total: u64 = vals.iter().copied().sum();
        cur.push((idle, total));
    }
    if cur.is_empty() {
        return None;
    }
    let mut guard = PREV.lock().ok()?;
    let res = guard.as_ref().and_then(|prev| {
        if prev.len() != cur.len() {
            return None;
        }
        let pct_at = |i: usize| -> Option<f64> {
            let dt = cur[i].1.saturating_sub(prev[i].1);
            let di = cur[i].0.saturating_sub(prev[i].0);
            if dt == 0 {
                None
            } else {
                Some(((dt.saturating_sub(di)) as f64 / dt as f64) * 100.0)
            }
        };
        let agg = pct_at(0)?;
        let mut cores: Vec<f64> = (1..cur.len()).filter_map(pct_at).collect();
        cores.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        let top2 = match cores.len() {
            0 => agg,
            1 => cores[0],
            _ => (cores[0] + cores[1]) * 0.5,
        };
        Some((agg, top2))
    });
    *guard = Some(cur);
    res
}
