//! Overview dashboard (`src/gigamate/ui/pages/dashboard_page.py`).
//!
//! Load path mirrors Qt `_refresh_telemetry`: `snapshot(overview=…)` (5 s),
//! `capabilities.get` with a 10 s cache, and `power_limits.get` for the
//! envelope + comparison matrix. Live polling and profile switching run off
//! the UI thread via GPUI's background executor / `jobs::run_background`.

use std::time::{Duration, Instant};

use gpui::{div, prelude::*, px, rgb, ClickEvent, Context, DefiniteLength, Div, FontWeight, Window};
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::jobs;
use crate::theme::{ThemeTokens, Tone, PROFILE_ACCENTS};
use crate::ui;
use crate::widgets;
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

fn fetch_power_limits() -> Option<JsonValue> {
    ipc::rpc("power_limits.get", Duration::from_secs(5), &[]).ok()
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

fn parse_hex_rgb(hex: &str) -> u32 {
    let trimmed = hex.trim().trim_start_matches('#');
    u32::from_str_radix(trimmed, 16).unwrap_or(0x14B8A6)
}

fn parse_hex_rgb_opt(hex: &str) -> Option<u32> {
    let trimmed = hex.trim().trim_start_matches('#');
    if trimmed.len() == 6 {
        u32::from_str_radix(trimmed, 16).ok()
    } else {
        None
    }
}

fn profile_accent(pid: i64, fallback: u32) -> u32 {
    PROFILE_ACCENTS
        .iter()
        .find(|&&(id, _)| id == pid)
        .map(|&(_, c)| c)
        .unwrap_or(fallback)
}

fn profile_dot_color(cfg: &JsonValue, pid: i64, fallback: u32) -> u32 {
    if let Some(JsonValue::Object(pairs)) = cfg.get("profile_rgb_map") {
        let key = pid.to_string();
        for (k, v) in pairs {
            if k == &key {
                let raw = v.get_str("hex").or(match v {
                    JsonValue::Str(s) => Some(s.as_str()),
                    _ => None,
                });
                if let Some(col) = raw.and_then(parse_hex_rgb_opt) {
                    return col;
                }
            }
        }
    }
    profile_accent(pid, fallback)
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
    pub dgpu_power_history: Vec<f32>,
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
    pub profile_busy: bool,
    caps: JsonValue,
    caps_at: Option<Instant>,
    limits: JsonValue,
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
            dgpu_power_history: Vec::new(),
            cpu_fan_history: Vec::new(),
            gpu_fan_history: Vec::new(),
            cpu_fan: FanTile {
                rpm: None,
                sub: "CPU cooling".to_string(),
            },
            gpu_fan: FanTile {
                rpm: None,
                sub: "GPU cooling".to_string(),
            },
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
            profile_busy: false,
            caps: JsonValue::Object(vec![]),
            caps_at: None,
            limits: JsonValue::Object(vec![]),
        }
    }

    pub fn load() -> Self {
        let mut s = Self::blank();
        s.refresh(true);
        s
    }

    /// Synchronous load helper (called from background startup hydration).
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
        let limits = fetch_power_limits();
        self.apply_snapshot(snap.as_ref(), caps.as_ref(), limits.as_ref());
    }

    pub(crate) fn caps_stale(&self) -> bool {
        self.caps_at
            .map(|t| t.elapsed() > Duration::from_secs(10))
            .unwrap_or(true)
    }

    /// Apply a fetched snapshot (+ optional fresh caps and power limits) with
    /// zero blocking IO on the UI thread.
    pub fn apply_snapshot(
        &mut self,
        snap: Option<&JsonValue>,
        caps: Option<&JsonValue>,
        limits: Option<&JsonValue>,
    ) {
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
            return;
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
        if let Some(l) = limits {
            self.limits = l.clone();
        }
        let caps = self.caps.clone();

        self.acpi_available = snap.get_bool("acpi_available").unwrap_or(false);
        self.high_ok = snap.get_bool("high_power_allowed").unwrap_or(true);

        // Profiles: snapshot first, then caps acpi_profiles.
        let mut profs = profiles_from(snap.get_array("profiles"));
        if profs.is_empty() {
            profs = profiles_from(caps.get_array("acpi_profiles"));
        }
        if profs.is_empty() {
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
                    "BIOS does not expose WMBD(0xED) power profiles — sensors and fans remain active."
                        .to_string(),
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

        // Active profile: snapshot first, config fallback.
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

        let fans = snap
            .get("fans")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        self.cpu_temp = num(&fans.get("temp_cpu").cloned().unwrap_or(JsonValue::Null))
            .map(|f| f as i32);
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

        let dgpu = snap
            .get("dgpu")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        let perf = snap
            .get("perf")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        self.cpu_w = perf.get("cpu_w").and_then(num).map(|f| f as f32);
        self.dgpu_t = perf.get("dgpu_temp_c").and_then(num).map(|f| f as f32);
        self.dgpu_w = perf.get("dgpu_w").and_then(num).map(|f| f as f32);
        if let Some(w) = self.cpu_w {
            push_hist(&mut self.cpu_power_history, w);
        }
        if let Some(t) = self.dgpu_t {
            push_hist(&mut self.dgpu_temp_history, t);
        }
        if let Some(w) = self.dgpu_w {
            push_hist(&mut self.dgpu_power_history, w);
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
            _ => String::new(),
        };

        self.gpu_auto = cfg
            .get_str("dgpu_power_mode")
            .unwrap_or("optimus")
            .eq_ignore_ascii_case("auto");
        self.gpu_status = gpu_status_text(&dgpu, &perf);

        // Battery quick card.
        let bat = snap
            .get("battery")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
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
            let rgb = snap
                .get("rgb")
                .cloned()
                .unwrap_or(JsonValue::Object(vec![]));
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

        // Power envelope + compare matrix (pure, from cached `self.limits`).
        let pd_w = snap_pd_w(snap);
        self.apply_power_limits(&cfg, &dgpu, pd_w);
    }

    fn name_of(&self, pid: i64) -> String {
        self.profiles
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| format!("Profile {pid}"))
    }

    /// Recompute envelope + comparison matrix from cached `self.limits`.
    fn apply_power_limits(&mut self, cfg: &JsonValue, dgpu: &JsonValue, pd_w: Option<i64>) {
        self.envelope = None;
        self.matrix_headers.clear();
        self.matrix.clear();
        if !self.acpi_available || self.profiles.is_empty() {
            return;
        }
        let limits = &self.limits;
        let profs: Vec<&JsonValue> = limits
            .get_array("profiles")
            .map(|a| a.iter().filter(|r| r.get_i64("id").is_some()).collect())
            .unwrap_or_default();
        let keys = [
            "combined_w",
            "cpu_shared_w",
            "cpu_sustained_w",
            "cpu_burst_w",
            "gpu_fixed_w",
            "gpu_boost_w",
        ];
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
                            .or_else(|| {
                                num(&r.get("cpu_sustained_w").cloned().unwrap_or(JsonValue::Null))
                            })
                            .unwrap_or(0.0);
                        let gpu = num(&r.get("gpu_fixed_w").cloned().unwrap_or(JsonValue::Null))
                            .unwrap_or(0.0);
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
                let cpu_solo =
                    num(&row.get("cpu_sustained_w").cloned().unwrap_or(JsonValue::Null))
                        .unwrap_or(0.0) as i32;
                let cpu_shared =
                    num(&row.get("cpu_shared_w").cloned().unwrap_or(JsonValue::Null))
                        .or_else(|| {
                            num(&row.get("cpu_sustained_w").cloned().unwrap_or(JsonValue::Null))
                        })
                        .unwrap_or(0.0) as i32;
                let gpu_w = if gated {
                    0
                } else {
                    num(&row.get("gpu_fixed_w").cloned().unwrap_or(JsonValue::Null)).unwrap_or(0.0)
                        as i32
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
                    format!(
                        "Shared {cpu_shared} W CPU + {gpu_w} W GPU = {combined} W cap (CPU-only {cpu_solo} W)"
                    )
                };
                let mut custom = String::new();
                if let Some(cap) = custom_cap_w(cfg, Some(active)) {
                    custom.push_str(&format!("CUSTOM CPU cap {cap} W"));
                }
                if let Some(w) = pd_w {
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
                    ac_mode: if on_battery {
                        "BAT".to_string()
                    } else {
                        "AC".to_string()
                    },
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
                    v.map(|x| format!("Up to {x} W"))
                        .unwrap_or_else(|| "—".to_string())
                } else {
                    v.map(|x| format!("{x} W"))
                        .unwrap_or_else(|| "—".to_string())
                };
                cells.push(txt);
            }
            rows.push(MatrixRow {
                pid,
                name: self.name_of(pid),
                cells,
            });
        }
        self.matrix_headers = headers;
        self.matrix = rows;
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
    let suffix = if bits.is_empty() {
        String::new()
    } else {
        format!(" · {}", bits.join(" · "))
    };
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
    let drain = est
        .get("drain_w")
        .and_then(num)
        .map(|f| f.abs())
        .unwrap_or(-1.0);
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

