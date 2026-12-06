//! Automation Hub port (`src/gigamate/ui/pages/automation_page.py`).
//!
//! Load order mirrors Qt `reload_from_config`: `snapshot()` (skip on active
//! dGPU transition) → `config.get` fallback; `capabilities.get` for gate /
//! hybrid / battery flags; `power_limits.get` (→ `capabilities.acpi_profiles`
//! fallback) for the discovered profile list; `system_power.status` for the
//! power-manager panel. Mutations are synchronous `patch_config` calls like
//! Qt, except pkexec handoff actions which run on the background executor.
//!
//! Documented simplifications (same RPCs): profile colour picking cycles the
//! 8 studio swatches (no QColorDialog); the game app picker dialog becomes
//! list + remove (no DesktopEntry/Steam scan UI); all QMessageBox confirms
//! become two-click arms; combos become option-chip rows.

use std::time::Duration;

use gpui::{div, prelude::*, rgb, ClickEvent, Context, Div, Window};
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::jobs::run_background;
use crate::widgets::toggle_row;
use crate::pages::rgb;
use crate::CenterApp;

/// AC mode cards, cf. `_AC_MODES`.
const AC_MODES: [(&str, &str, &str, &str); 3] = [
    (
        "off",
        "Off",
        "Manual control only",
        "Manual only: GigaMate will not automatically change your power profile when plugging or unplugging AC.",
    ),
    (
        "follow_system",
        "Follow System",
        "Mirror TLP / KDE / GNOME",
        "Mirroring system profile changes from TLP, KDE PowerDevil, or GNOME power-profiles-daemon into Gigabyte EC & keyboard RGB.",
    ),
    (
        "switch",
        "GigaMate-Driven",
        "GigaMate owns AC / Battery",
        "GigaMate takes full control of AC and Battery profile switching, updating both Gigabyte EC and your OS power backend automatically on plug/unplug.",
    ),
];

const PROFILE_NAMES: [(i64, &str); 4] = [
    (0, "Quiet"),
    (1, "Balanced"),
    (2, "Performance"),
    (3, "Gaming"),
];

const DEFAULT_RGB_MAP: [(i64, &str); 4] = [
    (0, "#2563eb"),
    (1, "#00b4a0"),
    (2, "#f59e0b"),
    (3, "#ef4444"),
];

const IDLE_STEPS: [(i32, &str); 7] = [
    (0, "Off"),
    (10, "10 seconds"),
    (30, "30 seconds"),
    (60, "1 minute"),
    (120, "2 minutes"),
    (300, "5 minutes"),
    (900, "15 minutes"),
];

const CAL_INTERVALS: [i64; 3] = [14, 30, 60];

/// Swatch cycle order for profile colours, cf. `_QUICK_SWATCHES`.
const CYCLE_SWATCHES: [&str; 8] = [
    "#FFFFFF", "#14B8A6", "#38BDF8", "#3B82F6", "#8B5CF6", "#FF6B2B", "#F59E0B", "#EF4444",
];

fn nearest_idle_step(secs: i32) -> i32 {
    let mut best = 10;
    let mut best_diff = (secs - 10).abs();
    for (s, _) in IDLE_STEPS.iter().skip(1) {
        let d = (secs - s).abs();
        if d < best_diff {
            best = *s;
            best_diff = d;
        }
    }
    best
}

fn profile_rgb_for(cfg: &JsonValue, pid: i64) -> String {
    if let Some(JsonValue::Object(pairs)) = cfg.get("profile_rgb_map") {
        for (k, v) in pairs {
            if k == &pid.to_string() {
                if let Some(s) = v.get_str("hex").or(match v {
                    JsonValue::Str(s) => Some(s.as_str()),
                    _ => None,
                }) {
                    if let Some(norm) = rgb::sanitize_hex(s) {
                        return norm;
                    }
                }
            }
        }
    }
    DEFAULT_RGB_MAP
        .iter()
        .find(|(p, _)| *p == pid)
        .map(|(_, h)| h.to_string())
        .unwrap_or_else(|| "#ffffff".to_string())
}

fn contrast_text(hex: &str) -> u32 {
    let (r, g, b) = rgb::parse_hex(hex).map(|c| {
        (
            ((c >> 16) & 0xFF) as f32 / 255.0,
            ((c >> 8) & 0xFF) as f32 / 255.0,
            (c & 0xFF) as f32 / 255.0,
        )
    }).unwrap_or((1.0, 1.0, 1.0));
    let lum = 0.299 * r + 0.587 * g + 0.114 * b;
    if lum > 0.45 { 0x09090B } else { 0xFAFAFA }
}

pub struct AutomationState {
    pub config: JsonValue,
    pub power_info: JsonValue,
    pub profiles: Vec<(i64, String)>,
    pub ac_mode: String,
    pub ac_target: i64,
    pub bat_target: i64,
    pub game_mode_id: i64,
    pub game_names: Vec<String>,
    pub dgpu_mode: String,
    pub gate_supported: bool,
    pub hybrid_supported: bool,
    pub bms_supported: bool,
    pub last_full_line: String,
    pub cal_interval: i64,
    pub action_status: String,
    pub notice: Option<(String, String)>,
    pub busy: Option<String>,
    pub handoff_armed: bool,
    pub gate_armed: bool,
    pub load_error: Option<String>,
}

impl AutomationState {
    pub(crate) fn blank() -> Self {
        Self {
            config: JsonValue::Object(vec![]),
            power_info: JsonValue::Object(vec![]),
            profiles: PROFILE_NAMES
                .iter()
                .map(|(p, n)| (*p, n.to_string()))
                .collect(),
            ac_mode: "off".to_string(),
            ac_target: 1,
            bat_target: 0,
            game_mode_id: 3,
            game_names: Vec::new(),
            dgpu_mode: "optimus".to_string(),
            gate_supported: false,
            hybrid_supported: false,
            bms_supported: false,
            last_full_line: "Last full charge calibration: Never recorded".to_string(),
            cal_interval: 30,
            action_status: String::new(),
            notice: None,
            busy: None,
            handoff_armed: false,
            gate_armed: false,
            load_error: None,
        }
    }

    /// Cf. `__init__`: config + power info only; full reload follows.
    pub fn load() -> Self {
        let mut s = Self::blank();
        s.refresh();
        s
    }

