//! Idempotent `read()` / `apply()` implementations for every knob owned by
//! `gigamate-powerd`.
//!
//! Every knob is level-triggered: `read` returns the observed hardware value,
//! `desired` recomputes the wanted value from the policy, and `apply` writes it
//! only when the drift guard decides a write is allowed (P1/P8).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gigamate_common::world;

use crate::policy::{PowerPolicy, PowerSection};

pub const KNOBS: [(&str, &str); 9] = [
    ("cpu_epp", "CPU Energy Performance Preference"),
    ("cpu_governor", "CPU Frequency Governor"),
    ("cpu_boost", "CPU Turbo / Boost"),
    ("wifi_ps", "Wi-Fi Power Save"),
    ("pcie_aspm", "PCIe ASPM Policy"),
    ("pci_runtime_pm", "PCI Runtime PM"),
    ("usb_autosuspend", "USB Autosuspend"),
    ("audio_ps", "HD Audio Power Save"),
    ("kernel_vm", "Kernel VM / Watchdog Hygiene"),
];

pub fn label(knob: &str) -> &'static str {
    KNOBS
        .iter()
        .find(|(id, _)| *id == knob)
        .map(|(_, label)| *label)
        .unwrap_or("Unknown Knob")
}

/// Hardware/OS result for one knob read or write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KnobError {
    /// No hardware, module, tool or writable interface for this knob.
    Unsupported(String),
    /// The kernel/BIOS refused the write (EPERM/EACCES/EROFS).
    Permission(String),
    /// Any other I/O error.
    Io(String),
}

impl KnobError {
    pub fn message(&self) -> &str {
        match self {
            KnobError::Unsupported(m) | KnobError::Permission(m) | KnobError::Io(m) => m,
        }
    }

    pub fn hint(&self) -> String {
        match self {
            KnobError::Unsupported(m) => m.clone(),
            KnobError::Permission(_) => {
                "Kernel or firmware refused the write. Check BIOS power settings or a locked driver parameter.".into()
            }
            KnobError::Io(_) => "Transient I/O error; the next reconcile tick retries.".into(),
        }
    }
}

fn map_io_error(path: &Path, err: std::io::Error) -> KnobError {
    use std::io::ErrorKind;
    let msg = format!("{}: {err}", path.display());
    match err.kind() {
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => KnobError::Permission(msg),
        ErrorKind::NotFound => KnobError::Unsupported(format!("{} is not present", path.display())),
        _ => KnobError::Io(msg),
    }
}

