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

use gpui::{div, img, prelude::*, px, rgb, ClickEvent, Context, Div, ElementId, FontWeight, Window};
use gpui_component::select::Select;
use gpui_component::switch::Switch;
use gpui_component::Disableable;
use gigamate_common::json::JsonValue;

use crate::apps;
use crate::ipc;
use crate::jobs::run_background;
use crate::pages::rgb;
use crate::theme::Tone;
use crate::ui::{self, ButtonVariant};
use crate::{CenterApp, Palette};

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
        self.apply_config(&self.config.clone());
        self.busy = busy;
        self.handoff_armed = armed.0;
        self.gate_armed = armed.1;
        self.action_status = status;
        self.notice = notice;
    }

    /// Apply an updated config snapshot without blocking RPCs.
    pub fn apply_config(&mut self, cfg: &JsonValue) {
        self.config = cfg.clone();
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
        self.cal_interval = self
            .config
            .get_i64("charge_calibration_interval_days")
            .unwrap_or(30);
        self.last_full_line = format!(
            "Last full charge calibration: {}",
            last_full_age(self.config.get_i64("last_full_charge_ts"))
        );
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

    pub fn game_names(&self) -> &[String] {
        &self.game_names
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


fn set_cfg_key(obj: &mut JsonValue, key: &str, val: JsonValue) {
    if let JsonValue::Object(entries) = obj {
        if let Some((_, v)) = entries.iter_mut().find(|(k, _)| k == key) {
            *v = val;
        } else {
            entries.push((key.to_string(), val));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn toggle_row_ctx(
    id: impl Into<ElementId>,
    label: String,
    sub: String,
    on: bool,
    enabled: bool,
    p: Palette,
    cx: &mut Context<CenterApp>,
    apply: impl Fn(&mut CenterApp, bool, &mut Context<CenterApp>) + 'static,
) -> Div {
    div().flex().flex_col().gap_1().child(
        div()
            .flex()
            .flex_row()
            .justify_between()
            .py_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(if enabled { p.text } else { p.muted }))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(p.sub))
                            .child(sub),
                    ),
            )
            .child(
                Switch::new(id)
                    .checked(on)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |this, on: &bool, _window, cx| {
                        apply(this, *on, cx);
                        cx.notify();
                    })),
            ),
    )
}

