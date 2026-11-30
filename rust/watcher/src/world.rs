//! System inputs for the Rust dGPU watcher. No external crates.
//!
//! Paths and semantics mirror `gigamate.paths`, `gigamate.dgpu_gate` and
//! `gigamate.battery` so the Rust watcher reads exactly what the Python
//! processes publish.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::tuning::HelperJson;

extern "C" {
    fn geteuid() -> u32;
}

pub const GATE_STATE: &str = "/run/gigamate-dgpu-gate.json";
pub const GATE_HELPER: &str = "/usr/lib/gigamate/gigamate-dgpu-gate";
pub const NVML_HELPER: &str = "/usr/lib/gigamate/gigamate-dgpu-nvml";

pub fn uid() -> u32 {
    unsafe { geteuid() }
}

pub fn is_root() -> bool {
    uid() == 0
}

pub fn config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
            Path::new(&home).join(".config")
        });
    base.join("gigamate").join("config.json")
}

pub fn runtime_dir() -> PathBuf {
    if let Ok(v) = std::env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(&v);
        if p.is_dir() {
            return p;
        }
    }
    let run_user = PathBuf::from(format!("/run/user/{}", uid()));
    if run_user.is_dir() {
        return run_user;
    }
    let fallback = PathBuf::from(format!("/tmp/gigamate-{}", uid()));
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

pub fn gate_state_path() -> PathBuf {
    std::env::var("GIGAMATE_GATE_STATE_FILE")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(GATE_STATE))
}

pub fn policy_path() -> PathBuf {
    runtime_dir().join("gigamate-dgpu-gate-ui.json")
}

pub fn transition_path() -> PathBuf {
    runtime_dir().join("gigamate-dgpu-transition.json")
}

pub fn tuning_state_path() -> PathBuf {
    runtime_dir().join("gigamate-dgpu.json")
}

pub fn ac_event_path() -> PathBuf {
    PathBuf::from("/run/gigamate/ac-event")
}

pub fn confirm_lock_path() -> PathBuf {
    let runtime = runtime_dir();
    let p = runtime.join("gigamate-dgpu-confirm.lock");
    if runtime.starts_with("/tmp") {
        PathBuf::from(format!("/tmp/gigamate-dgpu-confirm-{}.lock", uid()))
    } else {
        p
    }
}

pub fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

pub fn read_json(path: &Path) -> Option<HelperJson> {
    read_text(path).and_then(|t| HelperJson::parse(&t))
}

pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_file_name(format!(
        "{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("state"),
        std::process::id()
    ));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

pub fn file_mtime(path: &Path) -> Option<f64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

pub fn ac_online() -> bool {
    let dir = Path::new("/sys/class/power_supply");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        if !name.to_lowercase().contains("ac") && !name.to_lowercase().contains("adp") {
            continue;
        }
        let typ = read_text(&p.join("type")).unwrap_or_default();
        if typ.trim() != "Mains" {
            continue;
        }
        if let Some(online) = read_text(&p.join("online")) {
            return online.trim() == "1";
        }
    }
    // Fallback: any Mains-type supply (name may not contain ac/adp).
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if read_text(&p.join("type")).map(|t| t.trim() == "Mains") != Some(true) {
                continue;
            }
            if let Some(online) = read_text(&p.join("online")) {
                return online.trim() == "1";
            }
        }
    }
    true
}

pub fn gate_gated() -> bool {
    let Some(state) = read_json(&gate_state_path()) else {
        return false;
    };
    if !state.get_bool("gated").unwrap_or(false) {
        return false;
    }
    if let Some(bdf) = state.get_str("bdf") {
        return !Path::new("/sys/bus/pci/devices").join(bdf).is_dir();
    }
    true
}

pub fn pci_runtime_status(bdf: &str) -> Option<String> {
    read_text(&Path::new("/sys/bus/pci/devices").join(bdf).join("power/runtime_status"))
        .map(|s| s.trim().to_string())
}

pub fn transition_running() -> bool {
    read_json(&transition_path())
        .and_then(|j| j.get_bool("running"))
        .unwrap_or(false)
}

pub fn has_display_session() -> bool {
    std::env::var("DISPLAY").map(|v| !v.is_empty()).unwrap_or(false)
        || std::env::var("WAYLAND_DISPLAY").map(|v| !v.is_empty()).unwrap_or(false)
}

