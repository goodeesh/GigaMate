//! CPU & GPU page (`src/gigamate/ui/pages/gpu_page.py`).
//!
//! Load order mirrors Qt `__init__` + `reload_from_config`: forced
//! `capabilities.get` (15 s TTL cache), `snapshot()` (5 s), then
//! `repair.acpi_pg00_status` for the warning banner. All mutating RPCs
//! (`cpu_power.*`, `gpu.gate.*`, `gpu.tune.*`, `usbc.apply`) run off the UI
//! thread via `jobs::run_background`.

use std::time::{Duration, Instant};

use gpui::{div, prelude::*, px, rgb, Context, FontWeight, Window};
use gpui_component::slider::Slider;
use gpui_component::switch::Switch;
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::jobs::run_background;
use crate::theme::Tone;
use crate::ui::{self, ButtonVariant};
use crate::widgets;
use crate::CenterApp;

// Bounds from constants.py.
const DGPU_MAX_OFFSET_MHZ: i32 = 255;
const DGPU_MAX_CLOCK_SPAN: i32 = 800;
const DGPU_MEM_OFFSET_MIN: i32 = -1000;
const DGPU_MEM_OFFSET_MAX: i32 = 2000;
const USBC_MIN_PD: i32 = 90;
const USBC_MIN_CPU: i32 = 15;
const USBC_MAX_CTGP_OFF: i32 = 10;
const USBC_MIN_BUF: i32 = 15;
const USBC_MAX_BUF: i32 = 25;
const USBC_DEFAULT_BUF: i32 = 25;
const USBC_MIN_BUF_W: i32 = 15;

const GATE_MODE_OPTIONS: [(&str, &str); 2] = [
    ("optimus", "dGPU On · Optimus"),
    ("eco", "dGPU Off · Battery Only (~0 W)"),
];

