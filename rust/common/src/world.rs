//! Unified path and sysfs helpers shared across GigaMate Rust crates (zero external crates).

use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use crate::json::JsonValue;

pub const GATE_STATE: &str = "/run/gigamate-dgpu-gate.json";

extern "C" {
    fn geteuid() -> u32;
    fn flock(fd: i32, op: i32) -> i32;
}

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const LOCK_UN: i32 = 8;

pub fn uid() -> u32 {
    unsafe { geteuid() }
}

pub fn is_root() -> bool {
    uid() == 0
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
            Path::new(&home).join(".config")
        });
    base.join("gigamate")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn config_lock_path() -> PathBuf {
    config_dir().join("config.lock")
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

pub fn ac_event_path() -> PathBuf {
    PathBuf::from("/run/gigamate/ac-event")
}

pub fn gate_state_path() -> PathBuf {
    std::env::var("GIGAMATE_GATE_STATE_FILE")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(GATE_STATE))
}

pub fn transition_lock_path() -> PathBuf {
    runtime_dir().join("gigamate-dgpu-transition.lock")
}

pub fn transition_state_path() -> PathBuf {
    runtime_dir().join("gigamate-dgpu-transition.json")
}

pub fn dgpu_window_lock_path() -> PathBuf {
    runtime_dir().join("gigamate-dgpu-window.lock")
}

pub fn dgpu_window_socket_path() -> PathBuf {
    runtime_dir().join(format!("gigamate-dgpu-window-{}.sock", uid()))
}

pub fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

pub fn read_trim(path: &Path) -> Option<String> {
    read_text(path).map(|s| s.trim().to_string())
}

pub fn read_json(path: &Path) -> Option<JsonValue> {
    read_text(path).and_then(|t| JsonValue::parse(&t))
}

pub fn write_value(path: &Path, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(path)?;
    // One write: sysfs `store` handlers reject a separate trailing newline.
    f.write_all(format!("{value}\n").as_bytes())?;
    f.flush()
}

pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state");
    let tmp = path.with_file_name(format!("{name}.tmp.{}", std::process::id()));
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

static BASE: OnceLock<Instant> = OnceLock::new();

pub fn now_monotonic() -> f64 {
    BASE.get_or_init(Instant::now).elapsed().as_secs_f64()
}

pub fn ac_online() -> bool {
    let dir = Path::new("/sys/class/power_supply");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let lower = name.to_lowercase();
        if !lower.contains("ac") && !lower.contains("adp") {
            continue;
        }
        if read_trim(&p.join("type")).as_deref() != Some("Mains") {
            continue;
        }
        if let Some(online) = read_trim(&p.join("online")) {
            return online == "1";
        }
    }
    // Fallback: any Mains-type supply (name may not contain ac/adp).
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if read_trim(&p.join("type")).as_deref() != Some("Mains") {
                continue;
            }
            if let Some(online) = read_trim(&p.join("online")) {
                return online == "1";
            }
        }
    }
    true
}

pub fn is_ac_online() -> bool {
    ac_online()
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

pub fn transition_running() -> bool {
    // Check cross-process flock first (read-only open avoids emitting IN_CLOSE_WRITE),
    // then fall back to non-stale transition JSON.
    let lock_path = transition_lock_path();
    if let Ok(file) = std::fs::OpenOptions::new().read(true).open(&lock_path) {
        if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) != 0 } {
            return true;
        }
        unsafe { flock(file.as_raw_fd(), LOCK_UN) };
    }
    let Some(j) = read_json(&transition_state_path()) else {
        return false;
    };
    if j.get_bool("running") != Some(true) {
        return false;
    }
    if let Some(updated_at) = j.get_f64("updated_at") {
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if wall > 0.0 && (wall - updated_at) > 150.0 {
            return false;
        }
    }
    true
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

pub fn dgpu_sysfs_pci() -> Option<PathBuf> {
    let bdf = dgpu_bdf()?;
    let path = Path::new("/sys/bus/pci/devices").join(bdf);
    if path.is_dir() {
        Some(path)
    } else {
        None
    }
}

/// Connected displays wired to the dGPU (mirrors `connected_dgpu_displays`).
pub fn dgpu_displays(bdf: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    let gpu_real = std::fs::canonicalize(Path::new("/sys/bus/pci/devices").join(bdf)).ok();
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
        // connector -> DRM card -> PCI device (e.g. .../0000:64:00.0/drm/card0)
        let card_dev = std::fs::canonicalize(dir.join("device")).ok();
        let pci_dev = std::fs::canonicalize(dir.join("device/device")).ok();
        let matches = match (&gpu_real, &card_dev, &pci_dev) {
            (Some(g), _, Some(p)) if p == g => true,
            (Some(g), Some(c), _) => c == g || c.starts_with(g),
            _ => card_dev
                .as_ref()
                .and_then(|c| c.parent())
                .and_then(|p| p.parent())
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                == Some(bdf),
        };
        if matches {
            out.push(name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute() {
        assert!(config_dir().is_absolute());
        assert!(config_path().is_absolute());
        assert!(config_lock_path().is_absolute());
        assert!(runtime_dir().is_absolute());
        assert!(ac_event_path().is_absolute());
        assert!(transition_lock_path().is_absolute());
        assert!(transition_state_path().is_absolute());
    }

    #[test]
    fn ac_online_does_not_panic() {
        let _ = ac_online();
        let _ = is_ac_online();
    }

    #[test]
    fn monotonic_is_monotonic() {
        let a = now_monotonic();
        let b = now_monotonic();
        assert!(b >= a);
    }

    #[test]
    fn write_value_uses_one_write() {
        let path = std::env::temp_dir().join(format!(
            "gigamate-common-write-value-{}.txt",
            std::process::id()
        ));
        std::fs::write(&path, "old").unwrap();
        write_value(&path, "75").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "75\n");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn write_atomic_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "gigamate-common-write-atomic-{}.txt",
            std::process::id()
        ));
        write_atomic(&path, "hello").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
        let _ = std::fs::remove_file(path);
    }
}
