//! Shared system plumbing for the GigaMate Rust core (no external crates).

use std::path::{Path, PathBuf};

pub fn uid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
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

pub fn state_path() -> PathBuf {
    runtime_dir().join(format!("gigamate-state-{}.json", uid()))
}

pub fn ac_event_path() -> PathBuf {
    PathBuf::from("/run/gigamate/ac-event")
}

pub fn gate_state_path() -> PathBuf {
    std::env::var("GIGAMATE_GATE_STATE_FILE")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/gigamate-dgpu-gate.json"))
}

pub fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

pub fn read_trim(path: &Path) -> Option<String> {
    read_text(path).map(|s| s.trim().to_string())
}

pub fn write_value(path: &Path, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(path)?;
    f.write_all(value.as_bytes())?;
    f.write_all(b"\n")?;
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

pub fn ac_online() -> bool {
    let dir = Path::new("/sys/class/power_supply");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    let mut saw_mains = false;
    for entry in entries.flatten() {
        let p = entry.path();
        if read_trim(&p.join("type")).as_deref() != Some("Mains") {
            continue;
        }
        saw_mains = true;
        if let Some(online) = read_trim(&p.join("online")) {
            return online == "1";
        }
    }
    if saw_mains {
        return true;
    }
    true
}

pub fn gpu_bdf() -> Option<String> {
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

pub fn gpu_runtime_status() -> Option<String> {
    let bdf = gpu_bdf()?;
    read_trim(&Path::new("/sys/bus/pci/devices").join(bdf).join("power/runtime_status"))
}

pub fn gate_gated() -> bool {
    let Some(state) = read_text(&gate_state_path()) else {
        return false;
    };
    if !state.contains("\"gated\": true") {
        return false;
    }
    match (
        state.split("\"bdf\": \"").nth(1).and_then(|s| s.split('"').next()),
        state.split("\"bdf\": \"").nth(1),
    ) {
        (Some(bdf), Some(_)) => !Path::new("/sys/bus/pci/devices").join(bdf).is_dir(),
        _ => true,
    }
}

pub fn transition_running() -> bool {
    read_text(&runtime_dir().join("gigamate-dgpu-transition.json"))
        .map(|t| t.contains("\"running\": true"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute() {
        assert!(config_path().is_absolute());
        assert!(state_path().is_absolute());
    }

    #[test]
    fn ac_online_does_not_panic() {
        let _ = ac_online();
    }
}
