//! System Power page (per-profile native power engine).
//!
//! The primary axis is the discovered ACPI profile: each profile owns its
//! full tuning stack (CPU power cap, EPP/governor/boost/frequency cap,
//! e-cores, display refresh + ABM, Wi-Fi/ASPM/PCI/USB/audio/kernel savers),
//! with an optional per-profile "Separate AC / Battery" split. Automation
//! then only decides *which profile is active* on AC/battery; this page
//! decides what each profile means. Options are hardware-probed
//! (`capabilities` from `gigamate-powerd`, internal-panel modes from
//! `display_refresh`) — nothing is hardcoded.
//!
//! Data comes from `system_power.status`; mutations go through
//! `system_power.set` (deep-merged server-side), `profile.set` (Activate),
//! and the moved CPU-power Apply flow (`cpu_power.set_profile`).

use std::sync::Arc;
use std::time::Duration;

use gigamate_common::json::JsonValue;
use gpui::{
    div, prelude::*, px, rgb, Context, Div, FontWeight, SharedString, WeakEntity, Window,
};
use gpui_component::input::Input;
use gpui_component::Disableable;
use gpui_component::slider::Slider;
use gpui_component::switch::Switch;

use crate::theme::{ThemeTokens, Tone};
use crate::widgets;
use crate::{ipc, jobs, ui, CenterApp};

#[derive(Clone, Default)]
pub struct KnobRow {
    pub id: String,
    pub label: String,
    pub desired: String,
    pub observed: String,
    pub state: String,
    pub suspected_actor: String,
    pub hint: String,
}

impl KnobRow {
    fn from_json(v: &JsonValue) -> Self {
        Self {
            id: v.get_str("id").unwrap_or("").to_string(),
            label: v.get_str("label").unwrap_or("?").to_string(),
            desired: v.get_str("desired").unwrap_or("-").to_string(),
            observed: v.get_str("observed").unwrap_or("-").to_string(),
            state: v.get_str("state").unwrap_or("ok").to_string(),
            suspected_actor: v.get_str("suspected_actor").unwrap_or("").to_string(),
            hint: v.get_str("remediation_hint").unwrap_or("").to_string(),
        }
    }

    fn tone(&self) -> Tone {
        match self.state.as_str() {
            "ok" => Tone::Success,
            "healed" => Tone::Warning,
            "conflict" => Tone::Error,
            "unsupported" => Tone::Neutral,
            _ => Tone::Error,
        }
    }

    fn needs_badge(&self) -> bool {
        matches!(self.state.as_str(), "healed" | "conflict" | "error")
    }
}

#[derive(Clone)]
pub struct UsbDeviceRow {
    pub vid_pid: String,
    pub name: String,
    pub device: String,
    pub power_control: String,
    pub excluded: bool,
}

pub struct SystemPowerState {
    pub config: JsonValue,
    pub daemon_reachable: bool,
    pub ppd_owned: bool,
    pub active_profile: String,
    pub active_profile_id: i64,
    pub ac_online: Option<bool>,
    pub enabled: bool,
    pub conflict_count: usize,
    pub knobs: Vec<KnobRow>,
    pub static_conflicts: Vec<String>,
    pub engine_policy: JsonValue,
    // capabilities (hardware-probed by gigamate-powerd)
    pub available_epp: Vec<String>,
    pub available_governors: Vec<String>,
    pub cpu_min_khz: u32,
    pub cpu_max_khz: u32,
    pub boost_supported: bool,
    pub available_aspm: Vec<String>,
    pub abm_supported: bool,
    pub usb_devices: Vec<UsbDeviceRow>,
    // display refresh (internal eDP panel only)
    pub display_backend: String,
    pub display_supported: bool,
    pub display_connector: Option<String>,
    pub display_current_hz: Option<i64>,
    pub display_observed_hz: Option<i64>,
    pub display_available_hz: Vec<u32>,
    pub display_error: Option<String>,
    // deep idle
    pub s0ix_supported: bool,
    pub s2idle_available: bool,
    pub last_sleep_ms: Option<i64>,
    pub deepest_cstate: Option<String>,
    pub pc_cstate_pct: Option<f64>,
    pub stuck_devices: Vec<String>,
    // editing state
    pub editing_profile: Option<String>,
    pub editing_ac: bool,
    pub confirm_takeover: bool,
    pub freq_draft_khz: Option<u32>,
    pub load_error: Option<String>,
    pub busy: bool,
    pub feedback: Option<(String, bool)>,
    pub hovered_knob: Option<usize>,
}

/// Sentinel `hovered_knob` value for the header conflict badge overlay.
const HOVER_CONFLICTS: usize = usize::MAX;

fn default_profiles() -> Vec<(i64, String)> {
    vec![
        (0, "Quiet".into()),
        (1, "Balanced".into()),
        (2, "Performance".into()),
        (3, "Gaming".into()),
    ]
}

impl SystemPowerState {
    pub fn empty() -> Self {
        Self {
            config: JsonValue::Object(vec![]),
            daemon_reachable: false,
            ppd_owned: false,
            active_profile: "balanced".into(),
            active_profile_id: 1,
            ac_online: None,
            enabled: true,
            conflict_count: 0,
            knobs: Vec::new(),
            static_conflicts: Vec::new(),
            engine_policy: JsonValue::Object(vec![]),
            available_epp: Vec::new(),
            available_governors: Vec::new(),
            cpu_min_khz: 0,
            cpu_max_khz: 0,
            boost_supported: false,
            available_aspm: Vec::new(),
            abm_supported: false,
            usb_devices: Vec::new(),
            display_backend: "unsupported".into(),
            display_supported: false,
            display_connector: None,
            display_current_hz: None,
            display_observed_hz: None,
            display_available_hz: Vec::new(),
            display_error: None,
            s0ix_supported: false,
            s2idle_available: false,
            last_sleep_ms: None,
            deepest_cstate: None,
            pc_cstate_pct: None,
            stuck_devices: Vec::new(),
            editing_profile: None,
            editing_ac: true,
            confirm_takeover: false,
            freq_draft_khz: None,
            load_error: None,
            busy: false,
            feedback: None,
            hovered_knob: None,
        }
    }

    pub fn load() -> Self {
        let mut state = Self::empty();
        state.refresh();
        state
    }

    pub fn refresh(&mut self) {
        match ipc::rpc("system_power.status", Duration::from_secs(5), &[]) {
            Ok(v) => {
                self.apply_status(&v);
                self.load_error = None;
            }
            Err(err) => self.load_error = Some(err),
        }
        if let Ok(v) = ipc::rpc("config.get", Duration::from_secs(3), &[]) {
            if let Some(cfg) = v.get("config") {
                self.config = cfg.clone();
            }
        }
    }

