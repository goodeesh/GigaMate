//! Per-profile internal display refresh-rate controller (KDE/GNOME Wayland).
//!
//! Applies the active ACPI profile's `display_hz` (from
//! `system_power.profiles.<id>.{common,ac,battery}` respecting
//! `split_ac_dc`, falling back to the legacy flat
//! `system_power.display.{ac_hz,battery_hz}`) to the internal panel (`eDP-*`)
//! on profile/power-source changes. The internal panel's real modes are
//! probed read-only on startup and on demand — even when the feature is
//! disabled — strictly filtering to the internal connector so external
//! monitors never pollute the list. KDE goes through `kscreen-doctor -j`;
//! GNOME through `org.gnome.Mutter.DisplayConfig`. Any other compositor is
//! marked `Unsupported` cleanly (no errors).

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

/// Per-profile display intent parsed from `system_power.profiles.<id>`.
#[derive(Clone, Debug, Default, PartialEq)]
struct ProfileDisplay {
    split_ac_dc: bool,
    common: Option<u32>,
    ac: Option<u32>,
    battery: Option<u32>,
}

pub struct DisplayRefresh {
    pub enabled: bool,
    /// Legacy flat fallback (`system_power.display.{ac_hz,battery_hz}`).
    pub ac_hz: Option<u32>,
    pub battery_hz: Option<u32>,
    pub backend: Backend,
    pub desired_hz: Option<u32>,
    pub observed_hz: Option<u32>,
    /// Refresh rates the internal panel advertises at the current resolution,
    /// filled the last time the backend queried the compositor.
    pub available_hz: Vec<u32>,
    /// Internal connector name (e.g. `"eDP-1"`) from the last probe.
    pub connector: Option<String>,
    /// Panel refresh right now (from the last probe or apply).
    pub current_hz: Option<u32>,
    pub active_profile_id: i64,
    profiles: HashMap<String, ProfileDisplay>,
    pub last_error: Option<String>,
    last_action: String,
    last_ac: Option<bool>,
    last_probe: Option<Instant>,
}

const PROBE_STALE: Duration = Duration::from_secs(60);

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
    // v2 master switch lives at system_power.display_refresh_enabled; only fall
    // back to legacy system_power.display.enabled when the v2 key is absent so
    // an explicit v2 `false` is never overridden by a stale legacy `true`.
    cfg.get("system_power")
        .and_then(|sp| sp.get_bool("display_refresh_enabled"))
        .or_else(|| match display_field(cfg, "enabled") {
            Some(JsonValue::Bool(b)) => Some(b),
            _ => None,
        })
        .unwrap_or(false)
}

fn hz_of(value: Option<&JsonValue>) -> Option<u32> {
    value
        .and_then(|v| match v {
            JsonValue::Int(n) => u32::try_from(*n).ok(),
            JsonValue::Float(f) => Some(f.round() as u32),
            _ => None,
        })
        .filter(|v| *v > 0)
}

fn parse_profile_display(cfg: &JsonValue) -> HashMap<String, ProfileDisplay> {
    let mut out = HashMap::new();
    let Some(profiles) = cfg
        .get("system_power")
        .and_then(|sp| sp.get("profiles"))
        .and_then(JsonValue::as_object)
    else {
        return out;
    };
    for (id, entry) in profiles {
        out.insert(
            id.clone(),
            ProfileDisplay {
                split_ac_dc: entry.get_bool("split_ac_dc").unwrap_or(false),
                common: hz_of(entry.get("common").and_then(|c| c.get("display_hz"))),
                ac: hz_of(entry.get("ac").and_then(|c| c.get("display_hz"))),
                battery: hz_of(entry.get("battery").and_then(|c| c.get("display_hz"))),
            },
        );
    }
    out
}

fn active_profile_field(cfg: &JsonValue) -> i64 {
    cfg.get("system_power")
        .and_then(|sp| sp.get_i64("active_profile_id"))
        .or_else(|| cfg.get_i64("acpi_profile"))
        .unwrap_or(1)
}

impl DisplayRefresh {
    pub fn from_config(cfg: &JsonValue) -> Self {
        let mut me = Self {
            enabled: enabled_field(cfg),
            ac_hz: hz_field(cfg, "ac_hz"),
            battery_hz: hz_field(cfg, "battery_hz"),
            backend: detect_backend(),
            desired_hz: None,
            observed_hz: None,
            available_hz: Vec::new(),
            connector: None,
            current_hz: None,
            active_profile_id: active_profile_field(cfg),
            profiles: parse_profile_display(cfg),
            last_error: None,
            last_action: String::new(),
            last_ac: None,
            last_probe: None,
        };
        // Probe the internal panel even when disabled, so the UI can show
        // real modes (e.g. 60/90 Hz) before the user enables switching.
        me.probe();
        me
    }

    /// Re-read the display section. Forces one re-apply when it changed.
    pub fn reload(&mut self, cfg: &JsonValue) {
        let next_profiles = parse_profile_display(cfg);
        let next_id = active_profile_field(cfg);
        let next = (
            enabled_field(cfg),
            hz_field(cfg, "ac_hz"),
            hz_field(cfg, "battery_hz"),
        );
        if next != (self.enabled, self.ac_hz, self.battery_hz)
            || next_profiles != self.profiles
            || next_id != self.active_profile_id
        {
            self.enabled = next.0;
            self.ac_hz = next.1;
            self.battery_hz = next.2;
            self.profiles = next_profiles;
            self.active_profile_id = next_id;
            self.last_ac = None;
        }
    }