    /// Cf. `reload_from_config` (+ `showEvent`).
    pub fn refresh(&mut self) {
        let busy = self.busy.clone();
        let armed = (self.handoff_armed, self.gate_armed);
        let status = self.action_status.clone();
        let notice = self.notice.clone();
        let snap = ipc::rpc("snapshot", Duration::from_secs(5), &[]);
        let snap_ok = snap.as_ref().map(|v| v.get_bool("ok") == Some(true)).unwrap_or(false);
        if snap_ok && snap.as_ref().unwrap().get_bool("transition_running") == Some(true) {
            return; // Qt skips reloads during a gate transition
        }
        let cfg = if snap_ok {
            snap.as_ref()
                .unwrap()
                .get("config")
                .cloned()
                .unwrap_or(JsonValue::Object(vec![]))
        } else {
            match ipc::rpc("config.get", Duration::from_secs(3), &[]) {
                Ok(v) if v.get_bool("ok") == Some(true) => v
                    .get("config")
                    .cloned()
                    .unwrap_or(JsonValue::Object(vec![])),
                Ok(v) => {
                    self.load_error = Some(format!(
                        "config.get: {}",
                        v.get_str("error").unwrap_or("unknown_error")
                    ));
                    return;
                }
                Err(e) => {
                    self.load_error = Some(format!("config.get: {e}"));
                    return;
                }
            }
        };
        self.config = cfg;
        self.load_error = None;

        self.power_info = ipc::system_power_status().unwrap_or(JsonValue::Object(vec![]));

        let caps = ipc::rpc(
            "capabilities.get",
            Duration::from_secs(5),
            &[("refresh", JsonValue::Bool(false))],
        )
        .unwrap_or(JsonValue::Object(vec![]));
        self.gate_supported = caps.get_bool("dgpu_gate_supported").unwrap_or(false);
        self.hybrid_supported = caps.get_bool("hybrid_cpu_supported").unwrap_or(false);
        self.bms_supported = caps.get_bool("battery_present").unwrap_or(false)
            && caps.get_bool("has_battery_limit").unwrap_or(false);

        self.profiles = Self::discovered_profiles();
        let mode = self
            .config
            .get_str("ac_profile_mode")
            .unwrap_or("off")
            .to_string();
        self.ac_mode = if AC_MODES.iter().any(|(k, _, _, _)| *k == mode) {
            mode
        } else {
            "off".to_string()
        };
        self.dgpu_mode = self
            .config
            .get_str("dgpu_power_mode")
            .unwrap_or("optimus")
            .to_string();
        self.ac_target = self.config.get_i64("ac_profile_id").unwrap_or(1);
        self.bat_target = self.config.get_i64("battery_profile_id").unwrap_or(0);
        self.game_mode_id = self.config.get_i64("game_mode_id").unwrap_or(3);
        self.game_names = match self.config.get("game_names") {
            Some(JsonValue::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    JsonValue::Str(s) if !s.trim().is_empty() => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        self.cal_interval = self.config.get_i64("charge_calibration_interval_days").unwrap_or(30);
        self.last_full_line = format!(
            "Last full charge calibration: {}",
            last_full_age(self.config.get_i64("last_full_charge_ts"))
        );
        self.busy = busy;
        self.handoff_armed = armed.0;
        self.gate_armed = armed.1;
        self.action_status = status;
        self.notice = notice;
    }

    /// Cf. `_all_discovered_profiles` (+ `_enabled_discovered_profiles`).
    fn discovered_profiles() -> Vec<(i64, String)> {
        let mut rows: Vec<(i64, String)> = Vec::new();
        if let Ok(v) = ipc::rpc("power_limits.get", Duration::from_secs(5), &[]) {
            if v.get_bool("ok") == Some(true) {
                if let Some(items) = v.get_array("profiles") {
                    for e in items {
                        if let Some(pid) = e.get_i64("id") {
                            rows.push((
                                pid,
                                e.get_str("name")
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| format!("Profile {pid}")),
                            ));
                        }
                    }
                }
            }
        }
        if rows.is_empty() {
            if let Ok(c) = ipc::rpc("capabilities.get", Duration::from_secs(5), &[]) {
                if let Some(items) = c.get_array("acpi_profiles") {
                    for e in items {
                        if let Some(pid) = e.get_i64("id") {
                            rows.push((
                                pid,
                                e.get_str("name")
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| format!("Profile {pid}")),
                            ));
                        }
                    }
                }
            }
        }
        if rows.is_empty() {
            rows = PROFILE_NAMES
                .iter()
                .map(|(p, n)| (*p, n.to_string()))
                .collect();
        }
        rows.sort_by_key(|(p, _)| *p);
        rows
    }

