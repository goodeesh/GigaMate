//! AC/Battery internal display refresh-rate controller (KDE/GNOME Wayland).
//!
//! Applies `system_power.display.ac_hz` / `battery_hz` to the internal panel
//! (`eDP-*`) on power-source changes. KDE goes through `kscreen-doctor -j`;
//! GNOME through `org.gnome.Mutter.DisplayConfig`. Any other compositor is
//! marked `Unsupported` cleanly (no errors, plan §3.3).

use std::collections::HashMap;
use std::process::{Command, Stdio};

use gigamate_common::json::JsonValue;
use zbus::zvariant::OwnedValue;

const MUTTER_DEST: &str = "org.gnome.Mutter.DisplayConfig";
const MUTTER_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
const MUTTER_IFACE: &str = "org.gnome.Mutter.DisplayConfig";

#[derive(Clone, Debug, PartialEq)]
pub enum Backend {
    Kde,
    Gnome,
    Unsupported(String),
}

impl Backend {
    pub fn name(&self) -> &'static str {
        match self {
            Backend::Kde => "kde-kscreen",
            Backend::Gnome => "gnome-mutter",
            Backend::Unsupported(_) => "unsupported",
        }
    }
}

pub struct DisplayRefresh {
    pub enabled: bool,
    pub ac_hz: Option<u32>,
    pub battery_hz: Option<u32>,
    pub backend: Backend,
    pub desired_hz: Option<u32>,
    pub observed_hz: Option<u32>,
    /// Refresh rates the internal panel advertises at the current resolution,
    /// filled the last time the backend queried the compositor.
    pub available_hz: Vec<u32>,
    pub last_error: Option<String>,
    last_action: String,
    last_ac: Option<bool>,
}

fn display_field(cfg: &JsonValue, key: &str) -> Option<JsonValue> {
    cfg.get("system_power")
        .and_then(|sp| sp.get("display"))
        .and_then(|d| d.get(key))
        .cloned()
}

fn hz_field(cfg: &JsonValue, key: &str) -> Option<u32> {
    display_field(cfg, key)
        .and_then(|v| match v {
            JsonValue::Int(n) => u32::try_from(n).ok(),
            JsonValue::Float(f) => Some(f.round() as u32),
            _ => None,
        })
        .filter(|v| *v > 0)
}

fn enabled_field(cfg: &JsonValue) -> bool {
    matches!(display_field(cfg, "enabled"), Some(JsonValue::Bool(true)))
}

impl DisplayRefresh {
    pub fn from_config(cfg: &JsonValue) -> Self {
        Self {
            enabled: enabled_field(cfg),
            ac_hz: hz_field(cfg, "ac_hz"),
            battery_hz: hz_field(cfg, "battery_hz"),
            backend: detect_backend(),
            desired_hz: None,
            observed_hz: None,
            available_hz: Vec::new(),
            last_error: None,
            last_action: String::new(),
            last_ac: None,
        }
    }

    /// Re-read the display section. Forces one re-apply when it changed.
    pub fn reload(&mut self, cfg: &JsonValue) {
        let next = (enabled_field(cfg), hz_field(cfg, "ac_hz"), hz_field(cfg, "battery_hz"));
        if next != (self.enabled, self.ac_hz, self.battery_hz) {
            self.enabled = next.0;
            self.ac_hz = next.1;
            self.battery_hz = next.2;
            self.last_ac = None;
        }
    }

    /// Apply the configured refresh rate when the power source changes.
    pub fn tick(&mut self, ac: bool) {
        if !self.enabled {
            self.last_ac = Some(ac);
            return;
        }
        if self.last_ac == Some(ac) {
            return;
        }
        self.last_ac = Some(ac);
        self.apply(ac);
    }

    /// Re-apply even if the power source did not change (resume / manual).
    pub fn force_tick(&mut self, ac: bool) {
        self.last_ac = None;
        self.tick(ac);
    }

    fn apply(&mut self, ac: bool) {
        let desired = if ac { self.ac_hz } else { self.battery_hz };
        let Some(desired) = desired else {
            return; // nothing configured for this power source
        };
        self.desired_hz = Some(desired);
        let result = match &self.backend {
            Backend::Kde => kde_set_refresh(Some(desired)),
            Backend::Gnome => gnome_set_refresh(Some(desired)),
            Backend::Unsupported(reason) => Err(reason.clone()),
        };
        match result {
            Ok((observed, action, available)) => {
                self.observed_hz = observed;
                self.available_hz = available;
                self.last_error = None;
                self.last_action = action;
            }
            Err(err) => {
                self.last_error = Some(err);
            }
        }
    }