fn read_trim(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

fn write_sysfs(path: &Path, value: &str) -> Result<(), KnobError> {
    world::write_value(path, value).map_err(|e| map_io_error(path, e))
}

fn cpu_paths(file: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("cpu") else {
            continue;
        };
        if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let path = entry.path().join("cpufreq").join(file);
        if path.exists() {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn read_uniform(paths: &[PathBuf]) -> Result<String, KnobError> {
    if paths.is_empty() {
        return Err(KnobError::Unsupported("interface not present".into()));
    }
    let mut first: Option<String> = None;
    for path in paths {
        let Some(value) = read_trim(path) else {
            continue; // CPU/device went offline between readdir and read
        };
        match &first {
            None => first = Some(value),
            Some(prev) if *prev != value => return Ok("mixed".into()),
            _ => {}
        }
    }
    first.ok_or_else(|| KnobError::Unsupported("interface not readable".into()))
}

fn write_all(paths: &[PathBuf], value: &str) -> Result<(), KnobError> {
    if paths.is_empty() {
        return Err(KnobError::Unsupported("interface not present".into()));
    }
    let mut written = 0usize;
    for path in paths {
        match write_sysfs(path, value) {
            Ok(()) => written += 1,
            Err(KnobError::Unsupported(_)) => continue, // device disappeared
            Err(e) => return Err(e),
        }
    }
    if written == 0 {
        return Err(KnobError::Unsupported("no writable interface".into()));
    }
    Ok(())
}

// ─────────────────────────────────────────────── desired values ──

/// Wanted value for `knob` given the current power source, active profile and
/// policy. Always recomputed from level state (P1), never from the last write.
pub fn desired(policy: &PowerPolicy, ac: bool, profile: &str, knob: &str) -> String {
    let s: PowerSection = policy.effective_section(ac, profile);
    match knob {
        "cpu_epp" => s.cpu_epp,
        "cpu_governor" => s.cpu_governor,
        "cpu_boost" => bool_token(s.cpu_boost),
        "wifi_ps" => bool_token(s.wifi_ps),
        "pcie_aspm" => s.pcie_aspm,
        "pci_runtime_pm" => {
            if ac || !s.pci_runtime_pm {
                "on".into()
            } else {
                "auto".into()
            }
        }
        "usb_autosuspend" => {
            if ac || !s.usb_autosuspend {
                "on".into()
            } else {
                "auto".into()
            }
        }
        "audio_ps" => {
            if ac || !s.audio_ps {
                "0".into()
            } else {
                "1".into()
            }
        }
        "kernel_vm" => {
            let (dirty, laptop) = if !ac && s.kernel_vm {
                ("6000", "5")
            } else {
                ("500", "0")
            };
            format!(
                "nmi_watchdog=0,dirty_writeback_centisecs={dirty},laptop_mode={laptop}"
            )
        }
        _ => String::new(),
    }
}

fn bool_token(on: bool) -> String {
    if on { "on".into() } else { "off".into() }
}

/// Does an observed value satisfy the desired one? Composite values compare
/// only the keys the hardware actually exposes.
pub fn matches(knob: &str, observed: &str, desired: &str) -> bool {
    if knob == "kernel_vm" {
        let want = parse_pairs(desired);
        let have = parse_pairs(observed);
        return !have.is_empty()
            && have
                .iter()
                .all(|(k, v)| want.iter().any(|(wk, wv)| wk == k && wv == v));
    }
    observed == desired
}

fn parse_pairs(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|part| {
            let (k, v) = part.trim().split_once('=')?;
            Some((k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

// ─────────────────────────────────────────────── read ──

pub fn read(knob: &str, policy: &PowerPolicy) -> Result<String, KnobError> {
    match knob {
        "cpu_epp" => read_uniform(&cpu_paths("energy_performance_preference")),
        "cpu_governor" => read_uniform(&cpu_paths("scaling_governor")),
        "cpu_boost" => read_cpu_boost(),
        "wifi_ps" => read_wifi_ps(),
        "pcie_aspm" => read_aspm(),
        "pci_runtime_pm" => read_aggregate(&pci_power_control_paths(policy)),
        "usb_autosuspend" => read_aggregate(&usb_power_control_paths(policy)),
        "audio_ps" => read_audio_ps(),
        "kernel_vm" => read_kernel_vm(),
        _ => Err(KnobError::Unsupported("unknown knob".into())),
    }
}

fn read_cpu_boost() -> Result<String, KnobError> {
    let boost = Path::new("/sys/devices/system/cpu/cpufreq/boost");
    if let Some(v) = read_trim(boost) {
        return Ok(if v == "0" { "off".into() } else { "on".into() });
    }
    let no_turbo = Path::new("/sys/devices/system/cpu/intel_pstate/no_turbo");
    if let Some(v) = read_trim(no_turbo) {
        // intel_pstate exposes the inverse: no_turbo=1 means boost off.
        return Ok(if v == "1" { "off".into() } else { "on".into() });
    }
    Err(KnobError::Unsupported(
        "no cpufreq boost / intel_pstate no_turbo interface".into(),
    ))
}

fn wireless_ifaces() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return out;
    };
    for entry in entries.flatten() {
        if entry.path().join("wireless").is_dir() {
            out.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    out.sort();
    out
}

fn iw_power_save(iface: &str) -> Result<String, KnobError> {
    let out = Command::new("iw")
        .args(["dev", iface, "get", "power_save"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(KnobError::Unsupported(
            "iw is not installed (wireless-tools/iw package)".into(),
        )),
        Err(e) => Err(KnobError::Io(format!("iw dev {iface}: {e}"))),
        Ok(out) if !out.status.success() => Err(KnobError::Io(format!(
            "iw dev {iface} get power_save failed"
        ))),
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let lower = line.trim().to_ascii_lowercase();
                let rest = lower
                    .strip_prefix("power save:")
                    .or_else(|| lower.strip_prefix("power_save:"));
                if let Some(rest) = rest {
                    let v = rest.trim();
                    return Ok(if v == "on" { "on".into() } else { "off".into() });
                }
            }
            Err(KnobError::Io("iw returned no power_save state".into()))
        }
    }
}

fn read_wifi_ps() -> Result<String, KnobError> {
    let ifaces = wireless_ifaces();
    if ifaces.is_empty() {
        return Err(KnobError::Unsupported("no wireless interface".into()));
    }
    let mut first: Option<String> = None;
    for iface in &ifaces {
        let value = iw_power_save(iface)?;
        match &first {
            None => first = Some(value),
            Some(prev) if *prev != value => return Ok("mixed".into()),
            _ => {}
        }
    }
    first.ok_or_else(|| KnobError::Unsupported("no wireless interface".into()))
}

fn aspm_path() -> &'static Path {
    Path::new("/sys/module/pcie_aspm/parameters/policy")
}

fn read_aspm() -> Result<String, KnobError> {
    let raw = read_trim(aspm_path())
        .ok_or_else(|| KnobError::Unsupported("pcie_aspm parameters not present".into()))?;
    for token in raw.split_whitespace() {
        if let Some(inner) = token.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            return Ok(inner.to_string());
        }
    }
    Ok(raw)
}

fn read_aggregate(paths: &[PathBuf]) -> Result<String, KnobError> {
    if paths.is_empty() {
        return Err(KnobError::Unsupported("no device exposes power/control".into()));
    }
    read_uniform(paths)
}

fn read_audio_ps() -> Result<String, KnobError> {
    let paths = audio_paths();
    if paths.is_empty() {
        return Err(KnobError::Unsupported(
            "snd_hda_intel / snd_sof_pci module not loaded".into(),
        ));
    }
    read_uniform(&paths)
}

const KERNEL_VM_KEYS: [(&str, &str); 3] = [
    ("nmi_watchdog", "/proc/sys/kernel/nmi_watchdog"),
    ("dirty_writeback_centisecs", "/proc/sys/vm/dirty_writeback_centisecs"),
    ("laptop_mode", "/proc/sys/vm/laptop_mode"),
];

fn read_kernel_vm() -> Result<String, KnobError> {
    let mut pairs = Vec::new();
    for (key, path) in KERNEL_VM_KEYS {
        if let Some(v) = read_trim(Path::new(path)) {
            pairs.push(format!("{key}={v}"));
        }
    }
    if pairs.is_empty() {
        return Err(KnobError::Unsupported("procfs sysctls unavailable".into()));
    }
    Ok(pairs.join(","))
}

// ─────────────────────────────────────────────── device selection ──

/// PCIe devices managed by the dGPU gate / NVIDIA RTD3, which must never have
/// their `power/control` overwritten.
fn dgpu_bus_prefixes() -> Vec<String> {
    let mut out = Vec::new();
    if let Some(state) = world::read_json(&world::gate_state_path()) {
        if let Some(bdf) = state.get_str("bdf") {
            if let Some((bus, _)) = bdf.rsplit_once('.') {
                out.push(bus.to_string());
            }
            out.push(bdf.to_string());
        }
    }
    if let Some(bdf) = world::dgpu_bdf() {
        if let Some((bus, _)) = bdf.rsplit_once('.') {
            out.push(bus.to_string());
        }
        out.push(bdf);
    }
    out.sort();
    out.dedup();
    out
}

fn pci_excluded(bdf: &str, policy: &PowerPolicy) -> bool {
    let prefixes = dgpu_bus_prefixes();
    if prefixes
        .iter()
        .any(|p| bdf == p || bdf.starts_with(&format!("{p}.")))
    {
        return true;
    }
    let bdf_l = bdf.to_ascii_lowercase();
    policy
        .pci_exclude
        .iter()
        .any(|ex| !ex.is_empty() && (bdf_l == *ex || bdf_l.starts_with(&format!("{ex}."))))
}

fn pci_power_control_paths(policy: &PowerPolicy) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return out;
    };
    for entry in entries.flatten() {
        let bdf = entry.file_name().to_string_lossy().to_string();
        // Never touch the gated dGPU / NVIDIA RTD3 device or user exclusions.
        if pci_excluded(&bdf, policy) {
            continue;
        }
        let path = entry.path().join("power/control");
        if path.exists() {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn usb_excluded(vid: &str, pid: &str, policy: &PowerPolicy) -> bool {
    let vid = vid.trim_start_matches("0x").to_ascii_lowercase();
    let pid = pid.trim_start_matches("0x").to_ascii_lowercase();
    // Gigabyte keyboard/RGB devices must never autosuspend.
    if vid == "0414" || vid == "1044" || (vid == "04d9" && pid == "8105") {
        return true;
    }
    let pair = format!("{vid}:{pid}");
    policy
        .usb_exclude
        .iter()
        .any(|ex| ex == &vid || ex == &pair)
}

fn usb_device_has_hid_interface(dev_name: &str) -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return false;
    };
    let prefix = format!("{dev_name}:");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(&prefix) {
            continue;
        }
        if read_trim(&entry.path().join("bInterfaceClass")).as_deref() == Some("03") {
            return true;
        }
    }
    false
}

fn usb_power_control_paths(policy: &PowerPolicy) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.contains(':') {
            continue; // interface node: device-level autosuspend is what we own
        }
        let Some(vid) = read_trim(&path.join("idVendor")) else {
            continue; // root hub or non-device entry
        };
        let pid = read_trim(&path.join("idProduct")).unwrap_or_default();
        if read_trim(&path.join("bDeviceClass")).as_deref() == Some("09") {
            continue; // hub
        }
        if usb_excluded(&vid, &pid, policy) {
            continue;
        }
        if usb_device_has_hid_interface(&name) {
            continue;
        }
        let control = path.join("power/control");
        if control.exists() {
            out.push(control);
        }
    }
    out.sort();
    out
}

