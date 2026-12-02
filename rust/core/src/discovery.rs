//! Native hardware discovery, power-limit parsing, LampArray diagnostics,
//! system power manager status, doctor health checks, and update status.
//!
//! Pure Rust — reads sysfs, `/dev/hidraw*`, `gigamate_common::world`, and
//! sibling core modules without invoking Python.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use gigamate_common::world;

use crate::acpi::Acpi as AcpiController;
use crate::battery;
use crate::hid;
use crate::json::JsonValue;
use crate::ppd;
use crate::profiles::{self, ProfileInfo};
use crate::updates;

const REPO: &str = "goodeesh/GigaMate";
const SYS_HIDRAW: &str = "/sys/class/hidraw";
const SYS_POWER_SUPPLY: &str = "/sys/class/power_supply";
const INTEL_RAPL_SYSFS: &str = "/sys/class/powercap/intel-rapl:0";
const DMI_ID_DIR: &str = "/sys/class/dmi/id";
const MODULE_SYSFS: &str = "/sys/module/gigamate_acpi";

const RULE_PATH: &str = "/etc/udev/rules.d/70-gigamate.rules";
const VENDOR_RULE_PATH: &str = "/usr/lib/udev/rules.d/70-gigamate.rules";
const LEGACY_RULE_PATH: &str = "/etc/udev/rules.d/99-gigamate.rules";
const TLP_HANDOFF_PATH: &str = "/etc/tlp.d/99-gigamate.conf";

const GATE_HELPER: &str = "/usr/lib/gigamate/gigamate-dgpu-gate";
const NVML_HELPER: &str = "/usr/lib/gigamate/gigamate-dgpu-nvml";
const REPAIR_HELPER: &str = "/usr/lib/gigamate/gigamate-repair";

const KEYBOARD_VENDORS: [u16; 3] = [0x0414, 0x1044, 0x04D9];
const GIGABYTE_PRODUCT_TOKENS: [&str; 3] = ["GIGABYTE", "AORUS", "AERO"];
const GIGABYTE_VENDOR_TOKENS: [&str; 3] = ["GIGABYTE", "GIGA-BYTE", "AORUS"];

// ──────────────────────────────────────────────────────────── helpers ──

fn opt_i64(v: Option<i64>) -> JsonValue {
    v.map(JsonValue::Int).unwrap_or(JsonValue::Null)
}

fn opt_str(v: Option<String>) -> JsonValue {
    v.map(JsonValue::Str).unwrap_or(JsonValue::Null)
}

fn read_int(path: &Path) -> Option<i64> {
    world::read_trim(path)?.parse::<i64>().ok()
}

fn in_range(val: Option<i64>, lo: i64, hi: i64) -> Option<i64> {
    val.filter(|v| (lo..=hi).contains(v))
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn read_dmi(name: &str) -> Option<String> {
    world::read_trim(&Path::new(DMI_ID_DIR).join(name)).filter(|s| !s.is_empty())
}

fn detect_dmi_identity(battery_present: bool) -> (String, bool) {
    let raw_product = read_dmi("product_name");
    let product_name = raw_product
        .clone()
        .unwrap_or_else(|| "Standard PC".to_string());
    let vendor_upper = read_dmi("sys_vendor")
        .unwrap_or_default()
        .to_ascii_uppercase();

    let mut is_gigabyte = GIGABYTE_VENDOR_TOKENS
        .iter()
        .any(|tok| vendor_upper.contains(tok));
    if let Some(ref prod) = raw_product {
        let prod_upper = prod.to_ascii_uppercase();
        if GIGABYTE_PRODUCT_TOKENS
            .iter()
            .any(|tok| prod_upper.contains(tok))
        {
            is_gigabyte = true;
        }
    }

    if is_gigabyte {
        if let Some(chassis) = read_dmi("chassis_type").and_then(|s| s.parse::<i64>().ok()) {
            let desktop_like = (3..=7).contains(&chassis)
                || matches!(chassis, 17 | 23 | 24)
                || (matches!(chassis, 1 | 2) && !battery_present);
            if desktop_like {
                is_gigabyte = false;
            }
        }
    }

    (product_name, is_gigabyte)
}

fn is_gigabyte_keyboard(vid: u16, pid: u16, hid_name: &str) -> bool {
    if vid == 0x0414 {
        return true;
    }
    if vid == 0x04D9 && pid == 0x8105 {
        return true;
    }
    if vid == 0x1044 {
        let upper = hid_name.to_ascii_uppercase();
        return upper.contains("GIGABYTE") || upper.contains("AORUS");
    }
    false
}

fn contains_pair(haystack: &[u8], first: u8, second: u8) -> bool {
    haystack.windows(2).any(|w| w[0] == first && w[1] == second)
}

#[derive(Clone, Debug)]
struct HidrawInfo {
    node: String,
    vid: u16,
    pid: u16,
    name: String,
    driver: Option<String>,
    interface: Option<i64>,
    has_lamparray_usage: bool,
    has_lamparray_reports: bool,
    readable: bool,
    writable: bool,
}

fn parse_uevent_hid(uevent: &str) -> (Option<(u16, u16)>, String, Option<String>) {
    let mut vid_pid = None;
    let mut name = String::new();
    let mut driver = None;
    for line in uevent.lines() {
        if let Some(val) = line.strip_prefix("HID_ID=") {
            let mut parts = val.split(':');
            let _bus = parts.next();
            if let (Some(v), Some(p)) = (parts.next(), parts.next()) {
                if let (Ok(vid), Ok(pid)) = (u16::from_str_radix(v, 16), u16::from_str_radix(p, 16))
                {
                    vid_pid = Some((vid, pid));
                }
            }
        } else if let Some(val) = line.strip_prefix("HID_NAME=") {
            name = val.trim().to_string();
        } else if let Some(val) = line.strip_prefix("DRIVER=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                driver = Some(trimmed.to_string());
            }
        }
    }
    (vid_pid, name, driver)
}

fn read_usb_interface_number(device: &Path) -> Option<i64> {
    let resolved = fs::canonicalize(device).ok()?;
    for ancestor in resolved.ancestors() {
        let candidate = ancestor.join("bInterfaceNumber");
        if candidate.is_file() {
            if let Some(raw) = world::read_trim(&candidate) {
                if let Ok(num) = i64::from_str_radix(raw.trim(), 16) {
                    return Some(num);
                }
            }
        }
    }
    // Fallback: parse `:1.<iface>` from sysfs realpath.
    let s = resolved.to_string_lossy();
    if let Some(idx) = s.find(":1.") {
        let tail = &s[idx + 3..];
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return digits.parse::<i64>().ok();
        }
    }
    None
}

fn scan_gigabyte_hidraws_in(sys_hidraw: &Path, dev_dir: &Path) -> Vec<HidrawInfo> {
    let Ok(entries) = fs::read_dir(sys_hidraw) else {
        return Vec::new();
    };
    let mut nodes: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("hidraw"))
                .unwrap_or(false)
        })
        .collect();
    nodes.sort();

    let mut out = Vec::new();
    for node in nodes {
        let device = node.join("device");
        let Ok(uevent) = fs::read_to_string(device.join("uevent")) else {
            continue;
        };
        let (Some((vid, pid)), name, driver) = parse_uevent_hid(&uevent) else {
            continue;
        };
        if !KEYBOARD_VENDORS.contains(&vid) || !is_gigabyte_keyboard(vid, pid, &name) {
            continue;
        }
        let descriptor = fs::read(device.join("report_descriptor")).unwrap_or_default();
        let has_lamparray_usage = contains_pair(&descriptor, 0x05, 0x59);
        let has_lamparray_reports = has_lamparray_usage
            && [1u8, 5, 6]
                .iter()
                .all(|r| contains_pair(&descriptor, 0x85, *r));
        let iface = read_usb_interface_number(&device);
        let node_name = node
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let dev_path = dev_dir.join(node_name);
        let readable = OpenOptions::new().read(true).open(&dev_path).is_ok();
        let writable = OpenOptions::new().write(true).open(&dev_path).is_ok();

        out.push(HidrawInfo {
            node: dev_path.to_string_lossy().to_string(),
            vid,
            pid,
            name,
            driver,
            interface: iface,
            has_lamparray_usage,
            has_lamparray_reports,
            readable,
            writable,
        });
    }
    out
}

fn has_usbc_pd_hardware(acpi_base: &Path) -> bool {
    if acpi_base.join("usbc_adapter").exists() {
        return true;
    }
    let Ok(entries) = fs::read_dir(SYS_POWER_SUPPLY) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("ucsi-source-psy-") {
            return true;
        }
        let ty = world::read_trim(&entry.path().join("type")).unwrap_or_default();
        if matches!(ty.as_str(), "USB_PD" | "USB_TYPE_C") {
            return true;
        }
    }
    false
}

