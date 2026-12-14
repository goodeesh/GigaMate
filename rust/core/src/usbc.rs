//! USB-C PD power-budget controller (pure decide, I/O injected).
//!
//! Port of `src/gigamate/usbc_power.py`: charger/PD contract detection, the
//! safe budget envelope, the settle/reassert windows, the drain trim ladder
//! and stock restoration on unplug.  The only hardware write exposed by
//! [`UsbcIo`] is the ACPI profile, so this port applies the QUIET profile as
//! the EC constraint before marking the budget active.
//!
//! `power_source`'s detail lines are optional `key=value` (or `key: value`)
//! lines carrying the sysfs fields the Python snapshot had: `ac_online`,
//! `bat_present`, `bat_status`, `bat_capacity`, `bat_power_w`,
//! `wattage_source`, `negotiated_current_a`, plus the cached caps/flags
//! (`default_tgp_w`, `max_constraint_w`, `has_ctgp_ctrl`,
//! `has_cpu_ppt_ctrl`, `has_dyn_boost_ctrl`).  The same values may be supplied
//! through `cfg()`; config wins only where noted below.

#![allow(dead_code)]

use crate::json::JsonValue;

// Budget geometry & safety thresholds
const MIN_USBC_PD_WATTS: i64 = 90;
const MIN_CPU_WATTS: i64 = 10;
const MIN_CPU_TRIM_WATTS: i64 = 6;
const GPU_CLOCK_CAP_MIN_MHZ: i64 = 1200;
const GPU_CLOCK_CAP_MAX_MHZ: i64 = 3000;
const GPU_CLOCK_CAP_RELEASE_MHZ: i64 = 2600;
const MAX_CTGP_OFFSET_W: i64 = 10;
const DYN_BOOST_STEP_W: i64 = 15;
const MAX_USBC_GPU_BOOST_W: i64 = 75;
const MIN_BUFFER_PCT: i64 = 10;
const MAX_BUFFER_PCT: i64 = 35;
const DEFAULT_BUFFER_PCT: i64 = 25;
const BUFFER_RATIO: f64 = 0.25;
const MIN_BUFFER_W: i64 = 10;
const SHIFT_STEP_W: i64 = 5;
const SHIFT_COOLDOWN_SEC: f64 = 8.0;
const SHIFT_SUSTAIN_TICKS: u8 = 3;

// Timing constants (seconds)
const ATTACH_SETTLE_SEC: f64 = 1.5;
const ATTACH_REASSERT_SEC: f64 = 3.5;
const DRAIN_THRESHOLD_W: f64 = 3.0;
const DRAIN_SUSTAIN_SEC: f64 = 5.0;
const CRITICAL_BAT_PCT: i64 = 15;
const TRIM_COOLDOWN_SEC: f64 = 5.0;
const RECOVER_SUSTAIN_SEC: f64 = 15.0;

// C1 back-off: a settled "active" budget stops the 2 s fast poll.  Any
// source/aux/cap/error/trim transition restarts the window.
const ACTIVE_STABLE_SEC: f64 = 90.0;

// NVIDIA RM Aux Power States (NV2080_CTRL_CMD_PERF_SET_AUX_POWER_STATE)
const AUX_P0: i64 = 0; // AC / unlocked (50..85 W depending on profile & ACBT)
const AUX_P1: i64 = 1; // Undersized AC stock cap (~30 W)
const AUX_P2: i64 = 2; // ~20 W emergency cap
const AUX_P3: i64 = 3; // ~15 W cap
const AUX_P4: i64 = 4; // ~10 W cap

// ACPI FanProfile.QUIET; WMBD(0xED) reloads stock EC PPT/NPCF limits.
const PROFILE_QUIET: i64 = 0;

#[derive(Debug, Clone, Copy)]
pub struct LoadSample {
    pub gpu_util_pct: f64,
    pub gpu_w: f64,
    pub gpu_clock_mhz: Option<i64>,
    pub cpu_busy_pct: f64,
    pub cpu_top2_pct: f64,
    pub cpu_w: f64,
}

pub trait UsbcIo {
    fn power_source(&mut self) -> (String, i64, Vec<String>); // source kind, wattage, detail lines
    fn gpu_state(&mut self) -> (bool, String); // present, runtime state
    fn acpi_profile(&mut self) -> Option<i64>;
    fn set_acpi_profile(&mut self, id: i64) -> bool;
    fn cfg(&mut self) -> JsonValue;
    fn now(&mut self) -> f64;
    fn log(&mut self, msg: &str);
    // TTGP/PPT trims (Python's `acpi` setters). Defaults are no-ops so the
    // pure state machine stays testable without hardware.
    fn set_cpu_ppt(&mut self, _watts: i64) -> bool {
        true
    }
    fn set_cpu_ppt_burst(&mut self, stapm_w: i64, _fast_w: i64) -> bool {
        self.set_cpu_ppt(stapm_w)
    }
    fn set_ctgp_offset(&mut self, _offset_w: i64) -> bool {
        true
    }
    fn set_dynamic_boost(&mut self, _enabled: bool) -> bool {
        true
    }
    fn npcf_ctgp_offset(&mut self) -> Option<i64> {
        None
    }
    fn npcf_dynamic_boost(&mut self) -> Option<bool> {
        None
    }
    fn set_aux(&mut self, _state: i64) -> Result<(), String> {
        Ok(())
    }
    fn set_gpu_power_limit(&mut self, _watts: Option<i64>) -> bool {
        true
    }
    fn ensure_nvidia_powerd(&mut self, _active: bool) {}
    fn sample_load(&mut self) -> Option<LoadSample> {
        None
    }
}

#[derive(Clone, Copy)]
struct BudgetEnvelope {
    supported: bool,
    reason: &'static str,
    detected_charger_w: Option<i64>,
    buffer_w: i64,
    silicon_budget_w: i64,
    gpu_min_w: i64,
    gpu_max_w: i64,
    default_gpu_w: i64,
    cpu_floor_w: i64,
    has_ctgp_ctrl: bool,
    has_cpu_ppt_ctrl: bool,
    has_dyn_boost_ctrl: bool,
    buffer_pct: i64,
}

fn round_pct(watts: i64, pct: i64) -> i64 {
    ((watts as f64) * (pct as f64 / 100.0)).round() as i64
}

