//! CPU & GPU page port (`src/gigamate/ui/pages/gpu_page.py`).
//!
//! Load order mirrors Qt `__init__` + `reload_from_config`: forced
//! `capabilities.get` (15 s TTL cache), `snapshot()` (5 s), then
//! `repair.acpi_pg00_status` for the warning banner. Refresh mirrors
//! `_refresh` (snapshot + TTL caps, skip on transition). Mutations are
//! synchronous `patch_config` calls like Qt; gate switches run on the
//! background executor like the Qt worker thread.
//!
//! Documented simplifications (same RPCs): sliders become −/+ steppers
//! (same values, same commit points); the V/F curve canvas becomes a
//! computed bar strip showing offset lift + cap flattening (canvas paint
//! lands when windows can be visually verified); gate/holder confirm
//! dialogs become two-click arms; the USB-C charger math is ported verbatim.

use std::time::{Duration, Instant};

use gpui::{div, prelude::*, px, rgb, ClickEvent, Context, DefiniteLength, Div, Window};
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::jobs::run_background;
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
    supported: bool,
    detected_w: Option<i32>,
    buffer_w: i32,
    silicon_w: i32,
    gpu_min: i32,
    gpu_max: i32,
    buffer_pct: i32,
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
    let base = UsbcEnv { buffer_pct: pct, ..Default::default() };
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
        return UsbcEnv { detected_w: Some(dw), buffer_w, silicon_w, ..base };
    };
    let max_safe = silicon_w - USBC_MIN_CPU;
    if tgp > max_safe {
        return UsbcEnv {
            detected_w: Some(dw), buffer_w, silicon_w, gpu_min: tgp, gpu_max: tgp, ..base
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
    pub cpu_profiles: Vec<(i64, String)>,
    pub cpu_pid: i64,
    pub cpu_enabled: bool,
    pub cpu_advanced: bool,
    pub cpu_unified: i32,
    pub cpu_stapm: i32,
    pub cpu_slow: i32,
    pub cpu_fast: i32,
    pub cpu_dirty: bool,
    pub cpu_msg: String,
    pub cpu_err: bool,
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
            cpu_profiles: vec![(0, "Quiet".into()), (1, "Balanced".into()), (2, "Performance".into()), (3, "Gaming".into())],
            cpu_pid: 1,
            cpu_enabled: false,
            cpu_advanced: false,
            cpu_unified: 45,
            cpu_stapm: 45,
            cpu_slow: 45,
            cpu_fast: 45,
            cpu_dirty: false,
            cpu_msg: "Changes apply only when you press Apply.".to_string(),
            cpu_err: false,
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
            usbc_armed: false,
            uv: 0,
            max_cap: 3000,
            max_enabled: false,
            mem: 0,
            uv_status: "Off (stock)".to_string(),
            max_status: "Off (unlocked)".to_string(),
            mem_status: "Off (stock)".to_string(),
            mem_supported: false,
            apply_hint: "Sliders match the saved settings.".to_string(),
            load_error: None,
            caps: JsonValue::Object(vec![]),
            caps_at: None,
        }
    }

    pub fn load() -> Self {
        let mut s = Self::blank();
        s.caps_fetch(true);
        s.refresh(false);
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
        if snap.get_bool("transition_running") == Some(true) {
            self.transitioning = true;
            return;
        }
        self.transitioning = false;
        self.load_error = None;
        if let Some(cfg) = snap.get("config") {
            self.config = cfg.clone();
        }
        let dgpu = snap.get("dgpu").cloned().unwrap_or(JsonValue::Object(vec![]));
        self.caps_fetch(false);
        if recheck_gate {
            self.gate_supported = self.caps.get_bool("dgpu_gate_supported").unwrap_or(false);
        }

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
        let policy = dgpu.get("policy").cloned().unwrap_or(JsonValue::Object(vec![]));
        self.wedged = policy.get_str("last_reason") == Some("gpu_wedged");
        self.bdf = dgpu.get_str("bdf").unwrap_or("").to_string();
        self.tuning = dgpu.get("tuning").cloned().unwrap_or(JsonValue::Object(vec![]));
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
        self.sync_usbc(&snap);
        self.sync_tuning();
        if self.gate_busy {
            self.gate_status = format!("Switching dGPU power mode to {}…", self.gate_mode);
        }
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
            list = vec![(0, "Quiet".into()), (1, "Balanced".into()), (2, "Performance".into()), (3, "Gaming".into())];
        }
        let filtered: Vec<(i64, String)> =
            list.into_iter().filter(|(p, _)| !disabled.contains(p)).collect();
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
        let entry = match self.config.get("cpu_power_profiles") {
            Some(JsonValue::Object(pairs)) => pairs.iter().find(|(k, _)| k == &pid.to_string()).map(|(_, v)| v),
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
        let snap_hybrid = false; // snapshot cpu_power hybrid flag read in refresh if needed
        self.cpu_supported = ppt_ok;
        self.ecores_supported = self.caps.get_bool("hybrid_cpu_supported").unwrap_or(false) || snap_hybrid;
        self.cpu_profile_list();
        let active = self.config.get_i64("acpi_profile").unwrap_or(1);
        if self.cpu_profiles.iter().any(|(p, _)| *p == active) {
            self.cpu_pid = active;
        }
        let (en, adv, uni, stapm, slow, fast) = self.cpu_settings_for(self.cpu_pid);
        let (min_w, max_w) = (
            self.caps.get_i64("cpu_ppt_min_w").unwrap_or(5) as i32,
            self.caps.get_i64("cpu_ppt_max_w").unwrap_or(80) as i32,
        );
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
        self.ecores_manual = self.config.get_bool("prefer_ecores_manual").unwrap_or(false);
    }

    pub fn set_cpu_pid(&mut self, pid: i64) {
        if self.cpu_profiles.iter().any(|(p, _)| *p == pid) && !self.cpu_dirty {
            self.cpu_pid = pid;
            self.sync_cpu_card();
        }
    }

    pub fn bump_cpu(&mut self, field: &str, delta: i32) {
        let (min_w, max_w) = (
            self.caps.get_i64("cpu_ppt_min_w").unwrap_or(5) as i32,
            self.caps.get_i64("cpu_ppt_max_w").unwrap_or(80) as i32,
        );
        let v = match field {
            "unified" => &mut self.cpu_unified,
            "stapm" => &mut self.cpu_stapm,
            "slow" => &mut self.cpu_slow,
            "fast" => &mut self.cpu_fast,
            _ => return,
        };
        *v = (*v + delta).clamp(min_w, max_w);
        if field == "unified" && !self.cpu_advanced {
            self.cpu_stapm = self.cpu_unified;
            self.cpu_slow = self.cpu_unified;
            self.cpu_fast = self.cpu_unified;
        }
        if self.cpu_advanced {
            // SMU ladder Fast >= Slow >= STAPM, cf. Qt.
            self.cpu_slow = self.cpu_slow.max(self.cpu_stapm);
            self.cpu_fast = self.cpu_fast.max(self.cpu_slow);
        }
        self.cpu_dirty = true;
        self.cpu_msg = "Unapplied CPU power changes. Apply or Discard to switch profiles.".to_string();
    }

    pub fn toggle_cpu(&mut self, key: &str) {
        match key {
            "enabled" => self.cpu_enabled = !self.cpu_enabled,
            "advanced" => self.cpu_advanced = !self.cpu_advanced,
            _ => return,
        }
        self.cpu_dirty = true;
        self.cpu_msg = "Unapplied CPU power changes. Apply or Discard to switch profiles.".to_string();
    }

    pub fn apply_cpu(&mut self) {
        if !self.cpu_dirty {
            return;
        }
        let (mut stapm, mut slow, mut fast) = (self.cpu_stapm, self.cpu_slow, self.cpu_fast);
        if self.cpu_advanced {
            slow = slow.max(stapm);
            fast = fast.max(slow);
        } else {
            stapm = self.cpu_unified;
            slow = self.cpu_unified;
            fast = self.cpu_unified;
        }
        let settings = JsonValue::obj(vec![
            ("enabled", JsonValue::Bool(self.cpu_enabled)),
            ("unified_w", JsonValue::Int(self.cpu_unified as i64)),
            ("advanced", JsonValue::Bool(self.cpu_advanced)),
            ("stapm_w", JsonValue::Int(stapm as i64)),
            ("slow_ppt_w", JsonValue::Int(slow as i64)),
            ("fast_ppt_w", JsonValue::Int(fast as i64)),
        ]);
        match ipc::set_cpu_power_profile(self.cpu_pid, settings) {
            Ok(v) if v.get_bool("ok") == Some(true) => {
                if let JsonValue::Object(pairs) = &mut self.config {
                    let mut profs: Vec<(String, JsonValue)> = match pairs
                        .iter()
                        .find(|(k, _)| k == "cpu_power_profiles")
                        .map(|(_, v)| v)
                    {
                        Some(JsonValue::Object(p)) => p.clone(),
                        _ => Vec::new(),
                    };
                    let s = JsonValue::obj(vec![
                        ("enabled", JsonValue::Bool(self.cpu_enabled)),
                        ("unified_w", JsonValue::Int(self.cpu_unified as i64)),
                        ("advanced", JsonValue::Bool(self.cpu_advanced)),
                        ("stapm_w", JsonValue::Int(stapm as i64)),
                        ("slow_ppt_w", JsonValue::Int(slow as i64)),
                        ("fast_ppt_w", JsonValue::Int(fast as i64)),
                    ]);
                    profs.retain(|(k, _)| k != &self.cpu_pid.to_string());
                    profs.push((self.cpu_pid.to_string(), s));
                    pairs.retain(|(k, _)| k != "cpu_power_profiles");
                    pairs.push(("cpu_power_profiles".to_string(), JsonValue::Object(profs)));
                }
                self.cpu_dirty = false;
                self.cpu_err = false;
                self.cpu_msg = "Changes apply only when you press Apply.".to_string();
            }
            Ok(v) => {
                self.cpu_err = true;
                self.cpu_msg = format!(
                    "Could not save CPU power settings: {}",
                    v.get_str("error").unwrap_or("no response")
                );
            }
            Err(e) => {
                self.cpu_err = true;
                self.cpu_msg = format!("Could not save CPU power settings: {e}");
            }
        }
    }

    pub fn discard_cpu(&mut self) {
        self.cpu_dirty = false;
        self.sync_cpu_card();
    }

    pub fn toggle_ecores_manual(&mut self) {
        let next = !self.ecores_manual;
        let _ = ipc::set_cpu_ecores(Some(next), None);
        self.ecores_manual = next;
        if let JsonValue::Object(pairs) = &mut self.config {
            pairs.retain(|(k, _)| k != "prefer_ecores_manual");
            pairs.push(("prefer_ecores_manual".to_string(), JsonValue::Bool(next)));
        }
    }

    // ── Power gate card ──

    /// Cf. `_on_gate_mode_clicked` up to the worker spawn. Returns the
    /// `(mode, gated_now)` to run in the background, if any. The click
    /// handler owns `cx` and spawns the worker itself.
    pub fn prepare_gate_mode(&mut self, mode: &str) -> Option<(String, bool)> {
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
        if (mode == "eco" || mode == "auto")
            && !self.config.get_bool("dgpu_gate_disclaimer_accepted").unwrap_or(false)
        {
            // Two-click disclaimer arm (no dialog in the experiment).
            if !self.gate_armed {
                self.gate_armed = true;
                self.gate_status = "Hardware rail gating is firmware-dependent. Click again to accept and continue.".to_string();
                return None;
            }
            self.patch(vec![("dgpu_gate_disclaimer_accepted".to_string(), JsonValue::Bool(true))]);
        }
        self.gate_armed = false;
        if mode == "auto" && !self.ac_online && !self.confirm_armed {
            // Two-click holder confirm arm (no dialog in the experiment).
            self.confirm_armed = true;
            self.gate_status = "Auto on battery cuts the rail now. Click again to confirm.".to_string();
            return None;
        }
        self.confirm_armed = false;
        self.gate_busy = true;
        self.gate_status = format!("Switching dGPU power mode to {mode}…");
        Some((mode.to_string(), self.gated))
    }

    // ── USB-C card ──

    fn sync_usbc(&mut self, snap: &JsonValue) {
        let st = snap.get("usbc").cloned().unwrap_or(JsonValue::Object(vec![]));
        let has_nvidia = self.present && self.vendor_nvidia;
        self.usbc_visible = has_nvidia;
        if !has_nvidia {
            return;
        }
        let tgp = st.get_i64("default_tgp_w").map(|v| v as i32);
        let maxc = st.get_i64("max_constraint_w").map(|v| v as i32);
        let has_ctgp = st.get_bool("has_ctgp_ctrl").unwrap_or_else(|| self.caps.get_bool("has_ctgp_ctrl").unwrap_or(false));
        let has_cpu = st.get_bool("has_cpu_ppt_ctrl").unwrap_or(false);
        let has_dyn = st.get_bool("has_dyn_boost_ctrl").unwrap_or(false);
        let ps = snap.get("power_source").cloned().unwrap_or(JsonValue::Object(vec![]));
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
                Some(w) if w >= USBC_MIN_PD => format!("Detected: {w} W USB-C PD"),
                Some(w) => format!("Detected: {w} W USB-C PD (<{USBC_MIN_PD} W)"),
                None => "Detected: USB-C PD (unknown W)".to_string(),
            }
        } else if src_kind == "barrel_ac" {
            "Detected: Barrel AC".to_string()
        } else {
            "Detected: Battery".to_string()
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
        let saved_gpu = self.config.get_i64("usbc_gpu_budget_w").unwrap_or(env.gpu_min as i64) as i32;
        let (gpu_w, _) = clamp_usbc_split(saved_gpu, &env);
        self.usbc_split = if env.supported { gpu_w } else { env.gpu_min };
        self.usbc_on = self.config.get_bool("usbc_power_budget_enabled").unwrap_or(false);
    }

    pub fn toggle_usbc(&mut self, on: bool) {
        if on && !self.config.get_bool("usbc_power_budget_disclaimer_accepted").unwrap_or(false) {
            if !self.usbc_armed {
                self.usbc_armed = true;
                return;
            }
            self.patch(vec![
                ("usbc_power_budget_disclaimer_accepted".to_string(), JsonValue::Bool(true)),
                ("usbc_power_budget_enabled".to_string(), JsonValue::Bool(true)),
            ]);
        } else {
            self.patch(vec![("usbc_power_budget_enabled".to_string(), JsonValue::Bool(on))]);
        }
        self.usbc_armed = false;
        let _ = ipc::usbc_apply();
        self.refresh(false);
    }

    pub fn adjust_usbc(&mut self, field: &str, delta: i32) {
        if field == "split" {
            let (lo, hi) = (self.usbc_env.gpu_min, self.usbc_env.gpu_max.max(self.usbc_env.gpu_min));
            self.usbc_split = (self.usbc_split + delta).clamp(lo, hi);
        } else {
            self.usbc_buf = (self.usbc_buf + delta).clamp(USBC_MIN_BUF, USBC_MAX_BUF);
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
        }
        self.commit_usbc();
    }

    fn commit_usbc(&mut self) {
        let (gpu_w, _) = clamp_usbc_split(self.usbc_split, &self.usbc_env);
        self.patch(vec![
            ("usbc_gpu_budget_w".to_string(), JsonValue::Int(gpu_w as i64)),
            ("usbc_buffer_pct".to_string(), JsonValue::Int(self.usbc_buf as i64)),
        ]);
        let _ = ipc::usbc_apply();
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

    fn sync_tuning(&mut self) {
        let gated = self.gated;
        let auto = self.tuning_auto();
        // UV
        let (en, off) = self.tuning_cfg("dgpu_undervolt_offset_mhz", "dgpu_undervolt_enabled");
        self.uv = if en { off.clamp(0, DGPU_MAX_OFFSET_MHZ) } else { 0 };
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
            format!("Configured: +{off} MHz — paused while the dGPU is idle (re-applies under load)")
        } else if en && off > 0 && !auto {
            format!("Configured: +{off} MHz — pending (auto-apply off)")
        } else if en && off > 0 {
            format!("Configured: +{off} MHz — pending apply")
        } else if !matches!(hw_off, None | Some(0)) {
            format!("Stock requested; hardware still at +{} MHz", hw_off.unwrap_or(0))
        } else {
            "Off (stock)".to_string()
        };
        // Max clock
        let (men, want) = self.tuning_cfg("dgpu_max_clock_mhz", "dgpu_max_clock_enabled");
        let applied_max = self.hw_i64("applied_max").unwrap_or(0);
        if men && want > 0 {
            self.max_cap = want.clamp(self.norm_min.min(want), self.norm_max.max(want));
        } else {
            self.max_cap = self.norm_max;
        }
        self.max_enabled = men && want > 0;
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
            format!("Configured: cap {want} MHz — paused while the dGPU is idle (re-applies under load)")
        } else if men && want > 0 && !auto {
            format!("Configured: cap {want} MHz — pending (auto-apply off)")
        } else if men && want > 0 {
            format!("Configured: cap {want} MHz — pending apply")
        } else if applied_max != 0 {
            format!("Off requested; hardware still capped at {applied_max} MHz")
        } else {
            "Off (unlocked)".to_string()
        };
        // Mem
        let (menb, mwant) = self.tuning_cfg("dgpu_mem_offset_mhz", "dgpu_mem_offset_enabled");
        let applied_mem = self.hw_i64("applied_mem").unwrap_or(0);
        let api = self.hw.get_bool("mem_offset_api").unwrap_or(false)
            || (self.hw.get_bool("supported").unwrap_or(false) && (gated || !self.awake));
        self.mem_supported = api;
        self.mem = if menb { mwant.clamp(DGPU_MEM_OFFSET_MIN, DGPU_MEM_OFFSET_MAX) } else { 0 };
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
            format!("Configured: {mwant:+} MHz — paused while the dGPU is idle (re-applies under load)")
        } else if menb && mwant != 0 && !auto {
            format!("Configured: {mwant:+} MHz — pending (auto-apply off)")
        } else if menb && mwant != 0 {
            format!("Configured: {mwant:+} MHz — pending apply")
        } else if applied_mem != 0 {
            format!("Off requested; hardware still at {applied_mem:+} MHz")
        } else {
            "Off (stock)".to_string()
        };
        self.apply_hint = if self.staged_list().is_empty() {
            "Sliders match the saved settings. Tuning is applied while the dGPU is awake and in use; it pauses when the dGPU is idle or asleep.".to_string()
        } else {
            format!("Unapplied: {} — press Apply to send them to the GPU.", self.staged_list().join(", "))
        };
    }

    fn staged_list(&self) -> Vec<String> {
        let mut out = Vec::new();
        let (en, off) = self.tuning_cfg("dgpu_undervolt_offset_mhz", "dgpu_undervolt_enabled");
        let cur_uv = if en { off } else { 0 };
        if self.uv != cur_uv {
            out.push("Core offset".to_string());
        }
        let (men, want) = self.tuning_cfg("dgpu_max_clock_mhz", "dgpu_max_clock_enabled");
        let cur_max = if men && want > 0 { want } else { self.norm_max };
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

    fn controls_live(&self) -> bool {
        self.present && self.vendor_nvidia && !self.gated
    }

    pub fn adjust_uv(&mut self, delta: i32) {
        if !self.controls_live() {
            return;
        }
        self.uv = (self.uv + delta).clamp(0, DGPU_MAX_OFFSET_MHZ);
        self.sync_tuning_hint();
    }

    pub fn adjust_max(&mut self, delta: i32) {
        if !self.controls_live() {
            return;
        }
        let lo = self.norm_min.min(self.max_cap);
        let hi = self.norm_max.max(self.max_cap);
        self.max_cap = (self.max_cap + delta).clamp(lo, hi);
        self.max_enabled = self.max_cap < self.ceiling;
        self.sync_tuning_hint();
    }

    pub fn adjust_mem(&mut self, delta: i32) {
        if !self.controls_live() || !self.mem_supported {
            return;
        }
        self.mem = (self.mem + delta).clamp(DGPU_MEM_OFFSET_MIN, DGPU_MEM_OFFSET_MAX);
        self.sync_tuning_hint();
    }

    fn sync_tuning_hint(&mut self) {
        let staged = self.staged_list();
        self.apply_hint = if staged.is_empty() {
            "Sliders match the saved settings. Tuning is applied while the dGPU is awake and in use; it pauses when the dGPU is idle or asleep.".to_string()
        } else {
            format!("Unapplied: {} — press Apply to send them to the GPU.", staged.join(", "))
        };
    }

    pub fn apply_tuning(&mut self) {
        let cap_on = self.max_cap < self.ceiling;
        self.patch(vec![
            ("dgpu_undervolt_enabled".to_string(), JsonValue::Bool(self.uv > 0)),
            ("dgpu_undervolt_offset_mhz".to_string(), JsonValue::Int(self.uv as i64)),
            ("dgpu_max_clock_enabled".to_string(), JsonValue::Bool(cap_on)),
            ("dgpu_max_clock_mhz".to_string(), JsonValue::Int(if cap_on { self.max_cap as i64 } else { 0 })),
            ("dgpu_mem_offset_enabled".to_string(), JsonValue::Bool(self.mem != 0)),
            ("dgpu_mem_offset_mhz".to_string(), JsonValue::Int(self.mem as i64)),
        ]);
        self.dispatch_tuning();
        self.refresh(false);
    }

    pub fn reset_tuning(&mut self, which: &str) {
        match which {
            "uv" => {
                self.patch(vec![
                    ("dgpu_undervolt_enabled".to_string(), JsonValue::Bool(false)),
                    ("dgpu_undervolt_offset_mhz".to_string(), JsonValue::Int(0)),
                ]);
                self.uv = 0;
            }
            "max" => {
                self.patch(vec![
                    ("dgpu_max_clock_enabled".to_string(), JsonValue::Bool(false)),
                    ("dgpu_max_clock_mhz".to_string(), JsonValue::Int(0)),
                ]);
                self.max_cap = self.norm_max;
                self.max_enabled = false;
            }
            "mem" => {
                self.patch(vec![
                    ("dgpu_mem_offset_enabled".to_string(), JsonValue::Bool(false)),
                    ("dgpu_mem_offset_mhz".to_string(), JsonValue::Int(0)),
                ]);
                self.mem = 0;
            }
            _ => return,
        }
        self.dispatch_tuning();
        self.refresh(false);
    }

    pub fn discard_tuning(&mut self) {
        self.refresh(false);
    }

    fn dispatch_tuning(&self) {
        let any_on = (self.config.get_bool("dgpu_undervolt_enabled").unwrap_or(false)
            && self.config.get_i64("dgpu_undervolt_offset_mhz").unwrap_or(0) > 0)
            || (self.config.get_bool("dgpu_max_clock_enabled").unwrap_or(false)
                && self.config.get_i64("dgpu_max_clock_mhz").unwrap_or(0) > 0)
            || (self.config.get_bool("dgpu_mem_offset_enabled").unwrap_or(false)
                && self.config.get_i64("dgpu_mem_offset_mhz").unwrap_or(0) != 0);
        if any_on {
            let _ = ipc::gpu_tune_apply();
        } else {
            let _ = ipc::gpu_tune_reset();
        }
    }

}