    pub fn status_json(&self) -> JsonValue {
        let opt_u32 = |v: Option<u32>| v.map(|n| JsonValue::Int(n as i64)).unwrap_or(JsonValue::Null);
        JsonValue::obj(vec![
            ("enabled", JsonValue::Bool(self.enabled)),
            ("backend", JsonValue::Str(self.backend.name().into())),
            ("ac_hz", opt_u32(self.ac_hz)),
            ("battery_hz", opt_u32(self.battery_hz)),
            ("desired_hz", opt_u32(self.desired_hz)),
            ("observed_hz", opt_u32(self.observed_hz)),
            (
                "available_hz",
                JsonValue::Array(
                    self.available_hz
                        .iter()
                        .map(|hz| JsonValue::Int(*hz as i64))
                        .collect(),
                ),
            ),
            (
                "last_error",
                self.last_error
                    .clone()
                    .map(JsonValue::Str)
                    .unwrap_or(JsonValue::Null),
            ),
            ("last_action", JsonValue::Str(self.last_action.clone())),
        ])
    }
}

fn detect_backend() -> Backend {
    let kde = Command::new("kscreen-doctor")
        .arg("-j")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if kde {
        return Backend::Kde;
    }
    if mutter_available() {
        return Backend::Gnome;
    }
    Backend::Unsupported(
        "no supported Wayland display backend (kscreen-doctor or Mutter DisplayConfig)".into(),
    )
}

fn mutter_available() -> bool {
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return false;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) else {
        return false;
    };
    proxy
        .call::<_, _, bool>("NameHasOwner", &(MUTTER_DEST,))
        .unwrap_or(false)
}

// ─────────────────────────────────────────────── KDE (kscreen-doctor) ──