// Envelope inputs mirror the caller's config/sysfs fields one-to-one.
#[allow(clippy::too_many_arguments)]
fn compute_budget_envelope(
    detected_w: Option<i64>,
    default_tgp_w: Option<i64>,
    max_constraint_w: Option<i64>,
    has_ctgp_ctrl: bool,
    has_cpu_ppt_ctrl: bool,
    has_dyn_boost_ctrl: bool,
    has_nvidia_gpu: bool,
    buffer_pct: i64,
) -> BudgetEnvelope {
    let pct = buffer_pct.clamp(MIN_BUFFER_PCT, MAX_BUFFER_PCT);
    let base = |supported, reason, buffer_w, silicon_budget_w, gpu_min_w, gpu_max_w,
                default_gpu_w| BudgetEnvelope {
        supported,
        reason,
        detected_charger_w: detected_w,
        buffer_w,
        silicon_budget_w,
        gpu_min_w,
        gpu_max_w,
        default_gpu_w,
        cpu_floor_w: MIN_CPU_WATTS,
        has_ctgp_ctrl,
        has_cpu_ppt_ctrl,
        has_dyn_boost_ctrl,
        buffer_pct: pct,
    };

    if !has_nvidia_gpu {
        return base(false, "no_nvidia_gpu", 0, 0, 0, 0, 0);
    }
    let Some(detected) = detected_w else {
        let tgp = default_tgp_w.unwrap_or(0);
        return base(
            false,
            "unknown_charger_wattage",
            0,
            0,
            tgp,
            tgp,
            tgp,
        );
    };
    if detected < MIN_USBC_PD_WATTS {
        let buf = if detected > MIN_BUFFER_W {
            MIN_BUFFER_W.max(round_pct(detected, pct))
        } else {
            0
        };
        let tgp = default_tgp_w.unwrap_or(0);
        return base(
            false,
            "charger_too_small",
            buf,
            (detected - buf).max(0),
            tgp,
            tgp,
            tgp,
        );
    }

    let buffer_w = MIN_BUFFER_W.max(round_pct(detected, pct));
    let silicon_budget_w = (detected - buffer_w).max(0);
    let Some(default_tgp) = default_tgp_w else {
        return base(
            false,
            "gpu_tgp_unknown",
            buffer_w,
            silicon_budget_w,
            0,
            0,
            0,
        );
    };

    let gpu_min_w = default_tgp;
    let max_safe_gpu_w = silicon_budget_w - MIN_CPU_WATTS;
    if gpu_min_w > max_safe_gpu_w {
        return base(
            false,
            "gpu_tgp_exceeds_budget",
            buffer_w,
            silicon_budget_w,
            gpu_min_w,
            gpu_min_w,
            gpu_min_w,
        );
    }

    let ctgp_span = if has_ctgp_ctrl { MAX_CTGP_OFFSET_W } else { 0 };
    let vbios_cap = max_constraint_w.unwrap_or(gpu_min_w + ctgp_span);
    let boost_cap = if has_dyn_boost_ctrl {
        (gpu_min_w + ctgp_span + DYN_BOOST_STEP_W)
            .min(vbios_cap)
            .min(MAX_USBC_GPU_BOOST_W)
    } else {
        (gpu_min_w + ctgp_span).min(vbios_cap)
    };
    let gpu_max_w = gpu_min_w.max(boost_cap.min(max_safe_gpu_w));
    let default_gpu_w = gpu_max_w.min(gpu_min_w.max(gpu_min_w + (gpu_max_w - gpu_min_w) / 2));

    base(
        true,
        "ok",
        buffer_w,
        silicon_budget_w,
        gpu_min_w,
        gpu_max_w,
        default_gpu_w,
    )
}

fn clamp_split(desired_gpu_w: i64, env: &BudgetEnvelope) -> (i64, i64) {
    let gpu_w = env.gpu_min_w.max(desired_gpu_w.min(env.gpu_max_w));
    let cpu_w = env.cpu_floor_w.max(env.silicon_budget_w - gpu_w);
    (gpu_w, cpu_w)
}

fn build_trim_ladder(
    target_gpu_w: i64,
    target_cpu_w: i64,
    env: &BudgetEnvelope,
) -> Vec<(i64, i64, i64)> {
    let mut steps = vec![(target_gpu_w, target_cpu_w, AUX_P0)];

    let mut cur_cpu = target_cpu_w;
    if env.has_cpu_ppt_ctrl {
        while cur_cpu > env.cpu_floor_w {
            cur_cpu = env.cpu_floor_w.max(cur_cpu - 5);
            steps.push((target_gpu_w, cur_cpu, AUX_P0));
        }
    }

    let mut cur_gpu = target_gpu_w;
    if env.has_ctgp_ctrl {
        while cur_gpu > env.gpu_min_w {
            cur_gpu = env.gpu_min_w.max(cur_gpu - 5);
            steps.push((cur_gpu, cur_cpu, AUX_P0));
        }
    }

    steps.push((target_gpu_w.min(30), env.cpu_floor_w, AUX_P1));
    steps.push((target_gpu_w.min(20), env.cpu_floor_w, AUX_P2));

    let mut deduped: Vec<(i64, i64, i64)> = Vec::new();
    for step in steps {
        if deduped.last() != Some(&step) {
            deduped.push(step);
        }
    }
    deduped
}

fn cfg_i64(cfg: &JsonValue, key: &str) -> Option<i64> {
    cfg.get_i64(key)
}

fn cfg_bool(cfg: &JsonValue, key: &str) -> Option<bool> {
    match cfg.get(key) {
        Some(JsonValue::Bool(b)) => Some(*b),
        Some(JsonValue::Int(n)) => Some(*n != 0),
        Some(JsonValue::Float(f)) => Some(*f != 0.0),
        _ => None,
    }
}

fn cfg_pct(cfg: &JsonValue) -> i64 {
    match cfg_i64(cfg, "usbc_buffer_pct") {
        Some(v) if v != 0 => v,
        _ => DEFAULT_BUFFER_PCT,
    }
}

fn valid_profile(p: i64) -> bool {
    (0..=3).contains(&p)
}

#[derive(Default)]
struct Details {
    ac_online: Option<bool>,
    usbc_online: Option<bool>,
    wattage_source: Option<String>,
    negotiated_current_a: Option<f64>,
    bat_present: Option<bool>,
    bat_status: Option<String>,
    bat_capacity: Option<i64>,
    bat_power_w: Option<f64>,
    default_tgp_w: Option<i64>,
    max_constraint_w: Option<i64>,
    has_ctgp_ctrl: Option<bool>,
    has_cpu_ppt_ctrl: Option<bool>,
    has_dyn_boost_ctrl: Option<bool>,
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

impl Details {
    fn parse(lines: &[String]) -> Self {
        let mut d = Details::default();
        for line in lines {
            let Some((key, value)) = line
                .split_once('=')
                .or_else(|| line.split_once(':'))
            else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase().replace('-', "_");
            let value = value.trim();
            match key.as_str() {
                "ac_online" => d.ac_online = parse_bool(value),
                "usbc_online" => d.usbc_online = parse_bool(value),
                "wattage_source" => d.wattage_source = Some(value.to_string()),
                "negotiated_current_a" => d.negotiated_current_a = value.parse().ok(),
                "bat_present" => d.bat_present = parse_bool(value),
                "bat_status" => d.bat_status = Some(value.to_string()),
                "bat_capacity" => d.bat_capacity = value.parse().ok(),
                "bat_power_w" => d.bat_power_w = value.parse().ok(),
                "default_tgp_w" => d.default_tgp_w = value.parse().ok(),
                "max_constraint_w" => d.max_constraint_w = value.parse().ok(),
                "has_ctgp_ctrl" => d.has_ctgp_ctrl = parse_bool(value),
                "has_cpu_ppt_ctrl" => d.has_cpu_ppt_ctrl = parse_bool(value),
                "has_dyn_boost_ctrl" => d.has_dyn_boost_ctrl = parse_bool(value),
                _ => {}
            }
        }
        d
    }
}

#[derive(Default)]
struct Battery {
    present: bool,
    status: String,
    capacity: Option<i64>,
    power_w: Option<f64>,
}

#[derive(Default)]
struct Snapshot {
    mode: String,
    enabled: bool,
    active: bool,
    power_source: String,
    ac_online: bool,
    usbc_online: bool,
    detected_wattage_w: Option<i64>,
    wattage_source: String,
    negotiated_current_a: Option<f64>,
    buffer_pct: i64,
    buffer_w: i64,
    silicon_budget_w: i64,
    gpu_min_w: i64,
    gpu_max_w: i64,
    target_gpu_w: i64,
    target_cpu_w: i64,
    applied_gpu_w: Option<i64>,
    applied_cpu_w: Option<i64>,
    aux_state: Option<i64>,
    trim_level: i64,
    trim_max_level: i64,
    bat_present: bool,
    bat_status: String,
    bat_capacity: Option<i64>,
    bat_power_w: Option<f64>,
    default_tgp_w: Option<i64>,
    max_constraint_w: Option<i64>,
    has_ctgp_ctrl: bool,
    has_cpu_ppt_ctrl: bool,
    has_dyn_boost_ctrl: bool,
    reason: String,
    last_error: String,
    updated_ts: f64,
    active_stable: bool,
    fast_poll: bool,
    auto_balance: bool,
    auto_balance_reason: String,
    fine_trim_w: i64,
    gpu_clock_cap_mhz: Option<i64>,
    nvml_limit_w: Option<i64>,
}

fn opt_i(v: Option<i64>) -> JsonValue {
    match v {
        Some(n) => JsonValue::Int(n),
        None => JsonValue::Null,
    }
}

fn opt_f(v: Option<f64>) -> JsonValue {
    match v {
        Some(n) => JsonValue::Float(n),
        None => JsonValue::Null,
    }
}

impl Snapshot {
    fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("mode", JsonValue::Str(self.mode.clone())),
            ("enabled", JsonValue::Bool(self.enabled)),
            ("active", JsonValue::Bool(self.active)),
            ("power_source", JsonValue::Str(self.power_source.clone())),
            ("ac_online", JsonValue::Bool(self.ac_online)),
            ("usbc_online", JsonValue::Bool(self.usbc_online)),
            ("detected_wattage_w", opt_i(self.detected_wattage_w)),
            ("wattage_source", JsonValue::Str(self.wattage_source.clone())),
            ("negotiated_current_a", opt_f(self.negotiated_current_a)),
            ("buffer_pct", JsonValue::Int(self.buffer_pct)),
            ("buffer_w", JsonValue::Int(self.buffer_w)),
            ("silicon_budget_w", JsonValue::Int(self.silicon_budget_w)),
            ("gpu_min_w", JsonValue::Int(self.gpu_min_w)),
            ("gpu_max_w", JsonValue::Int(self.gpu_max_w)),
            ("target_gpu_w", JsonValue::Int(self.target_gpu_w)),
            ("target_cpu_w", JsonValue::Int(self.target_cpu_w)),
            ("applied_gpu_w", opt_i(self.applied_gpu_w)),
            ("applied_cpu_w", opt_i(self.applied_cpu_w)),
            ("aux_state", opt_i(self.aux_state)),
            ("trim_level", JsonValue::Int(self.trim_level)),
            ("trim_max_level", JsonValue::Int(self.trim_max_level)),
            ("bat_present", JsonValue::Bool(self.bat_present)),
            ("bat_status", JsonValue::Str(self.bat_status.clone())),
            ("bat_capacity", opt_i(self.bat_capacity)),
            ("bat_power_w", opt_f(self.bat_power_w)),
            ("default_tgp_w", opt_i(self.default_tgp_w)),
            ("max_constraint_w", opt_i(self.max_constraint_w)),
            ("has_ctgp_ctrl", JsonValue::Bool(self.has_ctgp_ctrl)),
            ("has_cpu_ppt_ctrl", JsonValue::Bool(self.has_cpu_ppt_ctrl)),
            ("has_dyn_boost_ctrl", JsonValue::Bool(self.has_dyn_boost_ctrl)),
            ("reason", JsonValue::Str(self.reason.clone())),
            ("last_error", JsonValue::Str(self.last_error.clone())),
            ("updated_ts", JsonValue::Float(self.updated_ts)),
            ("active_stable", JsonValue::Bool(self.active_stable)),
            ("fast_poll", JsonValue::Bool(self.fast_poll)),
            ("auto_balance", JsonValue::Bool(self.auto_balance)),
            (
                "auto_balance_reason",
                JsonValue::Str(self.auto_balance_reason.clone()),
            ),
            ("fine_trim_w", JsonValue::Int(self.fine_trim_w)),
            ("gpu_clock_cap_mhz", opt_i(self.gpu_clock_cap_mhz)),
            ("nvml_limit_w", opt_i(self.nvml_limit_w)),
        ])
    }
}