fn nvml_library_present() -> bool {
    const CANDIDATES: [&str; 6] = [
        "/usr/lib/libnvidia-ml.so.1",
        "/usr/lib64/libnvidia-ml.so.1",
        "/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
        "/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
        "/lib64/libnvidia-ml.so.1",
        "/usr/local/lib/libnvidia-ml.so.1",
    ];
    CANDIDATES.iter().any(|p| Path::new(p).exists())
}

/// Read instantaneous battery power in Watts (negative while discharging).
pub fn read_battery_power_w() -> Option<f64> {
    let entries = fs::read_dir(SYS_POWER_SUPPLY).ok()?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let ty = world::read_trim(&path.join("type")).unwrap_or_default();
        if !ty.eq_ignore_ascii_case("battery") {
            continue;
        }
        let scope = world::read_trim(&path.join("scope")).unwrap_or_default();
        if scope.eq_ignore_ascii_case("device") {
            continue;
        }
        if world::read_trim(&path.join("present")).as_deref() == Some("0") {
            continue;
        }
        let status = world::read_trim(&path.join("status")).unwrap_or_default();
        let raw_w = read_int(&path.join("power_now"))
            .map(|p| (p as f64 / 1_000_000.0).abs())
            .or_else(|| {
                let v = read_int(&path.join("voltage_now"))?;
                let i = read_int(&path.join("current_now"))?;
                Some(((v as f64 * i as f64) / 1e12).abs())
            })?;
        let rounded = (raw_w * 100.0).round() / 100.0;
        return Some(if status.eq_ignore_ascii_case("discharging") {
            -rounded
        } else {
            rounded
        });
    }
    None
}

fn discover_profiles_for(acpi: &AcpiController) -> Vec<ProfileInfo> {
    let aml_path = acpi.base_path().join("wmbd_aml");
    if let Ok(bytes) = fs::read(&aml_path) {
        let found = profiles::discover_from_aml(&bytes);
        if !found.is_empty() {
            return found;
        }
    }
    if acpi.available() {
        let ids = acpi.capabilities().profile_ids;
        return ids
            .into_iter()
            .map(|id| {
                let (name, desc) = match id {
                    0 => ("Quiet", "Low fan noise, capped GPU power"),
                    1 => ("Balanced", "Balanced performance and noise"),
                    2 => ("Performance", "High performance, more fan noise"),
                    3 => ("Gaming", "Maximum GPU power and cooling"),
                    _ => ("Profile", "ACPI power profile"),
                };
                ProfileInfo {
                    id,
                    name: name.to_string(),
                    description: desc.to_string(),
                }
            })
            .collect();
    }
    Vec::new()
}

// ────────────────────────────────────────────── 1. capabilities ──

/// Hardware capability snapshot (`capabilities.get`).
pub fn capabilities(acpi: &AcpiController) -> JsonValue {
    let bat = battery::read_info();
    let (product_name, is_gigabyte_laptop) = detect_dmi_identity(bat.present);
    let acpi_caps = acpi.capabilities();
    let acpi_available = acpi.available();
    let acpi_sysfs_available = acpi.base_path().is_dir();
    let acpi_driver_loaded = acpi_caps.backend == "module";
    let acpi_driver_missing = is_gigabyte_laptop && !acpi_available;

    let discovered = discover_profiles_for(acpi);
    let has_power_profiles = acpi_available && discovered.len() >= 2;
    let acpi_profiles_json: Vec<JsonValue> = discovered
        .iter()
        .map(|p| {
            JsonValue::obj(vec![
                ("id", JsonValue::Int(p.id)),
                ("name", JsonValue::Str(p.name.clone())),
                ("label", JsonValue::Str(p.name.clone())),
                ("description", JsonValue::Str(p.description.clone())),
            ])
        })
        .collect();

    let hid_list = scan_gigabyte_hidraws_in(Path::new(SYS_HIDRAW), Path::new("/dev"));
    let has_lamparray = hid_list.iter().any(|d| d.has_lamparray_reports)
        || hid::find_keyboard().is_some();
    let has_rgb = !hid_list.is_empty() || has_lamparray;
    let keyboard_name = hid_list.first().map(|d| d.name.clone());
    let keyboard_vid_pid = hid_list.first().map(|d| {
        JsonValue::Array(vec![
            JsonValue::Int(d.vid as i64),
            JsonValue::Int(d.pid as i64),
        ])
    });

    let hid_devices_json: Vec<JsonValue> = hid_list
        .iter()
        .map(|d| {
            JsonValue::obj(vec![
                ("node", JsonValue::Str(d.node.clone())),
                ("vid", JsonValue::Str(format!("0x{:04x}", d.vid))),
                ("pid", JsonValue::Str(format!("0x{:04x}", d.pid))),
                ("name", JsonValue::Str(d.name.clone())),
                ("driver", opt_str(d.driver.clone())),
                ("interface", opt_i64(d.interface)),
                ("lamparray", JsonValue::Bool(d.has_lamparray_reports)),
            ])
        })
        .collect();

    let gpu = crate::world::gpu_info();
    let has_dgpu = gpu.present;
    let gpu_name = if has_dgpu {
        let vendor = if gpu.vendor.is_empty() {
            "DISCRETE".to_string()
        } else {
            gpu.vendor.to_ascii_uppercase()
        };
        format!("{vendor} GPU")
    } else {
        "Integrated Only".to_string()
    };
    let dgpu_gate_supported =
        has_dgpu && (Path::new(GATE_HELPER).exists() || world::gate_state_path().exists());
    let has_usbc_pd = has_usbc_pd_hardware(acpi.base_path());
    let has_ctgp_ctrl = acpi.base_path().join("gpu_ctgp_offset_w").exists();
    let cpu_ppt_supported = ["cpu_stapm_w", "cpu_slow_ppt_w", "cpu_fast_ppt_w"]
        .iter()
        .all(|name| acpi.base_path().join(name).exists());
    let cpu_ppt_max_w = discovered_cpu_ppt_max_w(acpi.base_path()).unwrap_or(80);
    let cpu_topo = crate::cpu_topology::discover();
    let has_nvml = has_dgpu
        && gpu.vendor == "nvidia"
        && (Path::new(NVML_HELPER).exists() || nvml_library_present());

    JsonValue::obj(vec![
        ("product_name", JsonValue::Str(product_name)),
        ("is_gigabyte_laptop", JsonValue::Bool(is_gigabyte_laptop)),
        ("has_acpi", JsonValue::Bool(acpi_available)),
        ("acpi_backend", JsonValue::Str(acpi_caps.backend.to_string())),
        ("acpi_sysfs_available", JsonValue::Bool(acpi_sysfs_available)),
        ("acpi_driver_loaded", JsonValue::Bool(acpi_driver_loaded)),
        ("acpi_driver_missing", JsonValue::Bool(acpi_driver_missing)),
        ("acpi_profiles", JsonValue::Array(acpi_profiles_json)),
        ("has_power_profiles", JsonValue::Bool(has_power_profiles)),
        ("has_temperature", JsonValue::Bool(acpi_caps.has_temperature)),
        ("has_fan_rpm", JsonValue::Bool(acpi_caps.has_fan_rpm)),
        ("fan_count", JsonValue::Int(acpi_caps.fan_count)),
        ("has_rgb", JsonValue::Bool(has_rgb)),
        ("has_lamparray", JsonValue::Bool(has_lamparray)),
        ("keyboard_detected", JsonValue::Bool(!hid_list.is_empty())),
        ("keyboard_name", opt_str(keyboard_name)),
        (
            "keyboard_vid_pid",
            keyboard_vid_pid.unwrap_or(JsonValue::Null),
        ),
        ("hid_devices", JsonValue::Array(hid_devices_json)),
        ("battery_present", JsonValue::Bool(bat.present)),
        (
            "battery_name",
            JsonValue::Str(if bat.present { bat.name } else { "None".to_string() }),
        ),
        (
            "has_battery_limit",
            JsonValue::Bool(battery::charge_limit_supported()),
        ),
        ("has_dgpu", JsonValue::Bool(has_dgpu)),
        ("gpu_vendor", JsonValue::Str(gpu.vendor)),
        ("gpu_name", JsonValue::Str(gpu_name)),
        ("dgpu_gate_supported", JsonValue::Bool(dgpu_gate_supported)),
        ("has_usbc_pd", JsonValue::Bool(has_usbc_pd)),
        ("has_ctgp_ctrl", JsonValue::Bool(has_ctgp_ctrl)),
        ("has_nvml", JsonValue::Bool(has_nvml)),
        ("cpu_ppt_supported", JsonValue::Bool(cpu_ppt_supported)),
        ("cpu_ppt_min_w", JsonValue::Int(5)),
        ("cpu_ppt_max_w", JsonValue::Int(cpu_ppt_max_w)),
        (
            "hybrid_cpu_supported",
            JsonValue::Bool(cpu_topo.hybrid_supported),
        ),
        ("hybrid_cpu_label", JsonValue::Str(cpu_topo.label)),
        ("efficiency_cpus", JsonValue::Str(cpu_topo.efficiency_cpus)),
    ])
}

