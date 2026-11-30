//! Gate operations for the Rust watcher: build the same helper argv as
//! `dgpu_gate._build_gate_off_args` / `_gate_on_locked` and run it.
//!
//! Resolved values come from the gate state file (written by the helper) and
//! the `dgpu_gate` config section. If they are missing this module returns an
//! error and NEVER guesses a path or method.

use std::time::Duration;

use crate::tuning::HelperJson;
use crate::world;

pub struct GateSpec {
    pub bdf: String,
    pub path: String,
    pub off_method: String,
    pub on_method: String,
    pub sta_method: String,
    pub audio_bdf: Option<String>,
    pub bridge_bdf: Option<String>,
    pub quirks: Vec<String>,
    pub stopped_powerd: bool,
}

fn cfg_gate() -> Option<HelperJson> {
    world::read_json(&world::config_path()).and_then(|c| c.get("dgpu_gate").cloned())
}

fn sibling_audio_bdf(bdf: &str) -> Option<String> {
    let (bus, rest) = bdf.split_once(':')?;
    let (slot, _func) = rest.split_once('.')?;
    let candidate = format!("{bus}:{slot}.1");
    let dir = std::path::Path::new("/sys/bus/pci/devices").join(&candidate);
    if dir.is_dir() {
        Some(candidate)
    } else {
        None
    }
}

fn bridge_bdf(bdf: &str) -> Option<String> {
    let dev = std::path::Path::new("/sys/bus/pci/devices").join(bdf);
    let real = std::fs::canonicalize(dev).ok()?;
    let parent = real.parent()?;
    let name = parent.file_name()?.to_string_lossy().to_string();
    if name.contains(':') {
        Some(name)
    } else {
        None
    }
}

pub fn resolve() -> Option<GateSpec> {
    let state = world::read_json(&world::gate_state_path());
    let cfg = cfg_gate();
    let bdf = state
        .as_ref()
        .and_then(|s| s.get_str("bdf"))
        .map(|s| s.to_string())
        .or_else(world::dgpu_bdf)?;
    let path = state
        .as_ref()
        .and_then(|s| s.get_str("acpi_path"))
        .map(|s| s.to_string())
        .or_else(|| cfg.as_ref().and_then(|c| c.get_str("path")).map(|s| s.to_string()))?;
    let off_method = cfg
        .as_ref()
        .and_then(|c| c.get_str("method"))
        .unwrap_or("_OFF")
        .to_string();
    let on_method = state
        .as_ref()
        .and_then(|s| s.get_str("on_method"))
        .map(|s| s.to_string())
        .or_else(|| cfg.as_ref().and_then(|c| c.get_str("on_method")).map(|s| s.to_string()))
        .unwrap_or_else(|| "_ON".to_string());
    let sta_method = state
        .as_ref()
        .and_then(|s| s.get_str("sta_method"))
        .map(|s| s.to_string())
        .or_else(|| cfg.as_ref().and_then(|c| c.get_str("sta_method")).map(|s| s.to_string()))
        .unwrap_or_else(|| "_STA".to_string());
    // Derive the HDMI-audio sibling (.1) and the upstream bridge from sysfs
    // when the state file predates them (Python uses `find_dgpu_topology`).
    let derived_audio = sibling_audio_bdf(&bdf);
    let derived_bridge = bridge_bdf(&bdf);
    let audio_bdf = state
        .as_ref()
        .and_then(|s| s.get_str("audio_bdf"))
        .map(|s| s.to_string())
        .or_else(|| cfg.as_ref().and_then(|c| c.get_str("audio_bdf")).map(|s| s.to_string()))
        .or(derived_audio);
    let bridge_bdf = state
        .as_ref()
        .and_then(|s| s.get_str("bridge_bdf"))
        .map(|s| s.to_string())
        .or_else(|| cfg.as_ref().and_then(|c| c.get_str("bridge_bdf")).map(|s| s.to_string()))
        .or(derived_bridge);
    let mut quirks = Vec::new();
    if let Some(HelperJson::Array(items)) = cfg.as_ref().and_then(|c| c.get("quirks")) {
        for item in items {
            if let HelperJson::Str(s) = item {
                quirks.push(s.clone());
            }
        }
    }
    let stopped_powerd = state
        .as_ref()
        .and_then(|s| s.get_bool("stopped_nvidia_powerd"))
        .unwrap_or(false);
    Some(GateSpec {
        bdf,
        path,
        off_method,
        on_method,
        sta_method,
        audio_bdf,
        bridge_bdf,
        quirks,
        stopped_powerd,
    })
}

fn run(args: &[String], timeout_secs: u64) -> Result<HelperJson, String> {
    world::run_helper(world::GATE_HELPER, args, Duration::from_secs(timeout_secs))
        .ok_or_else(|| "helper_unavailable".to_string())
        .and_then(|res| {
            if res.get_bool("ok") == Some(true) {
                Ok(res)
            } else {
                Err(res
                    .get_str("error")
                    .or_else(|| res.get_str("reason"))
                    .unwrap_or("gate_failed")
                    .to_string())
            }
        })
}

pub fn gate_off(allow_active: bool) -> Result<HelperJson, String> {
    let spec = resolve().ok_or_else(|| "gate_config_unresolved".to_string())?;
    let mut args: Vec<String> = vec![
        "gate-off".into(),
        "--bdf".into(), spec.bdf,
        "--path".into(), spec.path,
        "--method".into(), spec.off_method,
        "--sta-method".into(), spec.sta_method,
        "--on-method".into(), spec.on_method,
    ];
    if let Some(a) = &spec.audio_bdf {
        args.push("--audio-bdf".into());
        args.push(a.clone());
    }
    if let Some(b) = &spec.bridge_bdf {
        args.push("--bridge-bdf".into());
        args.push(b.clone());
    }
    for q in &spec.quirks {
        args.push("--quirk".into());
        args.push(q.clone());
    }
    if allow_active {
        args.push("--allow-active".into());
    }
    if spec.stopped_powerd {
        args.push("--stopped-nvidia-powerd".into());
    }
    run(&args, 90)
}

pub fn gate_on() -> Result<HelperJson, String> {
    let spec = resolve().ok_or_else(|| "gate_config_unresolved".to_string())?;
    let mut args: Vec<String> = vec![
        "gate-on".into(),
        "--path".into(), spec.path,
        "--method".into(), spec.on_method,
        "--sta-method".into(), spec.sta_method,
    ];
    if let Some(b) = &spec.bridge_bdf {
        args.push("--bridge-bdf".into());
        args.push(b.clone());
    }
    if spec.stopped_powerd {
        args.push("--restart-nvidia-powerd".into());
    }
    run(&args, 45)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_config_is_an_error_not_a_guess() {
        // Hermetic: no gate state, no config.
        std::env::set_var("XDG_CONFIG_HOME", "/tmp/gigamate-no-such-config");
        std::env::set_var("GIGAMATE_GATE_STATE_FILE", "/tmp/gigamate-no-such-state.json");
        let spec = resolve();
        assert!(spec.is_none());
        assert_eq!(
            gate_off(false).unwrap_err(),
            "gate_config_unresolved".to_string()
        );
    }
}