fn audio_paths() -> Vec<PathBuf> {
    [
        "/sys/module/snd_hda_intel/parameters/power_save",
        "/sys/module/snd_sof_pci/parameters/power_save",
    ]
    .iter()
    .map(PathBuf::from)
    .filter(|p| p.exists())
    .collect()
}

// ─────────────────────────────────────────────── apply ──

pub fn apply(knob: &str, value: &str, policy: &PowerPolicy) -> Result<(), KnobError> {
    match knob {
        "cpu_epp" => apply_cpu_epp(value),
        "cpu_governor" => write_all(&cpu_paths("scaling_governor"), value),
        "cpu_boost" => apply_cpu_boost(value),
        "wifi_ps" => apply_wifi_ps(value),
        "pcie_aspm" => apply_aspm(value),
        "pci_runtime_pm" => write_all(&pci_power_control_paths(policy), value),
        "usb_autosuspend" => write_all(&usb_power_control_paths(policy), value),
        "audio_ps" => write_all(&audio_paths(), value),
        "kernel_vm" => apply_kernel_vm(value),
        _ => Err(KnobError::Unsupported("unknown knob".into())),
    }
}

fn apply_cpu_epp(value: &str) -> Result<(), KnobError> {
    let paths = cpu_paths("energy_performance_preference");
    if paths.is_empty() {
        return Err(KnobError::Unsupported(
            "energy_performance_preference not exposed (amd-pstate-epp / HWP required)"
                .into(),
        ));
    }
    for path in &paths {
        let available = read_trim(&path.with_file_name(
            "energy_performance_available_preferences",
        ))
        .unwrap_or_default();
        if !available.is_empty()
            && !available.split_whitespace().any(|token| token == value)
        {
            return Err(KnobError::Unsupported(format!(
                "EPP '{value}' not supported (available: {available})"
            )));
        }
        write_sysfs(path, value)?;
    }
    Ok(())
}