#[derive(PartialEq)]
struct Sig {
    source: String,
    watts: Option<i64>,
    enabled: bool,
    target_gpu: i64,
    target_cpu: i64,
    applied_gpu: Option<i64>,
    applied_cpu: Option<i64>,
    aux: Option<i64>,
    trim: i64,
    error: String,
    mode: String,
    buffer_w: i64,
    silicon: i64,
    gpu_min: i64,
    gpu_max: i64,
}

impl Sig {
    fn from_snapshot(s: &Snapshot) -> Self {
        Sig {
            source: s.power_source.clone(),
            watts: s.detected_wattage_w,
            enabled: s.enabled,
            target_gpu: s.target_gpu_w,
            target_cpu: s.target_cpu_w,
            applied_gpu: s.applied_gpu_w,
            applied_cpu: s.applied_cpu_w,
            aux: s.aux_state,
            trim: s.trim_level,
            error: s.last_error.clone(),
            mode: s.mode.clone(),
            buffer_w: s.buffer_w,
            silicon: s.silicon_budget_w,
            gpu_min: s.gpu_min_w,
            gpu_max: s.gpu_max_w,
        }
    }
}

fn fast_poll_for(s: &Snapshot) -> bool {
    s.enabled
        && s.power_source == "usbc_pd"
        && (s.mode == "settling"
            || s.mode == "auto_trimmed"
            || (s.mode == "active" && (!s.active_stable || s.auto_balance)))
}

pub struct Usbc {
    usbc_attached_at: Option<f64>,
    reassert_done: bool,
    aux_fail_at: Option<f64>,
    applied: bool,
    applied_gpu_w: Option<i64>,
    applied_cpu_w: Option<i64>,
    applied_aux_state: Option<i64>,
    nvml_limit_w: Option<i64>,
    last_applied_profile: Option<i64>,
    stock_profile: Option<i64>,
    trim_level: i64,
    drain_since: Option<f64>,
    recover_since: Option<f64>,
    last_trim_at: f64,
    auto_balance_gpu_w: Option<i64>,
    auto_balance_base_key: Option<(i64, i64, Option<i64>)>,
    ema_gpu_util: Option<f64>,
    ema_gpu_w: Option<f64>,
    ema_cpu_w: Option<f64>,
    ema_cpu_top2: Option<f64>,
    dyn_boost_cross_ticks: u32,
    fine_trim_w: i64,
    fine_drain_since: Option<f64>,
    fine_recover_since: Option<f64>,
    last_fine_trim_at: f64,
    gpu_clock_cap_mhz: Option<i64>,
    clock_drain_since: Option<f64>,
    clock_recover_since: Option<f64>,
    last_clock_trim_at: f64,
    auto_balance_reason: String,
    last_error: String,
    active_stable: bool,
    last_change_at: f64,
    last_sig: Option<Sig>,
    last: Snapshot,
}

impl Default for Usbc {
    fn default() -> Self {
        Usbc {
            usbc_attached_at: None,
            reassert_done: false,
            aux_fail_at: None,
            applied: false,
            applied_gpu_w: None,
            applied_cpu_w: None,
            applied_aux_state: None,
            nvml_limit_w: None,
            last_applied_profile: None,
            stock_profile: None,
            trim_level: 0,
            drain_since: None,
            recover_since: None,
            last_trim_at: 0.0,
            auto_balance_gpu_w: None,
            auto_balance_base_key: None,
            ema_gpu_util: None,
            ema_gpu_w: None,
            ema_cpu_w: None,
            ema_cpu_top2: None,
            dyn_boost_cross_ticks: 0,
            fine_trim_w: 0,
            fine_drain_since: None,
            fine_recover_since: None,
            last_fine_trim_at: 0.0,
            gpu_clock_cap_mhz: None,
            clock_drain_since: None,
            clock_recover_since: None,
            last_clock_trim_at: 0.0,
            auto_balance_reason: String::new(),
            last_error: String::new(),
            active_stable: false,
            last_change_at: 0.0,
            last_sig: None,
            last: Snapshot::default(),
        }
    }
}

impl Usbc {
    pub fn new() -> Self {
        Self::default()
    }

    /// Active CPU power budget (W) when USB-C PD budgeting is currently
    /// enforced, or `None` when not enforcing.
    pub fn active_cpu_budget_w(&self) -> Option<u32> {
        if self.applied {
            self.applied_cpu_w.and_then(|w| u32::try_from(w).ok())
        } else {
            None
        }
    }

    /// Active dynamic GPU max-clock cap (MHz) applied by USB-C zero-drain
    /// trimming below the 50 W `AUX_P0` GPU floor, or `None` when uncapped.
    pub fn gpu_clock_cap_mhz(&self) -> Option<i64> {
        if self.applied {
            self.gpu_clock_cap_mhz
        } else {
            None
        }
    }