    /// Desired Hz for a power source under the active profile, falling back
    /// to the legacy flat fields when the profile sets none.
    pub fn desired_for(&self, ac: bool) -> Option<u32> {
        if let Some(p) = self.profiles.get(&self.active_profile_id.to_string()) {
            let v = if p.split_ac_dc {
                if ac { p.ac } else { p.battery }
            } else {
                p.common
            };
            if v.is_some() {
                return v;
            }
        }
        if ac { self.ac_hz } else { self.battery_hz }
    }

    /// Read-only probe of the internal panel (no mode is changed). Runs when
    /// modes are unknown or the last probe is older than `PROBE_STALE`.
    pub fn probe(&mut self) {
        let stale = self
            .last_probe
            .map(|t| t.elapsed() >= PROBE_STALE)
            .unwrap_or(true);
        if !stale {
            return;
        }
        self.last_probe = Some(Instant::now());
        let result = match &self.backend {
            Backend::Kde => kde_probe(),
            Backend::Gnome => gnome_probe(),
            Backend::Unsupported(reason) => Err(reason.clone()),
        };
        match result {
            Ok((connector, current, available)) => {
                self.connector = Some(connector);
                self.current_hz = current;
                if self.observed_hz.is_none() {
                    self.observed_hz = current;
                }
                self.available_hz = available;
            }
            Err(err) => {
                if self.available_hz.is_empty() {
                    self.last_error = Some(err);
                }
            }
        }
    }

    /// Apply the configured refresh rate when the power source changes.
    pub fn tick(&mut self, ac: bool) {
        self.probe();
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
        self.last_probe = None;
        self.tick(ac);
    }

    fn apply(&mut self, ac: bool) {
        let Some(desired) = self.desired_for(ac) else {
            return; // nothing configured for this profile/power source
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
                self.current_hz = observed;
                self.available_hz = available;
                self.last_error = None;
                self.last_action = action;
                self.last_probe = Some(Instant::now());
            }
            Err(err) => {
                self.last_error = Some(err);
            }
        }
    }

    pub fn status_json(&self) -> JsonValue {
        let opt_u32 = |v: Option<u32>| v.map(|n| JsonValue::Int(n as i64)).unwrap_or(JsonValue::Null);
        let supported = !matches!(self.backend, Backend::Unsupported(_));
        JsonValue::obj(vec![
            ("enabled", JsonValue::Bool(self.enabled)),
            ("supported", JsonValue::Bool(supported)),
            ("backend", JsonValue::Str(self.backend.name().into())),
            (
                "connector",
                self.connector
                    .clone()
                    .map(JsonValue::Str)
                    .unwrap_or(JsonValue::Null),
            ),
            ("current_hz", opt_u32(self.current_hz.or(self.observed_hz))),
            ("active_profile_id", JsonValue::Int(self.active_profile_id)),
            // Legacy flat keys now resolve through the active profile.
            ("ac_hz", opt_u32(self.desired_for(true))),
            ("battery_hz", opt_u32(self.desired_for(false))),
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

/// Read-only: `(connector, current_hz, available_hz)` for the internal
/// panel at its current resolution. External outputs are never consulted.
fn kde_probe() -> Result<(String, Option<u32>, Vec<u32>), String> {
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
            o.get_str("name").is_some_and(is_internal_connector)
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
    let current_hz = current
        .and_then(|m| m.get_f64("refreshRate"))
        .map(|hz| hz.round() as u32);
    let mut available: Vec<u32> = modes
        .iter()
        .filter(|m| match (cur_w, cur_h) {
            (Some(w), Some(h)) => {
                m.get("size").and_then(|s| s.get_i64("width")) == Some(w)
                    && m.get("size").and_then(|s| s.get_i64("height")) == Some(h)
            }
            _ => true,
        })
        .filter_map(|m| m.get_f64("refreshRate"))
        .map(|hz| hz.round() as u32)
        .filter(|hz| *hz > 0)
        .collect();
    available.sort_unstable();
    available.dedup();
    Ok((name, current_hz, available))
}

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
            o.get_str("name").is_some_and(is_internal_connector)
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
    available.sort_unstable();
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

/// Read-only: `(connector, current_hz, available_hz)` for the built-in
/// panel. A monitor counts as internal when its connector is `eDP*`/
/// `LVDS*`/`DSI*` or Mutter flags it `is-built-in`; external monitors are
/// never consulted.
fn gnome_probe() -> Result<(String, Option<u32>, Vec<u32>), String> {
    let conn = zbus::blocking::Connection::session()
        .map_err(|e| format!("session D-Bus unavailable: {e}"))?;
    let proxy = zbus::blocking::Proxy::new(&conn, MUTTER_DEST, MUTTER_PATH, MUTTER_IFACE)
        .map_err(|e| format!("Mutter DisplayConfig unavailable: {e}"))?;
    let (_serial, monitors, _logical, _props): (
        u32,
        Vec<MutterMonitor>,
        Vec<MutterLogical>,
        HashMap<String, OwnedValue>,
    ) = proxy
        .call("GetCurrentState", &())
        .map_err(|e| format!("GetCurrentState failed: {e}"))?;
    let target = monitors
        .iter()
        .find(|(id, _, props)| {
            is_internal_connector(&id.0) || own_bool(props.get("is-built-in"))
        })
        .ok_or("no internal display found")?;
    let current = current_mode(target).ok_or("internal display has no modes")?;
    let (cur_w, cur_h) = (current.1, current.2);
    let current_hz = Some(current.3.round() as u32);
    let mut available: Vec<u32> = target
        .1
        .iter()
        .filter(|m| m.1 == cur_w && m.2 == cur_h)
        .map(|m| m.3.round() as u32)
        .filter(|hz| *hz > 0)
        .collect();
    available.sort_unstable();
    available.dedup();
    Ok((target.0.0.clone(), current_hz, available))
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
    available.sort_unstable();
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
