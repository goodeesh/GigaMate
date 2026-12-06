//! Overview dashboard port (`src/gigamate/ui/pages/dashboard_page.py`).
//!
//! Load path mirrors Qt `_refresh_telemetry`: `snapshot(overview=…)` (5 s),
//! `capabilities.get` with a 10 s cache, `power_limits.get` for the envelope
//! matrix. Profile switching is synchronous `profile.set` with the high-power
//! guard, like Qt `_select_profile`.
//!
//! Documented simplifications (same RPCs): arc gauges and session sparklines
//! render as proportional bars + bar strips (kit-styled) instead of canvas
//! arcs — canvas paint for gauges/V/F curves lands with the GPU page, where
//! the paint API can be verified in one batch. The 1.5 s Qt timer becomes
//! refresh-on-show plus a manual Refresh button (no background polling in
//! the experiment shell yet).

use std::time::{Duration, Instant};

use gpui::{div, prelude::*, px, rgb, ClickEvent, Context, DefiniteLength, Div, Window};
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::CenterApp;

const PROFILE_NAMES: [(i64, &str); 4] = [
    (0, "Quiet"),
    (1, "Balanced"),
    (2, "Performance"),
    (3, "Gaming"),
];

fn num(v: &JsonValue) -> Option<f64> {
    match v {
        JsonValue::Int(n) => Some(*n as f64),
        JsonValue::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

fn fetch_snapshot(foreground: bool) -> Option<JsonValue> {
    ipc::rpc(
        "snapshot",
        Duration::from_secs(5),
        &[("overview", JsonValue::Bool(foreground))],
    )
    .ok()
}

fn fetch_caps() -> Option<JsonValue> {
    ipc::rpc(
        "capabilities.get",
        Duration::from_secs(5),
        &[("refresh", JsonValue::Bool(false))],
    )
    .ok()
    .filter(|v| v.get_bool("ok") == Some(true))
}

fn push_hist(hist: &mut Vec<f32>, v: f32) {
    hist.push(v);
    if hist.len() > 30 {
        hist.drain(..hist.len() - 30);
    }
}

fn profiles_from(items: Option<&[JsonValue]>) -> Vec<(i64, String)> {
    let mut out = Vec::new();
    if let Some(list) = items {
        for e in list {
            if let Some(pid) = e.get_i64("id") {
                out.push((
                    pid,
                    e.get_str("name")
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("Profile {pid}")),
                ));
            }
        }
    }
    out.sort_by_key(|(p, _)| *p);
    out
}

fn format_eta(minutes: Option<f64>) -> String {
    match minutes {
        Some(m) if (0.0..100000.0).contains(&m) => {
            let total = (m.round() as i64).max(1);
            let (h, min) = (total / 60, total % 60);
            if h > 0 && min > 0 {
                format!("{h} h {min} min")
            } else if h > 0 {
                format!("{h} h")
            } else {
                format!("{min} min")
            }
        }
        _ => "—".to_string(),
    }
}

pub struct FanTile {
    pub rpm: Option<f32>,
    pub sub: String,
}

pub struct BatteryCard {
    pub pct: i32,
    pub health: String,
    pub cap: String,
    pub rate: String,
    pub eta: String,
}

#[derive(Clone)]
pub struct Envelope {
    pub cpu_w: i32,
    pub gpu_w: i32,
    pub combined_w: i32,
    pub max_w: i32,
    pub gated: bool,
    pub ac_mode: String,
    pub sub: String,
    pub custom_line: String,
    pub battery_notice: bool,
}

pub struct MatrixRow {
    pub pid: i64,
    pub name: String,
    pub cells: Vec<String>,
}

pub struct DashboardState {
    pub config: JsonValue,
    pub profiles: Vec<(i64, String)>,
    pub enabled: Vec<i64>,
    pub active: Option<i64>,
    pub active_name: String,
    pub high_ok: bool,
    pub acpi_available: bool,
    pub warn: Option<(String, String)>,
    pub offline: bool,
    pub cpu_temp: Option<i32>,
    pub cpu_history: Vec<f32>,
    pub cpu_power_history: Vec<f32>,
    pub dgpu_temp_history: Vec<f32>,
    pub cpu_fan_history: Vec<f32>,
    pub gpu_fan_history: Vec<f32>,
    pub cpu_fan: FanTile,
    pub gpu_fan: FanTile,
    pub show_gpu_fan: bool,
    pub cpu_w: Option<f32>,
    pub dgpu_t: Option<f32>,
    pub dgpu_w: Option<f32>,
    pub meter_note: String,
    pub gpu_status: String,
    pub gpu_auto: bool,
    pub battery_card: Option<BatteryCard>,
    pub kb_card: Option<(String, i32)>,
    pub envelope: Option<Envelope>,
    pub matrix_headers: Vec<String>,
    pub matrix: Vec<MatrixRow>,
    pub load_error: Option<String>,
    caps: JsonValue,
    caps_at: Option<Instant>,
}

impl DashboardState {
    pub(crate) fn blank() -> Self {
        Self {
            config: JsonValue::Object(vec![]),
            profiles: Vec::new(),
            enabled: Vec::new(),
            active: None,
            active_name: "—".to_string(),
            high_ok: true,
            acpi_available: false,
            warn: None,
            offline: true,
            cpu_temp: None,
            cpu_history: Vec::new(),
            cpu_power_history: Vec::new(),
            dgpu_temp_history: Vec::new(),
            cpu_fan_history: Vec::new(),
            gpu_fan_history: Vec::new(),
            cpu_fan: FanTile { rpm: None, sub: "CPU cooling".to_string() },
            gpu_fan: FanTile { rpm: None, sub: "GPU cooling".to_string() },
            show_gpu_fan: true,
            cpu_w: None,
            dgpu_t: None,
            dgpu_w: None,
            meter_note: String::new(),
            gpu_status: "Daemon Offline".to_string(),
            gpu_auto: false,
            battery_card: None,
            kb_card: None,
            envelope: None,
            matrix_headers: Vec::new(),
            matrix: Vec::new(),
            load_error: None,
            caps: JsonValue::Object(vec![]),
            caps_at: None,
        }
    }

    pub fn load() -> Self {
        let mut s = Self::blank();
        s.refresh(true);
        s
    }

    /// Cf. `_refresh_telemetry`. `foreground` mirrors `_telemetry_foreground`
    /// (the daemon uses it to gate dGPU-waking reads).
    pub fn refresh(&mut self, foreground: bool) {
        let snap = fetch_snapshot(foreground);
        let caps = if self.caps_stale() {
            fetch_caps().map(|c| {
                self.caps = c;
                self.caps_at = Some(Instant::now());
                self.caps.clone()
            })
        } else {
            None
        };
        self.apply_snapshot(snap.as_ref(), caps.as_ref());
    }

    pub(crate) fn caps_stale(&self) -> bool {
        self.caps_at
            .map(|t| t.elapsed() > Duration::from_secs(10))
            .unwrap_or(true)
    }

    /// Apply a fetched snapshot (+ optional fresh caps) with no IO of its
    /// own except the power-limits probe Qt performs on every tick.
    /// Used by the timer poller, which fetches off the UI thread.
    pub fn apply_snapshot(&mut self, snap: Option<&JsonValue>, caps: Option<&JsonValue>) {
        let Some(snap) = snap else {
            self.offline = true;
            self.warn = Some((
                "GigaMate Daemon Offline".to_string(),
                "Unable to reach gigamate-core.".to_string(),
            ));
            self.gpu_status = "Daemon Offline".to_string();
            return;
        };
        if snap.get_bool("ok") != Some(true) {
            self.offline = true;
            self.warn = Some((
                "GigaMate Daemon Offline".to_string(),
                format!(
                    "Unable to reach gigamate-core ({}). Start or restart the service to restore live telemetry.",
                    snap.get_str("error").unwrap_or("unknown error")
                ),
            ));
            self.gpu_status = "Daemon Offline".to_string();
            return;
        }
        if snap.get_bool("transition_running") == Some(true) {
            return; // Qt skips refreshes during a gate transition
        }
        if let Some(d) = snap.get("dgpu") {
            if d.get_bool("transition_running") == Some(true) {
                return;
            }
        }
        self.offline = false;

        let cfg = snap
            .get("config")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        self.config = cfg.clone();

        if let Some(c) = caps {
            if c.get_bool("ok") == Some(true) {
                self.caps = c.clone();
                self.caps_at = Some(Instant::now());
            }
        }
        let caps = self.caps.clone();

        self.acpi_available = snap.get_bool("acpi_available").unwrap_or(false);
        self.high_ok = snap.get_bool("high_power_allowed").unwrap_or(true);

        // Profiles: snapshot first, then caps acpi_profiles (mirror).
        let mut profs = profiles_from(snap.get_array("profiles"));
        if profs.is_empty() {
            profs = profiles_from(caps.get_array("acpi_profiles"));
        }
        if profs.is_empty() {
            // Last resort: configured names only if daemon exposed none.
            profs = PROFILE_NAMES
                .iter()
                .map(|(p, n)| (*p, n.to_string()))
                .collect();
        }
        let disabled: Vec<i64> = match cfg.get("disabled_profiles") {
            Some(JsonValue::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    JsonValue::Int(n) => Some(*n),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut enabled: Vec<i64> = profs
            .iter()
            .map(|(p, _)| *p)
            .filter(|p| !disabled.contains(p))
            .collect();
        if enabled.is_empty() {
            enabled = profs.iter().map(|(p, _)| *p).collect();
        }
        self.profiles = profs;
        self.enabled = enabled;

        if self.acpi_available {
            self.warn = None;
            if self.profiles.is_empty() {
                self.warn = Some((
                    "No Power Profiles Exposed".to_string(),
                    "BIOS does not expose WMBD(0xED) power profiles — sensors and fans remain active.".to_string(),
                ));
            }
            let has_rpm = caps.get_bool("has_fan_rpm").unwrap_or(true);
            let fans_n = caps.get_i64("fan_count").unwrap_or(2);
            self.show_gpu_fan = has_rpm && fans_n != 1;
        } else {
            let gigabyte = caps.get_bool("is_gigabyte_laptop").unwrap_or(false);
            self.warn = Some(if gigabyte {
                (
                    "ACPI Kernel Driver (gigamate_acpi) Not Loaded".to_string(),
                    "Hardware fan profiles and live telemetry require the gigamate_acpi kernel module. Reinstall gigamate-dkms, or try: sudo modprobe gigamate_acpi.".to_string(),
                )
            } else {
                (
                    "Non-Gigabyte Hardware Detected".to_string(),
                    "Hardware thermal profiles and EC sensor telemetry are only available on supported Gigabyte Aero / AORUS laptops.".to_string(),
                )
            });
        }

        // Active profile: snapshot first, config fallback (mirror).
        let mut active: Option<i64> = match snap.get("acpi_profile") {
            Some(JsonValue::Bool(_)) | None => None,
            Some(v) => num(v).map(|f| f as i64),
        };
        if active.is_none() {
            active = cfg.get_i64("acpi_profile");
        }
        self.active = active;
        self.active_name = active
            .map(|pid| self.name_of(pid))
            .unwrap_or_else(|| "—".to_string());

        let fans = snap.get("fans").cloned().unwrap_or(JsonValue::Object(vec![]));
        self.cpu_temp = num(&fans.get("temp_cpu").cloned().unwrap_or(JsonValue::Null)).map(|f| f as i32);
        if let Some(t) = self.cpu_temp {
            push_hist(&mut self.cpu_history, t as f32);
        }
        let duty = fans
            .get("duty_total")
            .or_else(|| fans.get("duty_cpu"))
            .and_then(num);
        self.cpu_fan = FanTile {
            rpm: fans.get("fan1_rpm").and_then(num).map(|f| f as f32),
            sub: duty
                .map(|d| format!("Duty {d:.0}%"))
                .unwrap_or_else(|| "CPU cooling".to_string()),
        };
        self.gpu_fan = FanTile {
            rpm: fans.get("fan2_rpm").and_then(num).map(|f| f as f32),
            sub: "GPU cooling".to_string(),
        };

        let dgpu = snap.get("dgpu").cloned().unwrap_or(JsonValue::Object(vec![]));
        let perf = snap.get("perf").cloned().unwrap_or(JsonValue::Object(vec![]));
        self.cpu_w = perf.get("cpu_w").and_then(num).map(|f| f as f32);
        self.dgpu_t = perf.get("dgpu_temp_c").and_then(num).map(|f| f as f32);
        self.dgpu_w = perf.get("dgpu_w").and_then(num).map(|f| f as f32);
        if let Some(w) = self.cpu_w {
            push_hist(&mut self.cpu_power_history, w);
        }
        if let Some(t) = self.dgpu_t {
            push_hist(&mut self.dgpu_temp_history, t);
        }
        if let Some(r) = self.cpu_fan.rpm {
            push_hist(&mut self.cpu_fan_history, r);
        }
        if let Some(r) = self.gpu_fan.rpm {
            push_hist(&mut self.gpu_fan_history, r);
        }
        self.meter_note = match perf.get_str("meter").unwrap_or("") {
            "off" => "Live power off in Settings".to_string(),
            "starting" => "Starting…".to_string(),
            "missing" => "Helper not installed".to_string(),
            "unauthorized" => "Helper declined (polkit)".to_string(),
            "error" => "Helper error".to_string(),
            _ => "No RAPL counter".to_string(),
        };

        self.gpu_auto = cfg
            .get_str("dgpu_power_mode")
            .unwrap_or("optimus")
            .eq_ignore_ascii_case("auto");
        self.gpu_status = gpu_status_text(&dgpu, &perf);

        // Battery quick card.
        let bat = snap.get("battery").cloned().unwrap_or(JsonValue::Object(vec![]));
        let bat_present = bat.get_bool("present").unwrap_or(false);
        self.battery_card = if bat_present {
            let pct = bat.get_i64("capacity").unwrap_or(0).clamp(0, 100) as i32;
            let health = match bat.get("health_percent").and_then(num) {
                Some(h) => format!("Health {h:.0}%"),
                None => "Health --".to_string(),
            };
            let cap = bat
                .get_i64("limit")
                .or_else(|| cfg.get_i64("charge_limit"))
                .unwrap_or(80);
            let (rate, eta) = battery_estimate(bat.get("estimate"));
            Some(BatteryCard {
                pct,
                health,
                cap: format!("Cap: {cap}%"),
                rate,
                eta,
            })
        } else {
            None
        };

        // Keyboard quick card.
        let kb_ok = caps.get_bool("keyboard_detected").unwrap_or(false)
            || caps.get_bool("has_rgb").unwrap_or(false);
        self.kb_card = if kb_ok {
            let rgb = snap.get("rgb").cloned().unwrap_or(JsonValue::Object(vec![]));
            let hex = rgb
                .get_str("hex")
                .map(|s| s.to_string())
                .unwrap_or_else(|| "#ffffff".to_string());
            let pct = rgb
                .get("pct")
                .and_then(num)
                .map(|f| (f as i32).clamp(5, 100))
                .unwrap_or(100);
            Some((hex.to_uppercase(), pct))
        } else {
            None
        };

        // Power envelope + compare matrix.
        self.refresh_power(&cfg, &dgpu);
    }

    fn name_of(&self, pid: i64) -> String {
        self.profiles
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| format!("Profile {pid}"))
    }

    /// Cf. `_update_power_limits_ui` (minus widget code).
    fn refresh_power(&mut self, cfg: &JsonValue, dgpu: &JsonValue) {
        self.envelope = None;
        self.matrix_headers.clear();
        self.matrix.clear();
        if !self.acpi_available || self.profiles.is_empty() {
            return;
        }
        let limits = ipc::rpc("power_limits.get", Duration::from_secs(5), &[]).unwrap_or(JsonValue::Object(vec![]));
        let profs: Vec<&JsonValue> = limits
            .get_array("profiles")
            .map(|a| a.iter().filter(|r| r.get_i64("id").is_some()).collect())
            .unwrap_or_default();
        let keys = ["combined_w", "cpu_shared_w", "cpu_sustained_w", "cpu_burst_w", "gpu_fixed_w", "gpu_boost_w"];
        let any = profs
            .iter()
            .any(|r| keys.iter().any(|k| r.get(k).and_then(num).is_some()));
        if profs.is_empty() || !any {
            return;
        }
        let gated = dgpu.get_bool("gated").unwrap_or(false);
        let max_w = profs
            .iter()
            .map(|r| {
                num(&r.get("combined_w").cloned().unwrap_or(JsonValue::Null))
                    .or_else(|| {
                        let cpu = num(&r.get("cpu_shared_w").cloned().unwrap_or(JsonValue::Null))
                            .or_else(|| num(&r.get("cpu_sustained_w").cloned().unwrap_or(JsonValue::Null)))
                            .unwrap_or(0.0);
                        let gpu = num(&r.get("gpu_fixed_w").cloned().unwrap_or(JsonValue::Null)).unwrap_or(0.0);
                        Some(cpu + gpu)
                    })
                    .unwrap_or(0.0) as i32
            })
            .max()
            .unwrap_or(120)
            .max(1);
        let on_battery = limits.get_bool("on_battery").unwrap_or(false);
        if let Some(active) = self.active {
            if let Some(row) = profs.iter().find(|r| r.get_i64("id") == Some(active)) {
                let cpu_solo = num(&row.get("cpu_sustained_w").cloned().unwrap_or(JsonValue::Null)).unwrap_or(0.0) as i32;
                let cpu_shared = num(&row.get("cpu_shared_w").cloned().unwrap_or(JsonValue::Null))
                    .or_else(|| num(&row.get("cpu_sustained_w").cloned().unwrap_or(JsonValue::Null)))
                    .unwrap_or(0.0) as i32;
                let gpu_w = if gated {
                    0
                } else {
                    num(&row.get("gpu_fixed_w").cloned().unwrap_or(JsonValue::Null)).unwrap_or(0.0) as i32
                };
                let bar_cpu = if gated { cpu_solo } else { cpu_shared };
                let combined = if gated {
                    cpu_solo
                } else {
                    num(&row.get("combined_w").cloned().unwrap_or(JsonValue::Null))
                        .unwrap_or((cpu_shared + gpu_w) as f64) as i32
                };
                let sub = if gated {
                    format!("CPU-only {cpu_solo} W · dGPU Off (0 W)")
                } else {
                    format!("Shared {cpu_shared} W CPU + {gpu_w} W GPU = {combined} W cap (CPU-only {cpu_solo} W)")
                };
                let pd = snap_pd_w(cfg);
                let mut custom = String::new();
                if let Some(cap) = custom_cap_w(cfg, Some(active)) {
                    custom.push_str(&format!("CUSTOM CPU cap {cap} W"));
                }
                if let Some(w) = pd {
                    if !custom.is_empty() {
                        custom.push_str(" · ");
                    }
                    custom.push_str(&format!("PD {w} W"));
                }
                self.envelope = Some(Envelope {
                    cpu_w: bar_cpu,
                    gpu_w,
                    combined_w: combined,
                    max_w,
                    gated,
                    ac_mode: if on_battery { "BAT".to_string() } else { "AC".to_string() },
                    sub,
                    custom_line: custom,
                    battery_notice: on_battery,
                });
            }
        }
        // Compare matrix.
        let cols: Vec<(&str, &str)> = [
            ("Combined", "combined_w"),
            ("CPU Sustained", "cpu_sustained_w"),
            ("CPU Boost", "cpu_burst_w"),
            ("GPU TGP", "gpu_fixed_w"),
            ("GPU Dynamic Boost", "gpu_boost_w"),
        ]
        .iter()
        .filter(|(_, k)| profs.iter().any(|r| r.get(k).and_then(num).is_some()))
        .map(|(h, k)| (*h, *k))
        .collect();
        let mut headers = vec!["Profile".to_string()];
        headers.extend(cols.iter().map(|(h, _)| h.to_string()));
        let mut rows = Vec::new();
        for r in &profs {
            let pid = r.get_i64("id").unwrap_or(0);
            if !self.enabled.contains(&pid) {
                continue;
            }
            let mut cells = Vec::new();
            for (_, k) in &cols {
                let v = r.get(k).and_then(num).map(|f| f as i64);
                let txt = if gated && (*k == "gpu_fixed_w" || *k == "gpu_boost_w") {
                    "Off (0 W)".to_string()
                } else if *k == "gpu_boost_w" {
                    v.map(|x| format!("Up to {x} W")).unwrap_or_else(|| "—".to_string())
                } else {
                    v.map(|x| format!("{x} W")).unwrap_or_else(|| "—".to_string())
                };
                cells.push(txt);
            }
            rows.push(MatrixRow { pid, name: self.name_of(pid), cells });
        }
        self.matrix_headers = headers;
        self.matrix = rows;
    }

    /// Cf. `_select_profile` (high-power guard + quiet set + refresh).
    pub fn select_profile(&mut self, pid: i64) {
        if (pid == 2 || pid == 3) && !self.high_ok {
            self.refresh(true);
            return;
        }
        match ipc::set_profile(pid) {
            Ok(v) if v.get_bool("ok") == Some(true) => {}
            _ => {
                self.refresh(true);
                return;
            }
        }
        self.refresh(true);
    }
}

fn gpu_status_text(dgpu: &JsonValue, perf: &JsonValue) -> String {
    if dgpu.get_bool("present") != Some(true) {
        return "Not Present (iGPU)".to_string();
    }
    if dgpu.get_bool("gated") == Some(true) {
        return "Off (0 W · Gated)".to_string();
    }
    let runtime = dgpu.get_str("runtime_status").unwrap_or("").to_lowercase();
    if runtime == "suspended" {
        return "Asleep (D3cold)".to_string();
    }
    let mut bits = Vec::new();
    if runtime == "active" {
        if let Some(t) = perf.get("dgpu_temp_c").and_then(num) {
            bits.push(format!("{} °C", t as i64));
        }
        if let Some(w) = perf.get("dgpu_w").and_then(num) {
            bits.push(format!("{w:.0} W"));
        }
    }
    let suffix = if bits.is_empty() { String::new() } else { format!(" · {}", bits.join(" · ")) };
    format!("Active (D0){suffix}")
}

fn battery_estimate(est: Option<&JsonValue>) -> (String, String) {
    let est = match est {
        Some(JsonValue::Object(_)) => est.unwrap(),
        _ => return ("--".to_string(), "Estimating…".to_string()),
    };
    let state = est.get_str("state").unwrap_or("unknown");
    if state == "at_cap" {
        return ("At cap".to_string(), "Fully charged to limit".to_string());
    }
    if est.get_str("confidence").unwrap_or("warming_up") != "ready" {
        return ("--".to_string(), "Estimating…".to_string());
    }
    let drain = est.get("drain_w").and_then(num).map(|f| f.abs()).unwrap_or(-1.0);
    if drain < 0.0 {
        return ("--".to_string(), "Rate unavailable".to_string());
    }
    let eta = format_eta(est.get("eta_minutes").and_then(num));
    if state == "charging" {
        match est.get_i64("target_pct") {
            Some(t) => (format!("+{drain:.1} W charging"), format!("~{eta} to {t}%")),
            None => (format!("+{drain:.1} W charging"), format!("~{eta} to full")),
        }
    } else {
        (format!("−{drain:.1} W drain"), format!("~{eta} left"))
    }
}

fn custom_cap_w(cfg: &JsonValue, pid: Option<i64>) -> Option<i64> {
    let pid = pid?;
    let map = cfg.get("cpu_power_profiles")?;
    let entry = match map {
        JsonValue::Object(pairs) => pairs
            .iter()
            .find(|(k, _)| k == &pid.to_string())
            .map(|(_, v)| v),
        _ => None,
    }?;
    let obj = match entry {
        JsonValue::Object(pairs) => pairs,
        _ => return None,
    };
    let get = |k: &str| obj.iter().find(|(ek, _)| ek == k).map(|(_, v)| v);
    let enabled = match get("enabled") {
        Some(JsonValue::Bool(b)) => *b,
        _ => false,
    };
    if !enabled {
        return None;
    }
    let advanced = match get("advanced") {
        Some(JsonValue::Bool(b)) => *b,
        _ => false,
    };
    let key = if advanced { "stapm_w" } else { "unified_w" };
    match get(key) {
        Some(JsonValue::Int(v)) if *v > 0 => Some(*v),
        _ => None,
    }
}

fn snap_pd_w(_cfg: &JsonValue) -> Option<i64> {
    // PD clamp comes from the live snapshot's cpu_power section; the caller
    // state doesn't retain it, so this hook reads nothing here. Kept as an
    // explicit seam for the polling pass.
    None
}

fn tile(p: crate::Palette, label: &str, pill: impl IntoElement, body: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .gap_2()
        .p_4()
        .rounded_lg()
        .bg(rgb(p.card))
        .border_1()
        .border_color(rgb(p.border))
        .child(
            div().flex().flex_row().justify_between()
                .child(div().text_color(rgb(p.muted)).text_xs().child(label.to_string()))
                .child(pill.into_any_element()),
        )
        .child(body)
}

fn bar(p: crate::Palette, frac: f32, color: u32) -> Div {
    let f = frac.clamp(0.0, 1.0);
    div()
        .w_full()
        .h(px(10.0))
        .rounded_md()
        .bg(rgb(p.surface))
        .child(
            div()
                .h_full()
                .w(DefiniteLength::Fraction(f))
                .rounded_md()
                .bg(rgb(color)),
        )
}

impl CenterApp {
    pub fn render_dashboard(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let s = &self.dashboard;
        // Responsive tiers mirroring M3ResponsiveGrid [(1500,4),(900,2),(0,1)].
        let vw = f32::from(window.viewport_size().width);
        let cols = if vw >= 1500.0 { 4 } else if vw >= 900.0 { 2 } else { 1 };
        let card = |body: Div| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_4()
                .rounded_lg()
                .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.border))
                .child(body)
        };

        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .id("dashboard-scroll")
            .overflow_y_scroll()
            .child(div().text_2xl().text_color(rgb(p.text)).child("Overview (GPUI experiment)"))
            .child(div().text_color(rgb(p.sub)).child("Hardware profiles, live thermals & quick controls"));

        if s.offline {
            let (t, b) = s.warn.clone().unwrap_or((
                "GigaMate Daemon Offline".to_string(),
                "Unable to reach gigamate-core.".to_string(),
            ));
            col = col.child(card(
                div().flex().flex_col().gap_1()
                    .child(div().text_color(rgb(p.err_text)).child(t))
                    .child(div().text_color(rgb(p.sub)).child(b)),
            ));
            return col;
        }

        // ── Power Profile card ──
        let mut pc = div().flex().flex_col().gap_3()
            .child(
                div().flex().flex_row().gap_3()
                    .child(div().text_base().text_color(rgb(p.text)).child("Power Profile".to_string()))
                    .child(
                        crate::widgets::pill(format!("{} ", s.active_name.clone()), p.active_text, p.active_bg),
                    )
                    .child(
                        div().id("dash-customize").px_2().py_1()
                            .text_color(rgb(p.sub))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.selected = 5;
                                cx.notify();
                            }))
                            .child("Customize →".to_string()),
                    ),
            );
        pc = pc.child(
            div().flex().flex_row().gap_2().children(s.enabled.iter().map(|pid| {
                let pid = *pid;
                let name = s.name_of(pid);
                let active = Some(pid) == s.active;
                let locked = !s.high_ok && (pid == 2 || pid == 3);
                div()
                    .id(("prof", pid as u64))
                    .flex_1()
                    .justify_center()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(rgb(if active { p.active_bg } else { p.surface }))
                    .border_1()
                    .border_color(rgb(if active { p.active_text } else { p.border }))
                    .text_color(rgb(if active { p.active_text } else if locked { p.muted } else { p.text }))
                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        if !this.dashboard.enabled.contains(&pid) {
                            return;
                        }
                        if (pid == 2 || pid == 3) && !this.dashboard.high_ok {
                            return;
                        }
                        this.dashboard.select_profile(pid);
                        cx.notify();
                    }))
                    .child(format!("{name}{}", if locked { " · locked" } else { "" }))
            })),
        );
        if !s.high_ok {
            pc = pc.child(
                div().text_color(rgb(p.err_text)).child(
                    "Performance & Gaming are locked while the discrete GPU is powered off (ECO / gated).".to_string(),
                ),
            );
        }
        if let Some((t, b)) = s.warn.clone() {
            pc = pc.child(
                div().p_3().rounded_md().bg(rgb(p.surface))
                    .child(div().text_color(rgb(p.err_text)).child(t))
                    .child(div().text_color(rgb(p.sub)).child(b)),
            );
        }
        // Compare matrix as a real table.
        if !s.matrix.is_empty() {
            let mut m = div().flex().flex_col().gap_1()
                .child(
                    div().flex().flex_row().gap_3()
                        .child(div().flex_1().text_color(rgb(p.muted)).text_xs().child("Profile".to_string()))
                        .children(s.matrix_headers.iter().skip(1).map(|h| {
                            div().flex_1().text_color(rgb(p.muted)).text_xs().child(h.clone())
                        })),
                );
            for row in &s.matrix {
                let active = Some(row.pid) == s.active;
                let fg = if active { p.active_text } else { p.sub };
                let name_cell = div().flex_1().text_color(rgb(fg)).child(row.name.clone());
                let cells = std::iter::once(name_cell).chain(row.cells.iter().map(|c| {
                    div().flex_1().text_color(rgb(fg)).child(c.clone())
                }));
                m = m.child(div().flex().flex_row().gap_3().children(cells));
            }
            pc = pc.child(m);
        }
        col = col.child(card(pc));

        // ── Tiles ──
        // CPU thermal.
        let (cpu_pill, cpu_fg, cpu_bg) = match s.cpu_temp {
            Some(t) if t >= 85 => ("Warm", p.error_fg, p.error_bg2),
            Some(t) if t >= 65 => ("Active", p.warning_fg, p.warning_bg),
            Some(_) => ("Optimal", p.success_fg, p.success_bg),
            None => ("—", p.sub, p.surface),
        };
        let cpu_sub = match s.cpu_temp {
            Some(t) if t >= 85 => "High thermal load",
            Some(t) if t >= 65 => "Active thermal load",
            Some(_) => "Idle / light load",
            None => "Monitoring",
        };
        let mut heroes: Vec<Div> = Vec::new();
        heroes.push(tile(
            p,
            "CPU THERMAL",
            crate::widgets::pill(cpu_pill.to_string(), cpu_fg, cpu_bg),
            div().flex().flex_row().gap_3()
                .child(crate::widgets::arc_gauge(s.cpu_temp.map(|t| (t as f32 - 30.0) / 65.0).unwrap_or(0.0), 0xEF4444, p.surface))
                .child(
                    div().flex().flex_col().gap_1().flex_1()
                        .child(div().text_color(rgb(p.text)).child(
                            s.cpu_temp.map(|t| format!("Package {t}°C")).unwrap_or_else(|| "--".to_string()),
                        ))
                        .child(div().text_color(rgb(p.sub)).child(cpu_sub.to_string()))
                        .child(crate::widgets::sparkline(&s.cpu_history, 35.0, 90.0, 0xF59E0B)),
                ),
        ));
        // Live power tiles.
        let perf_gate = if s.dgpu_t.is_none() && s.dgpu_w.is_none() { " · gated/paused" } else { "" };
        heroes.push(tile(
            p,
            "CPU PACKAGE",
            crate::widgets::pill(
                if s.cpu_w.is_some() { "Live" } else { "—" }.to_string(),
                if s.cpu_w.is_some() { p.success_fg } else { p.sub },
                if s.cpu_w.is_some() { p.success_bg } else { p.surface },
            ),
            div().flex().flex_row().gap_3()
                .child(crate::widgets::arc_gauge(s.cpu_w.unwrap_or(0.0) / 60.0, 0x14B8A6, p.surface))
                .child(
                    div().flex().flex_col().gap_1().flex_1()
                        .child(div().text_color(rgb(p.text)).child(
                            s.cpu_w.map(|w| format!("Package {w:.0} W")).unwrap_or_else(|| "--".to_string()),
                        ))
                        .child(crate::widgets::sparkline(&s.cpu_power_history, 0.0, 60.0, 0x14B8A6)),
                ),
        ));
        heroes.push(tile(
            p,
            "dGPU THERMAL / POWER",
            crate::widgets::pill(
                if s.dgpu_t.is_some() || s.dgpu_w.is_some() { "Live" } else { "Paused" }.to_string(),
                if s.dgpu_t.is_some() || s.dgpu_w.is_some() { p.success_fg } else { p.sub },
                if s.dgpu_t.is_some() || s.dgpu_w.is_some() { p.success_bg } else { p.surface },
            ),
            div().flex().flex_row().gap_3()
                .child(crate::widgets::arc_gauge(s.dgpu_t.map(|t| t / 95.0).or_else(|| s.dgpu_w.map(|w| w / 120.0)).unwrap_or(0.0), 0xF59E0B, p.surface))
                .child(
                    div().flex().flex_col().gap_1().flex_1()
                        .child(div().text_color(rgb(p.text)).child(format!(
                            "{}{}",
                            match (s.dgpu_t, s.dgpu_w) {
                                (Some(t), Some(w)) => format!("{t:.0} °C · {w:.0} W"),
                                (Some(t), None) => format!("{t:.0} °C"),
                                (None, Some(w)) => format!("{w:.0} W"),
                                (None, None) => format!("No reads while asleep{perf_gate}"),
                            },
                            if s.meter_note.is_empty() { String::new() } else { format!(" · {}", s.meter_note) },
                        )))
                        .child(crate::widgets::sparkline(&s.dgpu_temp_history, 30.0, 95.0, 0xF59E0B)),
                ),
        ));
        // Hero tiles in responsive rows (2 on this window, 4 on wide).
        let per_row = cols.max(1);
        let mut row = div().flex().flex_row().gap_3();
        let mut count = 0;
        for t in heroes {
            row = row.child(t);
            count += 1;
            if count % per_row == 0 {
                col = col.child(row);
                row = div().flex().flex_row().gap_3();
            }
        }
        if count % per_row != 0 {
            col = col.child(row);
        }
        // Fans.
        let mut fan_tiles: Vec<Div> = Vec::new();
        for (label, fan, show, hist) in [("CPU FAN", &s.cpu_fan, true, &s.cpu_fan_history), ("GPU FAN", &s.gpu_fan, s.show_gpu_fan, &s.gpu_fan_history)] {
            if !show {
                continue;
            }
            let (pill, fg, bg) = match fan.rpm {
                None => ("—", p.sub, p.surface),
                Some(r) if r <= 0.0 => ("IDLE", p.sub, p.surface),
                Some(r) if r >= 4000.0 => ("HIGH", p.warning_fg, p.warning_bg),
                Some(_) => ("ACTIVE", p.success_fg, p.success_bg),
            };
            fan_tiles.push(tile(
                p,
                label,
                crate::widgets::pill(pill.to_string(), fg, bg),
                div().flex().flex_row().gap_3()
                    .child(crate::widgets::arc_gauge(fan.rpm.unwrap_or(0.0) / 6000.0, 0x38BDF8, p.surface))
                    .child(
                        div().flex().flex_col().gap_1().flex_1()
                            .child(div().text_color(rgb(p.text)).child(
                                fan.rpm.map(|r| format!("{r:.0} RPM")).unwrap_or_else(|| "--".to_string()),
                            ))
                            .child(div().text_color(rgb(p.sub)).child(fan.sub.clone()))
                            .child(crate::widgets::sparkline(hist, 0.0, 6000.0, 0x38BDF8)),
                    ),
            ));
        }
        // Fans row, then the wide power envelope beside them.
        let mut fan_row = div().flex().flex_row().gap_3();
        for t in fan_tiles {
            fan_row = fan_row.child(t);
        }
        // Power envelope.
        if let Some(e) = s.envelope.clone() {
            let env_tile = tile(
                p,
                &format!("POWER ENVELOPE · {}", e.ac_mode),
                crate::widgets::pill(
                    if e.gated { "CPU-only" } else { "Shared" }.to_string(),
                    if e.gated { p.warning_fg } else { p.info_fg },
                    if e.gated { p.warning_bg } else { p.info_bg },
                ),
                div().flex().flex_col().gap_2()
                    .child(bar(p, e.cpu_w as f32 / e.max_w as f32, 0x14B8A6))
                    .child(bar(p, e.gpu_w as f32 / e.max_w as f32, 0xF59E0B))
                    .child(div().text_color(rgb(p.sub)).child(format!(
                        "CPU {} W + GPU {} W = {} W cap (max {})",
                        e.cpu_w, e.gpu_w, e.combined_w, e.max_w
                    )))
                    .child(div().text_color(rgb(p.sub)).child(e.sub.clone()))
                    .child(if e.custom_line.is_empty() {
                        div()
                    } else {
                        div().text_color(rgb(p.sub)).child(e.custom_line.clone())
                    })
                    .child(if e.battery_notice {
                        div().text_color(rgb(p.err_text)).child(
                            "Running on battery — firmware applies reduced battery power limits.".to_string(),
                        )
                    } else {
                        div()
                    }),
            );
            if cols >= 2 {
                // Wide row: fans left, envelope spans the rest.
                fan_row = fan_row.child(div().flex_1().child(env_tile));
                col = col.child(fan_row);
            } else {
                col = col.child(fan_row);
                col = col.child(env_tile);
            }
        } else {
            col = col.child(fan_row);
        }
        // Quick cards row.
        let mut quick: Vec<Div> = Vec::new();
        quick.push(tile(
            p,
            &format!("DISCRETE GPU · Auto: {} ↗", if s.gpu_auto { "ON" } else { "OFF" }),
            crate::widgets::pill(
                s.gpu_status.clone(),
                if s.gpu_status.starts_with("Asleep") { p.success_fg } else if s.gpu_status.starts_with("Off") { p.gated_fg } else if s.gpu_status.starts_with("Not Present") { p.sub } else { p.warning_fg },
                if s.gpu_status.starts_with("Asleep") { p.success_bg } else if s.gpu_status.starts_with("Off") { p.gated_bg } else if s.gpu_status.starts_with("Not Present") { p.surface } else { p.warning_bg },
            ),
            div()
                .id("dash-gpu")
                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                    this.selected = 3;
                    cx.notify();
                }))
                .child(div().text_color(rgb(p.sub)).child("Open GPU page →".to_string())),
        ));
        // Battery quick card.
        if let Some(b) = s.battery_card.as_ref() {
            quick.push(tile(
                p,
                &format!("BATTERY · {} · {} · {}", b.pct, b.health, b.cap),
                crate::widgets::pill(b.rate.clone(), p.info_fg, p.info_bg),
                div()
                    .id("dash-battery")
                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        this.selected = 1;
                        this.battery.refresh();
                        cx.notify();
                    }))
                    .child(
                        div().flex().flex_col().gap_1()
                            .child(bar(p, b.pct as f32 / 100.0, 0x10B981))
                            .child(div().text_color(rgb(p.sub)).child(b.eta.clone())),
                    ),
            ));
        }
        // Keyboard quick card.
        if let Some((hex, pct)) = s.kb_card.clone() {
            quick.push(tile(
                p,
                &format!("KEYBOARD · {hex} · {pct}%"),
                crate::widgets::pill("RGB".to_string(), p.active_text, p.active_bg),
                div()
                    .id("dash-keyboard")
                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        this.selected = 2;
                        cx.notify();
                    }))
                    .child(div().text_color(rgb(p.sub)).child("Open Keyboard page →".to_string())),
            ));
        }
        {
            let mut row = div().flex().flex_row().gap_3();
            for q in quick {
                row = row.child(q);
            }
            col = col.child(row);
        }

        // Refresh row.
        col = col.child(
            div().id("dash-refresh").px_3().py_1().rounded_md()
                .bg(rgb(p.surface)).text_color(rgb(p.text))
                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                    this.dashboard.refresh(this.selected == 0);
                    cx.notify();
                }))
                .child("Refresh telemetry".to_string()),
        );

        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_format_matches_qt() {
        assert_eq!(format_eta(Some(90.0)), "1 h 30 min");
        assert_eq!(format_eta(Some(60.0)), "1 h");
        assert_eq!(format_eta(Some(5.4)), "5 min");
        assert_eq!(format_eta(None), "—");
        assert_eq!(format_eta(Some(-3.0)), "—");
    }

    #[test]
    fn gpu_status_matches_qt_branches() {
        let absent = JsonValue::obj(vec![("present", JsonValue::Bool(false))]);
        assert_eq!(gpu_status_text(&absent, &JsonValue::Object(vec![])), "Not Present (iGPU)");
        let gated = JsonValue::obj(vec![
            ("present", JsonValue::Bool(true)),
            ("gated", JsonValue::Bool(true)),
        ]);
        assert_eq!(gpu_status_text(&gated, &JsonValue::Object(vec![])), "Off (0 W · Gated)");
        let asleep = JsonValue::obj(vec![
            ("present", JsonValue::Bool(true)),
            ("runtime_status", JsonValue::Str("suspended".into())),
        ]);
        assert_eq!(gpu_status_text(&asleep, &JsonValue::Object(vec![])), "Asleep (D3cold)");
    }

    #[test]
    fn battery_estimate_matches_qt() {
        let cap = JsonValue::obj(vec![("state", JsonValue::Str("at_cap".into()))]);
        assert_eq!(battery_estimate(Some(&cap)).0, "At cap");
        let warm = JsonValue::obj(vec![
            ("state", JsonValue::Str("discharging".into())),
            ("confidence", JsonValue::Str("warming_up".into())),
        ]);
        assert_eq!(battery_estimate(Some(&warm)).1, "Estimating…");
        assert_eq!(battery_estimate(None).0, "--");
    }

    #[test]
    fn profiles_from_skips_bad_ids() {
        let items = vec![
            JsonValue::obj(vec![("id", JsonValue::Int(2)), ("name", JsonValue::Str("P".into()))]),
            JsonValue::obj(vec![("name", JsonValue::Str("noid".into()))]),
        ];
        assert_eq!(profiles_from(Some(&items)).len(), 1);
    }
}