    /// True when USB-C Power Budget is actively using Dynamic Boost (>60 W GPU),
    /// which requires `nvidia-powerd.service` to remain running.
    pub fn needs_nvidia_powerd(&self) -> bool {
        self.applied && self.nvml_limit_w.is_some()
    }

    pub fn fast_poll_needed(&self) -> bool {
        fast_poll_for(&self.last)
    }

    /// Desired polling cadence in seconds while USB-C Power Budget is active.
    /// Uses 1.0 s for responsive closed-loop Auto-Balance v2, 2.0 s for normal
    /// fast-poll settling/trimming, or `None` when settled.
    pub fn poll_cadence_sec(&self) -> Option<f64> {
        if !self.fast_poll_needed() {
            return None;
        }
        if self.last.auto_balance && self.last.mode == "active" {
            Some(1.0)
        } else {
            Some(2.0)
        }
    }

    /// `usbc_power.shutdown`: restore the stock ACPI profile before the core
    /// exits or suspends while a budget is applied.
    pub fn shutdown(&mut self, io: &mut dyn UsbcIo, cfg: &JsonValue) {
        if !self.applied {
            return;
        }
        let (kind, _, _) = io.power_source();
        let enabled = cfg.truthy_key("usbc_power_budget_enabled");
        let live = io.acpi_profile();
        self.restore_stock(io, cfg, live, &kind, enabled);
        self.reset_applied_tracking();
    }

    pub fn state(&self) -> JsonValue {
        self.last.to_json()
    }

    fn reset_applied_tracking(&mut self) {
        self.applied = false;
        self.applied_gpu_w = None;
        self.applied_cpu_w = None;
        self.applied_aux_state = None;
        self.nvml_limit_w = None;
        self.last_applied_profile = None;
        self.stock_profile = None;
        self.trim_level = 0;
        self.drain_since = None;
        self.recover_since = None;
        self.reassert_done = false;
        self.auto_balance_gpu_w = None;
        self.auto_balance_base_key = None;
        self.ema_gpu_util = None;
        self.ema_gpu_w = None;
        self.ema_cpu_w = None;
        self.ema_cpu_top2 = None;
        self.dyn_boost_cross_ticks = 0;
        self.fine_trim_w = 0;
        self.fine_drain_since = None;
        self.fine_recover_since = None;
        self.last_fine_trim_at = 0.0;
        self.gpu_clock_cap_mhz = None;
        self.clock_drain_since = None;
        self.clock_recover_since = None;
        self.last_clock_trim_at = 0.0;
        self.auto_balance_reason.clear();
    }

    fn restore_stock(
        &mut self,
        io: &mut dyn UsbcIo,
        cfg: &JsonValue,
        live_profile: Option<i64>,
        kind: &str,
        enabled: bool,
    ) {
        // Config mirrors the daemon's applied-profile shadow (automation and
        // user switches update it), so it wins over the profile captured at
        // engage time. Python passed the same shadow into `_restore_stock`.
        let mut restore = cfg_i64(cfg, "acpi_profile").filter(|p| valid_profile(*p));
        if restore.is_none() {
            restore = self.stock_profile;
        }
        if restore.is_none() {
            restore = live_profile;
        }
        let id = restore.filter(|p| valid_profile(*p)).unwrap_or(1);
        // Writing the profile reloads stock EC PPT/NPCF limits (WMBD 0xED),
        // which also clears the trims the budget applied.
        if !io.set_acpi_profile(id) {
            io.log("usbc: failed restoring stock ACPI profile");
        }
        if io.gpu_state().1 == "active" {
            if self.nvml_limit_w.is_some() {
                let _ = io.set_gpu_power_limit(None);
            }
            if kind == "barrel_ac" && self.applied_aux_state != Some(AUX_P0) {
                let _ = io.set_aux(AUX_P0);
            } else if !enabled && kind == "usbc_pd" {
                let _ = io.set_aux(AUX_P1);
            }
        }
    }

    fn update_trim_level(&mut self, now: f64, bat: &Battery, max_level: i64) {
        self.trim_level = self.trim_level.clamp(0, max_level);
        let critical_low = bat.present
            && bat
                .capacity
                .map(|cap| cap < CRITICAL_BAT_PCT)
                .unwrap_or(false);
        let draining = critical_low
            || (bat.present
                && bat.status.eq_ignore_ascii_case("discharging")
                && bat
                    .power_w
                    .map(|p| p <= -DRAIN_THRESHOLD_W)
                    .unwrap_or(false));
        if draining {
            self.recover_since = None;
            if self.drain_since.is_none() {
                self.drain_since = Some(now);
            }
            let sustained = critical_low
                || (now - self.drain_since.unwrap_or(now)) >= DRAIN_SUSTAIN_SEC;
            let cooled =
                (now - self.last_trim_at) >= TRIM_COOLDOWN_SEC || self.last_trim_at == 0.0;
            if sustained && cooled && self.trim_level < max_level {
                self.trim_level += 1;
                self.last_trim_at = now;
                self.drain_since = Some(now);
            }
            return;
        }

        self.drain_since = None;
        if self.trim_level > 0 {
            let power_ok = bat.power_w.map(|p| p >= -0.5).unwrap_or(true);
            let cap_ok = bat
                .capacity
                .map(|c| c >= CRITICAL_BAT_PCT + 3)
                .unwrap_or(true);
            if power_ok && cap_ok {
                if self.recover_since.is_none() {
                    self.recover_since = Some(now);
                }
                if (now - self.recover_since.unwrap_or(now)) >= RECOVER_SUSTAIN_SEC {
                    self.trim_level -= 1;
                    self.recover_since = Some(now);
                }
            } else {
                self.recover_since = None;
            }
        } else {
            self.recover_since = None;
        }
    }

    fn update_fine_trim(&mut self, now: f64, bat: &Battery, max_fine_trim_w: i64) {
        self.fine_trim_w = self.fine_trim_w.clamp(0, max_fine_trim_w);
        if !bat.present {
            return;
        }
        let draining_soft = bat.status.eq_ignore_ascii_case("discharging")
            && bat.power_w.map(|p| p <= -1.0).unwrap_or(false);
        if draining_soft {
            self.fine_recover_since = None;
            if self.fine_drain_since.is_none() {
                self.fine_drain_since = Some(now);
            }
            let sustained = (now - self.fine_drain_since.unwrap_or(now)) >= 4.0;
            let cooled = (now - self.last_fine_trim_at) >= 4.0 || self.last_fine_trim_at == 0.0;
            if sustained && cooled && self.fine_trim_w < max_fine_trim_w {
                let drain = -bat.power_w.unwrap_or(0.0);
                let step = if drain >= 7.0 {
                    3
                } else if drain >= 3.5 {
                    2
                } else {
                    1
                };
                self.fine_trim_w = (self.fine_trim_w + step).min(max_fine_trim_w);
                self.last_fine_trim_at = now;
                self.fine_drain_since = Some(now);
            }
            return;
        }

        self.fine_drain_since = None;
        if self.fine_trim_w > 0 && self.gpu_clock_cap_mhz.is_none() {
            let surplus = bat.power_w.map(|p| p >= 1.5).unwrap_or(false);
            if surplus {
                if self.fine_recover_since.is_none() {
                    self.fine_recover_since = Some(now);
                }
                if (now - self.fine_recover_since.unwrap_or(now)) >= 10.0 {
                    self.fine_trim_w -= 1;
                    self.fine_recover_since = Some(now);
                }
            } else {
                self.fine_recover_since = None;
            }
        } else {
            self.fine_recover_since = None;
        }
    }