    /// Enabled (not Settings-disabled) profiles, cf. `_enabled_discovered_profiles`.
    fn enabled_ids(&self) -> Vec<i64> {
        let disabled: Vec<i64> = match self.config.get("disabled_profiles") {
            Some(JsonValue::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    JsonValue::Int(n) => Some(*n),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut out: Vec<i64> = self
            .profiles
            .iter()
            .map(|(p, _)| *p)
            .filter(|p| !disabled.contains(p))
            .collect();
        if out.is_empty() {
            out = self.profiles.iter().map(|(p, _)| *p).collect();
        }
        out
    }

    fn name_of(&self, pid: i64) -> String {
        self.profiles
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| format!("Profile {pid}"))
    }

    /// Local merge + `patch_config`, cf. `_patch_config`.
    fn patch(&mut self, patch: Vec<(String, JsonValue)>) -> bool {
        if let JsonValue::Object(pairs) = &mut self.config {
            for (k, v) in &patch {
                pairs.retain(|(ek, _)| ek != k);
                pairs.push((k.clone(), v.clone()));
            }
        }
        let rpc_patch: Vec<(&str, JsonValue)> =
            patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        ipc::patch_config(&rpc_patch)
            .map(|v| v.get_bool("ok") == Some(true))
            .unwrap_or(false)
    }

    // ── Card 1 handlers ──

    pub fn set_ac_mode(&mut self, mode: &str) {
        let mode = if AC_MODES.iter().any(|(k, _, _, _)| *k == mode) {
            mode
        } else {
            "off"
        };
        // Mirror Qt: entering GigaMate-Driven locks system-power sync on.
        if mode == "switch" {
            self.patch(vec![
                ("ac_profile_mode".to_string(), JsonValue::Str(mode.to_string())),
                ("sync_system_power".to_string(), JsonValue::Bool(true)),
            ]);
        } else {
            self.patch(vec![(
                "ac_profile_mode".to_string(),
                JsonValue::Str(mode.to_string()),
            )]);
        }
        self.refresh();
        if mode != "switch" && self.handoff_restorable() {
            self.action_status = "Previously paused power manager rules can be restored anytime using the button below.".to_string();
        }
    }

    fn handoff_restorable(&self) -> bool {
        self.power_info.get_bool("tlp_handoff_installed").unwrap_or(false)
            || self.power_info.get_bool("has_user_backup").unwrap_or(false)
    }

    pub fn deactivate_conflicts_job(cx: &mut Context<CenterApp>) {
        run_background(
            cx,
            || {
                let res = ipc::system_power_handoff("deactivate");
                match res {
                    Ok(v) => {
                        let ok = v.get_bool("ok") == Some(true);
                        let msg = v
                            .get_str("message")
                            .or_else(|| v.get_str("error"))
                            .map(|m| m.to_string())
                            .unwrap_or_else(|| {
                                if ok { "Done.".to_string() } else { "Failed to contact gigamate-core.".to_string() }
                            });
                        format!("{ok}|{msg}")
                    }
                    Err(e) => format!("false|{e}"),
                }
            },
            |this, _cx, out| {
                this.automation.busy = None;
                let (ok, msg) = out.split_once('|').unwrap_or(("false", &out));
                this.automation.action_status = msg.to_string();
                if ok == "true" {
                    this.automation.refresh();
                }
            },
        );
    }

    pub fn restore_handoff_job(cx: &mut Context<CenterApp>) {
        run_background(
            cx,
            || {
                let res = ipc::system_power_handoff("restore");
                match res {
                    Ok(v) => {
                        let ok = v.get_bool("ok") == Some(true);
                        let msg = v
                            .get_str("message")
                            .or_else(|| v.get_str("error"))
                            .map(|m| m.to_string())
                            .unwrap_or_else(|| {
                                if ok { "Done.".to_string() } else { "Failed to contact gigamate-core.".to_string() }
                            });
                        format!("{ok}|{msg}")
                    }
                    Err(e) => format!("false|{e}"),
                }
            },
            |this, _cx, out| {
                this.automation.busy = None;
                let (ok, msg) = out.split_once('|').unwrap_or(("false", &out));
                this.automation.action_status = msg.to_string();
                if ok == "true" {
                    this.automation.refresh();
                }
            },
        );
    }

    pub fn set_ac_target(&mut self, pid: i64) {
        if self.enabled_ids().contains(&pid) {
            self.patch(vec![("ac_profile_id".to_string(), JsonValue::Int(pid))]);
            self.ac_target = pid;
        }
    }

    pub fn set_battery_target(&mut self, pid: i64) {
        let gate_active = self.dgpu_mode == "auto" || self.dgpu_mode == "eco";
        if gate_active && (pid == 2 || pid == 3) {
            return; // Qt omits high profiles while the gate is active
        }
        if self.enabled_ids().contains(&pid) {
            self.patch(vec![("battery_profile_id".to_string(), JsonValue::Int(pid))]);
            self.bat_target = pid;
        }
    }

    /// Cf. `_on_sync_power_toggled` (incl. immediate `profile.set`).
    pub fn toggle_sync_power(&mut self, on: bool) {
        if self.config.get("acpi_profile").is_none() {
            self.patch(vec![
                ("sync_system_power".to_string(), JsonValue::Bool(on)),
                ("acpi_profile".to_string(), JsonValue::Int(1)),
            ]);
        } else {
            self.patch(vec![("sync_system_power".to_string(), JsonValue::Bool(on))]);
        }
        if on {
            let pid = self.config.get_i64("acpi_profile").unwrap_or(1);
            let _ = ipc::set_profile(pid);
        }
        self.refresh();
    }

    /// Cf. `_on_prefer_ecores_battery_toggled` (RPC with config fallback).
    pub fn toggle_ecores_battery(&mut self, on: bool) {
        match ipc::set_cpu_ecores(None, Some(on)) {
            Ok(v) if v.get_bool("ok") == Some(true) => {
                if let JsonValue::Object(pairs) = &mut self.config {
                    pairs.retain(|(k, _)| k != "prefer_ecores_on_battery");
                    pairs.push(("prefer_ecores_on_battery".to_string(), JsonValue::Bool(on)));
                }
            }
            _ => {
                self.patch(vec![("prefer_ecores_on_battery".to_string(), JsonValue::Bool(on))]);
            }
        }
        self.refresh();
    }

    /// Cf. `_on_auto_gate_toggled` (two-click disclaimer arm, no dialog).
    pub fn toggle_auto_gate(&mut self, on: bool) -> bool {
        if on {
            // Ask once per session via the settings-style arm handled by the caller.
            self.patch(vec![(
                "dgpu_power_mode".to_string(),
                JsonValue::Str("auto".to_string()),
            )]);
            if let Ok(fresh) = ipc::rpc("config.get", Duration::from_secs(3), &[]) {
                let bat_pid = fresh
                    .get("config")
                    .and_then(|c| c.get_i64("battery_profile_id"))
                    .unwrap_or(0);
                if bat_pid == 2 || bat_pid == 3 {
                    let safe: Vec<i64> = self
                        .enabled_ids()
                        .into_iter()
                        .filter(|p| *p != 2 && *p != 3)
                        .collect();
                    let fallback = if safe.contains(&0) {
                        0
                    } else {
                        safe.first().copied().unwrap_or(0)
                    };
                    self.patch(vec![("battery_profile_id".to_string(), JsonValue::Int(fallback))]);
                }
            }
        } else {
            self.patch(vec![(
                "dgpu_power_mode".to_string(),
                JsonValue::Str("optimus".to_string()),
            )]);
            if let Ok(snap) = ipc::rpc("snapshot", Duration::from_secs(5), &[]) {
                let gated = snap
                    .get("dgpu")
                    .and_then(|d| d.get_bool("gated"))
                    .unwrap_or(false);
                if gated {
                    let _ = ipc::gpu_gate_on();
                }
            }
        }
        self.refresh();
        true
    }

    // ── Card 2 handlers ──

    /// Cf. `_on_profile_rgb_toggled` (+ immediate apply when enabling).
    pub fn toggle_profile_rgb(&mut self, on: bool) {
        self.patch(vec![("profile_rgb_enabled".to_string(), JsonValue::Bool(on))]);
        if on {
            self.apply_active_profile_rgb();
        }
        self.refresh();
    }

    /// Cf. `_apply_active_profile_rgb`.
    fn apply_active_profile_rgb(&mut self) {
        let fresh = ipc::rpc("config.get", Duration::from_secs(3), &[])
            .ok()
            .and_then(|v| {
                if v.get_bool("ok") == Some(true) {
                    v.get("config").cloned()
                } else {
                    None
                }
            })
            .unwrap_or(JsonValue::Object(vec![]));
        if !fresh.get_bool("profile_rgb_enabled").unwrap_or(false) {
            return;
        }
        if !fresh.get_bool("rgb_enabled").unwrap_or(true) {
            return;
        }
        let active = fresh.get_i64("acpi_profile").unwrap_or(1);
        let hex = profile_rgb_for(&fresh, active);
        let pct = rgb::effective_pct(&fresh).max(1);
        let _ = ipc::rgb_set(&hex, pct as i64);
    }

    /// Colour picking cycles the 8 studio swatches (no QColorDialog yet).
    pub fn cycle_profile_color(&mut self, pid: i64) {
        
        let current = profile_rgb_for(&self.config, pid).to_lowercase();
        let next = CYCLE_SWATCHES
            .iter()
            .position(|h| h.to_lowercase() == current)
            .map(|i| CYCLE_SWATCHES[(i + 1) % CYCLE_SWATCHES.len()])
            .unwrap_or(CYCLE_SWATCHES[0]);
        let fresh_map: Vec<(String, JsonValue)> = match self.config.get("profile_rgb_map") {
            Some(JsonValue::Object(pairs)) => pairs.clone(),
            _ => DEFAULT_RGB_MAP
                .iter()
                .map(|(p, h)| (p.to_string(), JsonValue::Str(h.to_string())))
                .collect(),
        };
        let mut map = fresh_map;
        map.retain(|(k, _)| k != &pid.to_string());
        map.push((pid.to_string(), JsonValue::Str(next.to_string())));
        self.patch(vec![("profile_rgb_map".to_string(), JsonValue::Object(map))]);
        if self.config.get_bool("profile_rgb_enabled").unwrap_or(false) {
            let active = self.config.get_i64("acpi_profile").unwrap_or(1);
            if active == pid {
                self.apply_active_profile_rgb();
            }
        }
        self.refresh();
    }

    pub fn reset_profile_rgb(&mut self) {
        let map = JsonValue::Object(
            DEFAULT_RGB_MAP
                .iter()
                .map(|(p, h)| (p.to_string(), JsonValue::Str(h.to_string())))
                .collect(),
        );
        self.patch(vec![("profile_rgb_map".to_string(), map)]);
        if self.config.get_bool("profile_rgb_enabled").unwrap_or(false) {
            self.apply_active_profile_rgb();
        }
        self.refresh();
    }

    // ── Card 3 handlers ──

    pub fn toggle_game_mode(&mut self, on: bool) {
        self.patch(vec![("game_mode_enabled".to_string(), JsonValue::Bool(on))]);
        self.refresh();
    }

    pub fn set_game_mode(&mut self, pid: i64) {
        if (pid == 2 || pid == 3) && self.enabled_ids().contains(&pid) {
            self.patch(vec![("game_mode_id".to_string(), JsonValue::Int(pid))]);
            self.game_mode_id = pid;
        }
    }

    pub fn remove_game(&mut self, name: &str) {
        let folded = name.to_lowercase();
        let names: Vec<String> = self
            .game_names
            .iter()
            .filter(|n| n.to_lowercase() != folded)
            .cloned()
            .collect();
        if names.len() != self.game_names.len() {
            let arr = JsonValue::Array(names.iter().map(|n| JsonValue::Str(n.clone())).collect());
            if self.patch(vec![("game_names".to_string(), arr)]) {
                self.game_names = names;
            } else {
                self.notice = Some((
                    "Could not save: daemon not running".to_string(),
                    "The process list was not changed. Check that gigamate-core is running, then try again.".to_string(),
                ));
            }
        }
        self.refresh();
    }

    // ── Card 4 handlers ──

    pub fn set_idle_timeout(&mut self, secs: i32) {
        if secs == 0 {
            self.patch(vec![("idle_off_enabled".to_string(), JsonValue::Bool(false))]);
        } else {
            self.patch(vec![
                ("idle_off_enabled".to_string(), JsonValue::Bool(true)),
                ("idle_timeout_sec".to_string(), JsonValue::Int(secs as i64)),
            ]);
        }
        self.refresh();
    }

    pub fn toggle_idle_keep_ac(&mut self, on: bool) {
        self.patch(vec![("idle_keep_on_ac".to_string(), JsonValue::Bool(on))]);
        self.refresh();
    }

    pub fn toggle_idle_internal_only(&mut self, on: bool) {
        self.patch(vec![("idle_internal_only".to_string(), JsonValue::Bool(on))]);
        self.refresh();
    }

    pub fn toggle_lights_off(&mut self, on: bool) {
        self.patch(vec![("lights_off_enabled".to_string(), JsonValue::Bool(on))]);
        self.refresh();
    }

    pub(crate) fn lights_time(&self, key: &str, default: &str) -> (i32, i32) {
        let raw = self.config.get_str(key).unwrap_or(default);
        let mut parts = raw.split(':');
        let h = parts.next().and_then(|x| x.parse::<i32>().ok()).unwrap_or(-1);
        let m = parts.next().and_then(|x| x.parse::<i32>().ok()).unwrap_or(-1);
        if (0..24).contains(&h) && (0..60).contains(&m) {
            (h, m)
        } else {
            let mut d = default.split(':');
            (
                d.next().and_then(|x| x.parse().ok()).unwrap_or(0),
                d.next().and_then(|x| x.parse().ok()).unwrap_or(0),
            )
        }
    }

    pub fn adjust_lights_time(&mut self, key: &str, is_hour: bool, delta: i32) {
        let (sh, sm) = self.lights_time("lights_off_start", "23:00");
        let (eh, em) = self.lights_time("lights_off_end", "07:00");
        let (h, m, other) = if key == "lights_off_start" {
            (sh, sm, (eh, em))
        } else {
            (eh, em, (sh, sm))
        };
        let (nh, nm) = if is_hour {
            ((h + delta).rem_euclid(24), m)
        } else {
            (h, (m + delta).rem_euclid(60))
        };
        let _ = other;
        let val = format!("{nh:02}:{nm:02}");
        self.patch(vec![(key.to_string(), JsonValue::Str(val))]);
        self.refresh();
    }

    // ── Card 5 handlers ──

    pub fn toggle_startup_apply(&mut self, on: bool) {
        self.patch(vec![("startup_apply".to_string(), JsonValue::Bool(on))]);
        self.refresh();
    }

    pub fn toggle_dgpu_auto(&mut self, on: bool) {
        self.patch(vec![("dgpu_undervolt_auto".to_string(), JsonValue::Bool(on))]);
        self.refresh();
    }

    pub fn toggle_cal_auto(&mut self, on: bool) {
        self.patch(vec![("charge_calibration_auto".to_string(), JsonValue::Bool(on))]);
        self.refresh();
    }

    pub fn set_cal_interval(&mut self, days: i64) {
        self.patch(vec![("charge_calibration_interval_days".to_string(), JsonValue::Int(days))]);
        self.cal_interval = days;
        self.refresh();
    }

    // ── Card 1 derived text ──

    fn managers_text(&self) -> String {
        let managers = match self.power_info.get("managers") {
            Some(JsonValue::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    JsonValue::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        };
        let managers = if managers.is_empty() { "None detected".to_string() } else { managers };
        match self.power_info.get_str("tlp_summary") {
            Some(s) if !s.trim().is_empty() => {
                format!("Detected power managers: {managers} — {}", s.trim())
            }
            _ => format!("Detected power managers: {managers}"),
        }
    }

    fn conflicts_text(&self) -> Option<String> {
        let mut items: Vec<String> = Vec::new();
        if let Some(JsonValue::Array(cs)) = self.power_info.get("conflicts") {
            for c in cs {
                match c {
                    JsonValue::Object(_) => {
                        let name = c
                            .get_str("name")
                            .or_else(|| c.get_str("id"))
                            .unwrap_or("external");
                        let detail = c.get_str("detail").unwrap_or("").trim();
                        items.push(if detail.is_empty() {
                            name.to_string()
                        } else {
                            format!("{name} ({detail})")
                        });
                    }
                    JsonValue::Str(s) => items.push(s.clone()),
                    _ => {}
                }
            }
        }
        let has = !items.is_empty()
            || self.power_info.get_bool("has_external_ac_switching").unwrap_or(false);
        if !has {
            return None;
        }
        let list = if items.is_empty() {
            "an external power manager".to_string()
        } else {
            items.join(", ")
        };
        Some(format!(
            "{list} also switches profiles on AC/battery. Deactivate conflicts so GigaMate owns AC/battery, or switch to Follow System."
        ))
    }

    fn mode_desc(mode: &str) -> &'static str {
        match mode {
            "off" => "Manual only: GigaMate will not automatically change your power profile when plugging or unplugging AC.",
            "follow_system" => "Mirroring system profile changes from TLP, KDE PowerDevil, or GNOME power-profiles-daemon into Gigabyte EC & keyboard RGB.",
            "switch" => "GigaMate switches both Gigabyte EC (including Gaming on AC) and your OS power backend automatically on plug/unplug.",
            _ => "",
        }
    }
}

fn last_full_age(ts: Option<i64>) -> String {
    match ts {
        Some(t) if t > 0 => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(t);
            let days = ((now - t) / 86400).max(0);
            if days == 0 {
                "Today".to_string()
            } else if days == 1 {
                "Yesterday".to_string()
            } else {
                format!("{days} days ago")
            }
        }
        _ => "Never recorded".to_string(),
    }
}