/// Discover the maximum CPU PPT wattage across firmware profiles in `wmbd_aml`,
/// clamped to `[15, 120]`. Returns `None` if no AML limits are found.
fn discovered_cpu_ppt_max_w(acpi_base: &Path) -> Option<i64> {
    let raw = fs::read(acpi_base.join("wmbd_aml")).ok()?;
    let parsed = parse_wmbd_aml(&raw);
    let mut max_w: Option<i64> = None;
    for (_, prof) in parsed {
        for cand in [prof.ecpt_30_w, prof.ecpt_32_w, prof.ecpt_34_w]
            .into_iter()
            .flatten()
        {
            if (5..=120).contains(&cand) {
                max_w = Some(max_w.map_or(cand, |m| m.max(cand)));
            }
        }
    }
    max_w.map(|w| w.clamp(15, 120))
}

// ────────────────────────────────────────────── 2. power_limits ──

#[derive(Default, Clone, Debug)]
struct RawProfileAml {
    atpp_raw: Option<i64>,
    acbt_raw: Option<i64>,
    amat_raw: Option<i64>,
    dbac_raw: Option<i64>,
    ecpt_30_w: Option<i64>,
    ecpt_32_w: Option<i64>,
    ecpt_34_w: Option<i64>,
}

#[derive(Default, Clone, Debug)]
struct ValidatedLimits {
    combined_w: Option<i64>,
    cpu_shared_w: Option<i64>,
    cpu_sustained_w: Option<i64>,
    cpu_burst_w: Option<i64>,
    gpu_fixed_w: Option<i64>,
    gpu_boost_w: Option<i64>,
}

fn decode_aml_int(buf: &[u8]) -> Option<(i64, usize)> {
    match *buf.first()? {
        0x00 => Some((0, 1)),
        0x01 => Some((1, 1)),
        0x0a => Some((*buf.get(1)? as i64, 2)),
        0x0b => {
            let lo = *buf.get(1)? as i64;
            let hi = *buf.get(2)? as i64;
            Some((lo | (hi << 8), 3))
        }
        _ => None,
    }
}

