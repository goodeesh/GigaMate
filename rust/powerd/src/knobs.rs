//! Idempotent `read()` / `apply()` implementations for every knob owned by
//! `gigamate-powerd`.
//!
//! Every knob is level-triggered: `read` returns the observed hardware value,
//! `desired` recomputes the wanted value from the policy, and `apply` writes it
//! only when the drift guard decides a write is allowed (P1/P8).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gigamate_common::world;

use crate::policy::PowerPolicy;

pub const KNOBS: [(&str, &str); 11] = [
    ("cpu_epp", "CPU Energy Performance Preference"),
    ("cpu_governor", "CPU Frequency Governor"),
    ("cpu_boost", "CPU Turbo / Boost"),
    ("cpu_max_freq", "CPU Max Frequency Cap"),
    ("wifi_ps", "Wi-Fi Power Save"),
    ("pcie_aspm", "PCIe ASPM Policy"),
    ("pci_runtime_pm", "PCI Runtime PM"),
    ("usb_autosuspend", "USB Autosuspend"),
    ("audio_ps", "HD Audio Power Save"),
    ("kernel_vm", "Kernel VM / Watchdog Hygiene"),
    ("amdgpu_abm", "AMDGPU Panel Power Savings (ABM)"),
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

/// Wanted value for `knob` given the current power source and policy. The
/// active ACPI profile is resolved from `policy.active_profile_id` (synced by
/// `gigamate-core` / PPD requests), including the per-profile `split_ac_dc`
/// AC/Battery variance. Always recomputed from level state (P1), never from
/// the last write. Every knob honors its profile config on both power
/// sources — deciding "only on battery" is the profile's job, not the knob's.
pub fn desired(policy: &PowerPolicy, ac: bool, knob: &str) -> String {
    let s = policy.effective_knobs(ac);
    match knob {
        "cpu_epp" => s.cpu_epp,
        "cpu_governor" => s.cpu_governor,
        "cpu_boost" => bool_token(s.cpu_boost),
        "cpu_max_freq" => {
            let (min_khz, max_khz) = cpu_freq_bounds_khz();
            let want = s.cpu_max_freq_khz.filter(|v| *v > 0).unwrap_or(max_khz);
            want.clamp(min_khz, max_khz.max(min_khz)).to_string()
        }
        "wifi_ps" => bool_token(s.wifi_ps),
        "pcie_aspm" => s.pcie_aspm,
        "pci_runtime_pm" => {
            if s.pci_runtime_pm { "auto".into() } else { "on".into() }
        }
        "usb_autosuspend" => {
            if s.usb_autosuspend { "auto".into() } else { "on".into() }
        }
        "audio_ps" => {
            if s.audio_ps { "1".into() } else { "0".into() }
        }
        "kernel_vm" => {
            let (dirty, laptop) = if s.kernel_vm {
                ("6000", "5")
            } else {
                ("500", "0")
            };
            format!(
                "nmi_watchdog=0,dirty_writeback_centisecs={dirty},laptop_mode={laptop}"
            )
        }
        "amdgpu_abm" => match s.amdgpu_abm {
            Some(level) => level.to_string(),
            // Untouched: desired mirrors the hardware value so the knob can
            // never drift (and never writes) when ABM is off for this profile.
            None => read("amdgpu_abm", policy).unwrap_or_else(|_| "0".into()),
        },
        _ => String::new(),
    }
}

/// `(cpuinfo_min_freq, cpuinfo_max_freq)` for cpu0 in kHz; `(0, huge)` when
/// cpufreq is absent so clamping degrades to a no-op bound.
pub fn cpu_freq_bounds_khz() -> (u32, u32) {
    let base = Path::new("/sys/devices/system/cpu/cpu0/cpufreq");
    let read_khz = |name: &str| {
        read_trim(&base.join(name))
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(0)
    };
    let min = read_khz("cpuinfo_min_freq");
    let max = read_khz("cpuinfo_max_freq");
    (min, if max == 0 { u32::MAX / 2 } else { max })
}

fn amdgpu_abm_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("card") {
            continue;
        }
        for sub in ["amdgpu/panel_power_savings", "panel_power_savings"] {
            let path = entry.path().join(sub);
            if path.exists() && !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn read_amdgpu_abm() -> Result<String, KnobError> {
    let paths = amdgpu_abm_paths();
    if paths.is_empty() {
        return Err(KnobError::Unsupported(
            "no AMDGPU eDP panel_power_savings interface".into(),
        ));
    }
    read_uniform(&paths)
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
        "cpu_max_freq" => read_cpu_max_freq(),
        "wifi_ps" => read_wifi_ps(),
        "pcie_aspm" => read_aspm(),
        "pci_runtime_pm" => read_aggregate(&pci_power_control_paths(policy)),
        "usb_autosuspend" => read_aggregate(&usb_power_control_paths(policy)),
        "audio_ps" => read_audio_ps(),
        "kernel_vm" => read_kernel_vm(),
        "amdgpu_abm" => read_amdgpu_abm(),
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

/// Exact PCIe BDFs of the dGPU display function (`0000:64:00.0`) managed by
/// `gigamate-dgpu-gate` / NVIDIA RTD3. Never overwrite `power/control` on `.0`.
fn dgpu_display_bdfs() -> Vec<String> {
    let mut out = Vec::new();
    if let Some(state) = world::read_json(&world::gate_state_path()) {
        if let Some(bdf) = state.get_str("bdf") {
            out.push(bdf.to_string());
        }
    }
    if let Some(bdf) = world::dgpu_bdf() {
        out.push(bdf);
    }
    out.sort();
    out.dedup();
    out
}

/// Non-display sibling functions on the same PCIe slot as the dGPU (e.g.
/// NVIDIA HDMI audio `0000:64:00.1`, USB-C `.2`, UCSI `.3`). These MUST be
/// kept in runtime-PM `auto` so they never block the dGPU from entering D3cold.
fn dgpu_sibling_power_control_paths() -> Vec<PathBuf> {
    let display = dgpu_display_bdfs();
    if display.is_empty() {
        return Vec::new();
    }
    let slots: Vec<String> = display
        .iter()
        .filter_map(|bdf| bdf.rsplit_once('.').map(|(slot, _)| format!("{slot}.")))
        .collect();
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return out;
    };
    for entry in entries.flatten() {
        let bdf = entry.file_name().to_string_lossy().to_string();
        if display.iter().any(|d| d == &bdf) {
            continue;
        }
        if slots.iter().any(|slot| bdf.starts_with(slot)) {
            let path = entry.path().join("power/control");
            if path.exists() {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

pub(crate) fn pci_excluded(bdf: &str, policy: &PowerPolicy) -> bool {
    let display = dgpu_display_bdfs();
    if display.iter().any(|d| {
        if bdf == d {
            return true;
        }
        d.rsplit_once('.')
            .map(|(slot, _)| bdf.starts_with(&format!("{slot}.")))
            .unwrap_or(false)
    }) {
        return true;
    }
    let bdf_l = bdf.to_ascii_lowercase();
    policy
        .pci_exclude
        .iter()
        .any(|ex| !ex.is_empty() && (bdf_l == *ex || bdf_l.starts_with(&format!("{ex}."))))
}

/// Ensure non-display dGPU sibling functions (e.g. NVIDIA HDMI audio `.1`)
/// are always set to runtime-PM `auto` so they never hold the dGPU active and
/// block RTD3 / `gigamate-dgpu-gate`.
pub fn ensure_dgpu_siblings_auto() {
    let siblings = dgpu_sibling_power_control_paths();
    if !siblings.is_empty() {
        let _ = write_all(&siblings, "auto");
    }
}

fn apply_pci_runtime_pm(value: &str, policy: &PowerPolicy) -> Result<(), KnobError> {
    ensure_dgpu_siblings_auto();
    write_all(&pci_power_control_paths(policy), value)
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

pub(crate) fn usb_excluded(vid: &str, pid: &str, policy: &PowerPolicy) -> bool {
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

pub(crate) fn usb_device_has_hid_interface(dev_name: &str) -> bool {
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
        "cpu_max_freq" => apply_cpu_max_freq(value),
        "wifi_ps" => apply_wifi_ps(value),
        "pcie_aspm" => apply_aspm(value),
        "pci_runtime_pm" => apply_pci_runtime_pm(value, policy),
        "usb_autosuspend" => write_all(&usb_power_control_paths(policy), value),
        "audio_ps" => write_all(&audio_paths(), value),
        "kernel_vm" => apply_kernel_vm(value),
        "amdgpu_abm" => write_all(&amdgpu_abm_paths(), value),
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

fn apply_cpu_max_freq(value: &str) -> Result<(), KnobError> {
    let parsed: u32 = value
        .trim()
        .parse()
        .map_err(|_| KnobError::Io(format!("invalid cpu_max_freq value '{value}'")))?;
    let (min_khz, max_khz) = cpu_freq_bounds_khz();
    // `0` / out-of-range means hardware max; otherwise clamp into range so a
    // stale stored cap can never exceed what this CPU advertises.
    let clamped = if parsed == 0 {
        max_khz
    } else {
        parsed.clamp(min_khz, max_khz.max(min_khz))
    };
    let paths = cpu_paths("scaling_max_freq");
    if paths.is_empty() {
        return Err(KnobError::Unsupported("interface not present".into()));
    }
    // Per-core hardware maxima can differ (e.g. 4.85 vs 5.09 GHz); each core
    // must be capped to the smaller of the requested ceiling and its own max,
    // otherwise the kernel clamps and the aggregate read never matches.
    let own_max = |path: &Path| -> u32 {
        read_trim(&path.with_file_name("cpuinfo_max_freq"))
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(max_khz)
    };
    let mut written = 0usize;
    for path in &paths {
        let want = clamped.min(own_max(path));
        match write_sysfs(path, &want.to_string()) {
            Ok(()) => written += 1,
            Err(KnobError::Unsupported(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    if written == 0 {
        return Err(KnobError::Unsupported("no writable interface".into()));
    }
    Ok(())
}

/// Effective frequency ceiling: the highest `scaling_max_freq` among online
/// CPUs. Per-core maxima legitimately differ, so a uniform read would report
/// `"mixed"` on healthy hardware; the least-throttled core is what shows
/// whether the requested cap is actually applied (an external actor resetting
/// the cap raises this value).
fn read_cpu_max_freq() -> Result<String, KnobError> {
    let paths = cpu_paths("scaling_max_freq");
    if paths.is_empty() {
        return Err(KnobError::Unsupported("interface not present".into()));
    }
    let mut best: Option<u32> = None;
    for path in &paths {
        let Some(v) = read_trim(path).and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        best = Some(best.map_or(v, |b| b.max(v)));
    }
    best.map(|v| v.to_string())
        .ok_or_else(|| KnobError::Unsupported("interface not readable".into()))
}

// ─────────────────────────────────────────────── capabilities ──

use gigamate_common::json::JsonValue;

fn cpu0_cpufreq(file: &str) -> Option<String> {
    read_trim(
        &Path::new("/sys/devices/system/cpu/cpu0/cpufreq").join(file),
    )
    .filter(|v| !v.is_empty())
}

fn tokens(value: Option<String>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split_whitespace()
        .map(|t| {
            t.trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .to_string()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// Real hardware options for the Center UI, probed live (never hardcoded):
/// EPP values, governors, CPU frequency bounds, boost support, ASPM tokens,
/// AMDGPU ABM support, and connected non-HID USB devices eligible for the
/// autosuspend denylist.
pub fn probe_capabilities(policy: &PowerPolicy) -> JsonValue {
    let (cpu_min, cpu_max) = cpu_freq_bounds_khz();
    let boost_supported = Path::new("/sys/devices/system/cpu/cpufreq/boost").exists()
        || Path::new("/sys/devices/system/cpu/intel_pstate/no_turbo").exists();
    let aspm_tokens = tokens(read_trim(aspm_path()));
    let raw_epp = tokens(cpu0_cpufreq("energy_performance_available_preferences"));
    // Present the 4 standard, writable EPP presets in quiet→fast order.
    // Excludes `custom` (read-only status token, EINVAL on write), `default`
    // (redundant BIOS reset), and `dynamic` (unpredictable inside fixed profiles).
    const STANDARD_EPP: [&str; 4] = [
        "power",
        "balance_power",
        "balance_performance",
        "performance",
    ];
    let epp_tokens: Vec<String> = STANDARD_EPP
        .iter()
        .filter(|p| raw_epp.iter().any(|r| r == *p))
        .map(|p| (*p).to_string())
        .collect();
    let epp_tokens = if epp_tokens.is_empty() {
        raw_epp
            .into_iter()
            .filter(|t| t != "custom" && t != "default")
            .collect()
    } else {
        epp_tokens
    };
    JsonValue::obj(vec![
        (
            "available_epp",
            JsonValue::Array(epp_tokens.into_iter().map(JsonValue::Str).collect()),
        ),
        (
            "available_governors",
            JsonValue::Array(
                tokens(cpu0_cpufreq("scaling_available_governors"))
                    .into_iter()
                    .map(JsonValue::Str)
                    .collect(),
            ),
        ),
        ("cpu_min_freq_khz", JsonValue::Int(cpu_min as i64)),
        ("cpu_max_freq_khz", JsonValue::Int(cpu_max as i64)),
        ("boost_supported", JsonValue::Bool(boost_supported)),
        (
            "available_aspm",
            JsonValue::Array(aspm_tokens.into_iter().map(JsonValue::Str).collect()),
        ),
        (
            "amdgpu_abm_supported",
            JsonValue::Bool(!amdgpu_abm_paths().is_empty()),
        ),
        ("usb_devices", usb_device_infos(policy)),
    ])
}

/// Connected USB devices the UI may add to the autosuspend denylist: skips
/// root hubs (no idVendor), class `09` hubs, class `03` HID devices and the
/// Gigabyte RGB controllers that are always excluded.
fn usb_device_infos(policy: &PowerPolicy) -> JsonValue {
    let mut out: Vec<JsonValue> = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return JsonValue::Array(out);
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.file_name().unwrap_or_default().to_string_lossy().contains(':'))
        .collect();
    dirs.sort();
    for path in dirs {
        let Some(vid) = read_trim(&path.join("idVendor")) else {
            continue;
        };
        let pid = read_trim(&path.join("idProduct")).unwrap_or_default();
        if read_trim(&path.join("bDeviceClass")).as_deref() == Some("09") {
            continue;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        if usb_device_has_hid_interface(&name) {
            continue;
        }
        let vid_l = vid.trim_start_matches("0x").to_ascii_lowercase();
        let pid_l = pid.trim_start_matches("0x").to_ascii_lowercase();
        if vid_l == "0414" || vid_l == "1044" || (vid_l == "04d9" && pid_l == "8105") {
            continue; // Gigabyte RGB: always excluded, never offered
        }
        let vid_pid = format!("{vid_l}:{pid_l}");
        let product = read_trim(&path.join("product")).unwrap_or_default();
        let excluded = policy
            .usb_exclude
            .iter()
            .any(|ex| ex == &vid_l || ex == &vid_pid);
        let control = read_trim(&path.join("power/control")).unwrap_or_default();
        out.push(JsonValue::obj(vec![
            ("vid_pid", JsonValue::Str(vid_pid)),
            (
                "name",
                JsonValue::Str(if product.is_empty() {
                    name.clone()
                } else {
                    product
                }),
            ),
            ("device", JsonValue::Str(name)),
            ("power_control", JsonValue::Str(control)),
            ("excluded", JsonValue::Bool(excluded)),
        ]));
    }
    JsonValue::Array(out)
}