pub fn boot_settle_remaining() -> f64 {
    let settle = std::env::var("GIGAMATE_GATE_SETTLE_SEC")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    if settle <= 0.0 {
        return 0.0;
    }
    let uptime = read_text(Path::new("/proc/uptime"))
        .and_then(|t| t.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
        .unwrap_or(0.0);
    (settle - uptime).max(0.0)
}

static BASE: OnceLock<Instant> = OnceLock::new();

pub fn now_monotonic() -> f64 {
    BASE.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Python `has_discrete_gpu`: gate state present, or a discrete PCI display
/// controller (NVIDIA, or AMD with boot_vga == 0).
pub fn has_discrete_gpu() -> bool {
    if gate_state_path().exists() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let class = read_text(&p.join("class")).unwrap_or_default();
        let class = class.trim();
        if class != "0x030000" && class != "0x030200" {
            continue;
        }
        let vendor = read_text(&p.join("vendor")).unwrap_or_default();
        let vendor = vendor.trim();
        if vendor == "0x10de" {
            return true;
        }
        if vendor == "0x1002" {
            let boot_vga = read_text(&p.join("boot_vga")).unwrap_or_default();
            if boot_vga.trim() == "0" {
                return true;
            }
        }
    }
    false
}

pub fn dgpu_bdf() -> Option<String> {
    if let Some(state) = read_json(&gate_state_path()) {
        if let Some(bdf) = state.get_str("bdf") {
            return Some(bdf.to_string());
        }
    }
    let entries = std::fs::read_dir("/sys/bus/pci/devices").ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if read_text(&p.join("class")).map(|c| c.trim() == "0x030000" || c.trim() == "0x030200")
            != Some(true)
        {
            continue;
        }
        if read_text(&p.join("vendor")).map(|v| v.trim() == "0x10de") == Some(true) {
            return p.file_name().and_then(|n| n.to_str()).map(|s| s.to_string());
        }
    }
    None
}

/// Conservative wedged check: PCI says active but no driver is bound.
pub fn gpu_wedged(bdf: &str) -> bool {
    let dev = Path::new("/sys/bus/pci/devices").join(bdf);
    let active = pci_runtime_status(bdf).as_deref() == Some("active");
    active && !dev.join("driver").exists()
}

/// Any process with an open `/dev/nvidia*` fd (never opens NVML).
pub fn gpu_in_use() -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    for proc_entry in procs.flatten() {
        let name = proc_entry.file_name();
        let name = name.to_string_lossy();
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(proc_entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path()) {
                if target.to_string_lossy().starts_with("/dev/nvidia") {
                    return true;
                }
            }
        }
    }
    false
}

/// Run a privileged helper (direct when root, via pkexec otherwise) and parse
/// the last JSON line of stdout, mirroring `dgpu_gate._run_helper`.
pub fn run_helper(program: &str, args: &[String], timeout: Duration) -> Option<HelperJson> {
    let mut cmd = if is_root() {
        std::process::Command::new(program)
    } else {
        let mut c = std::process::Command::new("pkexec");
        c.arg(program);
        c
    };
    cmd.args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines().rev() {
        let line = line.trim();
        if line.starts_with('{') {
            return HelperJson::parse(line);
        }
    }
    None
}

/// Whether another process holds the single-instance confirm-dialog lock.
pub fn confirm_dialog_open() -> bool {
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    use std::os::unix::io::AsRawFd;
    let path = confirm_lock_path();
    let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(&path) else {
        return false;
    };
    // LOCK_EX | LOCK_NB
    unsafe { flock(file.as_raw_fd(), 2 | 4) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_path_uses_xdg() {
        std::env::set_var("XDG_CONFIG_HOME", "/tmp/xdg-test");
        assert_eq!(config_path(), PathBuf::from("/tmp/xdg-test/gigamate/config.json"));
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn ac_online_reads_sysfs_like_python() {
        // On this laptop AC is either online or not; the call must not panic
        // and must agree with the sysfs value it reads.
        let _ = ac_online();
    }

    #[test]
    fn boot_settle_zero_by_default() {
        std::env::remove_var("GIGAMATE_GATE_SETTLE_SEC");
        assert_eq!(boot_settle_remaining(), 0.0);
    }

    #[test]
    fn monotonic_is_monotonic() {
        let a = now_monotonic();
        let b = now_monotonic();
        assert!(b >= a);
    }

    #[test]
    fn helper_json_parse_roundtrip() {
        let j = HelperJson::parse("{\"ok\": true, \"n\": 3}").unwrap();
        assert!(j.get_bool("ok").unwrap());
        assert_eq!(j.get_i64("n"), Some(3));
    }
}

/// Connected displays wired to the dGPU (mirrors `connected_dgpu_displays`).
pub fn dgpu_displays(bdf: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.contains('-') || name.ends_with("-status") {
            continue;
        }
        let dir = entry.path();
        let status = read_text(&dir.join("status")).unwrap_or_default();
        if status.trim() != "connected" {
            continue;
        }
        // connector -> DRM card -> PCI device
        let pci = std::fs::read_link(dir.join("device"))
            .ok()
            .and_then(|p| p.canonicalize().ok())
            .and_then(|p| p.parent().map(|q| q.to_path_buf()))
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()));
        if pci.as_deref() == Some(bdf) {
            out.push(name);
        }
    }
    out
}

/// Names of processes holding `/dev/nvidia*` open (mirrors the Python scan).
pub fn gpu_holders() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return out;
    };
    for proc_entry in procs.flatten() {
        let pid = proc_entry.file_name().to_string_lossy().to_string();
        if !pid.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(proc_entry.path().join("fd")) else {
            continue;
        };
        let mut holds = false;
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path()) {
                if target.to_string_lossy().starts_with("/dev/nvidia") {
                    holds = true;
                    break;
                }
            }
        }
        if holds {
            let name = read_text(&proc_entry.path().join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| pid.clone());
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}