fn find_mode_marker(buf: &[u8], start: usize, mode_id: i64) -> Option<(usize, usize)> {
    let mut i = start;
    while i + 2 < buf.len() {
        if buf[i] == 0x93 && (0x60..=0x6e).contains(&buf[i + 1]) {
            let rest = &buf[i + 2..];
            match mode_id {
                0 => {
                    if rest.starts_with(&[0x00]) {
                        return Some((i, i + 3));
                    }
                    if rest.starts_with(&[0x0a, 0x00]) {
                        return Some((i, i + 4));
                    }
                }
                1 => {
                    if rest.starts_with(&[0x01]) {
                        return Some((i, i + 3));
                    }
                    if rest.starts_with(&[0x0a, 0x01]) {
                        return Some((i, i + 4));
                    }
                }
                2 if rest.starts_with(&[0x0a, 0x02]) => return Some((i, i + 4)),
                3 if rest.starts_with(&[0x0a, 0x03]) => return Some((i, i + 4)),
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn parse_mode_slice(slice: &[u8]) -> RawProfileAml {
    let mut raw = RawProfileAml::default();

    // Scan StoreOp (0x70) <int> <0..24 name bytes> "NPCF" ("ATPP"|"ACBT"|"AMAT"|"DBAC").
    let mut i = 0;
    while i < slice.len() {
        if slice[i] == 0x70 {
            if let Some((val, consumed)) = decode_aml_int(&slice[i + 1..]) {
                let name_start = i + 1 + consumed;
                let window_end = (name_start + 32).min(slice.len());
                let window = &slice[name_start..window_end];
                if let Some(pos) = window.windows(4).position(|w| w == b"NPCF") {
                    if pos <= 24 && name_start + pos + 8 <= slice.len() {
                        let field = &slice[name_start + pos + 4..name_start + pos + 8];
                        match field {
                            b"ATPP" if raw.atpp_raw.is_none() => raw.atpp_raw = Some(val),
                            b"ACBT" if raw.acbt_raw.is_none() => raw.acbt_raw = Some(val),
                            b"AMAT" if raw.amat_raw.is_none() => raw.amat_raw = Some(val),
                            b"DBAC" if raw.dbac_raw.is_none() => raw.dbac_raw = Some(val),
                            _ => {}
                        }
                    }
                }
            }
        }
        i += 1;
    }

    // Locate AC branch (ACST == 1) and stop before ElseOp (0xA1).
    let ac_body = if let Some(pos) = slice.windows(5).position(|w| {
        &w[..4] == b"ACST" && (w[4] == 0x01 || w[4] == 0x0a)
    }) {
        let after = if slice.get(pos + 4) == Some(&0x0a) && slice.get(pos + 5) == Some(&0x01) {
            &slice[pos + 6..]
        } else {
            &slice[pos + 5..]
        };
        if let Some(else_pos) = after.iter().position(|b| *b == 0xa1) {
            &after[..else_pos]
        } else {
            after
        }
    } else {
        slice
    };

    // Scan ECPT 0x0A <reg: 0x30|0x32|0x34> <int>.
    let mut j = 0;
    while j + 6 < ac_body.len() {
        if &ac_body[j..j + 5] == b"ECPT\x0a" {
            let reg = ac_body[j + 5];
            if matches!(reg, 0x30 | 0x32 | 0x34) {
                if let Some((val, _)) = decode_aml_int(&ac_body[j + 6..]) {
                    match reg {
                        0x30 => raw.ecpt_30_w = Some(val),
                        0x32 => raw.ecpt_32_w = Some(val),
                        0x34 => raw.ecpt_34_w = Some(val),
                        _ => {}
                    }
                }
            }
        }
        j += 1;
    }

    raw
}

fn parse_wmbd_aml(aml: &[u8]) -> Vec<(i64, RawProfileAml)> {
    let Some(ed_idx) = aml.windows(2).position(|w| w == [0x0a, 0xed]) else {
        return Vec::new();
    };
    let buf = &aml[ed_idx..];
    let mut positions: Vec<(i64, usize)> = Vec::new();
    let mut cursor = 0;
    for mode_id in 0..=3 {
        if let Some((start, end)) = find_mode_marker(buf, cursor, mode_id) {
            positions.push((mode_id, start));
            cursor = end;
        }
    }
    let mut out = Vec::new();
    for (idx, &(mode_id, start)) in positions.iter().enumerate() {
        let end = positions
            .get(idx + 1)
            .map(|&(_, next_start)| next_start)
            .unwrap_or_else(|| (start + 600).min(buf.len()));
        out.push((mode_id, parse_mode_slice(&buf[start..end])));
    }
    out
}

fn validate_aml_limits(
    raw_list: &[(i64, RawProfileAml)],
    default_tgp_w: Option<i64>,
    max_constraint_w: Option<i64>,
) -> Vec<(i64, ValidatedLimits)> {
    let valid_tgp = in_range(default_tgp_w, 25, 175);
    let valid_max = in_range(max_constraint_w, 30, 220);

    let mut stage1: Vec<(i64, ValidatedLimits)> = raw_list
        .iter()
        .map(|(pid, raw)| {
            let mut cpu_shared = raw
                .atpp_raw
                .filter(|&v| v > 0 && v % 8 == 0)
                .and_then(|v| in_range(Some(v / 8), 10, 95));
            if cpu_shared.is_none() {
                cpu_shared = in_range(raw.ecpt_30_w, 10, 95);
            }

            let mut cpu_sustained = in_range(raw.ecpt_32_w, 15, 140);
            if let (Some(sust), Some(shared)) = (cpu_sustained, cpu_shared) {
                if sust < shared {
                    cpu_sustained = None;
                }
            }

            let mut cpu_burst = in_range(raw.ecpt_34_w, 15, 180);
            if let (Some(burst), Some(sust)) = (cpu_burst, cpu_sustained) {
                if burst < sust {
                    cpu_burst = None;
                }
            }

            let gpu_fixed = match (valid_tgp, raw.acbt_raw) {
                (Some(tgp), Some(acbt)) if acbt >= 0 && acbt % 8 == 0 => {
                    let acbt_w = acbt / 8;
                    if (0..=60).contains(&acbt_w) {
                        in_range(Some(tgp + acbt_w), 25, 185)
                    } else {
                        None
                    }
                }
                _ => None,
            };

            let gpu_boost = if let Some(fixed) = gpu_fixed {
                if raw.dbac_raw == Some(1) || raw.acbt_raw == Some(0) {
                    Some(fixed)
                } else if let Some(amat) = raw.amat_raw.filter(|&v| v >= 0 && v % 8 == 0) {
                    let amat_w = amat / 8;
                    if (0..=35).contains(&amat_w) {
                        let mut cand = fixed + amat_w;
                        if let Some(m) = valid_max {
                            cand = cand.min(m);
                        }
                        if cand >= fixed && cand <= 220 {
                            Some(cand)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let combined = match (cpu_shared, gpu_fixed) {
                (Some(c), Some(g)) => in_range(Some(c + g), 45, 260),
                _ => None,
            };

            (
                *pid,
                ValidatedLimits {
                    combined_w: combined,
                    cpu_shared_w: cpu_shared,
                    cpu_sustained_w: cpu_sustained,
                    cpu_burst_w: cpu_burst,
                    gpu_fixed_w: gpu_fixed,
                    gpu_boost_w: gpu_boost,
                },
            )
        })
        .collect();

    // Tier 2: cross-profile monotonicity + VBIOS max constraint check.
    let get = |id: i64| stage1.iter().find(|(p, _)| *p == id).map(|(_, l)| l);
    let mut invalidate_gpu = false;
    let mut invalidate_cpu = false;
    let g0 = get(0).and_then(|l| l.gpu_fixed_w);
    let g1 = get(1).and_then(|l| l.gpu_fixed_w);
    let g2 = get(2).and_then(|l| l.gpu_fixed_w);
    if matches!((g0, g1), (Some(a), Some(b)) if a > b)
        || matches!((g1, g2), (Some(a), Some(b)) if a > b)
        || matches!((g0, g2), (Some(a), Some(b)) if a > b)
    {
        invalidate_gpu = true;
    }
    let c0 = get(0).and_then(|l| l.combined_w);
    let c1 = get(1).and_then(|l| l.combined_w);
    let c2 = get(2).and_then(|l| l.combined_w);
    if matches!((c0, c1), (Some(a), Some(b)) if a > b)
        || matches!((c1, c2), (Some(a), Some(b)) if a > b)
    {
        invalidate_gpu = true;
    }
    let s0 = get(0).and_then(|l| l.cpu_sustained_w);
    let s2 = get(2).and_then(|l| l.cpu_sustained_w);
    if matches!((s0, s2), (Some(a), Some(b)) if a > b) {
        invalidate_cpu = true;
    }
    if let Some(m) = valid_max {
        if stage1
            .iter()
            .any(|(_, l)| l.gpu_fixed_w.map(|g| g > m).unwrap_or(false))
        {
            invalidate_gpu = true;
        }
    }

    if invalidate_gpu || invalidate_cpu {
        for (_, lim) in &mut stage1 {
            if invalidate_gpu {
                lim.gpu_fixed_w = None;
                lim.gpu_boost_w = None;
                lim.combined_w = None;
            }
            if invalidate_cpu {
                lim.cpu_sustained_w = None;
                lim.cpu_burst_w = None;
            }
        }
    }

    stage1
}

fn read_cached_gpu_caps() -> (Option<i64>, Option<i64>) {
    let path = world::config_dir().join("gpu_power_caps.json");
    let Some(cfg) = world::read_json(&path) else {
        return (None, None);
    };
    let default_tgp = in_range(cfg.get_i64("default_tgp_w"), 25, 175);
    let max_constraint = in_range(cfg.get_i64("max_constraint_w"), 30, 220);
    (default_tgp, max_constraint)
}

fn read_intel_rapl_limits(rapl_dir: &Path) -> (Option<i64>, Option<i64>) {
    if !rapl_dir.is_dir() {
        return (None, None);
    }
    let read_w = |name: &str| -> Option<i64> {
        let uw = read_int(&rapl_dir.join(name))?;
        Some(((uw as f64) / 1_000_000.0).round() as i64)
    };
    let pl1 = in_range(read_w("constraint_0_power_limit_uw"), 15, 140);
    let mut pl2 = in_range(read_w("constraint_1_power_limit_uw"), 15, 180);
    if let (Some(a), Some(b)) = (pl1, pl2) {
        if b < a {
            pl2 = None;
        }
    }
    (pl1, pl2)
}

/// Discovered ACPI profiles and CPU/GPU power limits (`power_limits.get`).
pub fn power_limits(acpi: &AcpiController) -> JsonValue {
    let base = acpi.base_path();
    let active_profile = acpi.get_profile();
    let bat = battery::read_info();
    let on_battery = bat.present && !bat.ac_online;

    let discovered = discover_profiles_for(acpi);
    let (default_tgp_w, max_constraint_w) = read_cached_gpu_caps();

    let mut raw_aml = fs::read(base.join("wmbd_aml"))
        .map(|b| parse_wmbd_aml(&b))
        .unwrap_or_default();

    // Fall back to live NPCF sysfs attributes for the active profile when wmbd_aml is absent.
    if raw_aml.is_empty() {
        if let Some(pid) = active_profile {
            let atpp = read_int(&base.join("npcf_atpp"));
            let acbt = read_int(&base.join("npcf_acbt"));
            let amat = read_int(&base.join("npcf_amat"));
            let dbac = read_int(&base.join("npcf_dbac"));
            if atpp.is_some() || acbt.is_some() || amat.is_some() || dbac.is_some() {
                raw_aml.push((
                    pid,
                    RawProfileAml {
                        atpp_raw: atpp,
                        acbt_raw: acbt,
                        amat_raw: amat,
                        dbac_raw: dbac,
                        ..RawProfileAml::default()
                    },
                ));
            }
        }
    }

    let mut validated = validate_aml_limits(&raw_aml, default_tgp_w, max_constraint_w);
    let (rapl_pl1, rapl_pl2) = read_intel_rapl_limits(Path::new(INTEL_RAPL_SYSFS));

    // Intel RAPL fallback for active profile if AML lacked standalone CPU limits.
    if let Some(pid) = active_profile {
        if let Some((_, cur)) = validated.iter_mut().find(|(p, _)| *p == pid) {
            if cur.cpu_sustained_w.is_none()
                && cur.cpu_burst_w.is_none()
                && (rapl_pl1.is_some() || rapl_pl2.is_some())
                && (cur.cpu_shared_w.is_none()
                    || matches!((rapl_pl1, cur.cpu_shared_w), (Some(p1), Some(sh)) if p1 >= sh))
            {
                cur.cpu_sustained_w = rapl_pl1;
                cur.cpu_burst_w = rapl_pl2;
            }
        }
    }

    let profiles_json: Vec<JsonValue> = discovered
        .iter()
        .map(|p| {
            let lim = validated
                .iter()
                .find(|(id, _)| *id == p.id)
                .map(|(_, l)| l)
                .cloned()
                .unwrap_or_default();
            JsonValue::obj(vec![
                ("id", JsonValue::Int(p.id)),
                ("name", JsonValue::Str(p.name.clone())),
                ("label", JsonValue::Str(p.name.clone())),
                ("description", JsonValue::Str(p.description.clone())),
                ("supported", JsonValue::Bool(acpi.available())),
                ("combined_w", opt_i64(lim.combined_w)),
                ("cpu_shared_w", opt_i64(lim.cpu_shared_w)),
                ("cpu_sustained_w", opt_i64(lim.cpu_sustained_w)),
                ("cpu_burst_w", opt_i64(lim.cpu_burst_w)),
                ("gpu_fixed_w", opt_i64(lim.gpu_fixed_w)),
                ("gpu_boost_w", opt_i64(lim.gpu_boost_w)),
            ])
        })
        .collect();

    let cpu_stapm_w = read_int(&base.join("cpu_stapm_w"));
    let cpu_slow_ppt_w = read_int(&base.join("cpu_slow_ppt_w"));
    let cpu_fast_ppt_w = read_int(&base.join("cpu_fast_ppt_w"));
    let cpu_ppt = JsonValue::obj(vec![
        ("stapm_w", opt_i64(cpu_stapm_w)),
        ("slow_ppt_w", opt_i64(cpu_slow_ppt_w)),
        ("fast_ppt_w", opt_i64(cpu_fast_ppt_w)),
        ("rapl_pl1_w", opt_i64(rapl_pl1)),
        ("rapl_pl2_w", opt_i64(rapl_pl2)),
    ]);

    let ctgp_ctrl = base.join("gpu_ctgp_offset_w").exists();
    let ctgp_offset = read_int(&base.join("gpu_ctgp_offset_w"));
    let gpu_ctgp = JsonValue::obj(vec![
        ("offset_w", opt_i64(ctgp_offset)),
        ("default_tgp_w", opt_i64(default_tgp_w)),
        ("max_constraint_w", opt_i64(max_constraint_w)),
        ("ctrl_supported", JsonValue::Bool(ctgp_ctrl)),
    ]);

    let dyn_boost_sysfs = read_int(&base.join("gpu_dynamic_boost"));
    let npcf_dbac = read_int(&base.join("npcf_dbac"));
    let dynamic_boost_supported =
        base.join("gpu_dynamic_boost").exists() || npcf_dbac.is_some();
    let dynamic_boost_active = match dyn_boost_sysfs {
        Some(v) => v != 0,
        None => npcf_dbac == Some(0),
    };
    let gpu_dynamic_boost = JsonValue::obj(vec![
        ("supported", JsonValue::Bool(dynamic_boost_supported)),
        ("active", JsonValue::Bool(dynamic_boost_active)),
        ("sysfs_value", opt_i64(dyn_boost_sysfs)),
    ]);

    let source = if !raw_aml.is_empty() {
        if default_tgp_w.is_some() {
            "acpi+nvml"
        } else {
            "acpi-only"
        }
    } else if rapl_pl1.is_some() || rapl_pl2.is_some() {
        "rapl-only"
    } else {
        "none"
    };

    JsonValue::obj(vec![
        ("profiles", JsonValue::Array(profiles_json)),
        ("active_profile", opt_i64(active_profile)),
        ("on_battery", JsonValue::Bool(on_battery)),
        ("cpu_ppt", cpu_ppt),
        ("gpu_ctgp", gpu_ctgp),
        ("gpu_dynamic_boost", gpu_dynamic_boost),
        (
            "dynamic_boost_supported",
            JsonValue::Bool(dynamic_boost_supported),
        ),
        ("dynamic_boost_active", JsonValue::Bool(dynamic_boost_active)),
        ("source", JsonValue::Str(source.to_string())),
    ])
}

// ──────────────────────────────────────── 3. system_power_status ──

/// External power managers, conflict detection, and active PPD/platform profile (`system_power.status`).
pub fn system_power_status() -> JsonValue {
    const SERVICES: [&str; 5] = [
        "tlp.service",
        "tlp-pd.service",
        "power-profiles-daemon.service",
        "tuned.service",
        "auto-cpufreq.service",
    ];
    let mut managers = ppd::systemd_units_active(&SERVICES);

    let tlp_active = managers.iter().any(|s| s == "tlp.service" || s == "tlp-pd.service");
    let ppd_active = managers.iter().any(|s| {
        s == "power-profiles-daemon.service" || s == "tlp-pd.service" || s == "tuned.service"
    }) || ppd::ppd_bus_active();
    let auto_cpufreq_active = managers.iter().any(|s| s == "auto-cpufreq.service");

    let mut conflicts: Vec<JsonValue> = Vec::new();
    let mut tlp_auto_switch = false;

    if tlp_active {
        let tlp_cfg = ppd::read_tlp_effective_config();
        let get_tlp = |key: &str, default: &str| -> String {
            tlp_cfg
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| default.to_string())
        };
        let auto_sw = get_tlp("TLP_AUTO_SWITCH", "2");
        let ac_p = get_tlp("PLATFORM_PROFILE_ON_AC", "performance");
        let bat_p = get_tlp("PLATFORM_PROFILE_ON_BAT", "balanced");
        if auto_sw != "0" {
            tlp_auto_switch = true;
            conflicts.push(JsonValue::obj(vec![
                ("id", JsonValue::Str("tlp".into())),
                ("name", JsonValue::Str("TLP".into())),
                ("scope", JsonValue::Str("system".into())),
                (
                    "detail",
                    JsonValue::Str(format!(
                        "TLP_AUTO_SWITCH={auto_sw} (AC→{ac_p}, Battery→{bat_p})"
                    )),
                ),
            ]));
        }
    }

    let pd_profiles = ppd::read_powerdevil_ac_profiles();
    let powerdevil_active = !pd_profiles.is_empty();
    if powerdevil_active {
        managers.push("powerdevil".to_string());
        let detail = pd_profiles
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        conflicts.push(JsonValue::obj(vec![
            ("id", JsonValue::Str("powerdevil".into())),
            ("name", JsonValue::Str("KDE PowerDevil".into())),
            ("scope", JsonValue::Str("user".into())),
            ("detail", JsonValue::Str(detail)),
        ]));
    }

    if auto_cpufreq_active {
        conflicts.push(JsonValue::obj(vec![
            ("id", JsonValue::Str("auto_cpufreq".into())),
            ("name", JsonValue::Str("auto-cpufreq".into())),
            ("scope", JsonValue::Str("system".into())),
            (
                "detail",
                JsonValue::Str("auto-cpufreq.service is active".into()),
            ),
        ]));
    }

    let has_external_ac_switching = !conflicts.is_empty();
    let recommended_mode = if has_external_ac_switching {
        "follow_system"
    } else {
        "switch"
    };
    let active_ppd_profile = ppd::active_profile();
    let platform_profile = ppd::platform_profile();
    let tlp_handoff_installed = Path::new(TLP_HANDOFF_PATH).exists();
    let has_user_backup = world::config_dir()
        .join("power_handoff_backup.json")
        .exists();

    JsonValue::obj(vec![
        ("ppd_active", JsonValue::Bool(ppd_active)),
        ("tlp_active", JsonValue::Bool(tlp_active)),
        ("tlp_auto_switch", JsonValue::Bool(tlp_auto_switch)),
        ("powerdevil_active", JsonValue::Bool(powerdevil_active)),
        ("auto_cpufreq_active", JsonValue::Bool(auto_cpufreq_active)),
        ("conflicts", JsonValue::Array(conflicts)),
        ("active_ppd_profile", opt_str(active_ppd_profile)),
        ("platform_profile", opt_str(platform_profile)),
        (
            "managers",
            JsonValue::Array(managers.into_iter().map(JsonValue::Str).collect()),
        ),
        (
            "has_external_ac_switching",
            JsonValue::Bool(has_external_ac_switching),
        ),
        ("recommended_mode", JsonValue::Str(recommended_mode.into())),
        (
            "tlp_handoff_installed",
            JsonValue::Bool(tlp_handoff_installed),
        ),
        ("has_user_backup", JsonValue::Bool(has_user_backup)),
    ])
}

// ──────────────────────────────────────── 4. lamparray_diagnose ──

/// HID LampArray diagnostic summary (`lamparray.diagnose`).
pub fn lamparray_diagnose() -> JsonValue {
    lamparray_diagnose_in(Path::new(SYS_HIDRAW), Path::new("/dev"))
}

fn lamparray_diagnose_in(sys_hidraw: &Path, dev_dir: &Path) -> JsonValue {
    let devices = scan_gigabyte_hidraws_in(sys_hidraw, dev_dir);
    let devices_json: Vec<JsonValue> = devices
        .iter()
        .map(|d| {
            JsonValue::obj(vec![
                ("node", JsonValue::Str(d.node.clone())),
                ("vid", JsonValue::Str(format!("0x{:04x}", d.vid))),
                ("pid", JsonValue::Str(format!("0x{:04x}", d.pid))),
                ("name", JsonValue::Str(d.name.clone())),
                ("driver", opt_str(d.driver.clone())),
                ("interface", opt_i64(d.interface)),
                (
                    "has_lamparray_usage",
                    JsonValue::Bool(d.has_lamparray_usage),
                ),
                (
                    "has_lamparray_reports",
                    JsonValue::Bool(d.has_lamparray_reports),
                ),
                ("readable", JsonValue::Bool(d.readable)),
                ("writable", JsonValue::Bool(d.writable)),
            ])
        })
        .collect();

    if devices.is_empty() {
        return JsonValue::obj(vec![
            ("status", JsonValue::Str("not_detected".into())),
            ("node", JsonValue::Null),
            ("interface", JsonValue::Null),
            ("vid", JsonValue::Null),
            ("pid", JsonValue::Null),
            ("name", JsonValue::Null),
            ("driver", JsonValue::Null),
            ("readable", JsonValue::Bool(false)),
            ("writable", JsonValue::Bool(false)),
            ("lamp_count", JsonValue::Null),
            (
                "reason",
                JsonValue::Str("No Gigabyte HID keyboard found under /sys/class/hidraw.".into()),
            ),
            ("devices", JsonValue::Array(devices_json)),
        ]);
    }

    let mut layout_mismatch: Option<&HidrawInfo> = None;

    for dev in &devices {
        if !dev.has_lamparray_usage {
            continue;
        }
        if !dev.has_lamparray_reports {
            if layout_mismatch.is_none() {
                layout_mismatch = Some(dev);
            }
            continue;
        }

        // Check O_RDWR open permission first.
        match OpenOptions::new().read(true).write(true).open(&dev.node) {
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                return JsonValue::obj(vec![
                    ("status", JsonValue::Str("permission_denied".into())),
                    ("node", JsonValue::Str(dev.node.clone())),
                    ("interface", opt_i64(dev.interface)),
                    ("vid", JsonValue::Str(format!("0x{:04x}", dev.vid))),
                    ("pid", JsonValue::Str(format!("0x{:04x}", dev.pid))),
                    ("name", JsonValue::Str(dev.name.clone())),
                    ("driver", opt_str(dev.driver.clone())),
                    ("readable", JsonValue::Bool(dev.readable)),
                    ("writable", JsonValue::Bool(dev.writable)),
                    ("lamp_count", JsonValue::Null),
                    (
                        "reason",
                        JsonValue::Str(format!(
                            "HID LampArray found on {} (iface {:?}), but access was denied — run 'gigamate doctor'.",
                            dev.node, dev.interface
                        )),
                    ),
                    ("devices", JsonValue::Array(devices_json)),
                ]);
            }
            Err(err) => {
                return JsonValue::obj(vec![
                    ("status", JsonValue::Str("error".into())),
                    ("node", JsonValue::Str(dev.node.clone())),
                    ("interface", opt_i64(dev.interface)),
                    ("vid", JsonValue::Str(format!("0x{:04x}", dev.vid))),
                    ("pid", JsonValue::Str(format!("0x{:04x}", dev.pid))),
                    ("name", JsonValue::Str(dev.name.clone())),
                    ("driver", opt_str(dev.driver.clone())),
                    ("readable", JsonValue::Bool(dev.readable)),
                    ("writable", JsonValue::Bool(dev.writable)),
                    ("lamp_count", JsonValue::Null),
                    ("reason", JsonValue::Str(err.to_string())),
                    ("devices", JsonValue::Array(devices_json)),
                ]);
            }
            Ok(_file) => {
                let kbd = hid::Keyboard {
                    path: dev.node.clone(),
                };
                if let Some(count) = kbd.lamp_count() {
                    let plural = if count == 1 { "" } else { "s" };
                    return JsonValue::obj(vec![
                        ("status", JsonValue::Str("supported".into())),
                        ("node", JsonValue::Str(dev.node.clone())),
                        ("interface", opt_i64(dev.interface)),
                        ("vid", JsonValue::Str(format!("0x{:04x}", dev.vid))),
                        ("pid", JsonValue::Str(format!("0x{:04x}", dev.pid))),
                        ("name", JsonValue::Str(dev.name.clone())),
                        ("driver", opt_str(dev.driver.clone())),
                        ("readable", JsonValue::Bool(true)),
                        ("writable", JsonValue::Bool(true)),
                        ("lamp_count", JsonValue::Int(count as i64)),
                        (
                            "reason",
                            JsonValue::Str(format!(
                                "24-bit HID LampArray active on {} (iface {:?}, {} lamp{}).",
                                dev.node, dev.interface, count, plural
                            )),
                        ),
                        ("devices", JsonValue::Array(devices_json)),
                    ]);
                }
                return JsonValue::obj(vec![
                    ("status", JsonValue::Str("error".into())),
                    ("node", JsonValue::Str(dev.node.clone())),
                    ("interface", opt_i64(dev.interface)),
                    ("vid", JsonValue::Str(format!("0x{:04x}", dev.vid))),
                    ("pid", JsonValue::Str(format!("0x{:04x}", dev.pid))),
                    ("name", JsonValue::Str(dev.name.clone())),
                    ("driver", opt_str(dev.driver.clone())),
                    ("readable", JsonValue::Bool(true)),
                    ("writable", JsonValue::Bool(true)),
                    ("lamp_count", JsonValue::Null),
                    (
                        "reason",
                        JsonValue::Str(format!(
                            "Opened {} but HID LampArray attributes query returned 0 lamps.",
                            dev.node
                        )),
                    ),
                    ("devices", JsonValue::Array(devices_json)),
                ]);
            }
        }
    }

    if let Some(dev) = layout_mismatch {
        return JsonValue::obj(vec![
            ("status", JsonValue::Str("layout_mismatch".into())),
            ("node", JsonValue::Str(dev.node.clone())),
            ("interface", opt_i64(dev.interface)),
            ("vid", JsonValue::Str(format!("0x{:04x}", dev.vid))),
            ("pid", JsonValue::Str(format!("0x{:04x}", dev.pid))),
            ("name", JsonValue::Str(dev.name.clone())),
            ("driver", opt_str(dev.driver.clone())),
            ("readable", JsonValue::Bool(dev.readable)),
            ("writable", JsonValue::Bool(dev.writable)),
            ("lamp_count", JsonValue::Null),
            (
                "reason",
                JsonValue::Str(format!(
                    "HID LampArray usage page found on {}, but report IDs 1/5/6 are missing.",
                    dev.node
                )),
            ),
            ("devices", JsonValue::Array(devices_json)),
        ]);
    }

    let first = &devices[0];
    JsonValue::obj(vec![
        ("status", JsonValue::Str("not_supported".into())),
        ("node", JsonValue::Str(first.node.clone())),
        ("interface", opt_i64(first.interface)),
        ("vid", JsonValue::Str(format!("0x{:04x}", first.vid))),
        ("pid", JsonValue::Str(format!("0x{:04x}", first.pid))),
        ("name", JsonValue::Str(first.name.clone())),
        ("driver", opt_str(first.driver.clone())),
        ("readable", JsonValue::Bool(first.readable)),
        ("writable", JsonValue::Bool(first.writable)),
        ("lamp_count", JsonValue::Null),
        (
            "reason",
            JsonValue::Str(
                "Gigabyte HID keyboard detected, but it does not expose HID LampArray (usage page 0x59)."
                    .into(),
            ),
        ),
        ("devices", JsonValue::Array(devices_json)),
    ])
}

// ────────────────────────────────────────────── 5. doctor_run ──

fn make_check(
    id: &str,
    name: &str,
    status: &str,
    detail: impl Into<String>,
    fix_hint: Option<&str>,
) -> JsonValue {
    JsonValue::obj(vec![
        ("id", JsonValue::Str(id.to_string())),
        ("name", JsonValue::Str(name.to_string())),
        ("status", JsonValue::Str(status.to_string())),
        ("detail", JsonValue::Str(detail.into())),
        (
            "fix_hint",
            fix_hint
                .map(|s| JsonValue::Str(s.to_string()))
                .unwrap_or(JsonValue::Null),
        ),
    ])
}

/// Structured system health checks (`doctor.run`).
pub fn doctor_run(acpi: &AcpiController, cfg: &JsonValue) -> JsonValue {
    let mut checks: Vec<JsonValue> = Vec::new();
    let bat = battery::read_info();
    let (_product, is_gigabyte_laptop) = detect_dmi_identity(bat.present);

    // 1. DKMS gigamate_acpi
    let mod_loaded = Path::new(MODULE_SYSFS).is_dir();
    let acpi_caps = acpi.capabilities();
    if mod_loaded && acpi.available() && acpi_caps.backend == "module" {
        checks.push(make_check(
            "dkms_module",
            "DKMS gigamate_acpi",
            "ok",
            "gigamate_acpi kernel module is loaded and responding via sysfs.",
            None,
        ));
    } else if acpi.available() && acpi_caps.backend == "acpi_call" {
        checks.push(make_check(
            "dkms_module",
            "DKMS gigamate_acpi",
            "warn",
            "Using fallback acpi_call backend instead of gigamate_acpi kernel module.",
            Some("Install or rebuild the gigamate-dkms kernel module and reboot."),
        ));
    } else if mod_loaded {
        checks.push(make_check(
            "dkms_module",
            "DKMS gigamate_acpi",
            "warn",
            "gigamate_acpi module is loaded, but no sensors or profiles answered.",
            Some("Check dmesg for gigamate_acpi errors."),
        ));
    } else if is_gigabyte_laptop {
        checks.push(make_check(
            "dkms_module",
            "DKMS gigamate_acpi",
            "fail",
            "gigamate_acpi kernel module is not loaded on this Gigabyte laptop.",
            Some("Run 'gigamate repair' or reinstall gigamate-dkms."),
        ));
    } else {
        checks.push(make_check(
            "dkms_module",
            "DKMS gigamate_acpi",
            "warn",
            "gigamate_acpi kernel module is not loaded (non-Gigabyte or undetected DMI).",
            Some("Load gigamate_acpi with modprobe if this is a Gigabyte laptop."),
        ));
    }

    // 2. ACPI sysfs permissions
    let profile_attr = acpi.base_path().join("profile");
    if acpi.base_path().is_dir() {
        if profile_attr.exists() {
            let writable = OpenOptions::new().write(true).open(&profile_attr).is_ok();
            if writable {
                checks.push(make_check(
                    "sysfs_permissions",
                    "ACPI sysfs permissions",
                    "ok",
                    format!("{} is writable by the current user.", profile_attr.display()),
                    None,
                ));
            } else {
                checks.push(make_check(
                    "sysfs_permissions",
                    "ACPI sysfs permissions",
                    "fail",
                    format!(
                        "{} is not writable by the current user.",
                        profile_attr.display()
                    ),
                    Some("Install 70-gigamate.rules and trigger udev (or run 'gigamate repair')."),
                ));
            }
        } else {
            checks.push(make_check(
                "sysfs_permissions",
                "ACPI sysfs permissions",
                "warn",
                "gigamate_acpi sysfs directory exists, but profile attribute is absent.",
                None,
            ));
        }
    } else {
        checks.push(make_check(
            "sysfs_permissions",
            "ACPI sysfs permissions",
            "warn",
            format!("{} is not present.", acpi.base_path().display()),
            Some("Load the gigamate_acpi kernel module."),
        ));
    }

    // 3. udev rules
    let active_rule = [Path::new(RULE_PATH), Path::new(VENDOR_RULE_PATH)]
        .into_iter()
        .find(|p| p.exists());
    let legacy_rule = Path::new(LEGACY_RULE_PATH).exists();
    match (active_rule, legacy_rule) {
        (Some(path), true) => checks.push(make_check(
            "udev_rules",
            "udev rules",
            "warn",
            format!(
                "{} is present, but legacy {} is still installed.",
                path.display(),
                LEGACY_RULE_PATH
            ),
            Some("Remove /etc/udev/rules.d/99-gigamate.rules and reload udev rules."),
        )),
        (Some(path), false) => {
            let covers_kbd = fs::read_to_string(path)
                .map(|t| t.contains("SUBSYSTEM==\"hidraw\"") && t.contains("0414"))
                .unwrap_or(false);
            if covers_kbd {
                checks.push(make_check(
                    "udev_rules",
                    "udev rules",
                    "ok",
                    format!("{} is installed and covers Gigabyte HID devices.", path.display()),
                    None,
                ));
            } else {
                checks.push(make_check(
                    "udev_rules",
                    "udev rules",
                    "warn",
                    format!(
                        "{} is installed, but does not reference Gigabyte hidraw rules.",
                        path.display()
                    ),
                    Some("Reinstall 70-gigamate.rules via 'gigamate repair'."),
                ));
            }
        }
        (None, true) => checks.push(make_check(
            "udev_rules",
            "udev rules",
            "fail",
            "Only legacy /etc/udev/rules.d/99-gigamate.rules is present.",
            Some("Reinstall GigaMate or run 'gigamate repair' to install 70-gigamate.rules."),
        )),
        (None, false) => checks.push(make_check(
            "udev_rules",
            "udev rules",
            "fail",
            "70-gigamate.rules is missing from /etc/udev/rules.d and /usr/lib/udev/rules.d.",
            Some("Run 'gigamate repair' or reinstall GigaMate."),
        )),
    }

    // 4. Privileged helpers
    let helpers = [
        ("gigamate-dgpu-gate", Path::new(GATE_HELPER)),
        ("gigamate-dgpu-nvml", Path::new(NVML_HELPER)),
        ("gigamate-repair", Path::new(REPAIR_HELPER)),
    ];
    let missing_helpers: Vec<&str> = helpers
        .iter()
        .filter(|(_, p)| !is_executable(p))
        .map(|(name, _)| *name)
        .collect();
    if missing_helpers.is_empty() {
        checks.push(make_check(
            "privileged_helpers",
            "Privileged helpers",
            "ok",
            "All privileged helpers are installed and executable under /usr/lib/gigamate/.",
            None,
        ));
    } else if missing_helpers.len() == helpers.len() {
        checks.push(make_check(
            "privileged_helpers",
            "Privileged helpers",
            "fail",
            format!("Missing helpers: {}", missing_helpers.join(", ")),
            Some("Reinstall GigaMate to install /usr/lib/gigamate/* helpers."),
        ));
    } else {
        checks.push(make_check(
            "privileged_helpers",
            "Privileged helpers",
            "warn",
            format!("Some helpers missing: {}", missing_helpers.join(", ")),
            Some("Reinstall GigaMate to restore missing privileged helpers."),
        ));
    }

    // 5. HID keyboard
    let hid_list = scan_gigabyte_hidraws_in(Path::new(SYS_HIDRAW), Path::new("/dev"));
    if hid_list.is_empty() {
        checks.push(make_check(
            "hid_keyboard",
            "HID keyboard",
            "warn",
            "No Gigabyte HID keyboard detected under /sys/class/hidraw.",
            None,
        ));
    } else if let Some(lamp) = hid_list.iter().find(|d| d.has_lamparray_reports) {
        if lamp.readable && lamp.writable {
            checks.push(make_check(
                "hid_keyboard",
                "HID keyboard",
                "ok",
                format!(
                    "LampArray keyboard accessible on {} (0x{:04x}:0x{:04x}).",
                    lamp.node, lamp.vid, lamp.pid
                ),
                None,
            ));
        } else {
            checks.push(make_check(
                "hid_keyboard",
                "HID keyboard",
                "fail",
                format!(
                    "LampArray keyboard found on {} (0x{:04x}:0x{:04x}), but access is denied.",
                    lamp.node, lamp.vid, lamp.pid
                ),
                Some("Install 70-gigamate.rules and run 'udevadm trigger --subsystem-match=hidraw'."),
            ));
        }
    } else {
        let first = &hid_list[0];
        checks.push(make_check(
            "hid_keyboard",
            "HID keyboard",
            "warn",
            format!(
                "Gigabyte HID device detected on {} (0x{:04x}:0x{:04x}), without LampArray reports.",
                first.node, first.vid, first.pid
            ),
            None,
        ));
    }

    // 6. Battery sysfs
    if bat.present {
        if battery::charge_limit_supported() {
            checks.push(make_check(
                "battery_sysfs",
                "Battery sysfs",
                "ok",
                format!(
                    "{} detected ({}%, {}); charge limit control is writable.",
                    bat.name, bat.capacity, bat.status
                ),
                None,
            ));
        } else {
            checks.push(make_check(
                "battery_sysfs",
                "Battery sysfs",
                "warn",
                format!(
                    "{} detected ({}%, {}), but charge limit control is unavailable or read-only.",
                    bat.name, bat.capacity, bat.status
                ),
                Some("Ensure gigamate_acpi is loaded and udev rules grant write access to charge_limit."),
            ));
        }
    } else {
        checks.push(make_check(
            "battery_sysfs",
            "Battery sysfs",
            "warn",
            "No battery detected under /sys/class/power_supply.",
            None,
        ));
    }

    // 7. dGPU state
    let gpu = crate::world::gpu_info();
    let mode = cfg.get_str("dgpu_power_mode").unwrap_or("optimus");
    let transitioning = world::transition_running();
    if transitioning {
        checks.push(make_check(
            "dgpu_state",
            "dGPU state",
            "warn",
            format!("dGPU transition currently running (mode: {mode})."),
            Some("Wait for the transition to complete; if stuck, check gigamate-dgpu-gate logs."),
        ));
    } else if gpu.present {
        checks.push(make_check(
            "dgpu_state",
            "dGPU state",
            "ok",
            format!(
                "{} dGPU detected (status: {}, mode: {mode}).",
                if gpu.vendor.is_empty() {
                    "discrete"
                } else {
                    &gpu.vendor
                },
                gpu.status
            ),
            None,
        ));
    } else {
        checks.push(make_check(
            "dgpu_state",
            "dGPU state",
            "ok",
            format!("No discrete GPU detected (mode: {mode})."),
            None,
        ));
    }

    let mut ok_count = 0i64;
    let mut warn_count = 0i64;
    let mut fail_count = 0i64;
    for c in &checks {
        match c.get_str("status") {
            Some("ok") => ok_count += 1,
            Some("warn") => warn_count += 1,
            Some("fail") => fail_count += 1,
            _ => {}
        }
    }

    JsonValue::obj(vec![
        ("checks", JsonValue::Array(checks)),
        ("ok_count", JsonValue::Int(ok_count)),
        ("warn_count", JsonValue::Int(warn_count)),
        ("fail_count", JsonValue::Int(fail_count)),
    ])
}

// ─────────────────────────────────────────── 6. updates_status ──

/// Version and update availability snapshot (`updates.status`).
pub fn updates_status(rt_version: &str, latest_version: Option<&str>) -> JsonValue {
    let update_available = latest_version
        .map(|latest| updates::is_newer(latest, rt_version))
        .unwrap_or(false);
    let release_url = match latest_version {
        Some(latest) if !latest.trim().is_empty() => {
            let tag = if latest.starts_with('v') {
                latest.to_string()
            } else {
                format!("v{latest}")
            };
            format!("https://github.com/{REPO}/releases/tag/{tag}")
        }
        _ => format!("https://github.com/{REPO}/releases"),
    };

    JsonValue::obj(vec![
        ("current_version", JsonValue::Str(rt_version.to_string())),
        (
            "latest_version",
            latest_version
                .map(|s| JsonValue::Str(s.to_string()))
                .unwrap_or(JsonValue::Null),
        ),
        ("update_available", JsonValue::Bool(update_available)),
        ("release_url", JsonValue::Str(release_url)),
    ])
}

// ──────────────────────────────────────────────────────────── tests ──

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gigamate-discovery-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_aml() -> Vec<u8> {
        let mut aml = Vec::new();
        aml.extend_from_slice(b"WMBD\x03\x0a\xed");
        // Mode 0: DBAC=0, ATPP=160 (20W), ACBT=0 (0W), AMAT=120 (15W), ECPT 30=20, 32=65, 34=65
        aml.extend_from_slice(
            b"\x93\x61\x00\x70\x00^^^.NPCFDBAC\x70\x0a\xa0^^^.NPCFATPP\x70\x00^^^.NPCFACBT\x70\x0a\x78^^^.NPCFAMAT",
        );
        aml.extend_from_slice(b"ACST\x01ECPT\x0a\x30\x0a\x14ECPT\x0a\x32\x0a\x41ECPT\x0a\x34\x0a\x41\xa1");
        // Mode 1: DBAC=0, ATPP=200 (25W), ACBT=80 (10W), AMAT=120 (15W), ECPT 30=25, 32=65, 34=80
        aml.extend_from_slice(
            b"\x93\x61\x01\x70\x00^^^.NPCFDBAC\x70\x0a\xc8^^^.NPCFATPP\x70\x0a\x50^^^.NPCFACBT\x70\x0a\x78^^^.NPCFAMAT",
        );
        aml.extend_from_slice(b"ACST\x01ECPT\x0a\x30\x0a\x19ECPT\x0a\x32\x0a\x41ECPT\x0a\x34\x0a\x50\xa1");
        // Mode 2: DBAC=0, ATPP=240 (30W), ACBT=160 (20W), AMAT=120 (15W), ECPT 30=30, 32=80, 34=80
        aml.extend_from_slice(
            b"\x93\x61\x0a\x02\x70\x00^^^.NPCFDBAC\x70\x0a\xf0^^^.NPCFATPP\x70\x0a\xa0^^^.NPCFACBT\x70\x0a\x78^^^.NPCFAMAT",
        );
        aml.extend_from_slice(b"ACST\x01ECPT\x0a\x30\x0a\x1eECPT\x0a\x32\x0a\x50ECPT\x0a\x34\x0a\x50\xa1");
        aml
    }

    #[test]
    fn updates_status_shapes_with_and_without_latest() {
        let up = updates_status("5.1.0", Some("5.2.0"));
        assert_eq!(up.get_str("current_version"), Some("5.1.0"));
        assert_eq!(up.get_str("latest_version"), Some("5.2.0"));
        assert_eq!(up.get_bool("update_available"), Some(true));
        assert_eq!(
            up.get_str("release_url"),
            Some("https://github.com/goodeesh/GigaMate/releases/tag/v5.2.0")
        );

        let same = updates_status("5.2.0", Some("v5.2.0"));
        assert_eq!(same.get_bool("update_available"), Some(false));
        assert_eq!(
            same.get_str("release_url"),
            Some("https://github.com/goodeesh/GigaMate/releases/tag/v5.2.0")
        );

        let none = updates_status("5.2.0", None);
        assert_eq!(none.get("latest_version"), Some(&JsonValue::Null));
        assert_eq!(none.get_bool("update_available"), Some(false));
        assert_eq!(
            none.get_str("release_url"),
            Some("https://github.com/goodeesh/GigaMate/releases")
        );
    }

    #[test]
    fn parses_wmbd_aml_and_validates_power_limits() {
        let raw = parse_wmbd_aml(&sample_aml());
        assert_eq!(raw.len(), 3);
        let validated = validate_aml_limits(&raw, Some(50), Some(85));
        assert_eq!(validated.len(), 3);
        // Mode 0: shared 20W, sustained 65W, burst 65W, gpu_fixed 50W, gpu_boost 50W (ACBT=0)
        assert_eq!(validated[0].1.cpu_shared_w, Some(20));
        assert_eq!(validated[0].1.cpu_sustained_w, Some(65));
        assert_eq!(validated[0].1.gpu_fixed_w, Some(50));
        assert_eq!(validated[0].1.gpu_boost_w, Some(50));
        assert_eq!(validated[0].1.combined_w, Some(70));
        // Mode 1: gpu_fixed 60W, gpu_boost 75W
        assert_eq!(validated[1].1.gpu_fixed_w, Some(60));
        assert_eq!(validated[1].1.gpu_boost_w, Some(75));
        // Mode 2: gpu_fixed 70W, gpu_boost 85W
        assert_eq!(validated[2].1.gpu_fixed_w, Some(70));
        assert_eq!(validated[2].1.gpu_boost_w, Some(85));
    }

    #[test]
    fn capabilities_and_power_limits_shapes_on_fake_acpi() {
        let base = temp_dir("acpi-fake");
        fs::write(base.join("temp1_input"), "55\n").unwrap();
        fs::write(base.join("fan1_input"), "2200\n").unwrap();
        fs::write(base.join("profile"), "1\n").unwrap();
        fs::write(base.join("gpu_ctgp_offset_w"), "10\n").unwrap();
        fs::write(base.join("gpu_dynamic_boost"), "1\n").unwrap();
        fs::write(base.join("cpu_stapm_w"), "30\n").unwrap();
        fs::write(base.join("wmbd_aml"), sample_aml()).unwrap();

        let acpi = AcpiController::from_test_paths(base.clone(), base.join("no-proc-call"));
        let caps = capabilities(&acpi);
        assert_eq!(caps.get_bool("has_acpi"), Some(true));
        assert_eq!(caps.get_bool("acpi_sysfs_available"), Some(true));
        assert_eq!(caps.get_bool("has_ctgp_ctrl"), Some(true));
        assert!(caps.get_array("acpi_profiles").unwrap().len() == 3);
        assert!(caps.get("hid_devices").and_then(|v| match v {
            JsonValue::Array(_) => Some(true),
            _ => None,
        }) == Some(true));

        let lims = power_limits(&acpi);
        assert_eq!(lims.get_i64("active_profile"), Some(1));
        assert!(lims.get_array("profiles").unwrap().len() == 3);
        let first = &lims.get_array("profiles").unwrap()[0];
        assert_eq!(first.get_i64("id"), Some(0));
        assert_eq!(first.get_str("name"), Some("Eco"));
        assert_eq!(first.get_str("label"), Some("Eco"));
        assert_eq!(first.get_bool("supported"), Some(true));
        assert_eq!(
            lims.get("cpu_ppt").and_then(|o| o.get_i64("stapm_w")),
            Some(30)
        );
        assert_eq!(
            lims.get("gpu_ctgp").and_then(|o| o.get_i64("offset_w")),
            Some(10)
        );
        assert_eq!(
            lims.get("gpu_dynamic_boost")
                .and_then(|o| o.get_bool("active")),
            Some(true)
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn lamparray_diagnose_handles_empty_and_non_lamparray() {
        let root = temp_dir("hidraw");
        let sys = root.join("sys");
        let dev = root.join("dev");
        fs::create_dir_all(&sys).unwrap();
        fs::create_dir_all(&dev).unwrap();

        let empty = lamparray_diagnose_in(&sys, &dev);
        assert_eq!(empty.get_str("status"), Some("not_detected"));

        let h0 = sys.join("hidraw0/device");
        fs::create_dir_all(&h0).unwrap();
        fs::write(
            h0.join("uevent"),
            "DRIVER=hid-generic\nHID_ID=0003:00000414:00008105\nHID_NAME=GIGABYTE Keyboard\n",
        )
        .unwrap();
        fs::write(h0.join("report_descriptor"), [0x05, 0x01, 0x09, 0x06]).unwrap();
        fs::write(dev.join("hidraw0"), b"").unwrap();

        let diag = lamparray_diagnose_in(&sys, &dev);
        assert_eq!(diag.get_str("status"), Some("not_supported"));
        assert_eq!(diag.get_str("vid"), Some("0x0414"));
        assert_eq!(diag.get_str("pid"), Some("0x8105"));
        assert_eq!(diag.get_str("driver"), Some("hid-generic"));
        assert_eq!(diag.get_array("devices").unwrap().len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn system_power_status_has_expected_keys() {
        let st = system_power_status();
        for key in [
            "ppd_active",
            "tlp_active",
            "tlp_auto_switch",
            "powerdevil_active",
            "auto_cpufreq_active",
            "conflicts",
            "active_ppd_profile",
            "platform_profile",
        ] {
            assert!(st.get(key).is_some(), "missing key {key}");
        }
    }

    #[test]
    fn doctor_run_counts_match_checks() {
        let base = temp_dir("doctor");
        let acpi = AcpiController::from_test_paths(base.clone(), base.join("no-proc"));
        let cfg = JsonValue::obj(vec![("dgpu_power_mode", JsonValue::Str("optimus".into()))]);
        let doc = doctor_run(&acpi, &cfg);
        let checks = doc.get_array("checks").expect("checks array");
        assert_eq!(checks.len(), 7);
        let ok = doc.get_i64("ok_count").unwrap();
        let warn = doc.get_i64("warn_count").unwrap();
        let fail = doc.get_i64("fail_count").unwrap();
        assert_eq!(ok + warn + fail, checks.len() as i64);
        for check in checks {
            assert!(check.get_str("id").is_some());
            assert!(check.get_str("name").is_some());
            assert!(matches!(
                check.get_str("status"),
                Some("ok" | "warn" | "fail")
            ));
            assert!(check.get_str("detail").is_some());
            assert!(check.get("fix_hint").is_some());
        }
        let _ = fs::remove_dir_all(&base);
    }
}