/// Extract active USB-C PD clamp wattage from the live snapshot's `cpu_power` section.
fn snap_pd_w(snap: &JsonValue) -> Option<i64> {
    snap.get("cpu_power")?
        .get("usbc_clamped_w")
        .and_then(num)
        .map(|w| w.round() as i64)
        .filter(|&w| w > 0)
}

fn telemetry_tile(
    t: &ThemeTokens,
    label: &str,
    trailing: impl IntoElement,
    body: impl IntoElement,
) -> Div {
    ui::card(t)
        .flex_1()
        .min_w(px(200.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_muted))
                        .child(label.to_string()),
                )
                .child(trailing.into_any_element()),
        )
        .child(body)
}

fn progress_bar(t: &ThemeTokens, frac: f32, color: u32) -> Div {
    let f = frac.clamp(0.0, 1.0);
    div()
        .w_full()
        .h(px(8.0))
        .rounded(px(999.0))
        .bg(rgb(t.surface_container_high))
        .child(
            div()
                .h_full()
                .w(DefiniteLength::Fraction(f))
                .rounded(px(999.0))
                .bg(rgb(color)),
        )
}

impl CenterApp {
    /// Switch ACPI power profile off the UI thread via `jobs::run_background`,
    /// then refresh snapshot + power limits.
    pub fn select_dashboard_profile(&mut self, pid: i64, cx: &mut Context<Self>) {
        if self.dashboard.profile_busy || !self.dashboard.enabled.contains(&pid) {
            return;
        }
        if (pid == 2 || pid == 3) && !self.dashboard.high_ok {
            return;
        }
        self.dashboard.profile_busy = true;
        self.dashboard.active = Some(pid);
        self.dashboard.active_name = self.dashboard.name_of(pid);
        cx.notify();

        jobs::run_background(
            cx,
            move || {
                let _ = ipc::set_profile(pid);
                String::new()
            },
            |this, cx, _| {
                this.dashboard.profile_busy = false;
                cx.spawn(async move |this, cx| {
                    let (snap, limits) = cx
                        .background_executor()
                        .spawn(async move { (fetch_snapshot(true), fetch_power_limits()) })
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        this.dashboard
                            .apply_snapshot(snap.as_ref(), None, limits.as_ref());
                        cx.notify();
                    });
                })
                .detach();
            },
        );
    }

    pub fn render_dashboard(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.tokens();
        let p = self.pal();
        let s = &self.dashboard;
        let vw = f32::from(window.viewport_size().width);
        let cols = if vw >= 1400.0 {
            4
        } else if vw >= 900.0 {
            2
        } else {
            1
        };

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .gap_4()
            .p_6()
            .id("dashboard-scroll")
            .overflow_y_scroll()
            .child(ui::page_header(
                "Overview",
                "Hardware profiles, live thermals & quick controls",
                &t,
            ));

        if s.offline {
            let (title, body) = s.warn.clone().unwrap_or((
                "GigaMate Daemon Offline".to_string(),
                "Unable to reach gigamate-core.".to_string(),
            ));
            col = col.child(ui::banner(title, body, Tone::Error, &t));
            return col;
        }

        // ── Power Profile Card ──
        let customize_hover_bg = t.surface_container_highest;
        let customize_hover_border = t.outline;
        let mut pc = ui::card(&t).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child("Power Profile"),
                        )
                        .child(
                            div()
                                .px(px(8.0))
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(rgb(t.primary))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.primary))
                                .child(s.active_name.clone()),
                        ),
                )
                .child(
                    div()
                        .id("dash-customize")
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded(px(8.0))
                        .bg(rgb(t.surface_container_high))
                        .border_1()
                        .border_color(rgb(t.outline_variant))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(t.text_secondary))
                        .cursor_pointer()
                        .hover(move |st| {
                            st.bg(rgb(customize_hover_bg))
                                .border_color(rgb(customize_hover_border))
                        })
                        .on_click(cx.listener(|this, _e: &ClickEvent, _window, cx| {
                            this.navigate_to("settings:visible_profiles", cx);
                        }))
                        .child("Customize"),
                ),
        );

        if let Some((title, body)) = s.warn.clone() {
            pc = pc.child(ui::banner(title, body, Tone::Warning, &t));
        }

        // Segmented profile bar with lock icon + profile accent dot.
        let mut prof_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .p(px(4.0))
            .rounded(px(11.0))
            .bg(rgb(t.surface_container_high))
            .border_1()
            .border_color(rgb(t.outline_variant));

        for &pid in &s.enabled {
            let name = s.name_of(pid);
            let active = Some(pid) == s.active;
            let locked = !s.high_ok && (pid == 2 || pid == 3);
            let dot_col = profile_dot_color(&s.config, pid, t.primary);
            let bg = if active {
                t.primary_container
            } else {
                t.surface_container_high
            };
            let hover_bg = if active {
                t.primary_hover
            } else {
                t.surface_container_highest
            };
            let border = if active {
                t.primary
            } else {
                t.surface_container_high
            };
            let fg = if active {
                t.on_primary_container
            } else if locked {
                t.text_disabled
            } else {
                t.text_secondary
            };

            let mut seg = div()
                .id(("prof", pid as u64))
                .flex()
                .flex_row()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .px(px(12.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .bg(rgb(bg))
                .border_1()
                .border_color(rgb(border))
                .text_size(px(12.5))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(rgb(fg))
                .child(
                    div()
                        .w(px(7.0))
                        .h(px(7.0))
                        .rounded(px(999.0))
                        .bg(rgb(if locked { t.text_disabled } else { dot_col })),
                )
                .child(name);

            if locked {
                seg = seg.child(ui::icon("icons/lock.svg", 13.0, t.text_disabled));
            } else {
                seg = seg
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(hover_bg)))
                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        this.select_dashboard_profile(pid, cx);
                    }));
            }
            prof_bar = prof_bar.child(seg);
        }
        pc = pc.child(prof_bar);

        if !s.high_ok {
            pc = pc.child(ui::banner(
                "High-Power Profiles Locked",
                "Performance & Gaming are locked while the discrete GPU is powered off (ECO / gated).",
                Tone::Gated,
                &t,
            ));
        }

        if let Some(env) = s.envelope.as_ref() {
            if env.battery_notice {
                pc = pc.child(ui::banner(
                    "Running on Battery Power",
                    "Firmware applies reduced battery power limits while unplugged.",
                    Tone::Warning,
                    &t,
                ));
            }
        }

        // Power Limits Comparison Matrix.
        if !s.matrix.is_empty() {
            let mut table = div()
                .flex()
                .flex_col()
                .rounded(px(10.0))
                .bg(rgb(t.surface_container_low))
                .border_1()
                .border_color(rgb(t.outline_variant))
                .overflow_hidden();

            // Header row.
            let mut hdr = div()
                .flex()
                .flex_row()
                .items_center()
                .px(px(12.0))
                .py(px(8.0))
                .bg(rgb(t.surface_container_high))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_muted))
                        .child("Profile"),
                );
            for h in s.matrix_headers.iter().skip(1) {
                hdr = hdr.child(
                    div()
                        .flex_1()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_muted))
                        .child(h.clone()),
                );
            }
            table = table.child(hdr);

            for row in &s.matrix {
                let active = Some(row.pid) == s.active;
                let fg = if active { t.primary } else { t.text_secondary };
                let weight = if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                };
                let mut r = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .px(px(12.0))
                    .py(px(7.0))
                    .bg(rgb(t.surface_container_low))
                    .border_t_1()
                    .border_color(rgb(t.divider))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.0))
                            .font_weight(weight)
                            .text_color(rgb(fg))
                            .child(row.name.clone()),
                    );
                for cell in &row.cells {
                    r = r.child(
                        ui::mono()
                            .flex_1()
                            .text_size(px(12.0))
                            .font_weight(weight)
                            .text_color(rgb(fg))
                            .child(cell.clone()),
                    );
                }
                table = table.child(r);
            }
            pc = pc.child(table);
        }
        col = col.child(pc);

        // ── Telemetry Band (4-column responsive row) ──
        let gauge_track = if self.dark {
            0x27272F
        } else {
            t.surface_container_high
        };
        let (cpu_pill_lbl, cpu_tone, cpu_gauge_col) = match s.cpu_temp {
            Some(temp) if temp >= 85 => ("Warm", Tone::Error, t.error.fg),
            Some(temp) if temp >= 65 => ("Active", Tone::Warning, t.warning.fg),
            Some(_) => ("Optimal", Tone::Success, t.success.fg),
            None => ("—", Tone::Neutral, t.text_muted),
        };
        let cpu_headline = s
            .cpu_temp
            .map(|v| format!("Package {v}°C"))
            .unwrap_or_else(|| "Package --".into());
        let cpu_sub = match s.cpu_temp {
            Some(temp) if temp >= 85 => "High thermal load",
            Some(temp) if temp >= 65 => "Active thermal load",
            Some(_) => "Idle / light load",
            None => "Monitoring",
        };
        let cpu_temp_tile = telemetry_tile(
            &t,
            "CPU THERMAL",
            ui::status_pill(cpu_pill_lbl, cpu_tone, &t),
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_4()
                        .child(widgets::arc_gauge_with_readout(
                            s.cpu_temp.map(|v| (v as f32 - 30.0) / 65.0).unwrap_or(0.0),
                            cpu_gauge_col,
                            gauge_track,
                            s.cpu_temp
                                .map(|v| format!("{v}°C"))
                                .unwrap_or_else(|| "--".into()),
                            Some("CPU"),
                            t.text_primary,
                            t.text_muted,
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    ui::mono()
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(cpu_headline),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(cpu_sub),
                                ),
                        ),
                )
                .child(widgets::sparkline(&s.cpu_history, 35.0, 95.0, cpu_gauge_col)),
        );

        let (dgpu_t_pill, dgpu_t_tone, dgpu_t_col) = match s.dgpu_t {
            Some(v) if v >= 82.0 => ("WARM", Tone::Error, t.error.fg),
            Some(v) if v >= 65.0 => ("ACTIVE", Tone::Warning, t.warning.fg),
            Some(_) => ("LIVE", Tone::Success, t.primary),
            None => ("ASLEEP", Tone::Neutral, t.text_muted),
        };
        let dgpu_t_headline = s
            .dgpu_t
            .map(|v| format!("Core {v:.0}°C"))
            .unwrap_or_else(|| s.gpu_status.clone());
        let dgpu_t_sub = if s.dgpu_t.is_some() {
            "Live sensor"
        } else {
            "No reads while asleep"
        };
        let mut dgpu_temp_body = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_4()
                    .child(widgets::arc_gauge_with_readout(
                        s.dgpu_t.map(|v| (v - 25.0) / 70.0).unwrap_or(0.0),
                        dgpu_t_col,
                        gauge_track,
                        s.dgpu_t
                            .map(|v| format!("{v:.0}°C"))
                            .unwrap_or_else(|| "--".into()),
                        Some("dGPU"),
                        t.text_primary,
                        t.text_muted,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                ui::mono()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child(dgpu_t_headline),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(dgpu_t_sub),
                            ),
                    ),
            )
            .child(widgets::sparkline(
                &s.dgpu_temp_history,
                30.0,
                95.0,
                dgpu_t_col,
            ));
        if s.dgpu_t.is_none() {
            let det_hover_bg = t.surface_container_highest;
            let det_hover_border = t.outline;
            dgpu_temp_body = dgpu_temp_body.child(
                div()
                    .id("dash-dgpu-details")
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(rgb(t.surface_container_high))
                    .border_1()
                    .border_color(rgb(t.outline_variant))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(t.text_secondary))
                    .cursor_pointer()
                    .hover(move |st| {
                        st.bg(rgb(det_hover_bg))
                            .border_color(rgb(det_hover_border))
                    })
                    .on_click(cx.listener(|this, _e: &ClickEvent, _window, cx| {
                        this.navigate_to("gpu", cx);
                    }))
                    .child("Details →"),
            );
        }
        let dgpu_temp_tile = telemetry_tile(
            &t,
            "dGPU THERMAL",
            ui::status_pill(dgpu_t_pill, dgpu_t_tone, &t),
            dgpu_temp_body,
        );

        let cpu_cap_note = s
            .envelope
            .as_ref()
            .filter(|e| !e.custom_line.is_empty())
            .map(|e| e.custom_line.clone())
            .or_else(|| {
                s.envelope
                    .as_ref()
                    .map(|e| format!("cap {} W", e.cpu_w))
            })
            .unwrap_or_else(|| {
                if !s.meter_note.is_empty() {
                    s.meter_note.clone()
                } else {
                    "RAPL package".to_string()
                }
            });
        let cpu_power_headline = s
            .cpu_w
            .map(|w| format!("Package {w:.0} W"))
            .unwrap_or_else(|| "Package --".into());
        let cpu_power_tile = telemetry_tile(
            &t,
            "CPU PACKAGE",
            ui::status_pill(
                if s.cpu_w.is_some() { "LIVE" } else { "—" },
                if s.cpu_w.is_some() {
                    Tone::Success
                } else {
                    Tone::Neutral
                },
                &t,
            ),
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_4()
                        .child(widgets::arc_gauge_with_readout(
                            s.cpu_w.unwrap_or(0.0) / 65.0,
                            t.info.fg,
                            gauge_track,
                            s.cpu_w
                                .map(|w| format!("{w:.0}W"))
                                .unwrap_or_else(|| "--".into()),
                            Some("PKG"),
                            t.text_primary,
                            t.text_muted,
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    ui::mono()
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(cpu_power_headline),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(cpu_cap_note),
                                ),
                        ),
                )
                .child(widgets::sparkline(
                    &s.cpu_power_history,
                    0.0,
                    65.0,
                    t.info.fg,
                )),
        );

        let dgpu_power_headline = s
            .dgpu_w
            .map(|w| format!("Board {w:.0} W"))
            .unwrap_or_else(|| s.gpu_status.clone());
        let dgpu_power_tile = telemetry_tile(
            &t,
            "dGPU POWER",
            ui::status_pill(
                if s.dgpu_w.is_some() { "LIVE" } else { "ASLEEP" },
                if s.dgpu_w.is_some() {
                    Tone::Success
                } else {
                    Tone::Neutral
                },
                &t,
            ),
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_4()
                        .child(widgets::arc_gauge_with_readout(
                            s.dgpu_w.unwrap_or(0.0) / 120.0,
                            t.warning.fg,
                            gauge_track,
                            s.dgpu_w
                                .map(|w| format!("{w:.0}W"))
                                .unwrap_or_else(|| "--".into()),
                            Some("GPU"),
                            t.text_primary,
                            t.text_muted,
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    ui::mono()
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(dgpu_power_headline),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(if s.dgpu_w.is_some() {
                                            "Active draw"
                                        } else {
                                            "No reads while asleep"
                                        }),
                                ),
                        ),
                )
                .child(widgets::sparkline(
                    &s.dgpu_power_history,
                    0.0,
                    120.0,
                    t.warning.fg,
                )),
        );

        let heroes = vec![
            cpu_temp_tile,
            dgpu_temp_tile,
            cpu_power_tile,
            dgpu_power_tile,
        ];
        let per_row = cols.max(1);
        let mut row = div().flex().flex_row().gap_3();
        let mut count = 0;
        for tile in heroes {
            row = row.child(tile);
            count += 1;
            if count % per_row == 0 {
                col = col.child(row);
                row = div().flex().flex_row().gap_3();
            }
        }
        if count % per_row != 0 {
            col = col.child(row);
        }

        // ── Budget Band (1 + 1 + 2 span: CPU Fan, GPU Fan, Power Envelope) ──
        let mut budget_row = div().flex().flex_row().gap_3();
        for (label, unit, fan, show, hist) in [
            ("CPU FAN", "CPU", &s.cpu_fan, true, &s.cpu_fan_history),
            (
                "GPU FAN",
                "GPU",
                &s.gpu_fan,
                s.show_gpu_fan,
                &s.gpu_fan_history,
            ),
        ] {
            if !show {
                continue;
            }
            let (pill_lbl, tone) = match fan.rpm {
                None => ("—", Tone::Neutral),
                Some(r) if r <= 0.0 => ("IDLE", Tone::Neutral),
                Some(r) if r >= 4000.0 => ("HIGH", Tone::Warning),
                Some(_) => ("ACTIVE", Tone::Success),
            };
            let fan_headline = fan
                .rpm
                .map(|r| format!("{r:.0} RPM"))
                .unwrap_or_else(|| "-- RPM".into());
            budget_row = budget_row.child(telemetry_tile(
                &t,
                label,
                ui::status_pill(pill_lbl, tone, &t),
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_4()
                            .child(widgets::arc_gauge_with_readout(
                                fan.rpm.unwrap_or(0.0) / 6000.0,
                                t.info.fg,
                                gauge_track,
                                fan.rpm
                                    .map(|r| format!("{r:.0}"))
                                    .unwrap_or_else(|| "--".into()),
                                Some(unit),
                                t.text_primary,
                                t.text_muted,
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(
                                        ui::mono()
                                            .text_size(px(14.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(fan_headline),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgb(t.text_muted))
                                            .child(fan.sub.clone()),
                                    ),
                            ),
                    )
                    .child(widgets::sparkline(hist, 0.0, 6000.0, t.info.fg)),
            ));
        }

        if let Some(e) = s.envelope.clone() {
            let ac_tone = if e.battery_notice {
                Tone::Warning
            } else {
                Tone::Info
            };
            let mut env_body = div()
                .flex()
                .flex_col()
                .gap_3()
                .child(widgets::power_envelope_bar(
                    Some(e.cpu_w),
                    Some(e.gpu_w),
                    Some(e.combined_w),
                    e.max_w,
                    t.primary,
                    e.gated,
                    p,
                ))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.text_secondary))
                        .child(e.sub.clone()),
                );
            if !e.custom_line.is_empty() {
                env_body = env_body.child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(t.on_primary_container))
                        .child(e.custom_line.clone()),
                );
            }
            let env_card = ui::card(&t)
                .flex_grow(2.0)
                .flex_basis(px(0.0))
                .min_w(px(320.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_muted))
                                .child("POWER ENVELOPE"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(ui::status_pill(e.ac_mode.clone(), ac_tone, &t))
                                .child(ui::status_pill(
                                    if e.gated { "CPU-only" } else { "Shared" },
                                    if e.gated { Tone::Gated } else { Tone::Neutral },
                                    &t,
                                )),
                        ),
                )
                .child(env_body);

            if cols >= 2 {
                budget_row = budget_row.child(env_card);
                col = col.child(budget_row);
            } else {
                col = col.child(budget_row);
                col = col.child(env_card);
            }
        } else {
            col = col.child(budget_row);
        }

        // ── Quick Hardware Strip (3-column row) ──
        let mut quick_row = div().flex().flex_row().gap_3();
        let subtle_hover_bg = t.surface_container_highest;
        let subtle_hover_border = t.outline;

        // 1. DISCRETE GPU
        let gpu_tone = if s.gpu_status.starts_with("Asleep") {
            Tone::Success
        } else if s.gpu_status.starts_with("Off") {
            Tone::Gated
        } else if s.gpu_status.starts_with("Not Present") {
            Tone::Neutral
        } else {
            Tone::Warning
        };
        let gpu_fg = t.tone(gpu_tone).fg;
        quick_row = quick_row.child(
            ui::card(&t)
                .flex_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_muted))
                                .child("DISCRETE GPU"),
                        )
                        .child(ui::link_pill(
                            "dash-gpu-auto",
                            if s.gpu_auto { "Auto: ON" } else { "Auto: OFF" },
                            &t,
                            cx.listener(|this, _e: &ClickEvent, _window, cx| {
                                this.navigate_to("automation:dgpu_gate", cx);
                            }),
                        )),
                )
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(gpu_fg))
                        .child(s.gpu_status.clone()),
                )
                .child(
                    div()
                        .id("dash-gpu-nav")
                        .self_start()
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded(px(8.0))
                        .bg(rgb(t.surface_container_high))
                        .border_1()
                        .border_color(rgb(t.outline_variant))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(t.text_secondary))
                        .cursor_pointer()
                        .hover(move |st| {
                            st.bg(rgb(subtle_hover_bg))
                                .border_color(rgb(subtle_hover_border))
                        })
                        .on_click(cx.listener(|this, _e: &ClickEvent, _window, cx| {
                            this.navigate_to("gpu", cx);
                        }))
                        .child("Details →"),
                ),
        );

        // 2. BATTERY
        if let Some(b) = s.battery_card.as_ref() {
            quick_row = quick_row.child(
                ui::card(&t)
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_muted))
                                    .child("BATTERY"),
                            )
                            .child(
                                div()
                                    .id("dash-bat-care")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(8.0))
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |st| st.bg(rgb(subtle_hover_bg)))
                                    .on_click(cx.listener(|this, _e: &ClickEvent, _window, cx| {
                                        this.navigate_to("battery", cx);
                                    }))
                                    .child("Details →"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_baseline()
                            .justify_between()
                            .child(
                                ui::mono()
                                    .text_size(px(18.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child(format!("{}%", b.pct)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(b.health.clone()),
                            ),
                    )
                    .child(progress_bar(&t, b.pct as f32 / 100.0, t.success.fg))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.text_primary))
                                    .child(b.rate.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_secondary))
                                    .child(b.eta.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(b.cap.clone()),
                            ),
                    ),
            );
        }

        // 3. KEYBOARD RGB
        if let Some((hex, pct)) = s.kb_card.clone() {
            let kb_col = parse_hex_rgb(&hex);
            quick_row = quick_row.child(
                ui::card(&t)
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_muted))
                                    .child("KEYBOARD RGB"),
                            )
                            .child(
                                div()
                                    .id("dash-kb-studio")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(8.0))
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |st| st.bg(rgb(subtle_hover_bg)))
                                    .on_click(cx.listener(|this, _e: &ClickEvent, _window, cx| {
                                        this.navigate_to("rgb", cx);
                                    }))
                                    .child("Studio →"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .p(px(8.0))
                                    .rounded(px(10.0))
                                    .bg(rgb(t.surface_container_high))
                                    .border_1()
                                    .border_color(rgb(t.outline_variant))
                                    .child(ui::icon("icons/keyboard.svg", 20.0, kb_col)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        ui::mono()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(format!("{hex} · {pct}%")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgb(t.text_secondary))
                                            .child("Active backlight"),
                                    ),
                            ),
                    ),
            );
        }

        col = col.child(quick_row);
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
        assert_eq!(
            gpu_status_text(&absent, &JsonValue::Object(vec![])),
            "Not Present (iGPU)"
        );
        let gated = JsonValue::obj(vec![
            ("present", JsonValue::Bool(true)),
            ("gated", JsonValue::Bool(true)),
        ]);
        assert_eq!(
            gpu_status_text(&gated, &JsonValue::Object(vec![])),
            "Off (0 W · Gated)"
        );
        let asleep = JsonValue::obj(vec![
            ("present", JsonValue::Bool(true)),
            ("runtime_status", JsonValue::Str("suspended".into())),
        ]);
        assert_eq!(
            gpu_status_text(&asleep, &JsonValue::Object(vec![])),
            "Asleep (D3cold)"
        );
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
            JsonValue::obj(vec![
                ("id", JsonValue::Int(2)),
                ("name", JsonValue::Str("P".into())),
            ]),
            JsonValue::obj(vec![("name", JsonValue::Str("noid".into()))]),
        ];
        assert_eq!(profiles_from(Some(&items)).len(), 1);
    }
}