    fn update_auto_balance(
        &mut self,
        now: f64,
        io: &mut dyn UsbcIo,
        bat: &Battery,
        desired_raw: i64,
        detected_w: Option<i64>,
        env: &BudgetEnvelope,
    ) {
        if self.trim_level > 0 {
            self.dyn_boost_cross_ticks = 0;
            self.auto_balance_reason = "trim_active".to_string();
            return;
        }

        // Closed-loop 1–3 W battery zero-drain trim (adapts automatically to
        // internal display brightness vs external monitor; allows CPU STAPM
        // down to MIN_CPU_TRIM_WATTS = 6 W when CPU has headroom).
        let max_fine_trim =
            (env.silicon_budget_w - (env.gpu_min_w + MIN_CPU_TRIM_WATTS)).clamp(0, 34);
        let prev_fine_trim = self.fine_trim_w;
        self.update_fine_trim(now, bat, max_fine_trim);
        let fine_trim_delta = (self.fine_trim_w - prev_fine_trim).max(0);

        let eff_silicon = (env.silicon_budget_w - self.fine_trim_w)
            .max(env.gpu_min_w + MIN_CPU_TRIM_WATTS);
        let eff_gpu_max = env
            .gpu_max_w
            .min(eff_silicon - MIN_CPU_TRIM_WATTS)
            .max(env.gpu_min_w);

        let base_key = (desired_raw, env.silicon_budget_w, detected_w);
        if self.auto_balance_base_key != Some(base_key) || self.auto_balance_gpu_w.is_none() {
            let (base_gpu, _) = clamp_split(desired_raw, env);
            self.auto_balance_gpu_w = Some(base_gpu.clamp(env.gpu_min_w, eff_gpu_max));
            self.auto_balance_base_key = Some(base_key);
            self.ema_gpu_util = None;
            self.ema_gpu_w = None;
            self.ema_cpu_w = None;
            self.ema_cpu_top2 = None;
            self.dyn_boost_cross_ticks = 0;
            self.auto_balance_reason = "balanced".to_string();
            return;
        }

        let cur_gpu = self
            .auto_balance_gpu_w
            .unwrap_or(env.default_gpu_w)
            .clamp(env.gpu_min_w, eff_gpu_max);
        self.auto_balance_gpu_w = Some(cur_gpu);
        let cur_cpu = (eff_silicon - cur_gpu).max(MIN_CPU_TRIM_WATTS);

        let Some(sample) = io.sample_load() else {
            return;
        };

        // Short EMA (~2 s response window at 1 s cadence).
        const ALPHA: f64 = 0.45;
        let ema = |prev: Option<f64>, v: f64| match prev {
            Some(p) => p * (1.0 - ALPHA) + v * ALPHA,
            None => v,
        };
        let gpu_util = ema(self.ema_gpu_util, sample.gpu_util_pct);
        let gpu_w = ema(self.ema_gpu_w, sample.gpu_w);
        let cpu_w = ema(self.ema_cpu_w, sample.cpu_w);
        let cpu_top2 = ema(self.ema_cpu_top2, sample.cpu_top2_pct.max(sample.cpu_busy_pct));
        self.ema_gpu_util = Some(gpu_util);
        self.ema_gpu_w = Some(gpu_w);
        self.ema_cpu_w = Some(cpu_w);
        self.ema_cpu_top2 = Some(cpu_top2);

        let gpu_hungry = gpu_w >= (cur_gpu as f64 - 3.0) || gpu_util >= 90.0;
        let cpu_hungry = (sample.cpu_w > 0.5 && cpu_w >= (cur_cpu as f64 - 2.0)) || cpu_top2 >= 90.0;
        let cpu_headroom = if sample.cpu_w > 0.5 {
            (cur_cpu as f64 - cpu_w).max(0.0)
        } else if cpu_top2 < 65.0 {
            3.0
        } else {
            0.0
        };
        let gpu_headroom = (cur_gpu as f64 - gpu_w).max(0.0);

        // Sub-50 W GPU clock-cap trim: once GPU is at the 50 W AUX_P0 floor and
        // battery is still draining, trim GPU max clock (-45/-75 MHz) instead of
        // starving a bottlenecked CPU or hitting the 30 W AUX_P1 cliff.
        let draining_soft = bat.present
            && bat.status.eq_ignore_ascii_case("discharging")
            && bat.power_w.map(|p| p <= -1.0).unwrap_or(false);
        let surplus = bat.present && bat.power_w.map(|p| p >= 1.5).unwrap_or(false);

        if cur_gpu <= env.gpu_min_w && draining_soft && (cur_cpu <= MIN_CPU_TRIM_WATTS || (cpu_hungry && (!gpu_hungry || gpu_headroom >= 2.0))) {
            self.clock_recover_since = None;
            if self.clock_drain_since.is_none() {
                self.clock_drain_since = Some(now);
            }
            let sustained = (now - self.clock_drain_since.unwrap_or(now)) >= 4.0;
            let cooled = (now - self.last_clock_trim_at) >= 4.0 || self.last_clock_trim_at == 0.0;
            if sustained && cooled {
                let drain = -bat.power_w.unwrap_or(0.0);
                let step = if drain >= 3.5 { 75 } else { 45 };
                let cur_cap = self.gpu_clock_cap_mhz.unwrap_or_else(|| {
                    sample
                        .gpu_clock_mhz
                        .filter(|c| *c >= GPU_CLOCK_CAP_MIN_MHZ + 60)
                        .unwrap_or(2160)
                });
                let next_cap = (cur_cap - step).clamp(GPU_CLOCK_CAP_MIN_MHZ, GPU_CLOCK_CAP_MAX_MHZ);
                self.gpu_clock_cap_mhz = Some(next_cap);
                self.last_clock_trim_at = now;
                self.clock_drain_since = Some(now);
                self.auto_balance_reason = "clock_trim".to_string();
            }
            return;
        } else {
            self.clock_drain_since = None;
        }

        if let Some(cur_cap) = self.gpu_clock_cap_mhz {
            if surplus {
                if self.clock_recover_since.is_none() {
                    self.clock_recover_since = Some(now);
                }
                if (now - self.clock_recover_since.unwrap_or(now)) >= 8.0 {
                    let next_cap = cur_cap + 45;
                    if next_cap >= GPU_CLOCK_CAP_RELEASE_MHZ {
                        self.gpu_clock_cap_mhz = None;
                    } else {
                        self.gpu_clock_cap_mhz = Some(next_cap);
                    }
                    self.clock_recover_since = Some(now);
                }
            } else {
                self.clock_recover_since = None;
            }
            return;
        }

        // When zero-drain trim just reduced total silicon by `fine_trim_delta`,
        // take it from whichever chip suffers less: if CPU is the bottleneck
        // (or GPU has headroom), trim GPU to protect CPU; otherwise keep GPU
        // steady so the trim comes from CPU first.
        if fine_trim_delta > 0 && cpu_hungry && (!gpu_hungry || gpu_headroom >= 3.0) {
            let trimmed_gpu = (cur_gpu - fine_trim_delta).max(env.gpu_min_w);
            self.auto_balance_gpu_w = Some(trimmed_gpu);
            self.auto_balance_reason = "cpu_bound".to_string();
            return;
        }

        let boost_lo = env.gpu_min_w + MAX_CTGP_OFFSET_W; // 60 W
        let boost_hi = env.gpu_min_w + DYN_BOOST_STEP_W; // 65 W

        if gpu_hungry && (!cpu_hungry || cpu_headroom >= 3.0) && cur_gpu < eff_gpu_max {
            let step = (cpu_headroom.round() as i64).clamp(1, 3);
            let mut next = (cur_gpu + step).min(eff_gpu_max);
            // Crossing 60 -> 65 W toggles gpu_dynamic_boost: require 3 ticks
            // hysteresis and jump cleanly across the 61..64 W hardware gap.
            if env.has_dyn_boost_ctrl && cur_gpu <= boost_lo && next > boost_lo {
                self.dyn_boost_cross_ticks = self.dyn_boost_cross_ticks.saturating_add(1);
                if self.dyn_boost_cross_ticks < 3 {
                    next = boost_lo;
                } else {
                    self.dyn_boost_cross_ticks = 0;
                    next = boost_hi.min(eff_gpu_max);
                }
            } else {
                self.dyn_boost_cross_ticks = 0;
            }
            if next != cur_gpu {
                self.auto_balance_gpu_w = Some(next);
            }
            self.auto_balance_reason = "gpu_bound".to_string();
        } else if cpu_hungry && (!gpu_hungry || gpu_headroom >= 4.0) && cur_gpu > env.gpu_min_w {
            let step = (gpu_headroom.round() as i64).clamp(1, 3);
            let mut next = (cur_gpu - step).max(env.gpu_min_w);
            if env.has_dyn_boost_ctrl && cur_gpu >= boost_hi && next < boost_hi {
                self.dyn_boost_cross_ticks = self.dyn_boost_cross_ticks.saturating_add(1);
                if self.dyn_boost_cross_ticks < 3 {
                    next = boost_hi;
                } else {
                    self.dyn_boost_cross_ticks = 0;
                    next = boost_lo.max(env.gpu_min_w);
                }
            } else {
                self.dyn_boost_cross_ticks = 0;
            }
            if next != cur_gpu {
                self.auto_balance_gpu_w = Some(next);
            }
            self.auto_balance_reason = "cpu_bound".to_string();
        } else {
            self.dyn_boost_cross_ticks = 0;
            self.auto_balance_reason = "balanced".to_string();
        }
    }