fn num(v: &JsonValue) -> Option<f64> {
    match v {
        JsonValue::Int(n) => Some(*n as f64),
        JsonValue::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

/// USB-C PD envelope, cf. `compute_usbc_budget_envelope` (pure port).
#[derive(Clone, Default)]
pub struct UsbcEnv {
    pub supported: bool,
    pub detected_w: Option<i32>,
    pub buffer_w: i32,
    pub silicon_w: i32,
    pub gpu_min: i32,
    pub gpu_max: i32,
    pub buffer_pct: i32,
}

fn usbc_envelope(
    detected: Option<i32>,
    default_tgp: Option<i32>,
    max_constraint: Option<i32>,
    has_ctgp: bool,
    has_cpu_ppt: bool,
    has_dyn_boost: bool,
    buffer_pct: i32,
) -> UsbcEnv {
    let pct = buffer_pct.clamp(USBC_MIN_BUF, USBC_MAX_BUF);
    let base = UsbcEnv {
        buffer_pct: pct,
        ..Default::default()
    };
    let Some(dw) = detected else {
        return UsbcEnv {
            gpu_min: default_tgp.unwrap_or(0),
            gpu_max: default_tgp.unwrap_or(0),
            ..base
        };
    };
    if dw < USBC_MIN_PD {
        let buf = if dw > USBC_MIN_BUF_W {
            ((dw as f64 * pct as f64 / 100.0).round() as i32).max(USBC_MIN_BUF_W)
        } else {
            0
        };
        let tgp = default_tgp.unwrap_or(0);
        return UsbcEnv {
            detected_w: Some(dw),
            buffer_w: buf,
            silicon_w: (dw - buf).max(0),
            gpu_min: tgp,
            gpu_max: tgp,
            ..base
        };
    }
    let buffer_w = ((dw as f64 * pct as f64 / 100.0).round() as i32).max(USBC_MIN_BUF_W);
    let silicon_w = (dw - buffer_w).max(0);
    let Some(tgp) = default_tgp else {
        return UsbcEnv {
            detected_w: Some(dw),
            buffer_w,
            silicon_w,
            ..base
        };
    };
    let max_safe = silicon_w - USBC_MIN_CPU;
    if tgp > max_safe {
        return UsbcEnv {
            detected_w: Some(dw),
            buffer_w,
            silicon_w,
            gpu_min: tgp,
            gpu_max: tgp,
            ..base
        };
    }
    let ctgp_span = if has_ctgp { USBC_MAX_CTGP_OFF } else { 0 };
    let vbios_cap = max_constraint.unwrap_or(tgp + ctgp_span);
    let gpu_max = tgp.max((tgp + ctgp_span).min(vbios_cap).min(max_safe));
    let _ = (has_cpu_ppt, has_dyn_boost);
    UsbcEnv {
        supported: true,
        detected_w: Some(dw),
        buffer_w,
        silicon_w,
        gpu_min: tgp,
        gpu_max,
        ..base
    }
}

fn clamp_usbc_split(desired: i32, env: &UsbcEnv) -> (i32, i32) {
    let gpu = desired.clamp(env.gpu_min, env.gpu_max.max(env.gpu_min));
    (gpu, (env.silicon_w - gpu).max(USBC_MIN_CPU))
}

pub struct GpuState {
    pub config: JsonValue,
    pub present: bool,
    pub vendor_nvidia: bool,
    pub gated: bool,
    pub awake: bool,
    pub wedged: bool,
    pub transitioning: bool,
    pub ac_online: bool,
    pub bdf: String,
    pub holders: Vec<String>,
    pub hw: JsonValue,
    pub tuning: JsonValue,
    pub ceiling: i32,
    pub norm_min: i32,
    pub norm_max: i32,
    // CPU power card
    pub cpu_supported: bool,
    pub ecores_supported: bool,
    pub snap_hybrid: bool,
    pub cpu_profiles: Vec<(i64, String)>,
    pub cpu_pid: i64,
    pub cpu_enabled: bool,
    pub cpu_advanced: bool,
    pub cpu_unified: i32,
    pub cpu_stapm: i32,
    pub cpu_slow: i32,
    pub cpu_fast: i32,
    pub cpu_dirty: bool,
    pub cpu_busy: bool,
    pub cpu_msg: String,
    pub cpu_err: bool,
    pub cpu_usbc_clamp: Option<i32>,
    pub snap_ecores_preferred: Option<bool>,
    pub ecores_manual: bool,
    // Gate card
    pub gate_supported: bool,
    pub gate_mode: String,
    pub gate_busy: bool,
    pub gate_status: String,
    pub gate_armed: bool,
    pub confirm_armed: bool,
    pub acpi_warn: bool,
    // USB-C card
    pub usbc_visible: bool,
    pub usbc_on: bool,
    pub usbc_env: UsbcEnv,
    pub usbc_split: i32,
    pub usbc_buf: i32,
    pub usbc_charger: String,
    pub usbc_mode_label: String,
    pub usbc_armed: bool,
    // Tuning cards
    pub uv: i32,
    pub max_cap: i32,
    pub max_enabled: bool,
    pub mem: i32,
    pub uv_status: String,
    pub max_status: String,
    pub mem_status: String,
    pub mem_supported: bool,
    pub tuning_busy: bool,
    pub apply_hint: String,
    pub load_error: Option<String>,
    caps: JsonValue,
    caps_at: Option<Instant>,
}

impl GpuState {
    pub(crate) fn blank() -> Self {
        Self {
            config: JsonValue::Object(vec![]),
            present: false,
            vendor_nvidia: false,
            gated: false,
            awake: false,
            wedged: false,
            transitioning: false,
            ac_online: true,
            bdf: String::new(),
            holders: Vec::new(),
            hw: JsonValue::Object(vec![]),
            tuning: JsonValue::Object(vec![]),
            ceiling: 3000,
            norm_min: 2200,
            norm_max: 3000,
            cpu_supported: false,
            ecores_supported: false,
            snap_hybrid: false,
            cpu_profiles: vec![
                (0, "Quiet".into()),
                (1, "Balanced".into()),
                (2, "Performance".into()),
                (3, "Gaming".into()),
            ],
            cpu_pid: 1,
            cpu_enabled: false,
            cpu_advanced: false,
            cpu_unified: 45,
            cpu_stapm: 45,
            cpu_slow: 45,
            cpu_fast: 45,
            cpu_dirty: false,
            cpu_busy: false,
            cpu_msg: "Changes apply only when you press Apply.".to_string(),
            cpu_err: false,
            cpu_usbc_clamp: None,
            snap_ecores_preferred: None,
            ecores_manual: false,
            gate_supported: false,
            gate_mode: "optimus".to_string(),
            gate_busy: false,
            gate_status: String::new(),
            gate_armed: false,
            confirm_armed: false,
            acpi_warn: false,
            usbc_visible: false,
            usbc_on: false,
            usbc_env: UsbcEnv::default(),
            usbc_split: 0,
            usbc_buf: USBC_DEFAULT_BUF,
            usbc_charger: String::new(),
            usbc_mode_label: "Standby".to_string(),
            usbc_armed: false,
            uv: 0,
            max_cap: 3000,
            max_enabled: false,
            mem: 0,
            uv_status: "Off (stock)".to_string(),
            max_status: "Off (unlocked)".to_string(),
            mem_status: "Off (stock)".to_string(),
            mem_supported: false,
            tuning_busy: false,
            apply_hint: "Sliders match the saved settings.".to_string(),
            load_error: None,
            caps: JsonValue::Object(vec![]),
            caps_at: None,
        }
    }

    pub fn load() -> Self {
        let mut s = Self::blank();
        s.caps_fetch(true);
        s.refresh(true);
        s.refresh_acpi_warn();
        s
    }

    fn caps_fetch(&mut self, force: bool) {
        let stale = self
            .caps_at
            .map(|t| t.elapsed() > Duration::from_secs(15))
            .unwrap_or(true);
        if !force && !stale {
            return;
        }
        if let Ok(c) = ipc::rpc("capabilities.get", Duration::from_secs(5), &[]) {
            if c.get_bool("ok") == Some(true) {
                self.caps = c;
                self.caps_at = Some(Instant::now());
            }
        }
    }

    pub fn patch_local(&mut self, patch: &[(String, JsonValue)]) {
        if let JsonValue::Object(pairs) = &mut self.config {
            for (k, v) in patch {
                pairs.retain(|(ek, _)| ek != k);
                pairs.push((k.clone(), v.clone()));
            }
        }
    }

    pub fn cpu_bounds(&self) -> (i32, i32) {
        (
            self.caps.get_i64("cpu_ppt_min_w").unwrap_or(5) as i32,
            self.caps.get_i64("cpu_ppt_max_w").unwrap_or(80) as i32,
        )
    }

    /// Cf. `_refresh` / `_read_published` (snapshot + derived state).
    pub fn refresh(&mut self, recheck_gate: bool) {
        let snap = match ipc::rpc("snapshot", Duration::from_secs(5), &[]) {
            Ok(v) if v.get_bool("ok") == Some(true) => v,
            Ok(v) => {
                self.load_error = Some(format!(
                    "snapshot: {}",
                    v.get_str("error").unwrap_or("unknown error")
                ));
                return;
            }
            Err(e) => {
                self.load_error = Some(format!("snapshot: {e}"));
                return;
            }
        };
        self.caps_fetch(false);
        if recheck_gate {
            self.gate_supported = self.caps.get_bool("dgpu_gate_supported").unwrap_or(false);
        }
        self.apply_snapshot(&snap);
    }

    /// Apply a live daemon snapshot without blocking RPCs.
    /// Returns `true` if slider-backed values changed so slider widgets can resync.
    pub fn apply_snapshot(&mut self, snap: &JsonValue) -> bool {
        if snap.get_bool("transition_running") == Some(true) {
            self.transitioning = true;
            return false;
        }
        let was_transitioning = self.transitioning;
        self.transitioning = false;
        if was_transitioning {
            self.gate_busy = false;
            self.gate_status.clear();
        }
        self.load_error = None;

        let tuning_dirty = !self.staged_list().is_empty();
        let prev_sliders = (
            self.cpu_unified,
            self.cpu_stapm,
            self.cpu_slow,
            self.cpu_fast,
            self.usbc_split,
            self.usbc_buf,
            self.uv,
            self.max_cap,
            self.mem,
            self.norm_min,
            self.norm_max,
        );

        if let Some(cfg) = snap.get("config") {
            self.config = cfg.clone();
        }
        let dgpu = snap
            .get("dgpu")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));

        // Wire snap_hybrid from snapshot.cpu_power or snapshot.capabilities.
        let cpu_power = snap
            .get("cpu_power")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        self.snap_hybrid = cpu_power
            .get_bool("hybrid_cpu_supported")
            .or_else(|| cpu_power.get_bool("ecores_supported"))
            .or_else(|| {
                snap.get("capabilities")
                    .and_then(|c| c.get_bool("hybrid_cpu_supported"))
            })
            .unwrap_or(false);
        self.cpu_usbc_clamp = cpu_power.get_i64("usbc_clamp_w").map(|v| v as i32);
        self.snap_ecores_preferred = cpu_power.get_bool("ecores_preferred");

        self.present = dgpu.get_bool("present").unwrap_or(false)
            || self.caps.get_bool("has_dgpu").unwrap_or(false);
        let vendor = self
            .caps
            .get_str("gpu_vendor")
            .map(|s| s.to_lowercase())
            .unwrap_or_default();
        self.vendor_nvidia = vendor == "nvidia" || (self.present && vendor.is_empty());
        self.gated = dgpu.get_bool("gated").unwrap_or(false);
        let runtime = dgpu.get_str("runtime_status").unwrap_or("").to_lowercase();
        self.awake = runtime == "active";
        let policy = dgpu
            .get("policy")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        self.wedged = policy.get_str("last_reason") == Some("gpu_wedged");
        self.bdf = dgpu.get_str("bdf").unwrap_or("").to_string();
        self.tuning = dgpu
            .get("tuning")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        self.hw = self.tuning.clone();
        self.ac_online = snap
            .get("battery")
            .and_then(|b| b.get_bool("ac_online"))
            .unwrap_or(true);
        self.holders = match policy.get("holders") {
            Some(JsonValue::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    JsonValue::Str(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        if !self.awake || !self.vendor_nvidia {
            self.holders.clear();
        }

        // Ceilings, cf. `_recompute_normal_max`.
        let ceil = self
            .hw
            .get_i64("gpu_max_clock_mhz")
            .or_else(|| self.hw.get_i64("max_clock_mhz"))
            .unwrap_or(0)
            .max(0);
        if ceil > 0 {
            self.ceiling = self.ceiling.max(ceil as i32);
        }
        if self.ceiling <= 0 {
            self.ceiling = 3000;
        }
        self.norm_max = self.ceiling;
        self.norm_min = (self.ceiling - DGPU_MAX_CLOCK_SPAN).max(300);

        self.gate_mode = self
            .config
            .get_str("dgpu_power_mode")
            .unwrap_or("optimus")
            .to_lowercase();

        self.sync_cpu_card();
        self.sync_usbc(snap);
        self.sync_tuning(tuning_dirty);
        if self.gate_busy {
            self.gate_status = format!("Switching dGPU power mode to {}…", self.gate_mode);
        }

        let new_sliders = (
            self.cpu_unified,
            self.cpu_stapm,
            self.cpu_slow,
            self.cpu_fast,
            self.usbc_split,
            self.usbc_buf,
            self.uv,
            self.max_cap,
            self.mem,
            self.norm_min,
            self.norm_max,
        );
        new_sliders != prev_sliders
    }

    fn refresh_acpi_warn(&mut self) {
        self.acpi_warn = ipc::repair_acpi_pg00_status()
            .map(|v| {
                v.get_bool("affected").unwrap_or(false)
                    && !v.get_bool("patched").unwrap_or(false)
                    && !v.get_bool("staged_this_boot").unwrap_or(false)
            })
            .unwrap_or(false);
    }

    // ── CPU power card ──

    fn cpu_profile_list(&mut self) {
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
        let mut list: Vec<(i64, String)> = Vec::new();
        if let Some(items) = self.caps.get_array("acpi_profiles") {
            for e in items {
                if let Some(pid) = e.get_i64("id") {
                    list.push((
                        pid,
                        e.get_str("name")
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| format!("Profile {pid}")),
                    ));
                }
            }
        }
        if list.is_empty() {
            list = vec![
                (0, "Quiet".into()),
                (1, "Balanced".into()),
                (2, "Performance".into()),
                (3, "Gaming".into()),
            ];
        }
        let filtered: Vec<(i64, String)> = list
            .into_iter()
            .filter(|(p, _)| !disabled.contains(p))
            .collect();
        self.cpu_profiles = if filtered.is_empty() {
            vec![(1, "Balanced".into())]
        } else {
            filtered
        };
        if !self.cpu_profiles.iter().any(|(p, _)| *p == self.cpu_pid) {
            self.cpu_pid = self.cpu_profiles[0].0;
        }
    }

    fn cpu_settings_for(&self, pid: i64) -> (bool, bool, i32, i32, i32, i32) {
        let entry = match self
            .config
            .get("cpu_power_profiles")
            .or_else(|| self.config.get("cpu_ppt_profiles"))
        {
            Some(JsonValue::Object(pairs)) => pairs
                .iter()
                .find(|(k, _)| k == &pid.to_string())
                .map(|(_, v)| v),
            _ => None,
        };
        let get_i = |k: &str, d: i32| match entry {
            Some(JsonValue::Object(pairs)) => pairs
                .iter()
                .find(|(ek, _)| ek == k)
                .and_then(|(_, v)| match v {
                    JsonValue::Int(n) => Some(*n as i32),
                    _ => None,
                })
                .unwrap_or(d),
            _ => d,
        };
        let get_b = |k: &str, d: bool| match entry {
            Some(JsonValue::Object(pairs)) => pairs
                .iter()
                .find(|(ek, _)| ek == k)
                .and_then(|(_, v)| match v {
                    JsonValue::Bool(b) => Some(*b),
                    _ => None,
                })
                .unwrap_or(d),
            _ => d,
        };
        (
            get_b("enabled", false),
            get_b("advanced", false),
            get_i("unified_w", 45),
            get_i("stapm_w", 45),
            get_i("slow_ppt_w", 45),
            get_i("fast_ppt_w", 45),
        )
    }

    fn sync_cpu_card(&mut self) {
        let ppt_ok = self.caps.get_bool("cpu_ppt_supported").unwrap_or(false);
        self.cpu_supported = ppt_ok;
        self.ecores_supported =
            self.caps.get_bool("hybrid_cpu_supported").unwrap_or(false) || self.snap_hybrid;
        self.cpu_profile_list();
        let active = self.config.get_i64("acpi_profile").unwrap_or(1);
        if self.cpu_profiles.iter().any(|(p, _)| *p == active) {
            self.cpu_pid = active;
        }
        let (en, adv, uni, stapm, slow, fast) = self.cpu_settings_for(self.cpu_pid);
        let (min_w, max_w) = self.cpu_bounds();
        let clamp = |v: i32| v.clamp(min_w, max_w);
        if !self.cpu_dirty {
            self.cpu_enabled = en;
            self.cpu_advanced = adv;
            self.cpu_unified = clamp(uni);
            self.cpu_stapm = clamp(stapm);
            self.cpu_slow = clamp(slow);
            self.cpu_fast = clamp(fast);
            self.cpu_msg = "Changes apply only when you press Apply.".to_string();
            self.cpu_err = false;
        }
        self.ecores_manual = self
            .snap_ecores_preferred
            .or_else(|| self.config.get_bool("prefer_ecores_manual"))
            .unwrap_or(false);
    }

    pub fn set_cpu_pid(&mut self, pid: i64) {
        if self.cpu_profiles.iter().any(|(p, _)| *p == pid) && !self.cpu_dirty {
            self.cpu_pid = pid;
            self.sync_cpu_card();
        }
    }

    pub fn set_cpu_value(&mut self, field: &str, val: i32) {
        let (min_w, max_w) = self.cpu_bounds();
        let v = val.clamp(min_w, max_w);
        match field {
            "unified" => {
                self.cpu_unified = v;
                if !self.cpu_advanced {
                    self.cpu_stapm = v;
                    self.cpu_slow = v;
                    self.cpu_fast = v;
                }
            }
            "stapm" => {
                self.cpu_stapm = v;
                self.cpu_slow = self.cpu_slow.max(self.cpu_stapm);
                self.cpu_fast = self.cpu_fast.max(self.cpu_slow);
            }
            "slow" => {
                self.cpu_slow = v.max(self.cpu_stapm);
                self.cpu_fast = self.cpu_fast.max(self.cpu_slow);
            }
            "fast" => {
                self.cpu_fast = v.max(self.cpu_slow);
            }
            _ => return,
        }
        self.cpu_dirty = true;
        self.cpu_msg =
            "Unapplied CPU power changes. Apply or Discard to switch profiles.".to_string();
    }

    pub fn set_cpu_toggle(&mut self, key: &str, on: bool) {
        match key {
            "enabled" => self.cpu_enabled = on,
            "advanced" => self.cpu_advanced = on,
            _ => return,
        }
        self.cpu_dirty = true;
        self.cpu_msg =
            "Unapplied CPU power changes. Apply or Discard to switch profiles.".to_string();
    }

    pub fn discard_cpu(&mut self) {
        self.cpu_dirty = false;
        self.sync_cpu_card();
    }

    // ── Power gate card ──

    /// Cf. `_on_gate_mode_clicked` up to the worker spawn. Returns the
    /// `(mode, gated_now, accept_disclaimer)` to run in the background, if any.
    pub fn prepare_gate_mode(&mut self, mode: &str) -> Option<(String, bool, bool)> {
        if self.gate_busy || !self.gate_supported {
            return None;
        }
        if mode == "eco" && self.ac_online {
            self.gate_status = "ECO needs battery power — unplug AC first.".to_string();
            return None;
        }
        let current = self.gate_mode.clone();
        if mode == current {
            self.gate_status = format!("Already in {mode} mode.");
            return None;
        }
        let mut accept_disclaimer = false;
        if (mode == "eco" || mode == "auto")
            && !self
                .config
                .get_bool("dgpu_gate_disclaimer_accepted")
                .unwrap_or(false)
        {
            if !self.gate_armed {
                self.gate_armed = true;
                self.gate_status =
                    "Hardware rail gating is firmware-dependent. Click again to accept and continue."
                        .to_string();
                return None;
            }
            accept_disclaimer = true;
            self.patch_local(&[(
                "dgpu_gate_disclaimer_accepted".to_string(),
                JsonValue::Bool(true),
            )]);
        }
        self.gate_armed = false;
        if mode == "auto" && !self.ac_online && !self.confirm_armed {
            self.confirm_armed = true;
            self.gate_status =
                "Auto on battery cuts the rail now. Click again to confirm.".to_string();
            return None;
        }
        self.confirm_armed = false;
        self.gate_busy = true;
        self.gate_status = format!("Switching dGPU power mode to {mode}…");
        Some((mode.to_string(), self.gated, accept_disclaimer))
    }

    // ── USB-C card ──

    fn sync_usbc(&mut self, snap: &JsonValue) {
        let st = snap
            .get("usbc")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        let has_nvidia = self.present && self.vendor_nvidia;
        self.usbc_visible = has_nvidia;
        if !has_nvidia {
            return;
        }
        let tgp = st.get_i64("default_tgp_w").map(|v| v as i32);
        let maxc = st.get_i64("max_constraint_w").map(|v| v as i32);
        let has_ctgp = st
            .get_bool("has_ctgp_ctrl")
            .unwrap_or_else(|| self.caps.get_bool("has_ctgp_ctrl").unwrap_or(false));
        let has_cpu = st.get_bool("has_cpu_ppt_ctrl").unwrap_or(false);
        let has_dyn = st.get_bool("has_dyn_boost_ctrl").unwrap_or(false);
        let ps = snap
            .get("power_source")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        let src_kind = st
            .get_str("power_source")
            .or_else(|| ps.get_str("kind"))
            .unwrap_or("barrel_ac")
            .to_string();
        let mut detected: Option<i32> = st.get_i64("detected_wattage_w").map(|v| v as i32);
        if detected.is_none() {
            if let Some(w) = ps.get("watts").and_then(num) {
                if w > 0.0 {
                    detected = Some(w as i32);
                }
            }
        }
        let is_pd = src_kind == "usbc_pd";
        self.usbc_charger = if is_pd {
            match detected {
                Some(w) if w >= USBC_MIN_PD => format!("{w} W USB-C PD"),
                Some(w) => format!("{w} W USB-C PD (<{USBC_MIN_PD} W)"),
                None => "USB-C PD (unknown W)".to_string(),
            }
        } else if src_kind == "barrel_ac" {
            "Barrel AC".to_string()
        } else {
            "Battery".to_string()
        };
        let calc = if is_pd { detected } else { Some(100) };
        let buf = self
            .config
            .get_i64("usbc_buffer_pct")
            .unwrap_or(USBC_DEFAULT_BUF as i64)
            .clamp(USBC_MIN_BUF as i64, USBC_MAX_BUF as i64) as i32;
        let env = usbc_envelope(calc, tgp, maxc, has_ctgp, has_cpu, has_dyn, buf);
        self.usbc_env = env.clone();
        self.usbc_buf = buf;
        let saved_gpu = self
            .config
            .get_i64("usbc_gpu_budget_w")
            .unwrap_or(env.gpu_min as i64) as i32;
        let (gpu_w, _) = clamp_usbc_split(saved_gpu, &env);
        self.usbc_split = if env.supported { gpu_w } else { env.gpu_min };
        self.usbc_on = self
            .config
            .get_bool("usbc_power_budget_enabled")
            .unwrap_or(false);
        self.usbc_mode_label = if !self.usbc_on {
            "Disabled".to_string()
        } else if is_pd && env.supported {
            "Active (USB-C PD)".to_string()
        } else {
            "Standby (Barrel/Battery)".to_string()
        };
    }

    pub fn usbc_split_to_slider_pct(&self) -> f32 {
        let lo = self.usbc_env.gpu_min;
        let hi = self.usbc_env.gpu_max.max(lo);
        if hi <= lo {
            return 0.0;
        }
        (((self.usbc_split - lo) as f32 / (hi - lo) as f32) * 100.0).clamp(0.0, 100.0)
    }

    pub fn usbc_slider_pct_to_watts(&self, pct: f32) -> i32 {
        let lo = self.usbc_env.gpu_min;
        let hi = self.usbc_env.gpu_max.max(lo);
        if hi <= lo {
            return lo;
        }
        let t = (pct / 100.0).clamp(0.0, 1.0);
        (lo as f32 + t * (hi - lo) as f32).round() as i32
    }

    pub fn set_usbc_split_preview(&mut self, val: i32) {
        let lo = self.usbc_env.gpu_min;
        let hi = self.usbc_env.gpu_max.max(lo);
        self.usbc_split = val.clamp(lo, hi);
    }

    pub fn set_usbc_buf_preview(&mut self, val: i32) {
        self.usbc_buf = val.clamp(USBC_MIN_BUF, USBC_MAX_BUF);
        let env = usbc_envelope(
            self.usbc_env.detected_w,
            (self.usbc_env.supported || self.usbc_env.gpu_min > 0).then_some(self.usbc_env.gpu_min),
            None,
            true,
            true,
            true,
            self.usbc_buf,
        );
        self.usbc_env.buffer_w = env.buffer_w;
        self.usbc_env.buffer_pct = self.usbc_buf;
        self.usbc_env.silicon_w = env.silicon_w;
        self.usbc_env.gpu_max = env.gpu_max;
        let lo = self.usbc_env.gpu_min;
        let hi = self.usbc_env.gpu_max.max(lo);
        self.usbc_split = self.usbc_split.clamp(lo, hi);
    }

    // ── Tuning cards ──

    fn tuning_cfg(&self, key: &str, en_key: &str) -> (bool, i32) {
        (
            self.config.get_bool(en_key).unwrap_or(false),
            self.config.get_i64(key).unwrap_or(0) as i32,
        )
    }

    fn hw_i64(&self, key: &str) -> Option<i64> {
        self.hw.get_i64(key)
    }

    fn tuning_auto(&self) -> bool {
        self.config
            .get_bool("dgpu_undervolt_auto")
            .unwrap_or_else(|| self.hw.get_bool("auto").unwrap_or(true))
    }

    fn sync_tuning(&mut self, preserve_staged: bool) {
        let gated = self.gated;
        let auto = self.tuning_auto();
        let (en, off) = self.tuning_cfg("dgpu_undervolt_offset_mhz", "dgpu_undervolt_enabled");
        if !preserve_staged {
            self.uv = if en {
                off.clamp(0, DGPU_MAX_OFFSET_MHZ)
            } else {
                0
            };
        }
        let hw_off = self.hw_i64("offset_mhz");
        let idle_cleared = self.hw.get_bool("idle_cleared").unwrap_or(false);
        self.uv_status = if gated {
            if en && off > 0 {
                if auto {
                    format!("Saved: +{off} MHz — auto-reapplies when dGPU powers on")
                } else {
                    format!("Saved: +{off} MHz (auto-apply off)")
                }
            } else {
                "Off (stock)".to_string()
            }
        } else if en && off > 0 && hw_off == Some(off as i64) {
            format!("Applied: +{off} MHz")
        } else if en && off > 0 && !self.awake {
            format!("Configured: +{off} MHz — applies when the dGPU wakes")
        } else if en && off > 0 && idle_cleared {
            format!("Configured: +{off} MHz — paused while idle (re-applies under load)")
        } else if en && off > 0 && !auto {
            format!("Configured: +{off} MHz — pending (auto-apply off)")
        } else if en && off > 0 {
            format!("Configured: +{off} MHz — pending apply")
        } else if !matches!(hw_off, None | Some(0)) {
            format!(
                "Stock requested; hardware still at +{} MHz",
                hw_off.unwrap_or(0)
            )
        } else {
            "Off (stock)".to_string()
        };

        let (men, want) = self.tuning_cfg("dgpu_max_clock_mhz", "dgpu_max_clock_enabled");
        let applied_max = self.hw_i64("applied_max").unwrap_or(0);
        if !preserve_staged {
            if men && want > 0 {
                self.max_cap = want.clamp(self.norm_min.min(want), self.norm_max.max(want));
            } else {
                self.max_cap = self.norm_max;
            }
            self.max_enabled = men && want > 0;
        }
        self.max_status = if gated {
            if men && want > 0 {
                if auto {
                    format!("Saved: cap {want} MHz — auto-reapplies when dGPU powers on")
                } else {
                    format!("Saved: cap {want} MHz (auto-apply off)")
                }
            } else {
                "Off (unlocked)".to_string()
            }
        } else if men && want > 0 && applied_max == want as i64 {
            format!("Applied: cap {want} MHz")
        } else if men && want > 0 && !self.awake {
            format!("Configured: cap {want} MHz — applies when the dGPU wakes")
        } else if men && want > 0 && idle_cleared {
            format!("Configured: cap {want} MHz — paused while idle (re-applies under load)")
        } else if men && want > 0 && !auto {
            format!("Configured: cap {want} MHz — pending (auto-apply off)")
        } else if men && want > 0 {
            format!("Configured: cap {want} MHz — pending apply")
        } else if applied_max != 0 {
            format!("Off requested; hardware still capped at {applied_max} MHz")
        } else {
            "Off (unlocked)".to_string()
        };

        let (menb, mwant) = self.tuning_cfg("dgpu_mem_offset_mhz", "dgpu_mem_offset_enabled");
        let applied_mem = self.hw_i64("applied_mem").unwrap_or(0);
        let api = self.hw.get_bool("mem_offset_api").unwrap_or(false)
            || (self.hw.get_bool("supported").unwrap_or(false) && (gated || !self.awake));
        self.mem_supported = api;
        if !preserve_staged {
            self.mem = if menb {
                mwant.clamp(DGPU_MEM_OFFSET_MIN, DGPU_MEM_OFFSET_MAX)
            } else {
                0
            };
        }
        self.mem_status = if !api && !(gated && menb && mwant != 0) {
            String::new()
        } else if gated {
            if menb && mwant != 0 {
                if auto {
                    format!("Saved: {mwant:+} MHz — auto-reapplies when dGPU powers on")
                } else {
                    format!("Saved: {mwant:+} MHz (auto-apply off)")
                }
            } else {
                "Off (stock)".to_string()
            }
        } else if menb && mwant != 0 && applied_mem == mwant as i64 {
            format!("Applied: {mwant:+} MHz")
        } else if menb && mwant != 0 && !self.awake {
            format!("Configured: {mwant:+} MHz — applies when the dGPU wakes")
        } else if menb && mwant != 0 && idle_cleared {
            format!("Configured: {mwant:+} MHz — paused while idle (re-applies under load)")
        } else if menb && mwant != 0 && !auto {
            format!("Configured: {mwant:+} MHz — pending (auto-apply off)")
        } else if menb && mwant != 0 {
            format!("Configured: {mwant:+} MHz — pending apply")
        } else if applied_mem != 0 {
            format!("Off requested; hardware still at {applied_mem:+} MHz")
        } else {
            "Off (stock)".to_string()
        };
        self.sync_tuning_hint();
    }

    pub fn staged_list(&self) -> Vec<String> {
        let mut out = Vec::new();
        let (en, off) = self.tuning_cfg("dgpu_undervolt_offset_mhz", "dgpu_undervolt_enabled");
        let cur_uv = if en { off } else { 0 };
        if self.uv != cur_uv {
            out.push("Core offset".to_string());
        }
        let (men, want) = self.tuning_cfg("dgpu_max_clock_mhz", "dgpu_max_clock_enabled");
        let cur_max = if men && want > 0 {
            want
        } else {
            self.norm_max
        };
        if self.max_cap != cur_max || self.max_enabled != (men && want > 0) {
            out.push("Boost cap".to_string());
        }
        let (menb, mwant) = self.tuning_cfg("dgpu_mem_offset_mhz", "dgpu_mem_offset_enabled");
        let cur_mem = if menb { mwant } else { 0 };
        if self.mem != cur_mem {
            out.push("VRAM offset".to_string());
        }
        out
    }

    pub fn controls_live(&self) -> bool {
        self.present && self.vendor_nvidia && !self.gated
    }

    pub fn set_uv(&mut self, val: i32) {
        if !self.controls_live() {
            return;
        }
        self.uv = val.clamp(0, DGPU_MAX_OFFSET_MHZ);
        self.sync_tuning_hint();
    }

    pub fn set_max_cap(&mut self, val: i32) {
        if !self.controls_live() {
            return;
        }
        let lo = self.norm_min.min(self.max_cap);
        let hi = self.norm_max.max(self.max_cap);
        self.max_cap = val.clamp(lo, hi);
        self.max_enabled = self.max_cap < self.ceiling;
        self.sync_tuning_hint();
    }

    pub fn set_mem(&mut self, val: i32) {
        if !self.controls_live() || !self.mem_supported {
            return;
        }
        self.mem = val.clamp(DGPU_MEM_OFFSET_MIN, DGPU_MEM_OFFSET_MAX);
        self.sync_tuning_hint();
    }

    fn sync_tuning_hint(&mut self) {
        let staged = self.staged_list();
        self.apply_hint = if self.gated {
            "Read-only while the dGPU rail is gated off.".to_string()
        } else if staged.is_empty() {
            "Sliders match the saved settings. Tuning is applied while the dGPU is awake and in use."
                .to_string()
        } else {
            format!(
                "Unapplied: {} — press Apply Tuning to send them to the GPU.",
                staged.join(", ")
            )
        };
    }
}

impl CenterApp {
    pub fn apply_cpu_bg(&mut self, cx: &mut Context<Self>) {
        if !self.gpu.cpu_dirty || self.gpu.cpu_busy {
            return;
        }
        let pid = self.gpu.cpu_pid;
        let enabled = self.gpu.cpu_enabled;
        let advanced = self.gpu.cpu_advanced;
        let unified = self.gpu.cpu_unified;
        let (mut stapm, mut slow, mut fast) =
            (self.gpu.cpu_stapm, self.gpu.cpu_slow, self.gpu.cpu_fast);
        if advanced {
            slow = slow.max(stapm);
            fast = fast.max(slow);
        } else {
            stapm = unified;
            slow = unified;
            fast = unified;
        }
        self.gpu.cpu_busy = true;
        self.gpu.cpu_msg = "Applying CPU power limits…".to_string();
        self.gpu.cpu_err = false;
        cx.notify();

        let settings = JsonValue::obj(vec![
            ("enabled", JsonValue::Bool(enabled)),
            ("unified_w", JsonValue::Int(unified as i64)),
            ("advanced", JsonValue::Bool(advanced)),
            ("stapm_w", JsonValue::Int(stapm as i64)),
            ("slow_ppt_w", JsonValue::Int(slow as i64)),
            ("fast_ppt_w", JsonValue::Int(fast as i64)),
        ]);

        run_background(
            cx,
            move || match ipc::set_cpu_power_profile(pid, settings) {
                Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                Ok(v) => format!(
                    "err:{}",
                    v.get_str("error").unwrap_or("no response")
                ),
                Err(e) => format!("err:{e}"),
            },
            move |this, _cx, out| {
                this.gpu.cpu_busy = false;
                if out == "ok" {
                    if let JsonValue::Object(pairs) = &mut this.gpu.config {
                        let mut profs: Vec<(String, JsonValue)> = match pairs
                            .iter()
                            .find(|(k, _)| k == "cpu_power_profiles")
                            .map(|(_, v)| v)
                        {
                            Some(JsonValue::Object(p)) => p.clone(),
                            _ => Vec::new(),
                        };
                        let s = JsonValue::obj(vec![
                            ("enabled", JsonValue::Bool(enabled)),
                            ("unified_w", JsonValue::Int(unified as i64)),
                            ("advanced", JsonValue::Bool(advanced)),
                            ("stapm_w", JsonValue::Int(stapm as i64)),
                            ("slow_ppt_w", JsonValue::Int(slow as i64)),
                            ("fast_ppt_w", JsonValue::Int(fast as i64)),
                        ]);
                        profs.retain(|(k, _)| k != &pid.to_string());
                        profs.push((pid.to_string(), s));
                        pairs.retain(|(k, _)| k != "cpu_power_profiles");
                        pairs.push(("cpu_power_profiles".to_string(), JsonValue::Object(profs)));
                    }
                    this.gpu.cpu_dirty = false;
                    this.gpu.cpu_err = false;
                    this.gpu.cpu_msg = "Changes apply only when you press Apply.".to_string();
                } else {
                    let msg = out.strip_prefix("err:").unwrap_or(&out);
                    this.gpu.cpu_err = true;
                    this.gpu.cpu_msg = format!("Could not save CPU power settings: {msg}");
                }
            },
        );
    }

    pub fn apply_ecores_bg(&mut self, next: bool, cx: &mut Context<Self>) {
        self.gpu.ecores_manual = next;
        self.gpu.snap_ecores_preferred = Some(next);
        self.gpu.patch_local(&[(
            "prefer_ecores_manual".to_string(),
            JsonValue::Bool(next),
        )]);
        cx.notify();
        run_background(
            cx,
            move || {
                let _ = ipc::set_cpu_ecores(Some(next), None);
                String::new()
            },
            |_this, _cx, _out| {},
        );
    }

    pub fn apply_usbc_toggle_bg(&mut self, on: bool, cx: &mut Context<Self>) {
        if on
            && !self
                .gpu
                .config
                .get_bool("usbc_power_budget_disclaimer_accepted")
                .unwrap_or(false)
        {
            if !self.gpu.usbc_armed {
                self.gpu.usbc_armed = true;
                cx.notify();
                return;
            }
            let patch = vec![
                (
                    "usbc_power_budget_disclaimer_accepted".to_string(),
                    JsonValue::Bool(true),
                ),
                (
                    "usbc_power_budget_enabled".to_string(),
                    JsonValue::Bool(true),
                ),
            ];
            self.gpu.patch_local(&patch);
            self.gpu.usbc_on = true;
            self.gpu.usbc_armed = false;
            cx.notify();
            run_background(
                cx,
                move || {
                    let rpc_patch: Vec<(&str, JsonValue)> =
                        patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                    let _ = ipc::patch_config(&rpc_patch);
                    let _ = ipc::usbc_apply();
                    String::new()
                },
                |this, _cx, _out| {
                    this.gpu.refresh(false);
                    this.sliders_dirty = true;
                },
            );
            return;
        }
        let patch = vec![(
            "usbc_power_budget_enabled".to_string(),
            JsonValue::Bool(on),
        )];
        self.gpu.patch_local(&patch);
        self.gpu.usbc_on = on;
        self.gpu.usbc_armed = false;
        cx.notify();
        run_background(
            cx,
            move || {
                let rpc_patch: Vec<(&str, JsonValue)> =
                    patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                let _ = ipc::patch_config(&rpc_patch);
                let _ = ipc::usbc_apply();
                String::new()
            },
            |this, _cx, _out| {
                this.gpu.refresh(false);
            },
        );
    }

    pub fn apply_usbc_sliders_bg(&mut self, cx: &mut Context<Self>) {
        let (gpu_w, _) = clamp_usbc_split(self.gpu.usbc_split, &self.gpu.usbc_env);
        let buf = self.gpu.usbc_buf;
        let patch = vec![
            ("usbc_gpu_budget_w".to_string(), JsonValue::Int(gpu_w as i64)),
            ("usbc_buffer_pct".to_string(), JsonValue::Int(buf as i64)),
        ];
        self.gpu.patch_local(&patch);
        cx.notify();
        run_background(
            cx,
            move || {
                let rpc_patch: Vec<(&str, JsonValue)> =
                    patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                let _ = ipc::patch_config(&rpc_patch);
                let _ = ipc::usbc_apply();
                String::new()
            },
            |_this, _cx, _out| {},
        );
    }

    pub fn apply_tuning_bg(&mut self, cx: &mut Context<Self>) {
        if self.gpu.staged_list().is_empty() || !self.gpu.controls_live() || self.gpu.tuning_busy {
            return;
        }
        let uv = self.gpu.uv;
        let cap_on = self.gpu.max_cap < self.gpu.ceiling;
        let max_cap = self.gpu.max_cap;
        let mem = self.gpu.mem;
        let patch = vec![
            (
                "dgpu_undervolt_enabled".to_string(),
                JsonValue::Bool(uv > 0),
            ),
            ("dgpu_undervolt_offset_mhz".to_string(), JsonValue::Int(uv as i64)),
            ("dgpu_max_clock_enabled".to_string(), JsonValue::Bool(cap_on)),
            (
                "dgpu_max_clock_mhz".to_string(),
                JsonValue::Int(if cap_on { max_cap as i64 } else { 0 }),
            ),
            (
                "dgpu_mem_offset_enabled".to_string(),
                JsonValue::Bool(mem != 0),
            ),
            ("dgpu_mem_offset_mhz".to_string(), JsonValue::Int(mem as i64)),
        ];
        let any_on = uv > 0 || cap_on || mem != 0;
        self.gpu.patch_local(&patch);
        self.gpu.tuning_busy = true;
        self.gpu.apply_hint = "Applying GPU tuning…".to_string();
        cx.notify();
        run_background(
            cx,
            move || {
                let rpc_patch: Vec<(&str, JsonValue)> =
                    patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                let _ = ipc::patch_config(&rpc_patch);
                if any_on {
                    let _ = ipc::gpu_tune_apply();
                } else {
                    let _ = ipc::gpu_tune_reset();
                }
                String::new()
            },
            |this, _cx, _out| {
                this.gpu.tuning_busy = false;
                this.gpu.refresh(false);
                this.sliders_dirty = true;
            },
        );
    }

    pub fn reset_tuning_bg(&mut self, which: &'static str, cx: &mut Context<Self>) {
        if self.gpu.tuning_busy || !self.gpu.controls_live() {
            return;
        }
        let patch = match which {
            "uv" => {
                self.gpu.uv = 0;
                vec![
                    ("dgpu_undervolt_enabled".to_string(), JsonValue::Bool(false)),
                    ("dgpu_undervolt_offset_mhz".to_string(), JsonValue::Int(0)),
                ]
            }
            "max" => {
                self.gpu.max_cap = self.gpu.norm_max;
                self.gpu.max_enabled = false;
                vec![
                    ("dgpu_max_clock_enabled".to_string(), JsonValue::Bool(false)),
                    ("dgpu_max_clock_mhz".to_string(), JsonValue::Int(0)),
                ]
            }
            "mem" => {
                self.gpu.mem = 0;
                vec![
                    ("dgpu_mem_offset_enabled".to_string(), JsonValue::Bool(false)),
                    ("dgpu_mem_offset_mhz".to_string(), JsonValue::Int(0)),
                ]
            }
            _ => return,
        };
        self.gpu.patch_local(&patch);
        let any_on = (self.gpu.config.get_bool("dgpu_undervolt_enabled").unwrap_or(false)
            && self.gpu.config.get_i64("dgpu_undervolt_offset_mhz").unwrap_or(0) > 0)
            || (self.gpu.config.get_bool("dgpu_max_clock_enabled").unwrap_or(false)
                && self.gpu.config.get_i64("dgpu_max_clock_mhz").unwrap_or(0) > 0)
            || (self.gpu.config.get_bool("dgpu_mem_offset_enabled").unwrap_or(false)
                && self.gpu.config.get_i64("dgpu_mem_offset_mhz").unwrap_or(0) != 0);
        self.gpu.tuning_busy = true;
        cx.notify();
        run_background(
            cx,
            move || {
                let rpc_patch: Vec<(&str, JsonValue)> =
                    patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                let _ = ipc::patch_config(&rpc_patch);
                if any_on {
                    let _ = ipc::gpu_tune_apply();
                } else {
                    let _ = ipc::gpu_tune_reset();
                }
                String::new()
            },
            |this, _cx, _out| {
                this.gpu.tuning_busy = false;
                this.gpu.refresh(false);
                this.sliders_dirty = true;
            },
        );
    }

    pub fn render_gpu(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.tokens();
        let p = self.pal();
        let s = &self.gpu;
        let entity = cx.entity();

        // ── Page Header with trailing deep-link pills ──
        let header_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(ui::page_header(
                "CPU & GPU",
                "CPU power limits, efficiency cores, dGPU power gate & NVIDIA V/F tuning",
                &t,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(ui::link_pill(
                        "gpu-auto-link",
                        if s.gate_mode == "auto" {
                            "Battery Auto-Gate: ON"
                        } else {
                            "Battery Auto-Gate"
                        },
                        &t,
                        cx.listener(|this, _ev, _window, cx| {
                            this.navigate_to("automation:dgpu_gate", cx);
                        }),
                    ))
                    .child(ui::link_pill(
                        "gpu-boot-link",
                        "Boot Apply",
                        &t,
                        cx.listener(|this, _ev, _window, cx| {
                            this.navigate_to("automation:boot_apply", cx);
                        }),
                    )),
            );

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .gap_4()
            .p_6()
            .id("gpu-scroll")
            .overflow_y_scroll()
            .child(header_row);

        if let Some(e) = s.load_error.clone() {
            col = col.child(ui::banner("GPU data incomplete", e, Tone::Error, &t));
        }

        // ── 1. CPU POWER & EFFICIENCY Card ──
        if s.cpu_supported || s.ecores_supported {
            let mut cpu = ui::card(&t).child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(ui::icon("icons/bolt.svg", 16.0, t.primary))
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child("CPU POWER & EFFICIENCY"),
                            ),
                    )
                    .when(s.cpu_dirty, |d| {
                        d.child(ui::status_pill("Unapplied", Tone::Warning, &t))
                    }),
            );

            if s.cpu_supported {
                // Profile selector bar
                let prof_bar = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .p(px(3.0))
                    .rounded(px(10.0))
                    .bg(rgb(t.surface_container_high))
                    .border_1()
                    .border_color(rgb(t.outline_variant))
                    .children(s.cpu_profiles.iter().map(|(pid, name)| {
                        let pid = *pid;
                        let active = pid == s.cpu_pid;
                        let name = name.clone();
                        div()
                            .id(("cpup", pid as u64))
                            .px(px(12.0))
                            .py(px(5.0))
                            .rounded(px(8.0))
                            .bg(rgb(if active {
                                t.primary_container
                            } else {
                                t.surface_container_high
                            }))
                            .border_1()
                            .border_color(rgb(if active {
                                t.primary
                            } else {
                                t.surface_container_high
                            }))
                            .text_size(px(12.0))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(rgb(if active {
                                t.on_primary_container
                            } else {
                                t.text_secondary
                            }))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.gpu.set_cpu_pid(pid);
                                this.sync_gpu_sliders(window, cx);
                                cx.notify();
                            }))
                            .child(name)
                    }));

                cpu = cpu
                    .child(prof_bar)
                    .child(widgets::toggle_row(
                        "cpu-enable-sw",
                        "Custom Power Cap".to_string(),
                        "Override firmware CPU power limits for the selected profile.".to_string(),
                        s.cpu_enabled,
                        !s.cpu_busy,
                        p,
                        cx,
                        |this, on| {
                            this.gpu.set_cpu_toggle("enabled", on);
                        },
                    ));

                if s.cpu_enabled && !s.cpu_advanced {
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
                                            .text_color(rgb(t.text_primary))
                                            .child("Unified Power Limit"),
                                    )
                                    .child(ui::status_pill(
                                        format!("{} W", s.cpu_unified),
                                        Tone::Info,
                                        &t,
                                    )),
                            )
                            .child(
                                Slider::new(&self.cpu_unified_slider).disabled(s.cpu_busy),
                            ),
                    );
                }

                cpu = cpu.child(widgets::toggle_row(
                    "cpu-adv-sw",
                    "Advanced (STAPM / Slow PPT / Fast PPT)".to_string(),
                    "Expose the full monotonic SMU power ladder (Fast >= Slow >= STAPM)."
                        .to_string(),
                    s.cpu_advanced,
                    s.cpu_enabled && !s.cpu_busy,
                    p,
                    cx,
                    |this, on| {
                        this.gpu.set_cpu_toggle("advanced", on);
                    },
                ));

                if s.cpu_enabled && s.cpu_advanced {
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
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .text_size(px(12.5))
                                            .child(
                                                div()
                                                    .text_color(rgb(t.text_secondary))
                                                    .child("STAPM (Sustained)"),
                                            )
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.text_primary))
                                                    .child(format!("{} W", s.cpu_stapm)),
                                            ),
                                    )
                                    .child(
                                        Slider::new(&self.cpu_stapm_slider)
                                            .disabled(!s.cpu_enabled || s.cpu_busy),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .text_size(px(12.5))
                                            .child(
                                                div()
                                                    .text_color(rgb(t.text_secondary))
                                                    .child("Slow PPT"),
                                            )
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.text_primary))
                                                    .child(format!("{} W", s.cpu_slow)),
                                            ),
                                    )
                                    .child(
                                        Slider::new(&self.cpu_slow_slider)
                                            .disabled(!s.cpu_enabled || s.cpu_busy),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_between()
                                            .text_size(px(12.5))
                                            .child(
                                                div()
                                                    .text_color(rgb(t.text_secondary))
                                                    .child("Fast PPT (Burst)"),
                                            )
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.text_primary))
                                                    .child(format!("{} W", s.cpu_fast)),
                                            ),
                                    )
                                    .child(
                                        Slider::new(&self.cpu_fast_slider)
                                            .disabled(!s.cpu_enabled || s.cpu_busy),
                                    ),
                            ),
                    );
                }

                if let Some(clamp_w) = s.cpu_usbc_clamp {
                    cpu = cpu.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(t.tone(Tone::Warning).fg))
                            .child(format!(
                                "USB-C Power Budget active: CPU clamped to {clamp_w} W."
                            )),
                    );
                }

                cpu = cpu
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(if s.cpu_err {
                                t.tone(Tone::Error).fg
                            } else {
                                t.text_secondary
                            }))
                            .child(s.cpu_msg.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(ui::action_button(
                                "cpu-apply-btn",
                                if s.cpu_busy { "Applying…" } else { "Apply" },
                                ButtonVariant::Primary,
                                !s.cpu_dirty || s.cpu_busy,
                                &t,
                                cx.listener(|this, _ev, _window, cx| {
                                    this.apply_cpu_bg(cx);
                                }),
                            ))
                            .child(ui::action_button(
                                "cpu-discard-btn",
                                "Discard",
                                ButtonVariant::Secondary,
                                !s.cpu_dirty || s.cpu_busy,
                                &t,
                                cx.listener(|this, _ev, window, cx| {
                                    this.gpu.discard_cpu();
                                    this.sync_gpu_sliders(window, cx);
                                    cx.notify();
                                }),
                            )),
                    );
            }

            if s.ecores_supported {
                cpu = cpu.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .pt(px(4.0))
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
                                                .child("Restrict foreground workloads to efficiency cores."),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(ui::status_pill(
                                            if s.ecores_manual { "Active" } else { "Default" },
                                            if s.ecores_manual {
                                                Tone::Success
                                            } else {
                                                Tone::Neutral
                                            },
                                            &t,
                                        ))
                                        .child(
                                            Switch::new("ecores-manual-sw")
                                                .checked(s.ecores_manual)
                                                .on_click(cx.listener(|this, on: &bool, _window, cx| {
                                                    this.apply_ecores_bg(*on, cx);
                                                })),
                                        ),
                                ),
                        ),
                );
            }
            col = col.child(cpu);
        }

        // ── 2. DISCRETE GPU (Power Gate) Card ──
        if s.gate_supported {
            let entity_gate = entity.clone();
            let active_gate = if s.gated || s.gate_mode == "eco" {
                "eco"
            } else {
                "optimus"
            };
            let power_src = if s.ac_online { "AC" } else { "Battery" };
            let rail_pill = if s.gated {
                format!("Rail: OFF (~0 W) · {power_src}")
            } else {
                format!("Rail: ON · {power_src}")
            };
            let bdf_pill = if s.bdf.is_empty() {
                None
            } else if s.gated {
                Some(if s.vendor_nvidia {
                    format!("NVIDIA · {} removed (~0 W)", s.bdf)
                } else {
                    format!("{} removed (~0 W)", s.bdf)
                })
            } else {
                Some(if s.vendor_nvidia {
                    format!("NVIDIA · {}", s.bdf)
                } else {
                    s.bdf.clone()
                })
            };
            let mut gate = ui::card(&t)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_wrap()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child("DISCRETE GPU"),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(if s.gated {
                                            t.gated.fg
                                        } else {
                                            t.success.fg
                                        }))
                                        .child(if s.gated {
                                            "Off (gated)"
                                        } else {
                                            "On (Optimus)"
                                        }),
                                )
                                .when_some(bdf_pill, |d, pill| {
                                    d.child(ui::status_pill(pill, Tone::Neutral, &t))
                                })
                                .child(ui::status_pill("Auto-discovered ACPI", Tone::Warning, &t)),
                        )
                        .child(ui::status_pill(
                            rail_pill,
                            if s.gated {
                                Tone::Gated
                            } else {
                                Tone::Success
                            },
                            &t,
                        )),
                )
                .child(ui::segmented_bar_full(
                    "gpu-gate-seg",
                    &GATE_MODE_OPTIONS,
                    active_gate,
                    &t,
                    move |key, _window, app| {
                        let _ = entity_gate.update(app, |this, cx| {
                            if let Some((mode, gated_now, accept_disclaimer)) =
                                this.gpu.prepare_gate_mode(key)
                            {
                                cx.notify();
                                run_background(
                                    cx,
                                    move || {
                                        let mut patch = vec![(
                                            "dgpu_power_mode",
                                            JsonValue::Str(mode.clone()),
                                        )];
                                        if accept_disclaimer {
                                            patch.push((
                                                "dgpu_gate_disclaimer_accepted",
                                                JsonValue::Bool(true),
                                            ));
                                        }
                                        let ok = ipc::patch_config(&patch)
                                            .map(|v| v.get_bool("ok") == Some(true))
                                            .unwrap_or(false);
                                        if ok {
                                            if mode == "optimus" && gated_now {
                                                let _ = ipc::gpu_gate_on();
                                            } else if mode == "optimus" {
                                                let _ = ipc::gpu_gate_cancel();
                                            }
                                            format!("{mode}|true")
                                        } else {
                                            format!("{mode}|false")
                                        }
                                    },
                                    |this, _cx, out| {
                                        this.gpu.gate_busy = false;
                                        let (mode, ok) = out
                                            .split_once('|')
                                            .map(|(a, b)| (a.to_string(), b == "true"))
                                            .unwrap_or_default();
                                        this.gpu.gate_mode = mode;
                                        this.gpu.gate_status = if ok {
                                            String::new()
                                        } else {
                                            "Gate switch failed.".to_string()
                                        };
                                        this.gpu.refresh(false);
                                        this.sliders_dirty = true;
                                    },
                                );
                            } else {
                                cx.notify();
                            }
                        });
                    },
                ));

            if s.ac_online {
                gate = gate.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.text_muted))
                        .child("dGPU Off (ECO) is locked while on AC power — unplug AC to gate the rail."),
                );
            }
            if !s.gate_status.is_empty() {
                gate = gate.child(
                    div()
                        .text_size(px(12.5))
                        .text_color(rgb(t.text_secondary))
                        .child(s.gate_status.clone()),
                );
            }
            if !s.holders.is_empty() {
                gate = gate.child(
                    div()
                        .text_size(px(12.5))
                        .text_color(rgb(t.tone(Tone::Warning).fg))
                        .child(format!("Awake held by: {}", s.holders.join(", "))),
                );
            }
            if s.wedged {
                gate = gate.child(ui::banner(
                    "dGPU Wedged",
                    "The discrete GPU failed to wake. See Settings diagnostics for recovery.",
                    Tone::Error,
                    &t,
                ));
            }
            if s.transitioning {
                gate = gate.child(
                    div()
                        .text_size(px(12.5))
                        .text_color(rgb(t.tone(Tone::Info).fg))
                        .child("Power rail transition running…"),
                );
            }
            if s.acpi_warn {
                gate = gate.child(
                    div()
                        .id("gpu-acpi-warn")
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.navigate_to("settings:daemon_driver", cx);
                        }))
                        .child(ui::banner(
                            "PG00._ON ACPI Timeout Detected",
                            "Click to open Settings → Daemon & Driver to apply the ACPI fix.",
                            Tone::Warning,
                            &t,
                        )),
                );
            }
            gate = gate.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(t.text_muted))
                    .child("Hardware disclaimer: ACPI rail gating is firmware-dependent and requires no active display or CUDA holders."),
            );
            col = col.child(gate);
        }

        // ── 3. USB-C POWER BUDGET Card ──
        if s.usbc_visible {
            let (gpu_w, cpu_w) = clamp_usbc_split(s.usbc_split, &s.usbc_env);
            let total_w = s.usbc_env.detected_w.unwrap_or(100);
            let usbc_card = ui::card(&t)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child("USB-C POWER BUDGET"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(ui::status_pill(s.usbc_charger.clone(), Tone::Info, &t))
                                .child(ui::status_pill(
                                    s.usbc_mode_label.clone(),
                                    if s.usbc_on {
                                        Tone::Success
                                    } else {
                                        Tone::Neutral
                                    },
                                    &t,
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .py_1()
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
                                        .child(if s.usbc_armed {
                                            "Click again to accept USB-C disclaimer"
                                        } else {
                                            "Enable USB-C PD Power Budget"
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(t.text_secondary))
                                        .child("Override the 30 W undersized-charger cap on >=90 W PD chargers."),
                                ),
                        )
                        .child(
                            Switch::new("usbc-enable-sw")
                                .checked(s.usbc_on)
                                .on_click(cx.listener(|this, on: &bool, _window, cx| {
                                    this.apply_usbc_toggle_bg(*on, cx);
                                })),
                        ),
                )
                .child(widgets::usbc_budget_bar(
                    gpu_w,
                    cpu_w,
                    s.usbc_env.buffer_w,
                    total_w,
                    t.primary,
                    !s.usbc_on,
                    false,
                    p,
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .justify_between()
                                .text_size(px(12.5))
                                .child(
                                    div()
                                        .text_color(rgb(t.text_secondary))
                                        .child("GPU <-> CPU Split"),
                                )
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(format!("GPU {gpu_w} W / CPU {cpu_w} W")),
                                ),
                        )
                        .child(Slider::new(&self.usbc_split_slider).disabled(!s.usbc_on)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .justify_between()
                                .text_size(px(12.5))
                                .child(
                                    div()
                                        .text_color(rgb(t.text_secondary))
                                        .child("Safety Buffer (15–25%)"),
                                )
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(format!("{}% ({} W)", s.usbc_buf, s.usbc_env.buffer_w)),
                                ),
                        )
                        .child(Slider::new(&self.usbc_buf_slider).disabled(!s.usbc_on)),
                );
            col = col.child(usbc_card);
        }

        // ── 4. V/F & Clock Tuning Card + Apply Bar ──
        if s.present && s.vendor_nvidia {
            let cap_opt = if s.max_enabled { Some(s.max_cap) } else { None };
            let live = s.controls_live() && !s.tuning_busy;
            let staged = !s.staged_list().is_empty();

            let tile_uv = ui::metric_tile(&t)
                .flex_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child("1. Core V/F Offset"),
                        )
                        .child(ui::action_button(
                            "uv-reset-btn",
                            "Reset",
                            ButtonVariant::Secondary,
                            !live,
                            &t,
                            cx.listener(|this, _ev, window, cx| {
                                this.gpu_uv_slider.update(cx, |sl, cx| {
                                    sl.set_value(0.0, window, cx);
                                });
                                this.reset_tuning_bg("uv", cx);
                            }),
                        )),
                )
                .child(
                    div()
                        .text_size(px(18.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(t.text_primary))
                        .child(format!("+{} MHz", s.uv)),
                )
                .child(Slider::new(&self.gpu_uv_slider).disabled(!live))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_secondary))
                        .child(s.uv_status.clone()),
                );

            let tile_max = ui::metric_tile(&t)
                .flex_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child("2. Max Boost Cap"),
                        )
                        .child(ui::action_button(
                            "mx-reset-btn",
                            "Reset",
                            ButtonVariant::Secondary,
                            !live,
                            &t,
                            cx.listener(|this, _ev, window, cx| {
                                let norm = this.gpu.norm_max as f32;
                                this.gpu_max_slider.update(cx, |sl, cx| {
                                    sl.set_value(norm, window, cx);
                                });
                                this.reset_tuning_bg("max", cx);
                            }),
                        )),
                )
                .child(
                    div()
                        .text_size(px(18.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(if s.max_enabled {
                            t.tone(Tone::Success).fg
                        } else {
                            t.text_primary
                        }))
                        .child(if s.max_enabled {
                            format!("{} MHz", s.max_cap)
                        } else {
                            format!("Unlocked ({})", s.norm_max)
                        }),
                )
                .child(Slider::new(&self.gpu_max_slider).disabled(!live))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_secondary))
                        .child(s.max_status.clone()),
                );

            let tile_mem = ui::metric_tile(&t)
                .flex_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child("3. VRAM Clock"),
                        )
                        .child(ui::action_button(
                            "mm-reset-btn",
                            "Reset",
                            ButtonVariant::Secondary,
                            !live || !s.mem_supported,
                            &t,
                            cx.listener(|this, _ev, window, cx| {
                                this.gpu_mem_slider.update(cx, |sl, cx| {
                                    sl.set_value(0.0, window, cx);
                                });
                                this.reset_tuning_bg("mem", cx);
                            }),
                        )),
                )
                .child(
                    div()
                        .text_size(px(18.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(t.text_primary))
                        .child(format!("{:+} MHz", s.mem)),
                )
                .child(if s.mem_supported {
                    div()
                        .child(Slider::new(&self.gpu_mem_slider).disabled(!live))
                } else {
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_muted))
                        .child("Memory clock offset API not supported by driver.")
                })
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_secondary))
                        .child(s.mem_status.clone()),
                );

            let vf_card = ui::card(&t)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(14.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child("V/F & CLOCK TUNING"),
                        )
                        .when(s.gated, |d| {
                            d.child(ui::status_pill("Read-only (dGPU Gated)", Tone::Gated, &t))
                        }),
                )
                .child(widgets::vf_curve(
                    s.uv,
                    cap_opt,
                    s.ceiling,
                    t.primary,
                    t.outline_variant,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_3()
                        .child(tile_uv)
                        .child(tile_max)
                        .child(tile_mem),
                );
            col = col.child(vf_card);

            // Bottom Apply Bar
            let apply_bar = ui::card(&t).child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.5))
                            .text_color(rgb(t.text_secondary))
                            .child(s.apply_hint.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(ui::action_button(
                                "tune-apply-btn",
                                if s.tuning_busy {
                                    "Applying…"
                                } else {
                                    "Apply Tuning"
                                },
                                ButtonVariant::Primary,
                                !staged || !live,
                                &t,
                                cx.listener(|this, _ev, _window, cx| {
                                    this.apply_tuning_bg(cx);
                                }),
                            ))
                            .child(ui::action_button(
                                "tune-discard-btn",
                                "Discard",
                                ButtonVariant::Secondary,
                                !staged || s.tuning_busy,
                                &t,
                                cx.listener(|this, _ev, window, cx| {
                                    this.gpu.refresh(false);
                                    this.sync_gpu_sliders(window, cx);
                                    cx.notify();
                                }),
                            )),
                    ),
            );
            col = col.child(apply_bar);
        } else {
            col = col.child(ui::card(&t).child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child("V/F & CLOCK TUNING"),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(rgb(t.text_secondary))
                            .child(if !s.present {
                                "No discrete GPU detected."
                            } else if s.gated {
                                "Tuning controls unlock when the dGPU rail is on."
                            } else {
                                "V/F tuning needs an NVIDIA dGPU."
                            }),
                    ),
            ));
        }

        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usbc_envelope_matches_constants() {
        // Unknown charger: unsupported, TGP passthrough.
        let e = usbc_envelope(None, Some(80), Some(90), true, true, true, 25);
        assert!(!e.supported);
        assert_eq!(e.gpu_min, 80);
        // Small charger: charger_too_small path with 15 W floor.
        let e = usbc_envelope(Some(65), Some(80), Some(90), true, true, true, 25);
        assert!(!e.supported);
        assert_eq!(e.buffer_w, 16);
        // Healthy 100 W charger: 25 buffer, 75 silicon.
        let e = usbc_envelope(Some(100), Some(50), Some(60), true, true, true, 25);
        assert!(e.supported);
        assert_eq!(e.buffer_w, 25);
        assert_eq!(e.silicon_w, 75);
        assert_eq!(e.gpu_max, 60);
        let (gpu, cpu) = clamp_usbc_split(55, &e);
        assert_eq!((gpu, cpu), (55, 20));
        let (gpu, cpu) = clamp_usbc_split(1000, &e);
        assert_eq!((gpu, cpu), (60, 15));
    }

    #[test]
    fn gate_eco_needs_battery() {
        let mut s = GpuState::blank();
        s.ac_online = true;
        s.gate_supported = true;
        assert!(s.prepare_gate_mode("eco").is_none());
        assert!(s.gate_status.contains("battery"));
        assert!(!s.gate_busy);
    }
}