impl CenterApp {
    pub fn render_gpu(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let s = &self.gpu;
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
        let toggle = |on: bool, label: String, sub: String| {
            div()
                .flex()
                .flex_row()
                .justify_between()
                .py_1()
                .child(
                    div().flex().flex_col().gap_1()
                        .child(div().text_color(rgb(p.text)).child(label))
                        .child(div().text_color(rgb(p.sub)).child(sub)),
                )
                .child(
                    div()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(if on { p.active_bg } else { p.surface }))
                        .text_color(rgb(if on { p.active_text } else { p.muted }))
                        .child(if on { "ON".to_string() } else { "OFF".to_string() }),
                )
        };

        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .id("gpu-scroll")
            .overflow_y_scroll()
            .child(div().text_2xl().text_color(rgb(p.text)).child("CPU & GPU (GPUI experiment)"))
            .child(div().text_color(rgb(p.sub)).child("CPU power limits, efficiency cores, power gate & NVIDIA V/F tuning"))
            .child(
                div().flex().flex_row().gap_2()
                    .child(
                        div().id("gpu-auto-link").px_2().py_1().text_color(rgb(p.sub))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.selected = 4;
                                cx.notify();
                            }))
                            .child(format!("Battery Auto-Gate: {} ↗", if s.gate_mode == "auto" { "ON" } else { "OFF" })),
                    )
                    .child(
                        div().id("gpu-boot-link").px_2().py_1().text_color(rgb(p.sub))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.selected = 4;
                                cx.notify();
                            }))
                            .child("Boot Apply ↗".to_string()),
                    ),
            );

        if let Some(e) = s.load_error.clone() {
            col = col.child(
                div().p_3().rounded_md().bg(rgb(p.err_bg)).text_color(rgb(p.err_text))
                    .child(format!("GPU data incomplete: {e}")),
            );
        }
        if s.acpi_warn {
            col = col.child(
                div().id("gpu-acpi-warn").p_3().rounded_md().bg(rgb(p.surface))
                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        this.selected = 5;
                        cx.notify();
                    }))
                    .child(div().text_color(rgb(p.err_text)).child("dGPU ACPI Timeout Detected — fix in Settings →".to_string())),
            );
        }

        // ── CPU power card ──
        if s.cpu_supported || s.ecores_supported {
            let mut cpu = div().flex().flex_col().gap_2().child(header("CPU Power Limits"));
            if s.cpu_supported {
                cpu = cpu
                    .child(
                        div().flex().flex_row().gap_2().children(s.cpu_profiles.iter().map(|(pid, name)| {
                            let pid = *pid;
                            let active = pid == s.cpu_pid;
                            let name = name.clone();
                            div()
                                .id(("cpup", pid as u64))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(if active { p.active_bg } else { p.surface }))
                                .text_color(rgb(if active { p.active_text } else { p.sub }))
                                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                    this.gpu.set_cpu_pid(pid);
                                    cx.notify();
                                }))
                                .child(name)
                        })),
                    )
                    .child(
                        div().id("cpu-enable").on_click(cx.listener(
                            move |this, _e: &ClickEvent, _window, cx| {
                                this.gpu.toggle_cpu("enabled");
                                cx.notify();
                            },
                        )).child(toggle(s.cpu_enabled, "Custom CPU cap".to_string(), "Override firmware power limits for the selected profile.".to_string())),
                    )
                    .child(
                        div().id("cpu-adv").on_click(cx.listener(
                            move |this, _e: &ClickEvent, _window, cx| {
                                this.gpu.toggle_cpu("advanced");
                                cx.notify();
                            },
                        )).child(toggle(s.cpu_advanced, "Advanced (STAPM/Slow/Fast)".to_string(), "Expose the full SMU ladder.".to_string())),
                    )
                    .child(
                        div().flex().flex_col().gap_1()
                            .child(div().text_color(rgb(p.text)).child(format!("Unified: {} W", s.cpu_unified)))
                            .child(row_btn(cx, "cpu-u-", s.cpu_unified)),
                    );
                if s.cpu_advanced {
                    cpu = cpu
                        .child(div().text_color(rgb(p.text)).child(format!("STAPM: {} W", s.cpu_stapm)).child(row_btn(cx, "cpu-s-", s.cpu_stapm)))
                        .child(div().text_color(rgb(p.text)).child(format!("Slow PPT: {} W", s.cpu_slow)).child(row_btn(cx, "cpu-l-", s.cpu_slow)))
                        .child(div().text_color(rgb(p.text)).child(format!("Fast PPT: {} W", s.cpu_fast)).child(row_btn(cx, "cpu-f-", s.cpu_fast)));
                }
                cpu = cpu
                    .child(
                        div().text_color(rgb(if s.cpu_err { p.err_text } else { p.sub }))
                            .child(s.cpu_msg.clone()),
                    )
                    .child(
                        div().flex().flex_row().gap_2()
                            .child(
                                div().id("cpu-apply").px_3().py_1().rounded_md()
                                    .bg(rgb(if s.cpu_dirty { p.active_bg } else { p.surface }))
                                    .text_color(rgb(if s.cpu_dirty { p.active_text } else { p.muted }))
                                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        this.gpu.apply_cpu();
                                        cx.notify();
                                    }))
                                    .child("Apply".to_string()),
                            )
                            .child(
                                div().id("cpu-discard").px_3().py_1().rounded_md()
                                    .bg(rgb(p.surface)).text_color(rgb(p.sub))
                                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        this.gpu.discard_cpu();
                                        cx.notify();
                                    }))
                                    .child("Discard".to_string()),
                            ),
                    );
            }
            if s.ecores_supported {
                cpu = cpu.child(
                    div().id("ecores-manual").on_click(cx.listener(
                        move |this, _e: &ClickEvent, _window, cx| {
                            this.gpu.toggle_ecores_manual();
                            cx.notify();
                        },
                    )).child(toggle(s.ecores_manual, "Prefer Efficiency Cores (manual)".to_string(), "Restrict foreground apps to efficiency cores.".to_string())),
                );
            }
            col = col.child(card(cpu));
        }

        // ── Power gate card ──
        if s.gate_supported {
            let mut gate = div().flex().flex_col().gap_2()
                .child(header("Discrete GPU Power Gate"))
                .child(
                    div().flex().flex_row().gap_2().children(["optimus", "eco", "auto"].iter().enumerate().map(|(i, m)| {
                        let m = m.to_string();
                        let active = m == s.gate_mode;
                        let label = m.clone();
                        div()
                            .id(("gate", i))
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(if active { p.active_bg } else { p.surface }))
                            .text_color(rgb(if active { p.active_text } else { p.sub }))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                if let Some((mode, gated_now)) = this.gpu.prepare_gate_mode(&m) {
                                    cx.notify();
                                    run_background(
                                        cx,
                                        move || {
                                            let ok = ipc::patch_config(&[("dgpu_power_mode", JsonValue::Str(mode.clone()))])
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
                                            let (mode, ok) = out.split_once('|').map(|(a, b)| (a.to_string(), b == "true")).unwrap_or_default();
                                            this.gpu.gate_mode = mode;
                                            this.gpu.gate_status = if ok { String::new() } else { "Gate switch failed.".to_string() };
                                            this.gpu.refresh(false);
                                        },
                                    );
                                } else {
                                    cx.notify();
                                }
                            }))
                            .child(label)
                    })),
                );
            if !s.gate_status.is_empty() {
                gate = gate.child(div().text_color(rgb(p.sub)).child(s.gate_status.clone()));
            }
            if !s.holders.is_empty() {
                gate = gate.child(div().text_color(rgb(p.sub)).child(format!("Awake held by: {}", s.holders.join(", "))));
            }
            if s.wedged {
                gate = gate.child(div().text_color(rgb(p.err_text)).child("dGPU wedged — see Settings diagnostics.".to_string()));
            }
            if s.transitioning {
                gate = gate.child(div().text_color(rgb(p.sub)).child("Transition running…".to_string()));
            }
            col = col.child(card(gate));
        }

        // ── USB-C card ──
        if s.usbc_visible {
            let (gpu_w, cpu_w) = clamp_usbc_split(s.usbc_split, &s.usbc_env);
            let total = (s.usbc_env.detected_w.unwrap_or(100)).max(1) as f32;
            col = col.child(card(
                div().flex().flex_col().gap_2()
                    .child(header("USB-C PD Power Budget"))
                    .child(div().text_color(rgb(p.sub)).child(s.usbc_charger.clone()))
                    .child(
                        div().id("usbc-toggle").on_click(cx.listener(
                            move |this, _e: &ClickEvent, _window, cx| {
                                if !this.gpu.usbc_armed && !this.gpu.usbc_on
                                    && !this.gpu.config.get_bool("usbc_power_budget_disclaimer_accepted").unwrap_or(false)
                                {
                                    this.gpu.usbc_armed = true;
                                    cx.notify();
                                    return;
                                }
                                let cur = this.gpu.usbc_on;
                                this.gpu.toggle_usbc(!cur);
                                cx.notify();
                            },
                        )).child(toggle(s.usbc_on, if s.usbc_armed { "Click again to accept the USB-C disclaimer".to_string() } else { "Enable USB-C PD Power Budget".to_string() }, "Override the 30 W undersized-charger cap on ≥90 W PD chargers.".to_string())),
                    )
                    .child(
                        div().flex().flex_row().h(px(12.0)).rounded_md().bg(rgb(p.surface)).overflow_hidden().children([
                            div().h_full().w(DefiniteLength::Fraction((gpu_w as f32 / total).clamp(0.0, 1.0))).bg(rgb(0x14B8A6)),
                            div().h_full().w(DefiniteLength::Fraction((cpu_w as f32 / total).clamp(0.0, 1.0))).bg(rgb(0x38BDF8)),
                            div().h_full().w(DefiniteLength::Fraction((s.usbc_env.buffer_w as f32 / total).clamp(0.0, 1.0))).bg(rgb(p.muted)),
                        ])
                    )
                    .child(div().text_color(rgb(p.sub)).child(format!("{gpu_w} W GPU / {cpu_w} W CPU · buffer {} W", s.usbc_env.buffer_w)))
                    .child(div().text_color(rgb(p.text)).child(format!("GPU split: {gpu_w} W")).child(row_btn(cx, "usbc-s-", gpu_w)))
                    .child(div().text_color(rgb(p.text)).child(format!("Buffer: {}%", s.usbc_buf)).child(row_btn(cx, "usbc-b-", s.usbc_buf))),
            ));
        }

        // ── V/F tuning cards ──
        if s.present && s.vendor_nvidia {
            let cap_opt = if s.max_enabled { Some(s.max_cap) } else { None };
            col = col.child(card(
                div().flex().flex_col().gap_2()
                    .child(header("Core V/F Curve Offset"))
                    .child(crate::widgets::vf_curve(s.uv, cap_opt, s.ceiling, p.active_text, p.border))
                    .child(div().flex().flex_col().gap_1()
                        .child(div().text_color(rgb(p.text)).child(format!("Core offset: +{} MHz", s.uv)))
                        .child(row_btn(cx, "uv-", s.uv)))
                    .child(div().text_color(rgb(p.sub)).child(s.uv_status.clone()))
                    .child(
                        div().id("uv-reset").px_2().py_1().text_color(rgb(p.sub))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.gpu.reset_tuning("uv");
                                cx.notify();
                            }))
                            .child("Reset offset".to_string()),
                    ),
            ));
            col = col.child(card(
                div().flex().flex_col().gap_2()
                    .child(header("Boost Clock Cap"))
                    .child(div().text_color(rgb(p.text)).child(
                        if s.max_enabled { format!("Cap {} MHz", s.max_cap) } else { format!("Unlocked ({} MHz)", s.norm_max) },
                    ))
                    .child(row_btn(cx, "mx-", s.max_cap))
                    .child(div().text_color(rgb(p.sub)).child(s.max_status.clone()))
                    .child(
                        div().id("mx-reset").px_2().py_1().text_color(rgb(p.sub))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.gpu.reset_tuning("max");
                                cx.notify();
                            }))
                            .child("Reset cap".to_string()),
                    ),
            ));
            col = col.child(card(
                div().flex().flex_col().gap_2()
                    .child(header("VRAM Clock Offset"))
                    .child(div().text_color(rgb(p.text)).child(format!("VRAM: {:+} MHz", s.mem)))
                    .child(if s.mem_supported { row_btn(cx, "mm-", s.mem) } else {
                        div().text_color(rgb(p.sub)).child("This GPU/driver does not support the memory-clock offset API.".to_string())
                    })
                    .child(div().text_color(rgb(p.sub)).child(s.mem_status.clone()))
                    .child(
                        div().id("mm-reset").px_2().py_1().text_color(rgb(p.sub))
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                this.gpu.reset_tuning("mem");
                                cx.notify();
                            }))
                            .child("Reset VRAM".to_string()),
                    ),
            ));
            let staged = !s.staged_list().is_empty();
            col = col.child(card(
                div().flex().flex_col().gap_2()
                    .child(div().text_color(rgb(p.sub)).child(s.apply_hint.clone()))
                    .child(
                        div().flex().flex_row().gap_2()
                            .child(
                                div().id("tune-apply").px_3().py_1().rounded_md()
                                    .bg(rgb(if staged && s.controls_live() { p.active_bg } else { p.surface }))
                                    .text_color(rgb(if staged && s.controls_live() { p.active_text } else { p.muted }))
                                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        if this.gpu.staged_list().is_empty() || !this.gpu.controls_live() {
                                            return;
                                        }
                                        this.gpu.apply_tuning();
                                        cx.notify();
                                    }))
                                    .child("Apply".to_string()),
                            )
                            .child(
                                div().id("tune-discard").px_3().py_1().rounded_md()
                                    .bg(rgb(p.surface)).text_color(rgb(p.sub))
                                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        this.gpu.discard_tuning();
                                        cx.notify();
                                    }))
                                    .child("Discard".to_string()),
                            ),
                    ),
            ));
        } else {
            col = col.child(card(
                div().flex().flex_col().gap_1()
                    .child(header("V/F Tuning"))
                    .child(div().text_color(rgb(p.sub)).child(
                        if !s.present { "No discrete GPU detected.".to_string() }
                        else if s.gated { "Tuning controls unlock when the dGPU rail is on.".to_string() }
                        else { "V/F tuning needs an NVIDIA dGPU.".to_string() },
                    )),
            ));
        }

        // Refresh row.
        col = col.child(
            div().id("gpu-refresh").px_3().py_1().rounded_md()
                .bg(rgb(p.surface)).text_color(rgb(p.text))
                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                    this.gpu.refresh(true);
                    cx.notify();
                }))
                .child("Refresh".to_string()),
        );

        col
    }
}