    pub fn apply_status(&mut self, v: &JsonValue) {
        if v.get_bool("ok") == Some(false) {
            self.load_error = v.get_str("error").map(str::to_string);
            return;
        }
        self.daemon_reachable = v.get_bool("daemon_reachable").unwrap_or(false);
        self.conflict_count = 0;
        if let Some(engine) = v.get("native_engine") {
            if !matches!(engine, JsonValue::Null) {
                self.ppd_owned = engine.get_bool("ppd_owned").unwrap_or(false);
                self.active_profile = engine
                    .get_str("active_profile")
                    .unwrap_or("balanced")
                    .to_string();
                self.active_profile_id = engine.get_i64("active_profile_id").unwrap_or(1);
                self.ac_online = engine.get_bool("ac_online");
                self.enabled = engine.get_bool("enabled").unwrap_or(true);
                self.knobs = engine
                    .get_array("knobs")
                    .map(|rows| rows.iter().map(KnobRow::from_json).collect())
                    .unwrap_or_default();
                self.conflict_count =
                    engine.get_i64("conflict_count").unwrap_or(0).max(0) as usize;
                if let Some(pol) = engine.get("policy") {
                    self.engine_policy = pol.clone();
                }
                let statics = engine.get_array("static_conflicts").or_else(|| v.get_array("conflicts"));
                self.static_conflicts = statics
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|c| {
                                let name = c.get_str("name")?;
                                let detail = c.get_str("detail").unwrap_or("");
                                Some(if detail.is_empty() {
                                    name.to_string()
                                } else {
                                    format!("{name}: {detail}")
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(caps) = engine.get("capabilities") {
                    let list = |key: &str| -> Vec<String> {
                        caps.get_array(key)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|i| match i {
                                        JsonValue::Str(s) => Some(s.clone()),
                                        _ => None,
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                    self.available_epp = list("available_epp");
                    self.available_governors = list("available_governors");
                    self.available_aspm = list("available_aspm");
                    self.cpu_min_khz = caps.get_i64("cpu_min_freq_khz").unwrap_or(0).max(0) as u32;
                    self.cpu_max_khz = caps.get_i64("cpu_max_freq_khz").unwrap_or(0).max(0) as u32;
                    self.boost_supported = caps.get_bool("boost_supported").unwrap_or(false);
                    self.abm_supported = caps.get_bool("amdgpu_abm_supported").unwrap_or(false);
                    self.usb_devices = caps
                        .get_array("usb_devices")
                        .map(|items| {
                            items
                                .iter()
                                .map(|d| UsbDeviceRow {
                                    vid_pid: d.get_str("vid_pid").unwrap_or("").to_string(),
                                    name: d.get_str("name").unwrap_or("?").to_string(),
                                    device: d.get_str("device").unwrap_or("").to_string(),
                                    power_control: d
                                        .get_str("power_control")
                                        .unwrap_or("")
                                        .to_string(),
                                    excluded: d.get_bool("excluded").unwrap_or(false),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                }
            }
        }
        self.conflict_count += self.static_conflicts.len();

        // Merged status carries the persisted system_power intent; fold it
        // into the full-config copy so background polls stay accurate.
        if let Some(sp) = v.get("config") {
            if let Some(pairs) = self.config.as_object_mut() {
                pairs.retain(|(k, _)| k != "system_power");
                pairs.push(("system_power".to_string(), sp.clone()));
            } else {
                self.config = JsonValue::obj(vec![("system_power", sp.clone())]);
            }
        }

        if let Some(d) = v.get("display_refresh") {
            self.display_backend = d.get_str("backend").unwrap_or("unsupported").to_string();
            self.display_supported = d.get_bool("supported").unwrap_or(false);
            self.display_connector = d.get_str("connector").map(str::to_string);
            self.display_current_hz = d.get_i64("current_hz");
            self.display_observed_hz = d.get_i64("observed_hz");
            self.display_available_hz = d
                .get_array("available_hz")
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|hz| match hz {
                            JsonValue::Int(n) => u32::try_from(*n).ok(),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.display_error = d.get_str("last_error").map(str::to_string);
        }
        if let Some(i) = v.get("idle_diag") {
            self.s0ix_supported = i.get_bool("s0ix_supported").unwrap_or(false);
            self.s2idle_available = i.get_bool("s2idle_available").unwrap_or(false);
            self.last_sleep_ms = i.get_i64("last_s0ix_residency_ms");
            self.deepest_cstate = i.get_str("deepest_cstate").map(str::to_string);
            self.pc_cstate_pct = i.get_f64("pc_cstate_pct");
            self.stuck_devices = i
                .get_array("stuck_pci_devices")
                .into_iter()
                .flatten()
                .chain(i.get_array("stuck_usb_devices").into_iter().flatten())
                .filter_map(|d| match d {
                    JsonValue::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
        }
    }

    fn knob(&self, id: &str) -> Option<&KnobRow> {
        self.knobs.iter().find(|k| k.id == id)
    }

    /// Editing profile id (selected in the profile bar; default: active).
    pub fn editing_id(&self) -> i64 {
        self.editing_profile
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(self.active_profile_id)
    }

    fn split_ac_dc(&self, profile_id: i64) -> bool {
        let key = profile_id.to_string();
        cfg_path(&self.config, &["system_power", "profiles", &key, "split_ac_dc"])
            .and_then(|v| match v {
                JsonValue::Bool(b) => Some(*b),
                _ => None,
            })
            .or_else(|| {
                cfg_path(&self.engine_policy, &["profiles", &key, "split_ac_dc"])
                    .and_then(|v| match v {
                        JsonValue::Bool(b) => Some(*b),
                        _ => None,
                    })
            })
            .unwrap_or(false)
    }

    /// Config slot for the editing profile/sub-state.
    pub fn editing_slot(&self) -> (String, String) {
        let id = self.editing_id();
        let slot = if self.split_ac_dc(id) {
            if self.editing_ac { "ac" } else { "battery" }
        } else {
            "common"
        };
        (id.to_string(), slot.to_string())
    }

    fn slot_for(&self, profile_id: i64, ac_sub: bool) -> String {
        if self.split_ac_dc(profile_id) {
            if ac_sub { "ac" } else { "battery" }.to_string()
        } else {
            "common".to_string()
        }
    }

    /// Raw stored knob value: user config wins, then the daemon's effective
    /// policy, then the per-profile default mirroring `powerd`.
    fn knob_json(&self, profile_id: i64, ac_sub: bool, key: &str) -> Option<JsonValue> {
        let key_s = profile_id.to_string();
        let slot = self.slot_for(profile_id, ac_sub);
        cfg_path(
            &self.config,
            &["system_power", "profiles", &key_s, &slot, key],
        )
        .cloned()
        .or_else(|| {
            cfg_path(&self.engine_policy, &["profiles", &key_s, &slot, key]).cloned()
        })
        .or_else(|| default_knob(profile_id, key))
    }

    fn knob_str(&self, profile_id: i64, ac_sub: bool, key: &str) -> Option<String> {
        match self.knob_json(profile_id, ac_sub, key)? {
            JsonValue::Str(s) => Some(s),
            JsonValue::Int(n) => Some(n.to_string()),
            JsonValue::Bool(b) => Some(if b { "on".into() } else { "off".into() }),
            _ => None,
        }
    }

    fn knob_bool(&self, profile_id: i64, ac_sub: bool, key: &str) -> bool {
        match self.knob_json(profile_id, ac_sub, key) {
            Some(JsonValue::Bool(b)) => b,
            Some(JsonValue::Str(s)) => s == "on" || s == "true" || s == "1",
            Some(JsonValue::Int(n)) => n != 0,
            _ => false,
        }
    }

    fn display_hz(&self, profile_id: i64, ac_sub: bool) -> Option<i64> {
        let key_s = profile_id.to_string();
        let slot = self.slot_for(profile_id, ac_sub);
        cfg_path(
            &self.config,
            &["system_power", "profiles", &key_s, &slot, "display_hz"],
        )
        .and_then(|v| match v {
            JsonValue::Int(n) if *n > 0 => Some(*n),
            _ => None,
        })
    }

    pub fn display_enabled(&self) -> bool {
        matches!(
            cfg_path(&self.config, &["system_power", "display_refresh_enabled"]),
            Some(JsonValue::Bool(true))
        ) || matches!(
            cfg_path(&self.config, &["system_power", "display", "enabled"]),
            Some(JsonValue::Bool(true))
        )
    }

    pub fn usb_exclude_list(&self) -> Vec<String> {
        match cfg_path(&self.config, &["system_power", "usb_exclude"]) {
            Some(JsonValue::Array(items)) => items
                .iter()
                .filter_map(|i| match i {
                    JsonValue::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Slider position (kHz) for the editing profile's frequency cap.
    pub fn freq_slider_value(&self) -> f32 {
        if let Some(d) = self.freq_draft_khz {
            return (d.min(6_000_000) as f32).max(0.0);
        }
        let (id, slot) = self.editing_slot();
        let stored = cfg_path(
            &self.config,
            &["system_power", "profiles", &id, &slot, "cpu_max_freq_khz"],
        )
        .and_then(|v| match v {
            JsonValue::Int(n) if *n > 0 => Some(*n as u32),
            _ => None,
        })
        .or_else(|| {
            cfg_path(&self.engine_policy, &["profiles", &id, &slot, "cpu_max_freq_khz"])
                .and_then(|v| match v {
                    JsonValue::Int(n) if *n > 0 => Some(*n as u32),
                    _ => None,
                })
        });
        let want = stored.unwrap_or(self.cpu_max_khz);
        ((want.min(6_000_000)) as f32).max(0.0)
    }

    /// Slider position (0–1000) normalized over the probed hardware range, so
    /// the track has no dead zones.
    pub fn freq_slider_pct(&self) -> f32 {
        let (min, max) = (self.cpu_min_khz, self.cpu_max_khz);
        if max <= min {
            return 1000.0;
        }
        let khz = self.freq_slider_value() as u32;
        let span = (max - min) as f32;
        (((khz.min(max).saturating_sub(min)) as f32 / span) * 1000.0).clamp(0.0, 1000.0)
    }

    /// kHz for a normalized slider position (0–1000), rounded to 100 MHz and
    /// clamped to the probed hardware bounds.
    pub fn freq_from_pct(&self, pct: f32) -> u32 {
        let (min, max) = (self.cpu_min_khz, self.cpu_max_khz);
        if max <= min {
            return max;
        }
        let span = (max - min) as f32;
        let khz = min as f32 + (pct.clamp(0.0, 1000.0) / 1000.0) * span;
        let step = 100_000u32;
        let rounded = ((khz as u32 + step / 2) / step) * step;
        rounded.clamp(min, max)
    }

}

/// Per-profile knob defaults mirroring `powerd`'s seeded policy (last
/// resort when neither config nor the daemon policy carries a value).
fn default_knob(profile_id: i64, key: &str) -> Option<JsonValue> {
    let s = |v: &str| Some(JsonValue::Str(v.to_string()));
    let b = |v: bool| Some(JsonValue::Bool(v));
    match (profile_id, key) {
        (0, "cpu_epp") => s("power"),
        (0, "cpu_governor") => s("powersave"),
        (0, "cpu_boost") => b(false),
        (0, "wifi_ps") => b(true),
        (0, "pcie_aspm") => s("powersave"),
        (0, "pci_runtime_pm" | "usb_autosuspend" | "audio_ps" | "kernel_vm") => b(true),
        (1, "cpu_epp") => s("balance_power"),
        (1, "cpu_governor") => s("powersave"),
        (1, "cpu_boost") => b(true),
        (1, "wifi_ps") => b(false),
        (1, "pcie_aspm") => s("default"),
        (1, "pci_runtime_pm" | "usb_autosuspend" | "audio_ps") => b(false),
        (1, "kernel_vm") => b(true),
        (_, "cpu_epp") => s("performance"),
        (_, "cpu_governor") => s("powersave"),
        (_, "cpu_boost") => b(true),
        (_, "wifi_ps") => b(false),
        (_, "pcie_aspm") => s("performance"),
        (_, "pci_runtime_pm" | "usb_autosuspend" | "audio_ps" | "kernel_vm") => {
            b(key == "kernel_vm")
        }
        _ => None,
    }
}

fn cfg_path<'a>(value: &'a JsonValue, path: &[&str]) -> Option<&'a JsonValue> {
    let mut cur = value;
    for key in path {
        cur = cur.get(key)?;
    }
    Some(cur)
}

fn profile_patch(profile_id: &str, slot: &str, key: &str, value: JsonValue) -> JsonValue {
    JsonValue::obj(vec![(
        "profiles",
        JsonValue::obj(vec![(
            profile_id,
            JsonValue::obj(vec![(
                slot,
                JsonValue::obj(vec![(key, value)]),
            )]),
        )]),
    )])
}

fn pretty(token: &str) -> String {
    token
        .split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn options_with_current(mut options: Vec<String>, current: Option<&str>) -> Vec<(String, String)> {
    if let Some(cur) = current {
        if !cur.is_empty() && !options.iter().any(|o| o == cur) {
            options.push(cur.to_string());
        }
    }
    options.into_iter().map(|o| (o.clone(), pretty(&o))).collect()
}

fn tiny_label(text: impl Into<SharedString>, t: &ThemeTokens) -> Div {
    div()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(t.text_muted))
        .child(text.into())
}

fn dot(color: u32) -> Div {
    div().w(px(7.0)).h(px(7.0)).rounded_full().bg(rgb(color))
}

/// Probed-option chip row; clicking a chip deep-merges its patch through
/// `system_power.set`.
fn chips_row<F>(
    id_prefix: &'static str,
    options: &[(String, String)],
    active: &str,
    t: &ThemeTokens,
    entity: WeakEntity<CenterApp>,
    patch_for: F,
) -> Div
where
    F: Fn(String) -> JsonValue + Clone + 'static,
{
    let mut row = div().flex().flex_row().items_center().flex_wrap().gap_1();
    for (idx, (key, label)) in options.iter().enumerate() {
        let selected = key == active;
        let entity = entity.clone();
        let patch_for = patch_for.clone();
        let key_owned = key.clone();
        let hover_bg = t.surface_container_highest;
        row = row.child(
            div()
                .id((id_prefix, idx))
                .px(px(9.0))
                .py(px(4.0))
                .rounded(px(7.0))
                .bg(rgb(if selected {
                    t.primary_container
                } else {
                    t.surface_container_high
                }))
                .border_1()
                .border_color(rgb(if selected {
                    t.primary
                } else {
                    t.outline_variant
                }))
                .text_size(px(11.5))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(rgb(if selected {
                    t.on_primary_container
                } else {
                    t.text_secondary
                }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(move |_, _, app| {
                    let patch = patch_for(key_owned.clone());
                    let _ = entity.update(app, |this, cx| this.system_power_patch(patch, cx));
                })
                .child(label.clone()),
        );
    }
    row
}

fn knob_overlay(row: &KnobRow, t: &ThemeTokens) -> Div {
    let line = |text: String| {
        div()
            .text_size(px(11.5))
            .text_color(rgb(t.text_secondary))
            .child(text)
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .rounded(px(10.0))
        .bg(rgb(t.surface_container_highest))
        .border_1()
        .border_color(rgb(t.outline_variant))
        .child(line(format!("Expected: {}", row.desired)))
        .child(line(format!("Observed: {}", row.observed)))
        .child(line(format!(
            "Detected cause: {}",
            if row.suspected_actor.is_empty() {
                "none"
            } else {
                row.suspected_actor.as_str()
            }
        )))
        .child(line(format!(
            "Tip: {}",
            if row.hint.is_empty() {
                "No action needed."
            } else {
                row.hint.as_str()
            }
        )))
}

impl CenterApp {
    /// Deep-merged `system_power.set` (`"settings"` object).
    pub fn system_power_patch(&mut self, patch: JsonValue, cx: &mut Context<Self>) {
        if self.system_power.busy {
            return;
        }
        self.system_power.busy = true;
        cx.notify();
        jobs::run_background(
            cx,
            move || {
                match ipc::rpc(
                    "system_power.set",
                    Duration::from_secs(10),
                    &[("settings", patch)],
                ) {
                    Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                    Ok(v) => format!("err:{}", v.get_str("error").unwrap_or("set failed")),
                    Err(e) => format!("err:{e}"),
                }
            },
            |this, cx, out| {
                this.system_power.busy = false;
                if out == "ok" {
                    this.system_power.feedback =
                        Some(("Power policy applied".to_string(), true));
                    this.system_power.refresh();
                    this.sliders_dirty = true;
                } else {
                    let err = out.strip_prefix("err:").unwrap_or(&out).to_string();
                    this.system_power.feedback = Some((err, false));
                }
                cx.notify();
            },
        );
    }

    pub fn system_power_reapply(&mut self, cx: &mut Context<Self>) {
        if self.system_power.busy {
            return;
        }
        self.system_power.busy = true;
        cx.notify();
        jobs::run_background(
            cx,
            || {
                match ipc::rpc("system_power.reapply", Duration::from_secs(30), &[]) {
                    Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                    Ok(v) => format!("err:{}", v.get_str("error").unwrap_or("reapply failed")),
                    Err(e) => format!("err:{e}"),
                }
            },
            |this, cx, out| {
                this.system_power.busy = false;
                this.system_power.feedback = Some(if out == "ok" {
                    ("All power knobs re-applied".to_string(), true)
                } else {
                    (
                        out.strip_prefix("err:").unwrap_or(&out).to_string(),
                        false,
                    )
                });
                this.system_power.refresh();
                cx.notify();
            },
        );
    }

    pub fn system_power_takeover(&mut self, cx: &mut Context<Self>) {
        if self.system_power.busy {
            return;
        }
        self.system_power.busy = true;
        cx.notify();
        jobs::run_background(
            cx,
            || match ipc::rpc("system_power.takeover", Duration::from_secs(60), &[]) {
                Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                Ok(v) => format!("err:{}", v.get_str("error").unwrap_or("takeover failed")),
                Err(e) => format!("err:{e}"),
            },
            |this, cx, out| {
                this.system_power.busy = false;
                this.system_power.confirm_takeover = false;
                this.system_power.feedback = Some(if out == "ok" {
                    (
                        "TLP/PPD disabled; GigaMate now owns the power profile".to_string(),
                        true,
                    )
                } else {
                    (
                        out.strip_prefix("err:").unwrap_or(&out).to_string(),
                        false,
                    )
                });
                this.system_power.refresh();
                cx.notify();
            },
        );
    }

    /// Activate the editing ACPI profile (`profile.set`).
    pub fn activate_system_power_profile(&mut self, pid: i64, cx: &mut Context<Self>) {
        if self.system_power.busy {
            return;
        }
        self.system_power.busy = true;
        cx.notify();
        jobs::run_background(
            cx,
            move || match ipc::set_profile(pid) {
                Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                Ok(v) => format!("err:{}", v.get_str("error").unwrap_or("activate failed")),
                Err(e) => format!("err:{e}"),
            },
            move |this, cx, out| {
                this.system_power.busy = false;
                this.system_power.feedback = Some(if out == "ok" {
                    (format!("Profile {pid} activated"), true)
                } else {
                    (
                        out.strip_prefix("err:").unwrap_or(&out).to_string(),
                        false,
                    )
                });
                if out == "ok" {
                    this.gpu.refresh(false);
                    this.sliders_dirty = true;
                }
                this.system_power.refresh();
                cx.notify();
            },
        );
    }

    /// Apply the frequency-slider draft for the editing profile/slot.
    pub fn apply_system_power_freq(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.system_power.freq_draft_khz else {
            return;
        };
        let (id, slot) = self.system_power.editing_slot();
        let (min, max) = (
            self.system_power.cpu_min_khz,
            self.system_power.cpu_max_khz,
        );
        let clamped = if max > 0 {
            draft.clamp(min, max)
        } else {
            draft
        };
        let value = if max > 0 && clamped >= max {
            JsonValue::Null // at hardware max == Unlimited
        } else {
            JsonValue::Int(clamped as i64)
        };
        self.system_power.freq_draft_khz = None;
        self.system_power_patch(profile_patch(&id, &slot, "cpu_max_freq_khz", value), cx);
    }

    fn set_usb_excluded(&mut self, vid_pid: &str, excluded: bool, cx: &mut Context<Self>) {
        let mut list = self.system_power.usb_exclude_list();
        let key = vid_pid.trim().to_ascii_lowercase();
        if excluded {
            if !list.contains(&key) {
                list.push(key);
            }
        } else {
            list.retain(|e| e != &key);
        }
        let patch = JsonValue::obj(vec![(
            "usb_exclude",
            JsonValue::Array(list.into_iter().map(JsonValue::Str).collect()),
        )]);
        self.system_power_patch(patch, cx);
    }

    /// Manual `VID:PID` entry (Enter key or Add button).
    pub fn add_system_power_usb_exclude(&mut self, raw: String, cx: &mut Context<Self>) {
        let entry = raw.trim().to_ascii_lowercase();
        let valid = {
            let parts: Vec<&str> = entry.split(':').collect();
            parts.len() == 2
                && parts.iter().all(|p| {
                    p.len() == 4 && p.chars().all(|c| c.is_ascii_hexdigit())
                })
        };
        if !valid {
            self.system_power.feedback = Some((
                format!("\"{}\" is not a VID:PID pair (expected e.g. 0b95:1790)", raw.trim()),
                false,
            ));
            cx.notify();
            return;
        }
        self.set_usb_excluded(&entry, true, cx);
    }

    pub fn render_system_power(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.tokens();
        let p = self.pal();
        let s = &self.system_power;
        let entity = cx.entity().downgrade();

        let profiles: Vec<(i64, String)> = if self.gpu.cpu_profiles.is_empty() {
            default_profiles()
        } else {
            self.gpu.cpu_profiles.clone()
        };
        let editing_id = s.editing_id();
        let editing_name = profiles
            .iter()
            .find(|(id, _)| *id == editing_id)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| format!("Profile {editing_id}"));
        let split = s.split_ac_dc(editing_id);
        let ac_sub = s.editing_ac;
        let slot = s.slot_for(editing_id, ac_sub);
        let id_s = editing_id.to_string();
        let busy = s.busy;

        // ── ▸ editing-scope helpers (closures over resolved profile/slot) ──
        let patch_knob = {
            let id_s = id_s.clone();
            let slot = slot.clone();
            move |key: &str, value: JsonValue| profile_patch(&id_s, &slot, key, value)
        };

        let mut col = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w(px(0.0))
            .gap_4()
            .p_6()
            .child(ui::page_header(
                "System Power",
                "Per-profile native power tuning, drift guard & deep-idle health",
                &t,
            ));

        if let Some(err) = s.load_error.clone() {
            col = col.child(ui::banner("Power Engine Unreachable", err, Tone::Error, &t));
        }

        // ── Header strip: engine state, ownership, conflicts, actions ──
        let (health_text, health_tone) = if !s.daemon_reachable {
            ("Daemon Offline".to_string(), Tone::Error)
        } else if s.conflict_count > 0 {
            (
                format!("{} Conflicts", s.conflict_count),
                Tone::Warning,
            )
        } else if s.ppd_owned {
            ("Native Engine".to_string(), Tone::Success)
        } else {
            ("Coexist Mode".to_string(), Tone::Warning)
        };
        let mut health = ui::card(&t)
            .child(ui::section_title_row(
                "ENGINE & CONFLICTS",
                ui::status_pill(health_text, health_tone, &t),
                &t,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(ui::status_pill(
                        if s.ppd_owned {
                            "Desktop sliders: GigaMate"
                        } else {
                            "Desktop sliders: external"
                        },
                        if s.ppd_owned { Tone::Success } else { Tone::Neutral },
                        &t,
                    ))
                    .child(ui::status_pill(
                        format!(
                            "Active: {}",
                            profiles
                                .iter()
                                .find(|(id, _)| *id == s.active_profile_id)
                                .map(|(_, n)| n.clone())
                                .unwrap_or_else(|| s.active_profile.clone())
                        ),
                        Tone::Accent,
                        &t,
                    ))
                    .child(ui::status_pill(
                        match s.ac_online {
                            Some(true) => "On AC".to_string(),
                            Some(false) => "On Battery".to_string(),
                            None => "Power source: ?".to_string(),
                        },
                        Tone::Neutral,
                        &t,
                    )),
            );
        // Conflict badge with floating (non-shifting) hover overlay.
        if s.conflict_count > 0 {
            let conflicted: Vec<String> = s
                .knobs
                .iter()
                .filter(|k| k.needs_badge())
                .map(|k| format!("{}: {} ({})", k.label, k.state, k.suspected_actor))
                .collect();
            let mut lines_text: Vec<String> = conflicted;
            for c in &s.static_conflicts {
                lines_text.push(c.clone());
            }
            let hovered = s.hovered_knob == Some(HOVER_CONFLICTS);
            let badge = div()
                .id("sp-conflict-badge")
                .relative()
                .on_hover(cx.listener(move |this, h: &bool, _, cx| {
                    if *h {
                        if this.system_power.hovered_knob != Some(HOVER_CONFLICTS) {
                            this.system_power.hovered_knob = Some(HOVER_CONFLICTS);
                            cx.notify();
                        }
                    } else if this.system_power.hovered_knob == Some(HOVER_CONFLICTS) {
                        this.system_power.hovered_knob = None;
                        cx.notify();
                    }
                }))
                .child(ui::status_pill(
                    format!("{} conflicts", s.conflict_count),
                    Tone::Warning,
                    &t,
                ))
                .when(hovered, |el| {
                    let mut ov = div()
                        .absolute()
                        .top(px(30.0))
                        .right(px(0.0))
                        .w(px(340.0))
                        .p_3()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .rounded(px(10.0))
                        .bg(rgb(t.surface_container_highest))
                        .border_1()
                        .border_color(rgb(t.outline_variant));
                    for line in &lines_text {
                        ov = ov.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(rgb(t.text_secondary))
                                .child(line.clone()),
                        );
                    }
                    el.child(gpui::deferred(ov))
                });
            health = health.child(badge);
        }
        if !s.static_conflicts.is_empty() {
            health = health.child(ui::banner(
                "Competing power managers",
                s.static_conflicts.join(" · "),
                Tone::Warning,
                &t,
            ));
        }
        let reapply_entity = entity.clone();
        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(ui::action_button(
                "sp-reapply",
                "Re-apply All",
                ui::ButtonVariant::Secondary,
                busy,
                &t,
                move |_, _, app| {
                    let _ =
                        reapply_entity.update(app, |this, cx| this.system_power_reapply(cx));
                },
            ));
        if !s.ppd_owned || !s.static_conflicts.is_empty() {
            if s.confirm_takeover {
                let takeover_entity = entity.clone();
                let cancel_entity = entity.clone();
                actions = actions
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(t.warning.fg))
                            .child("Disable TLP/PPD/Tuned and let GigaMate own the desktop power profile?"),
                    )
                    .child(ui::action_button(
                        "sp-takeover-confirm",
                        "Confirm Takeover",
                        ui::ButtonVariant::Primary,
                        busy,
                        &t,
                        move |_, _, app| {
                            let _ = takeover_entity
                                .update(app, |this, cx| this.system_power_takeover(cx));
                        },
                    ))
                    .child(ui::action_button(
                        "sp-takeover-cancel",
                        "Cancel",
                        ui::ButtonVariant::Secondary,
                        busy,
                        &t,
                        move |_, _, app| {
                            let _ = cancel_entity.update(app, |this, cx| {
                                this.system_power.confirm_takeover = false;
                                cx.notify();
                            });
                        },
                    ));
            } else {
                let takeover_entity = entity.clone();
                actions = actions.child(ui::action_button(
                    "sp-takeover",
                    "Take Over From TLP/PPD",
                    ui::ButtonVariant::Primary,
                    busy,
                    &t,
                    move |_, _, app| {
                        let _ = takeover_entity.update(app, |this, cx| {
                            this.system_power.confirm_takeover = true;
                            cx.notify();
                        });
                    },
                ));
            }
        }
        health = health.child(actions);
        if let Some((msg, ok)) = s.feedback.clone() {
            health = health.child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(if ok { t.success.fg } else { t.error.fg }))
                    .child(msg),
            );
        }
        col = col.child(health);

        // ── Profile selector bar ──
        let mut prof_card = ui::card(&t).child(ui::section_title_row(
            "POWER PROFILE",
            ui::status_pill(
                format!("Editing: {editing_name}"),
                Tone::Accent,
                &t,
            ),
            &t,
        ));
        let mut chips = div().flex().flex_row().items_center().flex_wrap().gap_1();
        for (idx, (pid, name)) in profiles.iter().enumerate() {
            let is_editing = *pid == editing_id;
            let is_active = *pid == s.active_profile_id;
            let entity_cb = entity.clone();
            let pid_v = *pid;
            chips = chips.child(
                div()
                    .id(("sp-profile", idx))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .bg(rgb(if is_editing {
                        t.primary_container
                    } else {
                        t.surface_container_high
                    }))
                    .border_1()
                    .border_color(rgb(if is_editing {
                        t.primary
                    } else if is_active {
                        t.outline
                    } else {
                        t.outline_variant
                    }))
                    .text_size(px(12.0))
                    .font_weight(if is_editing {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(rgb(if is_editing {
                        t.on_primary_container
                    } else {
                        t.text_secondary
                    }))
                    .cursor_pointer()
                    .hover(move |st| st.bg(rgb(t.surface_container_highest)))
                    .on_click(move |_, _, app| {
                        let _ = entity_cb.update(app, |this, cx| {
                            if this.gpu.cpu_dirty {
                                this.system_power.feedback = Some((
                                    "Apply or Discard the CPU power changes first.".to_string(),
                                    false,
                                ));
                                cx.notify();
                                return;
                            }
                            this.system_power.editing_profile = Some(pid_v.to_string());
                            this.system_power.editing_ac = true;
                            this.system_power.freq_draft_khz = None;
                            this.gpu.set_cpu_pid(pid_v);
                            this.sliders_dirty = true;
                            cx.notify();
                        });
                    })
                    .child(name.clone())
                    .when(is_active, |el| {
                        el.child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(rgb(t.primary)))
                    }),
            );
        }
        prof_card = prof_card.child(chips);
        // Separate AC/Battery toggle + sub-tabs + Activate.
        let split_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .pt_2()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_primary))
                            .child("Separate AC / Battery tuning"),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(t.text_secondary))
                            .child("Give this profile different settings on AC and on battery (e.g. Balanced AC vs Balanced DC)."),
                    ),
            )
            .child(
                Switch::new("sp-split-sw")
                    .checked(split)
                    .disabled(busy)
                    .on_click(cx.listener({
                        let id_s = id_s.clone();
                        move |this, on: &bool, _, cx| {
                            if *on {
                                this.system_power.editing_ac = true;
                            }
                            let patch = JsonValue::obj(vec![(
                                "profiles",
                                JsonValue::obj(vec![(
                                    id_s.as_str(),
                                    JsonValue::obj(vec![(
                                        "split_ac_dc",
                                        JsonValue::Bool(*on),
                                    )]),
                                )]),
                            )]);
                            this.system_power_patch(patch, cx);
                        }
                    })),
            );
        prof_card = prof_card.child(split_row);
        if split {
            let mut sub = div().flex().flex_row().items_center().gap_1().pt_1();
            for (label, is_ac) in [("On AC", true), ("On Battery", false)] {
                let selected = ac_sub == is_ac;
                let entity_cb = entity.clone();
                sub = sub.child(
                    div()
                        .id(if is_ac { "sp-sub-ac" } else { "sp-sub-bat" })
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded(px(8.0))
                        .bg(rgb(if selected {
                            t.primary_container
                        } else {
                            t.surface_container_high
                        }))
                        .border_1()
                        .border_color(rgb(if selected {
                            t.primary
                        } else {
                            t.outline_variant
                        }))
                        .text_size(px(12.0))
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(rgb(if selected {
                            t.on_primary_container
                        } else {
                            t.text_secondary
                        }))
                        .cursor_pointer()
                        .on_click(move |_, _, app| {
                            let _ = entity_cb.update(app, |this, cx| {
                                this.system_power.editing_ac = is_ac;
                                this.system_power.freq_draft_khz = None;
                                this.sliders_dirty = true;
                                cx.notify();
                            });
                        })
                        .child(label),
                );
            }
            prof_card = prof_card.child(sub);
        }
        if editing_id != s.active_profile_id {
            let act_entity = entity.clone();
            prof_card = prof_card.child(
                div().flex().flex_row().pt_2().child(ui::action_button(
                    "sp-activate",
                    format!("Activate {editing_name}"),
                    ui::ButtonVariant::Secondary,
                    busy,
                    &t,
                    move |_, _, app| {
                        let _ = act_entity.update(app, |this, cx| {
                            this.activate_system_power_profile(editing_id, cx)
                        });
                    },
                )),
            );
        }
        col = col.child(prof_card);

        // ── Card 1: CPU & Silicon (moved from the GPU page) ──
        let g = &self.gpu;
        let mut cpu = ui::card(&t).child(if g.cpu_dirty {
            ui::section_title_row(
                "CPU & SILICON",
                ui::status_pill("Unapplied", Tone::Warning, &t),
                &t,
            )
        } else {
            ui::section_title("CPU & SILICON", &t)
        });

        if g.cpu_supported {
            cpu = cpu.child(widgets::toggle_row(
                "cpu-enable-sw",
                "Custom Power Cap".to_string(),
                format!(
                    "Override firmware CPU power limits for {editing_name}."
                ),
                g.cpu_enabled,
                !g.cpu_busy,
                p,
                cx,
                |this, on| {
                    this.gpu.set_cpu_toggle("enabled", on);
                },
            ));
            if g.cpu_enabled && !g.cpu_advanced {
                cpu = cpu.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(t.text_primary))
                                        .child("Unified Power Limit"),
                                )
                                .child(ui::status_pill(
                                    format!("{} W", g.cpu_unified),
                                    Tone::Neutral,
                                    &t,
                                )),
                        )
                        .child(
                            Slider::new(&self.cpu_unified_slider).disabled(g.cpu_busy),
                        ),
                );
            }
            cpu = cpu.child(widgets::toggle_row(
                "cpu-adv-sw",
                "Advanced (STAPM / Slow PPT / Fast PPT)".to_string(),
                "Expose the full monotonic SMU power ladder (Fast >= Slow >= STAPM)."
                    .to_string(),
                g.cpu_advanced,
                g.cpu_enabled && !g.cpu_busy,
                p,
                cx,
                |this, on| {
                    this.gpu.set_cpu_toggle("advanced", on);
                },
            ));
            if g.cpu_enabled && g.cpu_advanced {
                let adv_row = |label: &'static str, value: i32, slider: &gpui::Entity<gpui_component::slider::SliderState>| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(t.text_secondary))
                                        .child(label),
                                )
                                .child(
                                    ui::mono()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(format!("{value} W")),
                                ),
                        )
                        .child(Slider::new(slider).disabled(!g.cpu_enabled || g.cpu_busy))
                };
                cpu = cpu.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p(px(12.0))
                        .rounded(px(10.0))
                        .bg(rgb(t.surface_container_high))
                        .border_1()
                        .border_color(rgb(t.outline_variant))
                        .child(adv_row("STAPM (Sustained)", g.cpu_stapm, &self.cpu_stapm_slider))
                        .child(adv_row("Slow PPT", g.cpu_slow, &self.cpu_slow_slider))
                        .child(adv_row("Fast PPT (Burst)", g.cpu_fast, &self.cpu_fast_slider)),
                );
            }
            if let Some(clamp_w) = g.cpu_usbc_clamp {
                cpu = cpu.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.tone(Tone::Warning).fg))
                        .child(format!(
                            "USB-C Power Budget active: CPU clamped to {clamp_w} W."
                        )),
                );
            }
            cpu = cpu.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(t.outline_variant))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.0))
                            .text_color(rgb(if g.cpu_err {
                                t.tone(Tone::Error).fg
                            } else {
                                t.text_secondary
                            }))
                            .child(g.cpu_msg.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(ui::action_button(
                                "cpu-apply-btn",
                                if g.cpu_busy { "Applying…" } else { "Apply" },
                                ui::ButtonVariant::Primary,
                                !g.cpu_dirty || g.cpu_busy,
                                &t,
                                cx.listener(|this, _ev, _window, cx| {
                                    this.apply_cpu_bg(cx);
                                }),
                            ))
                            .child(ui::action_button(
                                "cpu-discard-btn",
                                "Discard",
                                ui::ButtonVariant::Secondary,
                                !g.cpu_dirty || g.cpu_busy,
                                &t,
                                cx.listener(|this, _ev, window, cx| {
                                    this.gpu.discard_cpu();
                                    this.sync_gpu_sliders(window, cx);
                                    cx.notify();
                                }),
                            )),
                    ),
            );
        }

        if g.ecores_supported {
            let pref = g.cpu_ecores_pref.unwrap_or(g.ecores_manual);
            cpu = cpu.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(t.outline_variant))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(t.text_primary))
                                            .child("Prefer Efficiency Cores"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(rgb(t.text_secondary))
                                            .child(format!(
                                                "Restrict foreground workloads to efficiency cores under {editing_name}."
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(ui::status_pill(
                                        if pref { "Active" } else { "Default" },
                                        if pref { Tone::Accent } else { Tone::Neutral },
                                        &t,
                                    ))
                                    .child(
                                        Switch::new("sp-ecores-sw")
                                            .checked(pref)
                                            .disabled(g.cpu_busy)
                                            .on_click(cx.listener(
                                                |this, on: &bool, _window, cx| {
                                                    this.gpu.cpu_ecores_pref = Some(*on);
                                                    this.gpu.cpu_dirty = true;
                                                    this.gpu.cpu_msg =
                                                        "Unapplied CPU power changes. Apply or Discard to switch profiles."
                                                            .to_string();
                                                    cx.notify();
                                                },
                                            )),
                                    ),
                            ),
                    ),
            );
        }

        cpu = cpu.child(ui::divider(&t));

        // EPP / Governor (probed) + Boost + Max frequency cap.
        let epp_cur = s.knob_str(editing_id, ac_sub, "cpu_epp");
        cpu = cpu.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(tiny_label("Energy Performance Preference (EPP)", &t))
                .child(chips_row(
                    "sp-epp",
                    &options_with_current(s.available_epp.clone(), epp_cur.as_deref()),
                    epp_cur.as_deref().unwrap_or(""),
                    &t,
                    entity.clone(),
                    {
                        let pk = Arc::new(patch_knob.clone());
                        move |key: String| pk("cpu_epp", JsonValue::Str(key))
                    },
                )),
        );
        let gov_cur = s.knob_str(editing_id, ac_sub, "cpu_governor");
        cpu = cpu.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(tiny_label("CPU Governor", &t))
                .child(chips_row(
                    "sp-gov",
                    &options_with_current(s.available_governors.clone(), gov_cur.as_deref()),
                    gov_cur.as_deref().unwrap_or(""),
                    &t,
                    entity.clone(),
                    {
                        let pk = Arc::new(patch_knob.clone());
                        move |key: String| pk("cpu_governor", JsonValue::Str(key))
                    },
                )),
        );

        if s.boost_supported || s.available_governors.is_empty() {
            let boost_on = s.knob_bool(editing_id, ac_sub, "cpu_boost");
            cpu = cpu.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tiny_label("Turbo / Boost", &t))
                    .child(
                        Switch::new("sp-boost-sw")
                            .checked(boost_on)
                            .disabled(busy)
                            .on_click(cx.listener({
                                let pk = patch_knob.clone();
                                move |this, on: &bool, _, cx| {
                                    this.system_power_patch(
                                        pk("cpu_boost", JsonValue::Bool(*on)),
                                        cx,
                                    );
                                }
                            })),
                    ),
            );
        }

        // Max frequency cap: slider + Unlimited chip.
        let freq_draft = s.freq_draft_khz;
        let freq_stored = s.knob_json(editing_id, ac_sub, "cpu_max_freq_khz");
        let freq_label = if let Some(d) = freq_draft {
            format!("{:.1} GHz", d as f64 / 1_000_000.0)
        } else {
            match freq_stored {
                Some(JsonValue::Int(n)) if n > 0 => {
                    format!("{:.1} GHz", n as f64 / 1_000_000.0)
                }
                _ => "Unlimited".to_string(),
            }
        };
        let unlimited_active = freq_draft.is_none()
            && !matches!(freq_stored, Some(JsonValue::Int(n)) if n > 0);
        cpu = cpu.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(tiny_label("Max Frequency Cap", &t))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(ui::status_pill(freq_label, Tone::Neutral, &t))
                                .child(chips_row(
                                    "sp-freq-unlim",
                                    &[("unlimited".to_string(), "Unlimited".to_string())],
                                    if unlimited_active { "unlimited" } else { "" },
                                    &t,
                                    entity.clone(),
                                    {
                                        let pk = Arc::new(patch_knob.clone());
                                        move |_key: String| {
                                            pk("cpu_max_freq_khz", JsonValue::Null)
                                        }
                                    },
                                )),
                        ),
                )
                .child(Slider::new(&self.sp_freq_slider).disabled(busy)),
        );

        // Drift dots for the CPU knobs in this card.
        for knob_id in ["cpu_epp", "cpu_governor", "cpu_boost", "cpu_max_freq"] {
            if let Some(row) = s.knob(knob_id) {
                if row.needs_badge() {
                    cpu = cpu.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(dot(t.tone(row.tone()).fg))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_secondary))
                                    .child(format!(
                                        "{}: expected {} · observed {} — {}",
                                        row.label, row.desired, row.observed, row.state
                                    )),
                            ),
                    );
                }
            }
        }
        col = col.child(cpu);

        // ── Card 2: Display & Visual Power ──
        let mut disp = ui::card(&t).child(ui::section_title_row(
            "DISPLAY & VISUAL POWER",
            ui::status_pill(
                format!(
                    "{} · {}",
                    s.display_connector.clone().unwrap_or_else(|| "eDP".into()),
                    s.display_current_hz
                        .or(s.display_observed_hz)
                        .map(|v| format!("{v} Hz"))
                        .unwrap_or_else(|| "? Hz".into())
                ),
                Tone::Neutral,
                &t,
            ),
            &t,
        ));
        disp = disp.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .py(px(3.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .flex_1()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child("Per-profile refresh-rate switching"),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(rgb(t.text_secondary))
                                .child("Apply this profile's refresh rate to the internal panel on profile/power-source changes."),
                        ),
                )
                .child(
                    Switch::new("sp-display-sw")
                        .checked(s.display_enabled())
                        .disabled(busy)
                        .on_click(cx.listener(|this, on_v: &bool, _, cx| {
                            let patch = JsonValue::obj(vec![(
                                "display_refresh_enabled",
                                JsonValue::Bool(*on_v),
                            )]);
                            this.system_power_patch(patch, cx);
                        })),
                ),
        );
        let hz_owned: Vec<(String, String)> = {
            let mut v: Vec<(String, String)> = vec![("".to_string(), "Keep".to_string())];
            for hz in &s.display_available_hz {
                v.push((hz.to_string(), format!("{hz} Hz")));
            }
            v
        };
        let hz_cur = s.display_hz(editing_id, ac_sub);
        if s.display_available_hz.is_empty() {
            disp = disp.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(t.text_muted))
                    .child(if s.display_supported {
                        "Refresh rate probing unavailable on this compositor."
                    } else {
                        "No supported Wayland display backend (kscreen-doctor or Mutter DisplayConfig)."
                    }),
            );
            if let Some(err) = &s.display_error {
                disp = disp.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(t.warning.fg))
                        .child(err.clone()),
                );
            }
        } else {
            disp = disp.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tiny_label("Internal Refresh Rate (eDP)", &t))
                    .child(chips_row(
                        "sp-hz",
                        &hz_owned,
                        &hz_cur.map(|v| v.to_string()).unwrap_or_default(),
                        &t,
                        entity.clone(),
                        {
                            let pk = Arc::new(patch_knob.clone());
                            move |key: String| {
                                if key.is_empty() {
                                    pk("display_hz", JsonValue::Null)
                                } else {
                                    let n: i64 = key.parse().unwrap_or(0);
                                    pk("display_hz", JsonValue::Int(n))
                                }
                            }
                        },
                    )),
            );
        }
        if s.abm_supported {
            let abm_cur = s.knob_str(editing_id, ac_sub, "amdgpu_abm");
            let abm_opts: Vec<(String, String)> = vec![
                ("".to_string(), "Untouched".to_string()),
                ("0".to_string(), "Off (0)".to_string()),
                ("1".to_string(), "1".to_string()),
                ("2".to_string(), "2".to_string()),
                ("3".to_string(), "3".to_string()),
                ("4".to_string(), "4".to_string()),
            ];
            disp = disp.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tiny_label("AMDGPU Panel Power Savings (ABM)", &t))
                    .child(chips_row(
                        "sp-abm",
                        &abm_opts,
                        abm_cur.as_deref().unwrap_or(""),
                        &t,
                        entity.clone(),
                        {
                            let pk = Arc::new(patch_knob.clone());
                            move |key: String| {
                                if key.is_empty() {
                                    pk("amdgpu_abm", JsonValue::Null)
                                } else {
                                    let n: i64 = key.parse().unwrap_or(0);
                                    pk("amdgpu_abm", JsonValue::Int(n))
                                }
                            }
                        },
                    )),
            );
        }
        col = col.child(disp);

        // ── Card 3: Platform, Radio & I/O ──
        let mut plat = ui::card(&t)
            .child(ui::section_title("PLATFORM, RADIO & I/O", &t))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(t.text_muted))
                    .child(format!(
                        "Settings for {editing_name}{}. Hover a warning badge for drift details.",
                        if split {
                            if ac_sub { " on AC" } else { " on battery" }
                        } else {
                            ""
                        }
                    )),
            );

        let switch_defs: [(&str, &str, &str, bool); 5] = [
            (
                "wifi_ps",
                "Wi-Fi Power Save",
                "Let the Wi-Fi firmware sleep between beacons (off on AC profiles).",
                true,
            ),
            (
                "pci_runtime_pm",
                "PCI Runtime PM",
                "Allow PCIe devices to runtime-suspend (dGPU auto-excluded).",
                true,
            ),
            (
                "usb_autosuspend",
                "USB Autosuspend",
                "Allow USB devices to autosuspend (HID & Gigabyte RGB auto-excluded).",
                true,
            ),
            (
                "audio_ps",
                "Audio Power Save",
                "HD-audio codec power saving when idle.",
                true,
            ),
            (
                "kernel_vm",
                "Kernel VM & Watchdog Hygiene",
                "Battery writeback tuning; watchdog counter off.",
                true,
            ),
        ];
        for (idx, (knob_id, label, sub, _)) in switch_defs.iter().enumerate() {
            let on = s.knob_bool(editing_id, ac_sub, knob_id);
            let row = s.knob(knob_id).cloned();
            let hovered = s.hovered_knob == Some(idx);
            let mut row_div = div()
                .id(("sp-knob", idx))
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .py(px(3.0))
                .on_hover(cx.listener(move |this, h: &bool, _, cx| {
                    if *h {
                        if this.system_power.hovered_knob != Some(idx) {
                            this.system_power.hovered_knob = Some(idx);
                            cx.notify();
                        }
                    } else if this.system_power.hovered_knob == Some(idx) {
                        this.system_power.hovered_knob = None;
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .flex_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .when(row.is_some(), |el| {
                                    let r = row.as_ref().unwrap();
                                    el.child(dot(t.tone(r.tone()).fg))
                                })
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(t.text_primary))
                                        .child(label.to_string()),
                                )
                                .when(row.as_ref().is_some_and(|r| r.needs_badge()), |el| {
                                    let r = row.as_ref().unwrap();
                                    el.child(ui::status_pill(
                                        r.state.to_uppercase(),
                                        r.tone(),
                                        &t,
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(rgb(t.text_secondary))
                                .child(sub.to_string()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .when(row.is_some(), |el| {
                            let r = row.as_ref().unwrap();
                            el.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(format!("{} → {}", r.desired, r.observed)),
                            )
                        })
                        .child(
                            Switch::new(knob_sw_id(knob_id))
                                .checked(on)
                                .disabled(busy)
                                .on_click(cx.listener({
                                    let pk = patch_knob.clone();
                                    let key = knob_id.to_string();
                                    move |this, on_v: &bool, _, cx| {
                                        this.system_power_patch(
                                            pk(&key, JsonValue::Bool(*on_v)),
                                            cx,
                                        );
                                    }
                                })),
                        ),
                );
            if hovered {
                if let Some(r) = &row {
                    if r.needs_badge() {
                        row_div = row_div.child(gpui::deferred(
                            div()
                                .absolute()
                                .top(px(36.0))
                                .right(px(0.0))
                                .w(px(340.0))
                                .child(knob_overlay(r, &t)),
                        ));
                    }
                }
            }
            plat = plat.child(row_div);
        }

        // PCIe ASPM (probed tokens).
        {
            let aspm_cur = s.knob_str(editing_id, ac_sub, "pcie_aspm");
            let row = s.knob("pcie_aspm").cloned();
            let mut aspm_div = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .py(px(3.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .flex_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .when(row.is_some(), |el| {
                                    let r = row.as_ref().unwrap();
                                    el.child(dot(t.tone(r.tone()).fg))
                                })
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(t.text_primary))
                                        .child("PCIe ASPM Policy"),
                                )
                                .when(row.as_ref().is_some_and(|r| r.needs_badge()), |el| {
                                    let r = row.as_ref().unwrap();
                                    el.child(ui::status_pill(
                                        r.state.to_uppercase(),
                                        r.tone(),
                                        &t,
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(rgb(t.text_secondary))
                                .child("Link-state power management for PCIe devices."),
                        ),
                )
                .child(chips_row(
                    "sp-aspm",
                    &options_with_current(s.available_aspm.clone(), aspm_cur.as_deref()),
                    aspm_cur.as_deref().unwrap_or(""),
                    &t,
                    entity.clone(),
                    {
                        let pk = Arc::new(patch_knob.clone());
                        move |key: String| pk("pcie_aspm", JsonValue::Str(key))
                    },
                ));
            if let Some(r) = &row {
                if r.needs_badge() {
                    aspm_div = aspm_div.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(t.text_muted))
                            .child(format!(
                                "expected {} · observed {} · {}",
                                r.desired, r.observed, r.suspected_actor
                            )),
                    );
                }
            }
            plat = plat.child(aspm_div);
        }
        col = col.child(plat);

        // ── Card 4: Global exclusions & deep-idle health ──
        let mut glob = ui::card(&t).child(ui::section_title_row(
            "HARDWARE EXCLUSIONS & DEEP-IDLE",
            ui::status_pill(
                if s.s0ix_supported { "S0ix capable" } else { "S0ix unavailable" },
                if s.s0ix_supported { Tone::Success } else { Tone::Neutral },
                &t,
            ),
            &t,
        ));

        glob = glob.child(tiny_label("USB KEEP-AWAKE (AUTOSUSPEND DENYLIST)", &t));
        if s.usb_devices.is_empty() {
            glob = glob.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(t.text_muted))
                    .child("No eligible USB devices detected (HID, hubs and Gigabyte RGB controllers are always excluded)."),
            );
        }
        for dev in &s.usb_devices {
            let excluded = dev.excluded;
            let vid_pid = dev.vid_pid.clone();
            glob = glob.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .py(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(rgb(t.text_primary))
                                    .child(format!("{} — {}", dev.name, dev.vid_pid)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(format!(
                                        "{} · power/control: {}",
                                        dev.device,
                                        if dev.power_control.is_empty() {
                                            "?"
                                        } else {
                                            dev.power_control.as_str()
                                        }
                                    )),
                            ),
                    )
                    .child(
                        Switch::new(SharedString::from(format!("sp-usb-{}", dev.vid_pid)))
                            .checked(excluded)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, on_v: &bool, _, cx| {
                                this.set_usb_excluded(&vid_pid, *on_v, cx);
                            })),
                    ),
            );
        }
        // Manual VID:PID + current deny list.
        {
            let add_entity = entity.clone();
            let excludes = s.usb_exclude_list();
            let mut manual = div()
                .flex()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap_2()
                .pt_2()
                .child(div().w(px(160.0)).child(Input::new(&self.sp_vidpid_input)))
                .child(ui::action_button(
                    "sp-usb-add",
                    "Keep Awake",
                    ui::ButtonVariant::Secondary,
                    busy,
                    &t,
                    move |_, _, app| {
                        let _ = add_entity.update(app, |this, cx| {
                            let raw = this
                                .sp_vidpid_input
                                .read_with(cx, |inp, _| inp.value().to_string());
                            this.add_system_power_usb_exclude(raw, cx);
                        });
                    },
                ));
            if !excludes.is_empty() {
                manual = manual.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_muted))
                        .child(format!("Keep-awake: {}", excludes.join(", "))),
                );
            }
            glob = glob.child(manual);
        }

        glob = glob.child(ui::divider(&t));
        for (label, value) in [
            ("s2idle sleep", if s.s2idle_available { "available".to_string() } else { "unavailable".to_string() }),
            ("Last hardware sleep", s.last_sleep_ms.map(|ms| format!("{ms} ms")).unwrap_or_else(|| "unavailable".into())),
            ("Deepest C-state", s.deepest_cstate.clone().unwrap_or_else(|| "unavailable".into())),
            ("Package C-state", s.pc_cstate_pct.map(|pct| format!("{pct:.0}%")).unwrap_or_else(|| "unavailable".into())),
            ("Devices blocking suspend", s.stuck_devices.len().to_string()),
        ] {
            glob = glob.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tiny_label(label, &t))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(t.text_primary))
                            .child(value),
                    ),
            );
        }
        if !s.stuck_devices.is_empty() {
            glob = glob.child(ui::banner(
                "Runtime-PM blockers on battery",
                s.stuck_devices.join(", "),
                Tone::Warning,
                &t,
            ));
        } else {
            glob = glob.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(t.text_muted))
                    .child("No PCI/USB device is blocking runtime suspend."),
            );
        }
        col = col.child(glob);

        self.page_scrolls[1].wrap("system-power-scroll", col)
    }
}

fn knob_sw_id(knob_id: &str) -> &'static str {
    match knob_id {
        "wifi_ps" => "sp-wifi-sw",
        "pci_runtime_pm" => "sp-pci-sw",
        "usb_autosuspend" => "sp-usb-sw",
        "audio_ps" => "sp-audio-sw",
        "kernel_vm" => "sp-kvm-sw",
        _ => "sp-knob-sw",
    }
}