    pub fn tick(&mut self, io: &mut dyn UsbcIo) {
        let now = io.now();
        let cfg = io.cfg();
        let enabled = cfg.truthy_key("usbc_power_budget_enabled");
        let (kind, watts, detail_lines) = io.power_source();
        let details = Details::parse(&detail_lines);
        let (present, runtime) = io.gpu_state();
        let acpi = io.acpi_profile();

        let ac_online = details.ac_online.unwrap_or(kind != "battery");
        let usbc_online = details
            .usbc_online
            .unwrap_or(kind == "usbc_pd");
        let detected_w = if watts > 0 { Some(watts) } else { None };
        let wattage_source = details.wattage_source.clone().unwrap_or_else(|| {
            if detected_w.is_some() {
                "exact".to_string()
            } else {
                "unknown".to_string()
            }
        });
        let bat = Battery {
            present: details.bat_present.unwrap_or(false),
            status: details
                .bat_status
                .clone()
                .unwrap_or_else(|| "Unknown".to_string()),
            capacity: details.bat_capacity,
            power_w: details.bat_power_w,
        };

        let has_acpi = acpi.is_some();
        let has_cpu_ppt = has_acpi
            && details
                .has_cpu_ppt_ctrl
                .or(cfg_bool(&cfg, "has_cpu_ppt_ctrl"))
                .unwrap_or(false);
        let has_ctgp = has_acpi
            && details
                .has_ctgp_ctrl
                .or(cfg_bool(&cfg, "has_ctgp_ctrl"))
                .unwrap_or(false);
        let has_dyn_boost = has_acpi
            && details
                .has_dyn_boost_ctrl
                .or(cfg_bool(&cfg, "has_dyn_boost_ctrl"))
                .unwrap_or(false);
        let has_nv = present;

        let default_tgp_w = details
            .default_tgp_w
            .or(cfg_i64(&cfg, "default_tgp_w"));
        let max_constraint_w = details
            .max_constraint_w
            .or(cfg_i64(&cfg, "max_constraint_w"));
        let auto_balance = cfg_bool(&cfg, "usbc_auto_balance").unwrap_or(true);
        let eff_buf_pct = if auto_balance {
            MIN_BUFFER_PCT
        } else {
            cfg_pct(&cfg)
        };
        let env = compute_budget_envelope(
            detected_w,
            default_tgp_w,
            max_constraint_w,
            has_ctgp,
            has_cpu_ppt,
            has_dyn_boost,
            has_nv,
            eff_buf_pct,
        );

        let pd_ready = kind == "usbc_pd" && ac_online;
        if pd_ready {
            if self.usbc_attached_at.is_none() {
                self.usbc_attached_at = Some(now);
                self.reassert_done = false;
            }
        } else {
            self.usbc_attached_at = None;
            self.reassert_done = false;
        }

        let desired_raw = cfg_i64(&cfg, "usbc_gpu_budget_w")
            .filter(|v| *v != 0)
            .unwrap_or(if env.default_gpu_w != 0 {
                env.default_gpu_w
            } else {
                55
            });
        let gated = present && runtime == "gated_off";
        let should_engage = enabled
            && pd_ready
            && env.supported
            && present
            && !gated
            && runtime == "active";

        if !auto_balance {
            self.auto_balance_gpu_w = None;
            self.auto_balance_base_key = None;
            self.ema_gpu_util = None;
            self.ema_gpu_w = None;
            self.ema_cpu_w = None;
            self.ema_cpu_top2 = None;
            self.dyn_boost_cross_ticks = 0;
            self.fine_trim_w = 0;
            self.fine_drain_since = None;
            self.fine_recover_since = None;
            self.gpu_clock_cap_mhz = None;
            self.clock_drain_since = None;
            self.clock_recover_since = None;
            self.auto_balance_reason = "disabled".to_string();
        } else if should_engage && self.applied && env.supported {
            self.update_auto_balance(now, io, &bat, desired_raw, detected_w, &env);
        }

        let eff_env = if auto_balance && env.supported && self.fine_trim_w > 0 {
            let mut e = env;
            e.cpu_floor_w = MIN_CPU_TRIM_WATTS;
            e.silicon_budget_w = (env.silicon_budget_w - self.fine_trim_w)
                .max(env.gpu_min_w + MIN_CPU_TRIM_WATTS);
            e.gpu_max_w = env
                .gpu_max_w
                .min(e.silicon_budget_w - MIN_CPU_TRIM_WATTS)
                .max(env.gpu_min_w);
            e
        } else {
            env
        };

        let effective_desired_gpu = if auto_balance {
            self.auto_balance_gpu_w.unwrap_or(desired_raw)
        } else {
            desired_raw
        };
        let (target_gpu_w, mut target_cpu_w, ladder) = if eff_env.supported {
            let (gpu, mut cpu) = clamp_split(effective_desired_gpu, &eff_env);
            // Unspent-watt borrowing: when GPU draw is well below its cap, let
            // CPU float up within the remaining silicon budget instead of
            // sitting strangled at 10 W during menus/loading/light scenes.
            if auto_balance && self.trim_level == 0 {
                if let Some(gpu_w_ema) = self.ema_gpu_w {
                    if (gpu as f64 - gpu_w_ema) >= 5.0 {
                        let avail_cpu = (eff_env.silicon_budget_w - gpu_w_ema.ceil() as i64 - 2)
                            .clamp(cpu, 45);
                        cpu = avail_cpu;
                    }
                }
            }
            (gpu, cpu, build_trim_ladder(gpu, cpu, &eff_env))
        } else {
            (eff_env.gpu_min_w, eff_env.cpu_floor_w, Vec::new())
        };
        let _ = &mut target_cpu_w;

        let trim_max_level = ladder.len().saturating_sub(1) as i64;
        let mode: String;

        if !should_engage {
            let gpu_just_asleep = enabled
                && pd_ready
                && env.supported
                && present
                && !gated
                && runtime == "suspended";
            if self.applied {
                // Never act while the rail is gated or the GPU is simply
                // sleeping in D3cold on USB-C PD: writing WMBD 0xED wakes
                // nvidia-powerd -> dGPU and creates a 24s wake loop.
                if !gated && !gpu_just_asleep {
                    self.restore_stock(io, &cfg, acpi, &kind, enabled);
                    self.reset_applied_tracking();
                }
            }

            mode = if !enabled {
                "off"
            } else if kind == "battery" {
                "standby_battery"
            } else if kind == "barrel_ac" {
                "standby_barrel"
            } else if !present {
                "unsupported_gpu"
            } else if gated {
                "standby_gpu_gated"
            } else if !env.supported {
                if env.reason == "charger_too_small"
                    || env.reason == "unknown_charger_wattage"
                {
                    "unsupported_charger"
                } else {
                    "unsupported_gpu"
                }
            } else if !ac_online {
                "settling"
            } else {
                "standby_gpu_asleep"
            }
            .to_string();
        } else {
            let attached_for = now - self.usbc_attached_at.unwrap_or(now);
            if attached_for < ATTACH_SETTLE_SEC {
                mode = "settling".to_string();
            } else {
                if self.applied {
                    let aux_p0_max_level = ladder
                        .iter()
                        .rposition(|(_, _, aux)| *aux == AUX_P0)
                        .unwrap_or(0) as i64;
                    let low_bat = bat.present
                        && bat.capacity.map(|c| c <= 25).unwrap_or(false);
                    let severe_drain = bat.present
                        && bat.status.eq_ignore_ascii_case("discharging")
                        && bat.power_w.map(|p| p <= -10.0).unwrap_or(false)
                        && self.drain_since.map(|t| now - t >= 30.0).unwrap_or(false);
                    if auto_balance {
                        // Auto-Balance handles smooth 1–3 W drain trimming inside AUX_P0;
                        // only fall back to the emergency AUX_P1/P2 ladder if we're already
                        // at the AUX_P0 floor and facing low battery or severe drain.
                        let at_p0_floor =
                            eff_env.silicon_budget_w <= env.gpu_min_w + env.cpu_floor_w;
                        if at_p0_floor && (low_bat || severe_drain) {
                            self.update_trim_level(now, &bat, trim_max_level);
                        } else {
                            self.trim_level = 0;
                        }
                    } else {
                        let eff_max_level = if low_bat || severe_drain {
                            trim_max_level
                        } else {
                            aux_p0_max_level
                        };
                        self.update_trim_level(now, &bat, eff_max_level);
                    }
                }
                let idx = self.trim_level.clamp(0, trim_max_level) as usize;
                let (eff_gpu_w, eff_cpu_w, eff_aux) = ladder
                    .get(idx)
                    .copied()
                    .unwrap_or((target_gpu_w, target_cpu_w, AUX_P0));

                // Drift: an out-of-band profile switch reloads stock NPCF
                // limits, as does anything changing Dynamic Boost.
                // Dynamic Boost adds +15 W on top of Base TGP + cTGP (0..=10 W):
                //   50..=60 W => dyn_boost=false, ctgp = target - 50
                //   65..=75 W => dyn_boost=true,  ctgp = target - 65
                let want_dyn_boost =
                    env.has_dyn_boost_ctrl && eff_gpu_w >= env.gpu_min_w + DYN_BOOST_STEP_W;
                let expected_ctgp = if want_dyn_boost {
                    (eff_gpu_w - env.gpu_min_w - DYN_BOOST_STEP_W).clamp(0, MAX_CTGP_OFFSET_W)
                } else {
                    (eff_gpu_w - env.gpu_min_w).clamp(0, MAX_CTGP_OFFSET_W)
                };
                let dyn_drift =
                    env.has_dyn_boost_ctrl && io.npcf_dynamic_boost() != Some(want_dyn_boost);
                let ctgp_drift =
                    env.has_ctgp_ctrl && io.npcf_ctgp_offset() != Some(expected_ctgp);
                let profile_changed = acpi.is_some() && acpi != self.last_applied_profile;
                let profile_drift = !env.has_ctgp_ctrl && acpi != Some(PROFILE_QUIET);
                let reassert_due =
                    !self.reassert_done && attached_for >= ATTACH_REASSERT_SEC;
                let applied_tuple =
                    (self.applied_gpu_w, self.applied_cpu_w, self.applied_aux_state);
                let aux_in_backoff = self
                    .aux_fail_at
                    .map(|t| now - t < 60.0)
                    .unwrap_or(false);
                let need_apply = !aux_in_backoff
                    && (!self.applied
                        || applied_tuple
                            != (Some(eff_gpu_w), Some(eff_cpu_w), Some(eff_aux))
                        || profile_changed
                        || dyn_drift
                        || ctgp_drift
                        || profile_drift
                        || reassert_due);

                if need_apply {
                    if self.stock_profile.is_none() {
                        self.stock_profile = cfg_i64(&cfg, "acpi_profile")
                            .filter(|p| valid_profile(*p))
                            .or(acpi)
                            .or(Some(1));
                    }
                    // Constrain EC/CPU/Dynamic-Boost before unlocking AUX P0.
                    // With cTGP available the fan profile stays the user's;
                    // only hardware without cTGP falls back to QUIET.
                    let mut ok = true;
                    if !env.has_ctgp_ctrl && acpi != Some(PROFILE_QUIET) && !io.set_acpi_profile(PROFILE_QUIET) {
                        ok = false;
                    }
                    if env.has_dyn_boost_ctrl && !io.set_dynamic_boost(want_dyn_boost) {
                        ok = false;
                    }
                    if env.has_ctgp_ctrl && !io.set_ctgp_offset(expected_ctgp) {
                        ok = false;
                    }
                    if env.has_cpu_ppt_ctrl {
                        let fast_w = if auto_balance && self.trim_level == 0 {
                            (eff_cpu_w + 5).min(eff_env.silicon_budget_w.min(50))
                        } else {
                            eff_cpu_w
                        };
                        if !io.set_cpu_ppt_burst(eff_cpu_w, fast_w) {
                            ok = false;
                        }
                    }
                    if ok && want_dyn_boost {
                        io.ensure_nvidia_powerd(true);
                    }
                    if ok {
                        match io.set_aux(eff_aux) {
                            Ok(()) => {
                                self.applied = true;
                                self.aux_fail_at = None;
                                self.applied_gpu_w = Some(eff_gpu_w);
                                self.applied_cpu_w = Some(eff_cpu_w);
                                self.applied_aux_state = Some(eff_aux);
                                self.nvml_limit_w = if want_dyn_boost { Some(eff_gpu_w) } else { None };
                                self.last_applied_profile = acpi.or(self.stock_profile);
                                self.last_error.clear();
                                if attached_for >= ATTACH_REASSERT_SEC {
                                    self.reassert_done = true;
                                }
                                io.log(&format!(
                                    "usbc: engaged gpu {}W cpu {}W aux {}",
                                    eff_gpu_w, eff_cpu_w, eff_aux
                                ));
                            }
                            Err(err) => {
                                self.applied = false;
                                self.aux_fail_at = Some(now);
                                self.last_error = err.clone();
                                io.log(&format!("usbc: failed applying aux state: {err}"));
                            }
                        }
                    } else {
                        self.applied = false;
                        self.last_error = if env.has_ctgp_ctrl {
                            "trim_set_failed".to_string()
                        } else {
                            "profile_set_failed".to_string()
                        };
                        io.log("usbc: failed applying budget trims");
                    }
                }

                if self.applied {
                    mode = if self.trim_level > 0 {
                        "auto_trimmed"
                    } else {
                        "active"
                    }
                    .to_string();
                } else {
                    mode = "error".to_string();
                }
            }
        }

        let mut snap = Snapshot {
            mode,
            enabled,
            active: self.applied && should_engage,
            power_source: kind,
            ac_online,
            usbc_online,
            detected_wattage_w: detected_w,
            wattage_source,
            negotiated_current_a: details.negotiated_current_a,
            buffer_pct: env.buffer_pct,
            buffer_w: env.buffer_w,
            silicon_budget_w: env.silicon_budget_w,
            gpu_min_w: env.gpu_min_w,
            gpu_max_w: env.gpu_max_w,
            target_gpu_w,
            target_cpu_w,
            applied_gpu_w: if self.applied { self.applied_gpu_w } else { None },
            applied_cpu_w: if self.applied { self.applied_cpu_w } else { None },
            aux_state: if self.applied {
                self.applied_aux_state
            } else {
                None
            },
            trim_level: self.trim_level,
            trim_max_level,
            bat_present: bat.present,
            bat_status: bat.status,
            bat_capacity: bat.capacity,
            bat_power_w: bat.power_w,
            default_tgp_w,
            max_constraint_w,
            has_ctgp_ctrl: env.has_ctgp_ctrl,
            has_cpu_ppt_ctrl: env.has_cpu_ppt_ctrl,
            has_dyn_boost_ctrl: env.has_dyn_boost_ctrl,
            reason: env.reason.to_string(),
            last_error: self.last_error.clone(),
            updated_ts: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(now),
            active_stable: false,
            fast_poll: false,
            auto_balance,
            auto_balance_reason: if auto_balance {
                if self.auto_balance_reason.is_empty() {
                    "balanced".to_string()
                } else {
                    self.auto_balance_reason.clone()
                }
            } else {
                "disabled".to_string()
            },
            fine_trim_w: self.fine_trim_w,
            gpu_clock_cap_mhz: if self.applied {
                self.gpu_clock_cap_mhz
            } else {
                None
            },
            nvml_limit_w: if self.applied { self.nvml_limit_w } else { None },
        };

        // C1: only a settled `active` mode stops fast polling.  Source, cap,
        // aux level, trim, error and mode changes restart the 90 s window.
        let sig = Sig::from_snapshot(&snap);
        if self.last_sig.as_ref() != Some(&sig) {
            self.last_sig = Some(sig);
            self.last_change_at = now;
            self.active_stable = false;
        }
        if snap.mode == "active" {
            if self.active_stable || (now - self.last_change_at) >= ACTIVE_STABLE_SEC {
                self.active_stable = true;
            }
        } else {
            self.active_stable = false;
        }
        snap.active_stable = self.active_stable;
        snap.fast_poll = fast_poll_for(&snap);
        self.last = snap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: &str = r#"{
        "usbc_power_budget_enabled": true,
        "usbc_auto_balance": false,
        "usbc_gpu_budget_w": 99,
        "usbc_buffer_pct": 25,
        "acpi_profile": 2,
        "default_tgp_w": 50,
        "max_constraint_w": 85,
        "has_ctgp_ctrl": true,
        "has_cpu_ppt_ctrl": true,
        "has_dyn_boost_ctrl": true
    }"#;