fn apply_cpu_boost(value: &str) -> Result<(), KnobError> {
    let want_on = value != "off";
    let boost = Path::new("/sys/devices/system/cpu/cpufreq/boost");
    if boost.exists() {
        return write_sysfs(boost, if want_on { "1" } else { "0" });
    }
    let no_turbo = Path::new("/sys/devices/system/cpu/intel_pstate/no_turbo");
    if no_turbo.exists() {
        return write_sysfs(no_turbo, if want_on { "0" } else { "1" });
    }
    Err(KnobError::Unsupported(
        "no cpufreq boost / intel_pstate no_turbo interface".into(),
    ))
}

fn apply_wifi_ps(value: &str) -> Result<(), KnobError> {
    let ifaces = wireless_ifaces();
    if ifaces.is_empty() {
        return Err(KnobError::Unsupported("no wireless interface".into()));
    }
    let mode = if value == "on" { "on" } else { "off" };
    for iface in &ifaces {
        let out = Command::new("iw")
            .args(["dev", iface, "set", "power_save", mode])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match out {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(KnobError::Unsupported(
                    "iw is not installed (wireless-tools/iw package)".into(),
                ))
            }
            Err(e) => return Err(KnobError::Io(format!("iw dev {iface}: {e}"))),
            Ok(out) if !out.status.success() => {
                return Err(KnobError::Io(format!(
                    "iw dev {iface} set power_save {mode} failed"
                )))
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

fn apply_aspm(value: &str) -> Result<(), KnobError> {
    match write_sysfs(aspm_path(), value) {
        // BIOS/ACPI left ASPM disabled: the kernel parameter is locked. This is
        // an unsupported configuration, not a conflict (plan §3.3).
        Err(KnobError::Permission(_)) | Err(KnobError::Io(_)) => Err(KnobError::Unsupported(
            "BIOS/kernel locked ASPM (add pcie_aspm=force only if your SSD/Wi-Fi supports it)"
                .into(),
        )),
        other => other,
    }
}

fn apply_kernel_vm(value: &str) -> Result<(), KnobError> {
    let pairs = parse_pairs(value);
    if pairs.is_empty() {
        return Err(KnobError::Io("empty kernel_vm value".into()));
    }
    let mut wrote = 0usize;
    for (key, val) in pairs {
        let Some((_, path)) = KERNEL_VM_KEYS.iter().find(|(k, _)| *k == key) else {
            continue;
        };
        let path = Path::new(path);
        if !path.exists() {
            continue;
        }
        write_sysfs(path, &val)?;
        wrote += 1;
    }
    if wrote == 0 {
        return Err(KnobError::Unsupported("procfs sysctls unavailable".into()));
    }
    Ok(())
}