impl CenterApp {
    pub fn render_automation(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let s = &self.automation;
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
        let header = |t: &str| div().text_sm().text_color(rgb(p.text)).child(t.to_string());
        let action_btn = |label: &str, running: bool| {
            div()
                .px_3()
                .py_1()
                .rounded_md()
                .bg(rgb(if running { p.surface } else { p.active_bg }))
                .text_color(rgb(if running { p.muted } else { p.active_text }))
                .child(if running { "Working…".to_string() } else { label.to_string() })
        };

        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .id("automation-scroll")
            .overflow_y_scroll()
            .child(div().text_2xl().text_color(rgb(p.text)).child("Automation (GPUI experiment)"))
            .child(
                div().text_color(rgb(p.sub)).child(
                    "Unified trigger → action rules for power, lighting, idle & boot",
                ),
            );

        if let Some(e) = s.load_error.clone() {
            col = col.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(p.err_bg))
                    .text_color(rgb(p.err_text))
                    .child(format!("Automation data incomplete: {e}")),
            );
        }

        // ── Card 1: ON AC / BATTERY ──
        let gate_on = s.dgpu_mode == "auto";
        let is_switch = s.ac_mode == "switch";
        let conflicts = s.conflicts_text();
        let mut ac = div().flex().flex_col().gap_2()
            .child(header("ON AC / BATTERY — Power Source, Sync & dGPU Rules"))
            .child(div().text_color(rgb(p.sub)).child(s.managers_text()));
        if s.gate_supported {
            let armed = s.gate_armed;
            ac = ac.child(toggle_row(
                "auto-gate",
                if armed {
                    "Auto-gate dGPU off on battery — click again to accept the hardware notice".to_string()
                } else {
                    "Auto-gate dGPU off on battery".to_string()
                },
                "Cuts discrete GPU power rail when unplugged to maximize battery life.".to_string(),
                gate_on,
                true,
                p,
                cx,
                move |this, on| {
                    if !on {
                        this.automation.toggle_auto_gate(false);
                        return;
                    }
                    if !this.automation.gate_armed {
                        // First click arms (replaces the disclaimer dialog).
                        this.automation.gate_armed = true;
                        return;
                    }
                    this.automation.gate_armed = false;
                    this.automation.toggle_auto_gate(true);
                },
            ));
        } else if gate_on {
            // Gate mode persisted but unsupported here: offer the way back.
            ac = ac.child(toggle_row(
                "auto-gate-off",
                "Auto-gate dGPU off on battery".to_string(),
                "dGPU gate not supported on this machine — click to return to Optimus.".to_string(),
                true,
                true,
                p,
                cx,
                move |this, _| {
                    this.automation.toggle_auto_gate(false);
                },
            ));
        }
        ac = ac
            .child(
                div().flex().flex_col().gap_1().children(
                    AC_MODES.iter().enumerate().map(|(i, (key, title, sub, _))| {
                        let key = key.to_string();
                        let active = *key == s.ac_mode;
                        let rec = s.power_info.get_str("recommended_mode") == Some(key.as_str());
                        div()
                            .id(("acmode", i))
                            .p_3()
                            .rounded_md()
                            .bg(rgb(if active { p.active_bg } else { p.surface }))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.automation.set_ac_mode(&key);
                                cx.notify();
                            }))
                            .child(
                                div().text_color(rgb(if active { p.active_text } else { p.text }))
                                    .child(format!("{title}{}", if rec { " · Recommended" } else { "" })),
                            )
                            .child(div().text_color(rgb(p.sub)).child(sub.to_string()))
                    }),
                ),
            )
            .child(div().text_color(rgb(p.sub)).child(AutomationState::mode_desc(&s.ac_mode).to_string()));
        if is_switch {
            if let Some(c) = conflicts.clone() {
                ac = ac.child(
                    div().p_3().rounded_md().bg(rgb(p.surface))
                        .child(div().text_color(rgb(p.err_text)).child("External AC/battery switching detected".to_string()))
                        .child(div().text_color(rgb(p.sub)).child(c)),
                );
                let busy = s.busy.clone();
                ac = ac.child(
                    div().flex().flex_row().gap_2()
                        .child(
                            action_btn(
                                if s.handoff_armed { "Click again to confirm" } else { "Deactivate Conflicts (Take Over)" },
                                busy.as_deref() == Some("deactivate"),
                            )
                            .id("btn-deactivate")
                            .on_click(cx.listener(
                                move |this, _e: &ClickEvent, _window, cx| {
                                    if this.automation.busy.is_some() {
                                        return;
                                    }
                                    if !this.automation.handoff_armed {
                                        this.automation.handoff_armed = true;
                                        cx.notify();
                                        return;
                                    }
                                    this.automation.handoff_armed = false;
                                    this.automation.busy = Some("deactivate".to_string());
                                    cx.notify();
                                    AutomationState::deactivate_conflicts_job(cx);
                                },
                            )),
                        )
                        .child(
                            action_btn("Switch to Follow System", false)
                                .id("btn-follow")
                                .on_click(cx.listener(
                                    move |this, _e: &ClickEvent, _window, cx| {
                                        this.automation.set_ac_mode("follow_system");
                                        cx.notify();
                                    },
                                )),
                        ),
                );
            } else {
                ac = ac.child(
                    div().p_3().rounded_md().bg(rgb(p.surface))
                        .child(div().text_color(rgb(p.active_text)).child("GigaMate is the sole AC/Battery controller".to_string()))
                        .child(div().text_color(rgb(p.sub)).child("Other power managers are paused or absent.".to_string())),
                );
            }
        } else if s.power_info.get_bool("tlp_handoff_installed").unwrap_or(false)
            || s.power_info.get_bool("has_user_backup").unwrap_or(false)
        {
            let busy = s.busy.clone();
            ac = ac.child(
                action_btn("Restore Paused Power Managers", busy.as_deref() == Some("restore"))
                    .id("btn-restore")
                    .on_click(cx.listener(
                        move |this, _e: &ClickEvent, _window, cx| {
                            if this.automation.busy.is_some() {
                                return;
                            }
                            this.automation.busy = Some("restore".to_string());
                            cx.notify();
                            AutomationState::restore_handoff_job(cx);
                        },
                    )),
            );
        }
        if !s.action_status.is_empty() {
            ac = ac.child(div().text_color(rgb(p.sub)).child(s.action_status.clone()));
        }
        if is_switch && (s.dgpu_mode == "auto" || s.dgpu_mode == "eco") {
            ac = ac.child(
                div().p_3().rounded_md().bg(rgb(p.surface))
                    .child(div().text_color(rgb(p.err_text)).child("Battery profile guard active".to_string()))
                    .child(div().text_color(rgb(p.sub)).child(
                        "Performance & Gaming are locked for On Battery while dGPU Auto-Gate is active.".to_string(),
                    )),
            );
        }
        if is_switch {
            let enabled = s.enabled_ids();
            let ac_t = s.ac_target;
            let bat_t = s.bat_target;
            let gate_active = s.dgpu_mode == "auto" || s.dgpu_mode == "eco";
            ac = ac
                .child(
                    div().flex().flex_col().gap_1()
                        .child(div().text_color(rgb(p.text)).child("On AC Power".to_string()))
                        .child(div().flex().flex_row().gap_2().children(
                            enabled.iter().map(|pid| {
                                let pid = *pid;
                                let name = s.name_of(pid);
                                let active = pid == ac_t;
                                div()
                                    .id(("acp", pid as u64))
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(if active { p.active_bg } else { p.surface }))
                                    .text_color(rgb(if active { p.active_text } else { p.sub }))
                                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        this.automation.set_ac_target(pid);
                                        cx.notify();
                                    }))
                                    .child(name)
                            }),
                        )),
                )
                .child(
                    div().flex().flex_col().gap_1()
                        .child(div().text_color(rgb(p.text)).child("On Battery".to_string()))
                        .child(div().flex().flex_row().gap_2().children(
                            enabled.iter().filter(|pid| !(gate_active && (**pid == 2 || **pid == 3))).map(|pid| {
                                let pid = *pid;
                                let name = s.name_of(pid);
                                let active = pid == bat_t;
                                div()
                                    .id(("batp", pid as u64))
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(if active { p.active_bg } else { p.surface }))
                                    .text_color(rgb(if active { p.active_text } else { p.sub }))
                                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        this.automation.set_battery_target(pid);
                                        cx.notify();
                                    }))
                                    .child(name)
                            }),
                        )),
                );
        }
        {
            let locked = is_switch;
            let on = if locked {
                true
            } else {
                s.config.get_bool("sync_system_power").unwrap_or(false)
            };
            ac = ac.child(toggle_row(
                "sync-power",
                "Synchronize system power profile with fan profile".to_string(),
                if locked {
                    "Always active in GigaMate-Driven mode.".to_string()
                } else {
                    "Aligns Linux power-profiles-daemon and NVIDIA/AMD Dynamic Boost with your active fan mode.".to_string()
                },
                on,
                !locked,
                p,
                cx,
                move |this, on| {
                    if this.automation.ac_mode == "switch" {
                        return; // locked on in GigaMate-Driven mode, like Qt
                    }
                    this.automation.toggle_sync_power(on);
                },
            ));
        }
        if s.hybrid_supported {
            let on = s.config.get_bool("prefer_ecores_on_battery").unwrap_or(false);
            ac = ac.child(toggle_row(
                "ecores-battery",
                "Prefer Efficiency Cores on Battery".to_string(),
                "Restricts background and user apps to efficiency cores while running on battery power.".to_string(),
                on,
                true,
                p,
                cx,
                move |this, on| {
                    this.automation.toggle_ecores_battery(on);
                },
            ));
        }
        col = col.child(card(ac));

        // ── Card 2: ON PROFILE SWITCH ──
        let rgb_on = s.config.get_bool("profile_rgb_enabled").unwrap_or(false);
        let mut pc = div().flex().flex_col().gap_2()
            .child(header("ON PROFILE SWITCH — Keyboard Lighting"))
            .child(toggle_row(
                "profile-rgb",
                "Link keyboard colour to Power Profile".to_string(),
                "Automatically switch keyboard backlight colour when changing power profiles".to_string(),
                rgb_on,
                true,
                p,
                cx,
                move |this, on| {
                    this.automation.toggle_profile_rgb(on);
                },
            ));
        for (pid, name) in s.profiles.clone() {
            let name = name.clone();
            let hex = profile_rgb_for(&s.config, pid);
            let color = rgb::parse_hex(&hex).unwrap_or(0x888888);
            let fg = contrast_text(&hex);
            let dis = s.config.get("disabled_profiles").map(|v| match v {
                JsonValue::Array(items) => items.iter().any(|x| matches!(x, JsonValue::Int(n) if *n == pid)),
                _ => false,
            }).unwrap_or(false);
            let label = if dis { format!("{name} (Disabled in Settings)") } else { name };
            pc = pc.child(
                div().flex().flex_row().gap_2()
                    .child(
                        div().text_color(rgb(if dis { p.muted } else { p.text })).child(label),
                    )
                    .child(
                        div()
                            .id(("pswatch", pid as u64))
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if dis { p.surface } else { color }))
                            .text_color(rgb(if dis { p.muted } else { fg }))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                if !this.automation.config.get_bool("profile_rgb_enabled").unwrap_or(false) {
                                    return;
                                }
                                this.automation.cycle_profile_color(pid);
                                cx.notify();
                            }))
                            .child(if dis { "—".to_string() } else { hex }),
                    ),
            );
        }
        pc = pc.child(
            action_btn("Reset Defaults", false)
                .id("btn-rgb-reset")
                .on_click(cx.listener(
                    move |this, _e: &ClickEvent, _window, cx| {
                        this.automation.reset_profile_rgb();
                        cx.notify();
                    },
                )),
        );
        col = col.child(card(pc));

        // ── Card 3: ON PROCESS ──
        let game_on = s.config.get_bool("game_mode_enabled").unwrap_or(false);
        let mut gc = div().flex().flex_col().gap_2()
            .child(header("ON PROCESS — Per-process power profile"))
            .child(toggle_row(
                "game-mode",
                "Enable per-process profile".to_string(),
                "Automatically switch power profile when a listed process starts. Works only while on AC.".to_string(),
                game_on,
                true,
                p,
                cx,
                move |this, on| {
                    this.automation.toggle_game_mode(on);
                },
            ))
            .child(
                div().flex().flex_col().gap_1()
                    .child(div().text_color(rgb(p.text)).child("Process power profile".to_string()))
                    .child(div().flex().flex_row().gap_2().children(
                        [2i64, 3].iter().filter(|pid| s.enabled_ids().contains(pid)).map(|pid| {
                            let pid = *pid;
                            let active = pid == s.game_mode_id;
                            div()
                                .id(("gamep", pid as u64))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(if active { p.active_bg } else { p.surface }))
                                .text_color(rgb(if active { p.active_text } else { p.sub }))
                                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                    this.automation.set_game_mode(pid);
                                    cx.notify();
                                }))
                                .child(s.name_of(pid))
                        }),
                    )),
            )
            .child(
                div().text_color(rgb(p.sub)).child(
                    "Process list editing needs the app picker dialog (Qt-only in this experiment); saved entries can be removed below.".to_string(),
                ),
            );
        for (gi, name) in s.game_names.clone().iter().enumerate() {
            let n = name.clone();
            gc = gc.child(
                div().flex().flex_row().gap_2()
                    .child(div().text_color(rgb(p.text)).child(name.clone()))
                    .child(
                        action_btn("Remove", false)
                            .id(("rmgame", gi))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.automation.remove_game(&n);
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some((t, b)) = s.notice.clone() {
            gc = gc.child(
                div().p_3().rounded_md().bg(rgb(p.surface))
                    .child(div().text_color(rgb(p.err_text)).child(t))
                    .child(div().text_color(rgb(p.sub)).child(b)),
            );
        }
        col = col.child(card(gc));

        // ── Card 4: ON INACTIVITY ──
        let idle_on = s.config.get_bool("idle_off_enabled").unwrap_or(false);
        let idle_sec = if idle_on {
            nearest_idle_step(s.config.get_i64("idle_timeout_sec").unwrap_or(60) as i32)
        } else {
            0
        };
        let keep_ac = s.config.get_bool("idle_keep_on_ac").unwrap_or(false);
        let internal_only = s.config.get_bool("idle_internal_only").unwrap_or(false);
        let lights_on = s.config.get_bool("lights_off_enabled").unwrap_or(false);
        let mut ic = div().flex().flex_col().gap_2()
            .child(header("ON INACTIVITY — Keyboard Idle Sleep"))
            .child(div().text_color(rgb(p.text)).child("Idle timeout".to_string()))
            .child(
                div().flex().flex_row().gap_2().children(
                    IDLE_STEPS.iter().enumerate().map(|(i, (secs, label))| {
                        let secs = *secs;
                        let active = idle_sec == secs;
                        div()
                            .id(("idle", i))
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if active { p.active_bg } else { p.surface }))
                            .text_color(rgb(if active { p.active_text } else { p.sub }))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.automation.set_idle_timeout(secs);
                                cx.notify();
                            }))
                            .child(label.to_string())
                    }),
                ),
            )
            .child(toggle_row(
                "idle-keep-ac",
                "Keep backlight on while plugged into AC".to_string(),
                "Only sleep the keyboard backlight when running on battery.".to_string(),
                keep_ac,
                idle_on,
                p,
                cx,
                move |this, on| {
                    if !this.automation.config.get_bool("idle_off_enabled").unwrap_or(false) {
                        return;
                    }
                    this.automation.toggle_idle_keep_ac(on);
                },
            ))
            .child(toggle_row(
                "idle-internal",
                "Built-in keyboard & touchpad only".to_string(),
                "Ignore external USB/Bluetooth keyboards and mice so the backlight stays off while docked.".to_string(),
                internal_only,
                idle_on,
                p,
                cx,
                move |this, on| {
                    if !this.automation.config.get_bool("idle_off_enabled").unwrap_or(false) {
                        return;
                    }
                    this.automation.toggle_idle_internal_only(on);
                },
            ))
            .child(toggle_row(
                "lights-off",
                "Daily lights-off window".to_string(),
                "Dark at night while the laptop is unattended.".to_string(),
                lights_on,
                true,
                p,
                cx,
                move |this, on| {
                    this.automation.toggle_lights_off(on);
                },
            ));
        {
            let (sh, sm) = self.automation.lights_time("lights_off_start", "23:00");
            let (eh, em) = self.automation.lights_time("lights_off_end", "07:00");
            let step = |key: &str, hour: bool, delta: i32, val: i32, tag: &'static str| {
                let key = key.to_string();
                div()
                    .id((tag, val as u64))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(p.surface))
                    .text_color(rgb(if lights_on { p.text } else { p.muted }))
                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        if !this.automation.config.get_bool("lights_off_enabled").unwrap_or(false) {
                            return;
                        }
                        this.automation.adjust_lights_time(&key, hour, delta);
                        cx.notify();
                    }))
                    .child(format!("{val:02}"))
            };
            ic = ic.child(
                div().flex().flex_col().gap_1()
                    .child(div().text_color(rgb(p.text)).child("From".to_string()))
                    .child(
                        div().flex().flex_row().gap_2()
                            .child(step("lights_off_start", true, -1, sh, "lsh-"))
                            .child(div().text_color(rgb(p.text)).child(format!("{sh:02}")))
                            .child(step("lights_off_start", true, 1, sh, "lsh+"))
                            .child(div().text_color(rgb(p.text)).child(":".to_string()))
                            .child(step("lights_off_start", false, -5, sm, "lsm-"))
                            .child(div().text_color(rgb(p.text)).child(format!("{sm:02}")))
                            .child(step("lights_off_start", false, 5, sm, "lsm+")),
                    )
                    .child(div().text_color(rgb(p.text)).child("Until".to_string()))
                    .child(
                        div().flex().flex_row().gap_2()
                            .child(step("lights_off_end", true, -1, eh, "leh-"))
                            .child(div().text_color(rgb(p.text)).child(format!("{eh:02}")))
                            .child(step("lights_off_end", true, 1, eh, "leh+"))
                            .child(div().text_color(rgb(p.text)).child(":".to_string()))
                            .child(step("lights_off_end", false, -5, em, "lem-"))
                            .child(div().text_color(rgb(p.text)).child(format!("{em:02}")))
                            .child(step("lights_off_end", false, 5, em, "lem+")),
                    ),
            );
        }
        col = col.child(card(ic));

        // ── Card 5: ON BOOT & SCHEDULE ──
        let startup = s.config.get_bool("startup_apply").unwrap_or(false);
        let dgpu_auto = s.config.get_bool("dgpu_undervolt_auto").unwrap_or(true);
        let cal_auto = s.config.get_bool("charge_calibration_auto").unwrap_or(false);
        let mut bc = div().flex().flex_col().gap_2()
            .child(header("ON BOOT & SCHEDULE — Startup & Periodic BMS Calibration"))
            .child(toggle_row(
                "startup-apply",
                "Restore keyboard backlight on login".to_string(),
                "Re-applies your saved keyboard backlight when you log in.".to_string(),
                startup,
                true,
                p,
                cx,
                move |this, on| {
                    this.automation.toggle_startup_apply(on);
                },
            ))
            .child(toggle_row(
                "dgpu-auto",
                "Auto-apply GPU tuning on boot and resume".to_string(),
                "Applies saved dGPU undervolt / clock caps automatically on boot and resume.".to_string(),
                dgpu_auto,
                true,
                p,
                cx,
                move |this, on| {
                    this.automation.toggle_dgpu_auto(on);
                },
            ));
        if s.bms_supported {
            bc = bc
                .child(toggle_row(
                    "cal-auto",
                    "Periodic BMS full-charge calibration".to_string(),
                    "Periodically charges to 100% to keep the battery gauge accurate.".to_string(),
                    cal_auto,
                    true,
                    p,
                    cx,
                    move |this, on| {
                        this.automation.toggle_cal_auto(on);
                    },
                ))
                .child(
                    div().flex().flex_row().gap_2().children(
                        CAL_INTERVALS.iter().enumerate().map(|(i, d)| {
                            let d = *d;
                            let active = s.cal_interval == d;
                            div()
                                .id(("cal", i))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(if active { p.active_bg } else { p.surface }))
                                .text_color(rgb(if active { p.active_text } else { p.sub }))
                                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                    this.automation.set_cal_interval(d);
                                    cx.notify();
                                }))
                                .child(format!("{d}d"))
                        }),
                    ),
                )
                .child(
                    div()
                        .text_color(rgb(p.sub))
                        .child(s.last_full_line.clone()),
                );
        }
        col = col.child(card(bc));

        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_step_rounding_matches_nearest() {
        assert_eq!(nearest_idle_step(45), 30);
        assert_eq!(nearest_idle_step(60), 60);
        assert_eq!(nearest_idle_step(1000), 900);
        assert_eq!(nearest_idle_step(5), 10);
    }

    #[test]
    fn mode_desc_covers_all_modes() {
        assert!(!AutomationState::mode_desc("off").is_empty());
        assert!(!AutomationState::mode_desc("follow_system").is_empty());
        assert!(!AutomationState::mode_desc("switch").is_empty());
        assert_eq!(AutomationState::mode_desc("bogus"), "");
    }
}