impl CenterApp {
    /// Patch config keys off the UI thread via `jobs::run_background`.
    fn automation_patch_bg(cx: &mut Context<Self>, entries: Vec<(String, JsonValue)>) {
        run_background(
            cx,
            move || {
                let refs: Vec<(&str, JsonValue)> = entries
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.clone()))
                    .collect();
                match ipc::patch_config(&refs) {
                    Ok(_) => String::new(),
                    Err(e) => e,
                }
            },
            |this, _cx, err| {
                if !err.is_empty() {
                    this.automation.notice = Some((
                        "Could not save: daemon not running".to_string(),
                        err,
                    ));
                } else {
                    this.automation.notice = None;
                }
            },
        );
    }

    /// Add a process name to `automation.game_names` off the UI thread.
    pub fn automation_add_game_bg(&mut self, name: String, cx: &mut Context<Self>) {
        let trimmed = name.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let folded = trimmed.to_ascii_lowercase();
        if self
            .automation
            .game_names
            .iter()
            .any(|g| g.to_ascii_lowercase() == folded)
        {
            return;
        }
        self.automation.game_names.push(trimmed);
        let arr = JsonValue::Array(
            self.automation
                .game_names
                .iter()
                .map(|n| JsonValue::Str(n.clone()))
                .collect(),
        );
        cx.notify();
        Self::automation_patch_bg(cx, vec![("game_names".to_string(), arr)]);
    }

    /// Remove a process name from `automation.game_names` off the UI thread.
    fn automation_remove_game_bg(&mut self, name: &str, cx: &mut Context<Self>) {
        let folded = name.to_ascii_lowercase();
        let before = self.automation.game_names.len();
        self.automation
            .game_names
            .retain(|n| n.to_ascii_lowercase() != folded);
        if self.automation.game_names.len() == before {
            return;
        }
        let arr = JsonValue::Array(
            self.automation
                .game_names
                .iter()
                .map(|n| JsonValue::Str(n.clone()))
                .collect(),
        );
        cx.notify();
        Self::automation_patch_bg(cx, vec![("game_names".to_string(), arr)]);
    }

    /// Enable dGPU Auto-Gate after disclaimer acknowledgement.
    pub fn confirm_auto_gate_enable(&mut self, cx: &mut Context<Self>) {
        self.automation.dgpu_mode = "auto".to_string();
        set_cfg_key(
            &mut self.automation.config,
            "dgpu_power_mode",
            JsonValue::Str("auto".to_string()),
        );
        set_cfg_key(
            &mut self.automation.config,
            "dgpu_gate_disclaimer_accepted",
            JsonValue::Bool(true),
        );
        cx.notify();
        Self::automation_patch_bg(
            cx,
            vec![
                (
                    "dgpu_power_mode".to_string(),
                    JsonValue::Str("auto".to_string()),
                ),
                (
                    "dgpu_gate_disclaimer_accepted".to_string(),
                    JsonValue::Bool(true),
                ),
            ],
        );
    }

    /// Update `lights_off_start` or `lights_off_end` from the time dropdown.
    pub fn automation_set_lights_time(&mut self, key: &str, val: String, cx: &mut Context<Self>) {
        set_cfg_key(
            &mut self.automation.config,
            key,
            JsonValue::Str(val.clone()),
        );
        cx.notify();
        Self::automation_patch_bg(cx, vec![(key.to_string(), JsonValue::Str(val))]);
    }

    pub fn render_automation(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.tokens();
        let p = self.pal();
        let s = &self.automation;

        let section_header = |title: &str| ui::section_title(title.to_string(), &t);

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .gap_4()
            .p_6()
            .id("automation-scroll")
            .overflow_y_scroll()
            .child(ui::page_header(
                "Automation Hub",
                "Unified trigger → action rules for power, lighting, idle & boot",
                &t,
            ));

        if let Some(e) = s.load_error.clone() {
            col = col.child(ui::banner(
                "Automation data incomplete",
                e,
                Tone::Error,
                &t,
            ));
        }

        // ── Card 1: ON AC / BATTERY ──
        let gate_on = s.dgpu_mode == "auto";
        let is_switch = s.ac_mode == "switch";
        let conflicts = s.conflicts_text();
        let mut ac = ui::card(&t)
            .child(section_header("ON AC / BATTERY — Power Source, Sync & dGPU Rules"))
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(t.text_secondary))
                    .child(s.managers_text()),
            );

        if s.gate_supported {
            ac = ac.child(ui::highlight_row(
                "hl-dgpu-gate",
                toggle_row_ctx(
                    "auto-gate",
                    "Auto-gate dGPU off on battery".to_string(),
                    "Cuts discrete GPU power rail when unplugged to maximize battery life.".to_string(),
                    gate_on,
                    true,
                    p,
                    cx,
                    move |this, on, cx| {
                        if !on {
                            this.automation.dgpu_mode = "optimus".to_string();
                            set_cfg_key(
                                &mut this.automation.config,
                                "dgpu_power_mode",
                                JsonValue::Str("optimus".to_string()),
                            );
                            Self::automation_patch_bg(
                                cx,
                                vec![(
                                    "dgpu_power_mode".to_string(),
                                    JsonValue::Str("optimus".to_string()),
                                )],
                            );
                            return;
                        }
                        let acked = this
                            .automation
                            .config
                            .get_bool("dgpu_gate_disclaimer_accepted")
                            .unwrap_or(false);
                        if acked {
                            this.confirm_auto_gate_enable(cx);
                        } else {
                            this.overlays.dgpu_disclaimer.open = true;
                            cx.notify();
                        }
                    },
                ),
                self.is_section_highlighted("dgpu_gate"),
                &t,
            ));
        } else if gate_on {
            ac = ac.child(ui::highlight_row(
                "hl-dgpu-gate",
                toggle_row_ctx(
                    "auto-gate-off",
                    "Auto-gate dGPU off on battery".to_string(),
                    "dGPU gate not supported on this machine — click to return to Optimus.".to_string(),
                    true,
                    true,
                    p,
                    cx,
                    move |this, _, cx| {
                        this.automation.dgpu_mode = "optimus".to_string();
                        set_cfg_key(
                            &mut this.automation.config,
                            "dgpu_power_mode",
                            JsonValue::Str("optimus".to_string()),
                        );
                        Self::automation_patch_bg(
                            cx,
                            vec![(
                                "dgpu_power_mode".to_string(),
                                JsonValue::Str("optimus".to_string()),
                            )],
                        );
                    },
                ),
                self.is_section_highlighted("dgpu_gate"),
                &t,
            ));
        }

        // 3 clickable AC mode cards
        ac = ac
            .child(
                div().flex().flex_row().gap_2().children(
                    AC_MODES.iter().enumerate().map(|(i, (key, title, sub, _))| {
                        let key_str = key.to_string();
                        let active = *key == s.ac_mode;
                        let rec = s.power_info.get_str("recommended_mode") == Some(*key);
                        let bg = if active { t.primary_container } else { t.surface_container_high };
                        let hover_bg = if active { t.primary_hover } else { t.surface_container_highest };
                        let border = if active { t.primary } else { t.outline_variant };
                        let fg = if active { t.on_primary_container } else { t.text_primary };
                        let mut top = div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(fg))
                                    .child(*title),
                            );
                        if rec {
                            top = top.child(ui::status_pill("Recommended", Tone::Gated, &t));
                        }
                        div()
                            .id(("acmode", i))
                            .flex()
                            .flex_col()
                            .flex_1()
                            .gap_1()
                            .p(px(12.0))
                            .rounded(px(11.0))
                            .bg(rgb(bg))
                            .border_1()
                            .border_color(rgb(border))
                            .cursor_pointer()
                            .hover(move |st| st.bg(rgb(hover_bg)))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                let k = key_str.clone();
                                this.automation.ac_mode = k.clone();
                                this.automation.handoff_armed = false;
                                set_cfg_key(
                                    &mut this.automation.config,
                                    "ac_profile_mode",
                                    JsonValue::Str(k.clone()),
                                );
                                let mut patch = vec![(
                                    "ac_profile_mode".to_string(),
                                    JsonValue::Str(k.clone()),
                                )];
                                if k == "switch" {
                                    set_cfg_key(
                                        &mut this.automation.config,
                                        "sync_system_power",
                                        JsonValue::Bool(true),
                                    );
                                    patch.push((
                                        "sync_system_power".to_string(),
                                        JsonValue::Bool(true),
                                    ));
                                }
                                cx.notify();
                                Self::automation_patch_bg(cx, patch);
                            }))
                            .child(top)
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(t.text_secondary))
                                    .child(*sub),
                            )
                    }),
                ),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(t.text_secondary))
                    .child(AutomationState::mode_desc(&s.ac_mode).to_string()),
            );

        if is_switch {
            if let Some(c) = conflicts.clone() {
                ac = ac.child(ui::banner(
                    "External AC/battery switching detected",
                    c,
                    Tone::Warning,
                    &t,
                ));
                let busy = s.busy.clone();
                ac = ac.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(ui::action_button(
                            "btn-deactivate",
                            if busy.as_deref() == Some("deactivate") {
                                "Working…"
                            } else if s.handoff_armed {
                                "Click again to confirm"
                            } else {
                                "Deactivate Conflicts (Take Over)"
                            },
                            ButtonVariant::Primary,
                            busy.is_some(),
                            &t,
                            cx.listener(move |this, _e: &ClickEvent, _window, cx| {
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
                            }),
                        ))
                        .child(ui::action_button(
                            "btn-follow",
                            "Switch to Follow System",
                            ButtonVariant::Secondary,
                            false,
                            &t,
                            cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.automation.ac_mode = "follow_system".to_string();
                                set_cfg_key(
                                    &mut this.automation.config,
                                    "ac_profile_mode",
                                    JsonValue::Str("follow_system".to_string()),
                                );
                                cx.notify();
                                Self::automation_patch_bg(
                                    cx,
                                    vec![(
                                        "ac_profile_mode".to_string(),
                                        JsonValue::Str("follow_system".to_string()),
                                    )],
                                );
                            }),
                        )),
                );
            } else {
                ac = ac.child(ui::banner(
                    "GigaMate is the sole AC/Battery controller",
                    "Other power managers are paused or absent; GigaMate manages AC and Battery transitions directly.",
                    Tone::Success,
                    &t,
                ));
            }
        } else if s
            .power_info
            .get_bool("tlp_handoff_installed")
            .unwrap_or(false)
            || s.power_info.get_bool("has_user_backup").unwrap_or(false)
        {
            let busy = s.busy.clone();
            ac = ac.child(
                div().flex().flex_row().child(ui::action_button(
                    "btn-restore",
                    if busy.as_deref() == Some("restore") {
                        "Working…"
                    } else {
                        "Restore Paused Power Managers"
                    },
                    ButtonVariant::Secondary,
                    busy.is_some(),
                    &t,
                    cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        if this.automation.busy.is_some() {
                            return;
                        }
                        this.automation.busy = Some("restore".to_string());
                        cx.notify();
                        AutomationState::restore_handoff_job(cx);
                    }),
                )),
            );
        }

        if !s.action_status.is_empty() {
            ac = ac.child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(t.text_secondary))
                    .child(s.action_status.clone()),
            );
        }

        if is_switch && (s.dgpu_mode == "auto" || s.dgpu_mode == "eco") {
            ac = ac.child(ui::banner(
                "Battery profile guard active",
                "Performance & Gaming are locked for On Battery while dGPU Auto-Gate is active (they require NVIDIA Dynamic Boost). On AC Power, the dGPU wakes first and then applies your AC target.",
                Tone::Warning,
                &t,
            ));
        }

        if is_switch {
            let enabled = s.enabled_ids();
            let ac_t = s.ac_target;
            let bat_t = s.bat_target;
            let gate_active = s.dgpu_mode == "auto" || s.dgpu_mode == "eco";
            ac = ac
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child("On AC Power"),
                        )
                        .child(div().flex().flex_row().gap_2().children(
                            enabled.iter().map(|pid| {
                                let pid = *pid;
                                let name = s.name_of(pid);
                                let active = pid == ac_t;
                                let bg = if active { t.primary_container } else { t.surface_container_high };
                                let border = if active { t.primary } else { t.outline_variant };
                                let fg = if active { t.on_primary_container } else { t.text_secondary };
                                div()
                                    .id(("acp", pid as u64))
                                    .px(px(12.0))
                                    .py(px(5.0))
                                    .rounded(px(8.0))
                                    .bg(rgb(bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .text_size(px(12.0))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        this.automation.ac_target = pid;
                                        cx.notify();
                                        Self::automation_patch_bg(
                                            cx,
                                            vec![("ac_profile_id".to_string(), JsonValue::Int(pid))],
                                        );
                                    }))
                                    .child(name)
                            }),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child("On Battery"),
                        )
                        .child(div().flex().flex_row().gap_2().children(
                            enabled
                                .iter()
                                .filter(|pid| !(gate_active && (**pid == 2 || **pid == 3)))
                                .map(|pid| {
                                    let pid = *pid;
                                    let name = s.name_of(pid);
                                    let active = pid == bat_t;
                                    let bg = if active { t.primary_container } else { t.surface_container_high };
                                    let border = if active { t.primary } else { t.outline_variant };
                                    let fg = if active { t.on_primary_container } else { t.text_secondary };
                                    div()
                                        .id(("batp", pid as u64))
                                        .px(px(12.0))
                                        .py(px(5.0))
                                        .rounded(px(8.0))
                                        .bg(rgb(bg))
                                        .border_1()
                                        .border_color(rgb(border))
                                        .text_size(px(12.0))
                                        .text_color(rgb(fg))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                            this.automation.bat_target = pid;
                                            cx.notify();
                                            Self::automation_patch_bg(
                                                cx,
                                                vec![("battery_profile_id".to_string(), JsonValue::Int(pid))],
                                            );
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
            ac = ac.child(toggle_row_ctx(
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
                move |this, on, cx| {
                    if this.automation.ac_mode == "switch" {
                        return;
                    }
                    set_cfg_key(&mut this.automation.config, "sync_system_power", JsonValue::Bool(on));
                    Self::automation_patch_bg(
                        cx,
                        vec![("sync_system_power".to_string(), JsonValue::Bool(on))],
                    );
                },
            ));
        }

        if s.hybrid_supported {
            let on = s.config.get_bool("prefer_ecores_on_battery").unwrap_or(false);
            ac = ac.child(toggle_row_ctx(
                "ecores-battery",
                "Prefer Efficiency Cores on Battery".to_string(),
                "Restricts background and user apps to efficiency cores while running on battery power.".to_string(),
                on,
                true,
                p,
                cx,
                move |this, on, cx| {
                    set_cfg_key(
                        &mut this.automation.config,
                        "prefer_ecores_on_battery",
                        JsonValue::Bool(on),
                    );
                    Self::automation_patch_bg(
                        cx,
                        vec![("prefer_ecores_on_battery".to_string(), JsonValue::Bool(on))],
                    );
                },
            ));
        }
        col = col.child(ac);

        // ── Card 2: ON PROFILE SWITCH ──
        let rgb_on = s.config.get_bool("profile_rgb_enabled").unwrap_or(false);
        let mut pc = ui::card(&t)
            .child(section_header("ON PROFILE SWITCH — Keyboard Lighting"))
            .child(ui::highlight_row(
                "hl-profile-rgb",
                toggle_row_ctx(
                    "profile-rgb",
                    "Link keyboard colour to Power Profile".to_string(),
                    "Automatically switch keyboard backlight colour when changing power profiles".to_string(),
                    rgb_on,
                    true,
                    p,
                    cx,
                    move |this, on, cx| {
                        set_cfg_key(
                            &mut this.automation.config,
                            "profile_rgb_enabled",
                            JsonValue::Bool(on),
                        );
                        Self::automation_patch_bg(
                            cx,
                            vec![("profile_rgb_enabled".to_string(), JsonValue::Bool(on))],
                        );
                    },
                ),
                self.is_section_highlighted("profile_rgb"),
                &t,
            ));

        for (pid, name) in s.profiles.clone() {
            let hex = profile_rgb_for(&s.config, pid);
            let color = rgb::parse_hex(&hex).unwrap_or(0x888888);
            let fg = contrast_text(&hex);
            let dis = s
                .config
                .get("disabled_profiles")
                .map(|v| match v {
                    JsonValue::Array(items) => {
                        items.iter().any(|x| matches!(x, JsonValue::Int(n) if *n == pid))
                    }
                    _ => false,
                })
                .unwrap_or(false);
            let label = if dis {
                format!("{name} (Disabled in Settings)")
            } else {
                name
            };
            pc = pc.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .py(px(2.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(rgb(if dis { t.text_muted } else { t.text_primary }))
                            .child(label),
                    )
                    .child(
                        div()
                            .id(("pswatch", pid as u64))
                            .px(px(12.0))
                            .py(px(4.0))
                            .rounded(px(8.0))
                            .bg(rgb(if dis { t.surface_container_high } else { color }))
                            .border_1()
                            .border_color(rgb(t.outline_variant))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(if dis { t.text_muted } else { fg }))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                if !this
                                    .automation
                                    .config
                                    .get_bool("profile_rgb_enabled")
                                    .unwrap_or(false)
                                {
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
            div().flex().flex_row().child(ui::action_button(
                "btn-rgb-reset",
                "Reset Defaults",
                ButtonVariant::Secondary,
                false,
                &t,
                cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                    this.automation.reset_profile_rgb();
                    cx.notify();
                }),
            )),
        );
        col = col.child(pc);

        // ── Card 3: ON PROCESS ──
        let game_on = s.config.get_bool("game_mode_enabled").unwrap_or(false);
        let mut gc = ui::card(&t)
            .child(section_header("ON PROCESS — Per-process power profile"))
            .child(toggle_row_ctx(
                "game-mode",
                "Enable per-process profile".to_string(),
                "Automatically switch power profile when a listed process starts. Works only while on AC.".to_string(),
                game_on,
                true,
                p,
                cx,
                move |this, on, cx| {
                    set_cfg_key(
                        &mut this.automation.config,
                        "game_mode_enabled",
                        JsonValue::Bool(on),
                    );
                    Self::automation_patch_bg(
                        cx,
                        vec![("game_mode_enabled".to_string(), JsonValue::Bool(on))],
                    );
                },
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.text_primary))
                                    .child("Process power profile"),
                            )
                            .child(div().flex().flex_row().gap_2().children(
                                [2i64, 3]
                                    .iter()
                                    .filter(|pid| s.enabled_ids().contains(pid))
                                    .map(|pid| {
                                        let pid = *pid;
                                        let active = pid == s.game_mode_id;
                                        let bg = if active { t.primary_container } else { t.surface_container_high };
                                        let border = if active { t.primary } else { t.outline_variant };
                                        let fg = if active { t.on_primary_container } else { t.text_secondary };
                                        div()
                                            .id(("gamep", pid as u64))
                                            .px(px(12.0))
                                            .py(px(5.0))
                                            .rounded(px(8.0))
                                            .bg(rgb(bg))
                                            .border_1()
                                            .border_color(rgb(border))
                                            .text_size(px(12.0))
                                            .text_color(rgb(fg))
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                                this.automation.game_mode_id = pid;
                                                cx.notify();
                                                Self::automation_patch_bg(
                                                    cx,
                                                    vec![("game_mode_id".to_string(), JsonValue::Int(pid))],
                                                );
                                            }))
                                            .child(s.name_of(pid))
                                    }),
                            )),
                    )
                    .child(ui::action_button(
                        "btn-add-apps",
                        "Add apps…",
                        ButtonVariant::Primary,
                        false,
                        &t,
                        cx.listener(|this, _e: &ClickEvent, _window, cx| {
                            this.open_app_picker(cx);
                        }),
                    )),
            );

        if s.game_names.is_empty() {
            gc = gc.child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(t.text_muted))
                    .child("No processes configured yet. Click \"Add apps…\" to select installed apps or games."),
            );
        } else {
            gc = gc.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .children(s.game_names.clone().into_iter().enumerate().map(|(gi, name)| {
                        let n = name.clone();
                        let left = if let Some((title, header)) = apps::resolve_steam_entry(&name) {
                            let mut row = div().flex().flex_row().items_center().gap_3();
                            if let Some(path) = header {
                                row = row.child(
                                    img(path)
                                        .w(px(64.0))
                                        .h(px(30.0))
                                        .rounded(px(4.0)),
                                );
                            }
                            row.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(t.text_primary))
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgb(t.text_muted))
                                            .child(name),
                                    ),
                            )
                        } else {
                            div()
                                .text_size(px(13.0))
                                .text_color(rgb(t.text_primary))
                                .child(name)
                        };
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(12.0))
                            .py(px(7.0))
                            .rounded(px(9.0))
                            .bg(rgb(t.surface_container_high))
                            .border_1()
                            .border_color(rgb(t.outline_variant))
                            .child(left)
                            .child(ui::action_button(
                                ("rmgame", gi),
                                "Remove",
                                ButtonVariant::Secondary,
                                false,
                                &t,
                                cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                    this.automation_remove_game_bg(&n, cx);
                                }),
                            ))
                    })),
            );
        }

        if let Some((title, body)) = s.notice.clone() {
            gc = gc.child(ui::banner(title, body, Tone::Error, &t));
        }
        col = col.child(gc);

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

        let mut ic = ui::card(&t)
            .child(section_header("ON INACTIVITY — Keyboard Idle Sleep"))
            .child(ui::highlight_row(
                "hl-idle-sleep",
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_primary))
                            .child("Idle timeout"),
                    )
                    .child(
                        div().flex().flex_row().flex_wrap().gap_2().children(
                            IDLE_STEPS.iter().enumerate().map(|(i, (secs, label))| {
                                let secs = *secs;
                                let active = idle_sec == secs;
                                let bg = if active { t.primary_container } else { t.surface_container_high };
                                let border = if active { t.primary } else { t.outline_variant };
                                let fg = if active { t.on_primary_container } else { t.text_secondary };
                                div()
                                    .id(("idle", i))
                                    .px(px(11.0))
                                    .py(px(5.0))
                                    .rounded(px(8.0))
                                    .bg(rgb(bg))
                                    .border_1()
                                    .border_color(rgb(border))
                                    .text_size(px(12.0))
                                    .text_color(rgb(fg))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        if secs == 0 {
                                            set_cfg_key(
                                                &mut this.automation.config,
                                                "idle_off_enabled",
                                                JsonValue::Bool(false),
                                            );
                                            cx.notify();
                                            Self::automation_patch_bg(
                                                cx,
                                                vec![("idle_off_enabled".to_string(), JsonValue::Bool(false))],
                                            );
                                        } else {
                                            set_cfg_key(
                                                &mut this.automation.config,
                                                "idle_off_enabled",
                                                JsonValue::Bool(true),
                                            );
                                            set_cfg_key(
                                                &mut this.automation.config,
                                                "idle_timeout_sec",
                                                JsonValue::Int(secs as i64),
                                            );
                                            cx.notify();
                                            Self::automation_patch_bg(
                                                cx,
                                                vec![
                                                    ("idle_off_enabled".to_string(), JsonValue::Bool(true)),
                                                    ("idle_timeout_sec".to_string(), JsonValue::Int(secs as i64)),
                                                ],
                                            );
                                        }
                                    }))
                                    .child(*label)
                            }),
                        ),
                    ),
                self.is_section_highlighted("idle_sleep"),
                &t,
            ))
            .child(toggle_row_ctx(
                "idle-keep-ac",
                "Keep backlight on while plugged into AC".to_string(),
                "Only sleep the keyboard backlight when running on battery.".to_string(),
                keep_ac,
                idle_on,
                p,
                cx,
                move |this, on, cx| {
                    if !this.automation.config.get_bool("idle_off_enabled").unwrap_or(false) {
                        return;
                    }
                    set_cfg_key(&mut this.automation.config, "idle_keep_on_ac", JsonValue::Bool(on));
                    Self::automation_patch_bg(
                        cx,
                        vec![("idle_keep_on_ac".to_string(), JsonValue::Bool(on))],
                    );
                },
            ))
            .child(toggle_row_ctx(
                "idle-internal",
                "Built-in keyboard & touchpad only".to_string(),
                "Ignore external USB/Bluetooth keyboards and mice so the backlight stays off while docked.".to_string(),
                internal_only,
                idle_on,
                p,
                cx,
                move |this, on, cx| {
                    if !this.automation.config.get_bool("idle_off_enabled").unwrap_or(false) {
                        return;
                    }
                    set_cfg_key(
                        &mut this.automation.config,
                        "idle_internal_only",
                        JsonValue::Bool(on),
                    );
                    Self::automation_patch_bg(
                        cx,
                        vec![("idle_internal_only".to_string(), JsonValue::Bool(on))],
                    );
                },
            ))
            .child(toggle_row_ctx(
                "lights-off",
                "Daily lights-off window".to_string(),
                "Dark at night while the laptop is unattended — the counterpart of the keep-on-AC rule. The backlight goes off after 4 min without input; touching the keyboard or touchpad lights it back up instantly, and a manual colour or brightness change wins until the window ends.".to_string(),
                lights_on,
                true,
                p,
                cx,
                move |this, on, cx| {
                    set_cfg_key(
                        &mut this.automation.config,
                        "lights_off_enabled",
                        JsonValue::Bool(on),
                    );
                    Self::automation_patch_bg(
                        cx,
                        vec![("lights_off_enabled".to_string(), JsonValue::Bool(on))],
                    );
                },
            ));

        ic = ic.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_6()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(rgb(if lights_on { t.text_primary } else { t.text_muted }))
                                .child("From"),
                        )
                        .child(
                            div().w(px(110.0)).child(
                                Select::new(&self.lights_off_start_select)
                                    .disabled(!lights_on),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(rgb(if lights_on { t.text_primary } else { t.text_muted }))
                                .child("Until"),
                        )
                        .child(
                            div().w(px(110.0)).child(
                                Select::new(&self.lights_off_end_select)
                                    .disabled(!lights_on),
                            ),
                        ),
                ),
        );
        col = col.child(ic);

        // ── Card 5: ON BOOT & SCHEDULE ──
        let startup = s.config.get_bool("startup_apply").unwrap_or(false);
        let dgpu_auto = s.config.get_bool("dgpu_undervolt_auto").unwrap_or(true);
        let cal_auto = s.config.get_bool("charge_calibration_auto").unwrap_or(false);
        let mut bc = ui::card(&t)
            .child(section_header("ON BOOT & SCHEDULE — Startup & Periodic BMS Calibration"))
            .child(toggle_row_ctx(
                "startup-apply",
                "Restore keyboard backlight on login".to_string(),
                "Re-applies your saved keyboard backlight when you log in.".to_string(),
                startup,
                true,
                p,
                cx,
                move |this, on, cx| {
                    set_cfg_key(&mut this.automation.config, "startup_apply", JsonValue::Bool(on));
                    Self::automation_patch_bg(
                        cx,
                        vec![("startup_apply".to_string(), JsonValue::Bool(on))],
                    );
                },
            ))
            .child(ui::highlight_row(
                "hl-boot-apply",
                toggle_row_ctx(
                    "dgpu-auto",
                    "Auto-apply GPU tuning on boot and resume".to_string(),
                    "Applies saved dGPU undervolt / clock caps automatically on boot and resume.".to_string(),
                    dgpu_auto,
                    true,
                    p,
                    cx,
                    move |this, on, cx| {
                        set_cfg_key(
                            &mut this.automation.config,
                            "dgpu_undervolt_auto",
                            JsonValue::Bool(on),
                        );
                        Self::automation_patch_bg(
                            cx,
                            vec![("dgpu_undervolt_auto".to_string(), JsonValue::Bool(on))],
                        );
                    },
                ),
                self.is_section_highlighted("boot_apply"),
                &t,
            ));

        if s.bms_supported {
            let active_cal = match s.cal_interval {
                14 => "14",
                60 => "60",
                _ => "30",
            };
            let entity = cx.entity().clone();
            bc = bc
                .child(ui::highlight_row(
                    "hl-calibration",
                    toggle_row_ctx(
                        "cal-auto",
                        "Periodic BMS full-charge calibration".to_string(),
                        "Periodically charges to 100% to keep the battery gauge accurate.".to_string(),
                        cal_auto,
                        true,
                        p,
                        cx,
                        move |this, on, cx| {
                            set_cfg_key(
                                &mut this.automation.config,
                                "charge_calibration_auto",
                                JsonValue::Bool(on),
                            );
                            Self::automation_patch_bg(
                                cx,
                                vec![("charge_calibration_auto".to_string(), JsonValue::Bool(on))],
                            );
                        },
                    ),
                    self.is_section_highlighted("calibration"),
                    &t,
                ))
                .child(
                    div().flex().flex_row().items_center().justify_between().child(
                        ui::segmented_bar(
                            "cal-interval",
                            &[("14", "14d"), ("30", "30d"), ("60", "60d")],
                            active_cal,
                            &t,
                            move |key, _window, cx| {
                                let days: i64 = key.parse().unwrap_or(30);
                                let _ = entity.update(cx, |this, cx| {
                                    this.automation.cal_interval = days;
                                    cx.notify();
                                    Self::automation_patch_bg(
                                        cx,
                                        vec![("charge_calibration_interval_days".to_string(), JsonValue::Int(days))],
                                    );
                                });
                            },
                        ),
                    ).child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(t.text_muted))
                            .child(s.last_full_line.clone()),
                    ),
                );
        }
        col = col.child(bc);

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