fn kde_set_refresh(desired_hz: Option<u32>) -> Result<(Option<u32>, String, Vec<u32>), String> {
    let out = Command::new("kscreen-doctor")
        .arg("-j")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("kscreen-doctor: {e}"))?;
    if !out.status.success() {
        return Err("kscreen-doctor -j failed".into());
    }
    let doc = JsonValue::parse(&String::from_utf8_lossy(&out.stdout))
        .ok_or("kscreen-doctor returned invalid JSON")?;
    let outputs = doc.get_array("outputs").ok_or("kscreen JSON has no outputs")?;
    let output = outputs
        .iter()
        .find(|o| {
            o.get_str("name")
                .map(|n| is_internal_connector(n))
                .unwrap_or(false)
                && o.get_bool("connected").unwrap_or(true)
        })
        .ok_or("no internal display found")?;
    let name = output.get_str("name").unwrap_or("eDP-1").to_string();
    let current_id = output.get_str("currentModeId").map(str::to_string);
    let modes = output.get_array("modes").ok_or("kscreen JSON has no modes")?;

    let current = modes
        .iter()
        .find(|m| m.get_str("id") == current_id.as_deref())
        .or_else(|| modes.first());
    let (cur_w, cur_h) = current
        .and_then(|m| m.get("size"))
        .map(|s| (s.get_i64("width"), s.get_i64("height")))
        .unwrap_or((None, None));

    let target = desired_hz.map(|h| h as f64);
    let candidates: Vec<&JsonValue> = modes
        .iter()
        .filter(|m| {
            let size = m.get("size");
            match (cur_w, cur_h) {
                (Some(w), Some(h)) => {
                    size.and_then(|s| s.get_i64("width")) == Some(w)
                        && size.and_then(|s| s.get_i64("height")) == Some(h)
                }
                _ => true,
            }
        })
        .filter(|m| m.get_f64("refreshRate").is_some())
        .collect();
    let mut available: Vec<u32> = candidates
        .iter()
        .filter_map(|m| m.get_f64("refreshRate"))
        .map(|hz| hz.round() as u32)
        .collect();
    available.sort_by(|a, b| b.cmp(a));
    available.dedup();
    let chosen = candidates
        .iter()
        .copied()
        .min_by(|a, b| {
            let ra = a.get_f64("refreshRate").unwrap_or(0.0);
            let rb = b.get_f64("refreshRate").unwrap_or(0.0);
            match target {
                Some(t) => (ra - t).abs().partial_cmp(&(rb - t).abs()).unwrap_or(std::cmp::Ordering::Equal),
                None => rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal),
            }
        })
        .ok_or("no mode matches the current resolution")?;
    let mode_id = chosen.get_str("id").ok_or("mode without id")?;
    let refresh = chosen.get_f64("refreshRate").unwrap_or(0.0);

    if current_id.as_deref() == Some(mode_id) {
        return Ok((
            Some(refresh.round() as u32),
            format!("{name} already at {refresh:.0} Hz"),
            available,
        ));
    }
    let status = Command::new("kscreen-doctor")
        .arg(format!("output.{name}.mode.{mode_id}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("kscreen-doctor: {e}"))?;
    if !status.success() {
        return Err(format!("kscreen-doctor failed to set {name} mode {mode_id}"));
    }
    Ok((
        Some(refresh.round() as u32),
        format!("{name} → mode {mode_id} ({refresh:.0} Hz)"),
        available,
    ))
}

// ─────────────────────────────────────────── GNOME (Mutter DisplayConfig) ──

type MonitorId = (String, String, String, String);
type MutterMode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type MutterMonitor = (MonitorId, Vec<MutterMode>, HashMap<String, OwnedValue>);
type MutterLogical = (i32, i32, f64, u32, bool, Vec<MonitorId>, HashMap<String, OwnedValue>);
type ApplyMonitor = (String, String, HashMap<String, OwnedValue>);
type ApplyLogical = (i32, i32, f64, u32, bool, Vec<ApplyMonitor>);

fn own_bool(value: Option<&OwnedValue>) -> bool {
    value.and_then(|v| bool::try_from(v).ok()).unwrap_or(false)
}

fn current_mode(monitor: &MutterMonitor) -> Option<&MutterMode> {
    monitor
        .1
        .iter()
        .find(|m| own_bool(m.6.get("is-current")))
        .or_else(|| monitor.1.first())
}

fn gnome_set_refresh(desired_hz: Option<u32>) -> Result<(Option<u32>, String, Vec<u32>), String> {
    let conn = zbus::blocking::Connection::session()
        .map_err(|e| format!("session D-Bus unavailable: {e}"))?;
    let proxy = zbus::blocking::Proxy::new(&conn, MUTTER_DEST, MUTTER_PATH, MUTTER_IFACE)
        .map_err(|e| format!("Mutter DisplayConfig unavailable: {e}"))?;
    let (serial, monitors, logical, mut props): (
        u32,
        Vec<MutterMonitor>,
        Vec<MutterLogical>,
        HashMap<String, OwnedValue>,
    ) = proxy
        .call("GetCurrentState", &())
        .map_err(|e| format!("GetCurrentState failed: {e}"))?;

    let target_idx = monitors
        .iter()
        .position(|(id, _, _)| is_internal_connector(&id.0))
        .ok_or("no internal display found")?;
    let (target_id, modes, _) = &monitors[target_idx];
    let current = current_mode(&monitors[target_idx]).ok_or("internal display has no modes")?;
    let (cur_w, cur_h) = (current.1, current.2);
    let target = desired_hz.map(|h| h as f64);
    let candidates: Vec<&MutterMode> = modes.iter().filter(|m| m.1 == cur_w && m.2 == cur_h).collect();
    let mut available: Vec<u32> = candidates.iter().map(|m| m.3.round() as u32).collect();
    available.sort_by(|a, b| b.cmp(a));
    available.dedup();
    let chosen = candidates
        .iter()
        .copied()
        .min_by(|a, b| match target {
            Some(t) => (a.3 - t)
                .abs()
                .partial_cmp(&(b.3 - t).abs())
                .unwrap_or(std::cmp::Ordering::Equal),
            None => b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal),
        })
        .ok_or("no mode matches the current resolution")?;

    let mode_for = |connector: &str| -> Option<String> {
        monitors
            .iter()
            .find(|(id, _, _)| id.0 == connector)
            .and_then(current_mode)
            .map(|m| m.0.clone())
    };

    let new_logical: Vec<ApplyLogical> = logical
        .iter()
        .map(|(x, y, scale, transform, primary, mons, _)| {
            let list: Vec<ApplyMonitor> = mons
                .iter()
                .filter_map(|id| {
                    let mode = if id.0 == target_id.0 {
                        chosen.0.clone()
                    } else {
                        mode_for(&id.0)?
                    };
                    Some((id.0.clone(), mode, HashMap::new()))
                })
                .collect();
            (*x, *y, *scale, *transform, *primary, list)
        })
        .collect();

    let mut apply_props: HashMap<String, OwnedValue> = HashMap::new();
    if let Some(layout) = props.remove("layout-mode") {
        apply_props.insert("layout-mode".into(), layout);
    }
    // Method 1 = temporary: never overwrite the user's saved monitor config.
    proxy
        .call::<_, _, ()>("ApplyMonitorsConfig", &(serial, 1u32, new_logical, apply_props))
        .map_err(|e| format!("ApplyMonitorsConfig failed: {e}"))?;
    Ok((
        Some(chosen.3.round() as u32),
        format!("{} → mode {} ({:.0} Hz)", target_id.0, chosen.0, chosen.3),
        available,
    ))
}

fn is_internal_connector(name: &str) -> bool {
    name.starts_with("eDP-") || name.starts_with("LVDS-") || name.starts_with("DSI-")
}