    struct FakeIo {
        now: f64,
        kind: String,
        watts: i64,
        details: Vec<String>,
        present: bool,
        runtime: String,
        profile: Option<i64>,
        cfg_text: String,
        calls: Vec<i64>,
        logs: Vec<String>,
        ppt: Option<i64>,
        ctgp: Option<i64>,
        dyn_boost: Option<bool>,
        aux: Option<i64>,
        npcf_ctgp: Option<i64>,
        npcf_db: Option<bool>,
    }

    impl FakeIo {
        fn pd(watts: i64) -> Self {
            FakeIo {
                now: 0.0,
                kind: "usbc_pd".to_string(),
                watts,
                details: Vec::new(),
                present: true,
                runtime: "active".to_string(),
                profile: Some(2),
                cfg_text: CFG.to_string(),
                calls: Vec::new(),
                logs: Vec::new(),
                ppt: None,
                ctgp: None,
                dyn_boost: None,
                aux: None,
                npcf_ctgp: Some(0),
                npcf_db: Some(true),
            }
        }
    }

    impl UsbcIo for FakeIo {
        fn power_source(&mut self) -> (String, i64, Vec<String>) {
            (self.kind.clone(), self.watts, self.details.clone())
        }
        fn gpu_state(&mut self) -> (bool, String) {
            (self.present, self.runtime.clone())
        }
        fn acpi_profile(&mut self) -> Option<i64> {
            self.profile
        }
        fn set_acpi_profile(&mut self, id: i64) -> bool {
            self.profile = Some(id);
            self.calls.push(id);
            true
        }
        fn cfg(&mut self) -> JsonValue {
            JsonValue::parse(&self.cfg_text).expect("test cfg")
        }
        fn now(&mut self) -> f64 {
            self.now
        }
        fn log(&mut self, msg: &str) {
            self.logs.push(msg.to_string());
        }
        fn set_cpu_ppt(&mut self, watts: i64) -> bool {
            self.ppt = Some(watts);
            true
        }
        fn set_ctgp_offset(&mut self, offset_w: i64) -> bool {
            self.ctgp = Some(offset_w);
            self.npcf_ctgp = Some(offset_w);
            true
        }
        fn set_dynamic_boost(&mut self, enabled: bool) -> bool {
            self.dyn_boost = Some(enabled);
            self.npcf_db = Some(!enabled);
            true
        }
        fn npcf_ctgp_offset(&mut self) -> Option<i64> {
            self.npcf_ctgp
        }
        fn npcf_dynamic_boost(&mut self) -> Option<bool> {
            self.npcf_db
        }
        fn set_aux(&mut self, state: i64) -> Result<(), String> {
            self.aux = Some(state);
            Ok(())
        }
    }