fn row_btn(cx: &mut Context<CenterApp>, tag: &'static str, val: i32) -> Div {
    div().flex().flex_row().gap_2()
        .child(
            gpui_component::button::Button::new((tag, (val as i64 as u64).wrapping_mul(2)))
                .label("−5")
                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                    bump_gpu(this, tag, -gpu_step(tag));
                    cx.notify();
                })),
        )
        .child(
            gpui_component::button::Button::new((tag, (val as i64 as u64).wrapping_mul(2).wrapping_add(1)))
                .label("+5")
                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                    bump_gpu(this, tag, gpu_step(tag));
                    cx.notify();
                })),
        )
}

fn gpu_step(tag: &str) -> i32 {
    match tag {
        "uv-" => 5,
        "mx-" => 25,
        "mm-" => 25,
        "usbc-s-" => 5,
        "usbc-b-" => 1,
        "cpu-u-" => 5,
        "cpu-s-" | "cpu-l-" | "cpu-f-" => 5,
        _ => 5,
    }
}

fn bump_gpu(this: &mut CenterApp, tag: &str, delta: i32) {
    match tag {
        "uv-" => this.gpu.adjust_uv(delta),
        "mx-" => this.gpu.adjust_max(delta),
        "mm-" => this.gpu.adjust_mem(delta),
        "usbc-s-" => this.gpu.adjust_usbc("split", delta),
        "usbc-b-" => this.gpu.adjust_usbc("buffer", delta),
        "cpu-u-" => this.gpu.bump_cpu("unified", delta),
        "cpu-s-" => this.gpu.bump_cpu("stapm", delta),
        "cpu-l-" => this.gpu.bump_cpu("slow", delta),
        "cpu-f-" => this.gpu.bump_cpu("fast", delta),
        _ => {}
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