    #[test]
    fn no_pd_source_makes_no_action() {
        let mut io = FakeIo::pd(0);
        io.kind = "battery".to_string();
        let mut usbc = Usbc::new();
        io.now = 0.0;
        usbc.tick(&mut io);
        io.now = 10.0;
        usbc.tick(&mut io);

        assert!(io.calls.is_empty());
        let st = usbc.state();
        assert_eq!(st.get_str("mode"), Some("standby_battery"));
    }

    #[test]
    fn pd_attach_trims_to_budget_after_settle() {
        let mut io = FakeIo::pd(100);
        let mut usbc = Usbc::new();

        io.now = 0.0;
        usbc.tick(&mut io);
        assert_eq!(usbc.state().get_str("mode"), Some("settling"));
        assert!(io.calls.is_empty());

        io.now = 2.0;
        usbc.tick(&mut io);
        let st = usbc.state();
        assert_eq!(st.get_str("mode"), Some("active"));
        // 100 W - 25 W buffer = 75 W silicon, MIN_CPU_WATTS = 10 => 65 W GPU cap via Dynamic Boost (+15 W, cTGP = 0).
        assert_eq!(st.get_i64("target_gpu_w"), Some(65));
        assert_eq!(st.get_i64("target_cpu_w"), Some(10));
        assert_eq!(st.get_i64("applied_gpu_w"), Some(65));
        assert_eq!(st.get_i64("nvml_limit_w"), Some(65));
        // cTGP present: trims are written, the fan profile is left alone.
        assert!(io.calls.is_empty());
        assert_eq!(io.ctgp, Some(0));
        assert_eq!(io.ppt, Some(10));
        assert_eq!(io.dyn_boost, Some(true));
        assert_eq!(io.aux, Some(0));
        assert_eq!(io.profile, Some(2));
    }

    #[test]
    fn stable_active_stops_fast_poll_and_change_restarts_it() {
        let mut io = FakeIo::pd(100);
        io.cfg_text = io.cfg_text.replace(
            "\"usbc_power_budget_enabled\": true,",
            "\"usbc_power_budget_enabled\": true, \"usbc_auto_balance\": false,",
        );
        let mut usbc = Usbc::new();
        io.now = 0.0;
        usbc.tick(&mut io);
        io.now = 2.0;
        usbc.tick(&mut io);
        assert!(usbc.fast_poll_needed());

        io.now = 92.0;
        usbc.tick(&mut io);
        assert!(!usbc.fast_poll_needed());

        io.watts = 140;
        io.now = 93.0;
        usbc.tick(&mut io);
        assert!(usbc.fast_poll_needed());
    }

    #[test]
    fn unplug_restores_stock_profile() {
        let mut io = FakeIo::pd(100);
        let mut usbc = Usbc::new();
        io.now = 0.0;
        usbc.tick(&mut io);
        io.now = 2.0;
        usbc.tick(&mut io);
        io.calls.clear();

        io.kind = "barrel_ac".to_string();
        io.watts = 0;
        io.now = 4.0;
        usbc.tick(&mut io);

        assert_eq!(io.calls, vec![2]);
        let st = usbc.state();
        assert_eq!(st.get_str("mode"), Some("standby_barrel"));
        assert_eq!(st.get_i64("applied_gpu_w"), None);
    }

    #[test]
    fn gated_dgpu_skips_actions() {
        let mut io = FakeIo::pd(100);
        io.runtime = "gated_off".to_string();
        let mut usbc = Usbc::new();
        io.now = 0.0;
        usbc.tick(&mut io);
        io.now = 5.0;
        usbc.tick(&mut io);

        assert!(io.calls.is_empty());
        assert_eq!(usbc.state().get_str("mode"), Some("standby_gpu_gated"));
    }
}
