//! Sleep-aware NVIDIA dGPU tuning state machine.
//!
//! Port of `gigamate.dgpu_tune.DgpuWatcher`: it applies/clears the GPC V/F
//! offset, the max-clock cap and the memory-clock V/F offset only while the
//! dGPU is awake. All NVML access goes through [`Io`], so this module never
//! links NVML, never holds a handle open and never touches sysfs: the caller
//! wires `Io` to the privileged Rust NVML helper and passes the sleep state in.
//!
//! Key invariant: a suspended dGPU must never be woken by a tuning call. The
//! helper is only invoked for a transition, a desired-value change or the idle
//! probe, and `clear` is skipped when the card is known to be in D3cold (the
//! kernel already dropped the clock locks there).

use gigamate_common::Json;

/// Validation ceilings. The real clock range comes from the GPU.
pub const MAX_OFFSET_MHZ: i64 = 255;
pub const MAX_CLOCK_MHZ: i64 = 4000;
pub const MEM_OFFSET_MIN_MHZ: i64 = -1000;
pub const MEM_OFFSET_MAX_MHZ: i64 = 2000;

/// Watcher timing (seconds). Each idle probe opens NVML briefly, so keep the
/// cadence modest to avoid churn (and avoid resetting the driver's autosuspend).
pub const IDLE_POLL_SEC: f64 = 60.0;
pub const IDLE_CLEAR_SEC: f64 = 60.0;
pub const RETRY_BACKOFF_SEC: f64 = 30.0;
pub const IDLE_UTIL_REAPPLY: i64 = 5; // percent

/// One helper JSON result. Values are only read through accessors, so the
/// parent can hand over whatever the helper subprocess printed.
#[derive(Clone, Debug, PartialEq)]
pub enum HelperJson {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<HelperJson>),
    Object(Vec<(String, HelperJson)>),
}

impl HelperJson {
    /// Convenience constructor for the helper's stdout shape and for tests.
    pub fn obj(pairs: Vec<(&str, HelperJson)>) -> Self {
        HelperJson::Object(
            pairs
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    /// Parse one helper JSON document (the last stdout line).
    pub fn parse(text: &str) -> Option<Self> {
        let mut p = Parser {
            bytes: text.as_bytes(),
            pos: 0,
        };
        let value = p.value()?;
        p.ws();
        if p.pos == p.bytes.len() {
            Some(value)
        } else {
            None
        }
    }

    pub fn get(&self, key: &str) -> Option<&HelperJson> {
        match self {
            HelperJson::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            HelperJson::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn get_i64(&self, key: &str) -> Option<i64> {
        match self.get(key)? {
            HelperJson::Int(n) => Some(*n),
            HelperJson::Float(f) if f.is_finite() => Some(*f as i64),
            _ => None,
        }
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            HelperJson::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Python truthiness of a top-level key (`res.get(key)`).
    pub fn truthy_key(&self, key: &str) -> bool {
        self.get(key).map(HelperJson::truthy).unwrap_or(false)
    }

    fn truthy(&self) -> bool {
        match self {
            HelperJson::Null => false,
            HelperJson::Bool(b) => *b,
            HelperJson::Int(n) => *n != 0,
            HelperJson::Float(f) => *f != 0.0,
            HelperJson::Str(s) => !s.is_empty(),
            HelperJson::Array(a) => !a.is_empty(),
            HelperJson::Object(o) => !o.is_empty(),
        }
    }

    fn is_empty_object(&self) -> bool {
        matches!(self, HelperJson::Object(pairs) if pairs.is_empty())
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while matches!(
            self.bytes.get(self.pos),
            Some(b' ' | b'\t' | b'\n' | b'\r')
        ) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn value(&mut self) -> Option<HelperJson> {
        self.ws();
        match self.peek()? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string().map(HelperJson::Str),
            b't' => self.literal("true", HelperJson::Bool(true)),
            b'f' => self.literal("false", HelperJson::Bool(false)),
            b'n' => self.literal("null", HelperJson::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn literal(&mut self, text: &str, value: HelperJson) -> Option<HelperJson> {
        if self.bytes[self.pos..].starts_with(text.as_bytes()) {
            self.pos += text.len();
            Some(value)
        } else {
            None
        }
    }

    fn object(&mut self) -> Option<HelperJson> {
        self.pos += 1;
        let mut pairs = Vec::new();
        self.ws();
        if self.peek()? == b'}' {
            self.pos += 1;
            return Some(HelperJson::Object(pairs));
        }
        loop {
            self.ws();
            let key = self.string()?;
            self.ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            let value = self.value()?;
            pairs.push((key, value));
            self.ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(HelperJson::Object(pairs));
                }
                _ => return None,
            }
        }
    }

    fn array(&mut self) -> Option<HelperJson> {
        self.pos += 1;
        let mut items = Vec::new();
        self.ws();
        if self.peek()? == b']' {
            self.pos += 1;
            return Some(HelperJson::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(HelperJson::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            let c = *self.bytes.get(self.pos)?;
            self.pos += 1;
            match c {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            if (0xD800..=0xDBFF).contains(&hi) {
                                if self.bytes.get(self.pos) == Some(&b'\\')
                                    && self.bytes.get(self.pos + 1) == Some(&b'u')
                                {
                                    self.pos += 2;
                                    let lo = self.hex4()?;
                                    let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo.wrapping_sub(0xDC00));
                                    out.push(char::from_u32(cp)?);
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else {
                                out.push(char::from_u32(hi)?);
                            }
                        }
                        _ => return None,
                    }
                }
                c if c < 0x20 => return None,
                c if c < 0x80 => out.push(c as char),
                _ => {
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..]).ok()?;
                    let ch = rest.chars().next()?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let text = std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?).ok()?;
        let value = u32::from_str_radix(text, 16).ok()?;
        self.pos += 4;
        Some(value)
    }

    fn number(&mut self) -> Option<HelperJson> {
        let start = self.pos;
        let mut is_float = false;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(c) = self.peek() {
            match c {
                b'0'..=b'9' => self.pos += 1,
                b'.' | b'e' | b'E' => {
                    is_float = true;
                    self.pos += 1;
                }
                b'+' | b'-' => self.pos += 1,
                _ => break,
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        if is_float {
            text.parse::<f64>().ok().map(HelperJson::Float)
        } else {
            text.parse::<i64>().ok().map(HelperJson::Int)
        }
    }
}

/// Effective target values plus the master switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Desired {
    pub offset_mhz: i64,
    pub max_clock_mhz: i64,
    pub mem_offset_mhz: i64,
    pub auto: bool,
    pub enabled: bool,
}

/// The same fields the Python status dict carries.
#[derive(Clone, Debug)]
pub struct TunerStatus {
    pub supported: Option<bool>,
    pub mem_offset_api: Option<bool>,
    pub device: Option<String>,
    pub runtime: Option<String>,
    pub power_state: Option<String>,
    pub applied: bool,
    pub offset_mhz: Option<i64>,
    pub max_clock_mhz: Option<i64>,
    pub mem_offset_mhz: Option<i64>,
    pub util: Option<i64>,
    pub enabled: bool,
    pub desired_offset: i64,
    pub desired_max_clock: i64,
    pub desired_mem_offset: i64,
    pub auto: bool,
    pub last_error: Option<String>,
}

impl Default for TunerStatus {
    fn default() -> Self {
        TunerStatus {
            supported: None,
            mem_offset_api: None,
            device: None,
            runtime: None,
            power_state: None,
            applied: false,
            offset_mhz: None,
            max_clock_mhz: None,
            mem_offset_mhz: None,
            util: None,
            enabled: false,
            desired_offset: 0,
            desired_max_clock: 0,
            desired_mem_offset: 0,
            auto: true,
            last_error: None,
        }
    }
}

/// All privileged I/O the state machine needs. Nothing here may be done
/// directly: the parent wires this to the nvml helper subprocess and sysfs.
pub trait Io {
    /// One NVML operation through the privileged helper; mirrors `_run_helper`
    /// JSON. `probe` has `probe_if_awake` semantics: it must never wake a
    /// suspended dGPU.
    fn probe(&mut self) -> Result<HelperJson, String>;
    fn get(&mut self) -> Result<HelperJson, String>;
    fn apply(&mut self, offset: i64, max: i64, mem: i64) -> Result<HelperJson, String>;
    fn clear(&mut self) -> Result<HelperJson, String>;
    fn reset_mem_pin(&mut self) -> Result<HelperJson, String>;
    fn now(&mut self) -> f64;
    fn sleep(&mut self, secs: f64);
    fn log(&mut self, msg: &str);

    /// Best-effort `/proc` check for a process holding /dev/nvidia* open.
    /// Defaults to false so a caller without that scan behaves like an idle
    /// card; it never opens NVML.
    fn gpu_in_use(&mut self) -> bool {
        false
    }

    /// Free sysfs read of `power_state` ("D0", "D3hot", "D3cold", "OFF").
    /// Unknown is reported as `None`; sleeping is then treated as D3cold so
    /// no NVML call can resume the card.
    fn power_state(&mut self) -> Option<String> {
        None
    }
}

pub struct Tuner {
    desired_offset: i64,
    desired_max: i64,
    desired_mem: i64,
    desired_enabled: bool,
    auto: bool,

    // What we last successfully applied to the hardware (0 = stock).
    applied_offset: i64,
    applied_max: i64,
    applied_mem: i64,
    idle_cleared: bool,
    idle_since: Option<f64>,
    last_poll: f64,
    last_apply_fail: f64,

    probe_cache: Option<HelperJson>,
    status: TunerStatus,
    ts: f64,
}

impl Default for Tuner {
    fn default() -> Self {
        Self::new()
    }
}

impl Tuner {
    pub fn new() -> Self {
        Tuner {
            desired_offset: 0,
            desired_max: 0,
            desired_mem: 0,
            desired_enabled: false,
            auto: true,
            applied_offset: 0,
            applied_max: 0,
            applied_mem: 0,
            idle_cleared: false,
            idle_since: None,
            last_poll: 0.0,
            last_apply_fail: 0.0,
            probe_cache: None,
            status: TunerStatus::default(),
            ts: 0.0,
        }
    }

    /// Public status snapshot.
    pub fn status(&self) -> TunerStatus {
        self.status.clone()
    }

    /// Mirror of `load_desired_from_config`: clamp each profile value, zero it
    /// when its master switch is off, and remember the result.
    pub fn load_desired(&mut self, cfg: &HelperJson) -> Desired {
        let enabled = cfg.get_bool("dgpu_undervolt_enabled").unwrap_or(false);
        let offset = clamp(
            cfg.get_i64("dgpu_undervolt_offset_mhz").unwrap_or(0),
            0,
            MAX_OFFSET_MHZ,
        );
        let auto = cfg.get_bool("dgpu_undervolt_auto").unwrap_or(true);
        let max_enabled = cfg.get_bool("dgpu_max_clock_enabled").unwrap_or(false);
        let max_clock = clamp(
            cfg.get_i64("dgpu_max_clock_mhz").unwrap_or(0),
            0,
            MAX_CLOCK_MHZ,
        );
        let mem_enabled = cfg.get_bool("dgpu_mem_offset_enabled").unwrap_or(false);
        let mem_offset = clamp(
            cfg.get_i64("dgpu_mem_offset_mhz").unwrap_or(0),
            MEM_OFFSET_MIN_MHZ,
            MEM_OFFSET_MAX_MHZ,
        );

        let desired = Desired {
            offset_mhz: if enabled { offset } else { 0 },
            max_clock_mhz: if max_enabled { max_clock } else { 0 },
            mem_offset_mhz: if mem_enabled { mem_offset } else { 0 },
            auto,
            enabled: enabled || max_enabled || mem_enabled,
        };
        self.adopt(&desired);
        desired
    }

    /// One state-machine step. `asleep` is the caller's sysfs read; when true
    /// the dGPU is never probed, applied or cleared in a way that could wake it.
    pub fn tick(
        &mut self,
        io: &mut dyn Io,
        desired: &Desired,
        asleep: bool,
        force_apply: bool,
    ) {
        let now = io.now();
        self.ts = now;
        self.adopt(desired);

        // Probe only if awake; otherwise reuse the cached result so a sleeping
        // dGPU is never resumed just to render status.
        // Probe only when the cache is cold or the caller forces it (wake /
        // apply). The Python module caches the probe forever: NVML exposes no
        // telemetry worth polling here, and each probe is a pkexec round-trip.
        let probed = if !asleep {
            if self.probe_cache.is_none() || force_apply {
                match io.probe() {
                    Ok(result) => {
                        self.probe_cache = Some(result.clone());
                        Some(result)
                    }
                    Err(err) => {
                        io.log(&format!("dGPU probe failed: {err}"));
                        self.probe_cache.clone()
                    }
                }
            } else {
                self.probe_cache.clone()
            }
        } else {
            self.probe_cache.clone()
        };
        let has_probe = probed
            .as_ref()
            .map(|p| !p.is_empty_object())
            .unwrap_or(false);

        self.status.device = probed
            .as_ref()
            .and_then(|p| p.get_str("device"))
            .map(|d| d.to_string())
            .or_else(|| self.status.device.clone());
        self.status.runtime = Some(if asleep { "suspended" } else { "active" }.to_string());
        let pstate = io.power_state();
        self.status.power_state = pstate.clone();
        if has_probe {
            let supp = probed
                .as_ref()
                .map(|p| p.truthy_key("supported"))
                .unwrap_or(false);
            self.status.supported = Some(supp);
            if let Some(value) = probed.as_ref().and_then(|p| p.get("mem_offset_api")) {
                self.status.mem_offset_api = Some(value.truthy());
            }
        }

        if asleep {
            if self.applied_any() {
                // D3cold wipes the driver's state, so the clock locks are already
                // gone: calling NVML here would resume a card the kernel has just
                // powered down in order to change nothing. Forget the applied
                // values and let the wake path reconcile them instead. D3hot
                // keeps device state, so it is still cleared (only when the
                // caller could read the state; unknown never risks a wake).
                match pstate.as_deref() {
                    Some(p) if p != "D3cold" && p != "OFF" => {
                        let _ = io.clear();
                    }
                    _ => {}
                }
                self.set_applied(0, 0, 0);
            }
            self.idle_cleared = false;
            self.idle_since = None;
            self.sync_status();
            return;
        }

        // Effective target. A switch may be on with a zero value; that is still
        // "off" for the hardware, exactly like the Python tick.
        let enabled = self.desired_offset > 0
            || self.desired_max > 0
            || self.desired_mem != 0;

        if !enabled {
            if self.applied_any() {
                let _ = io.clear();
                self.set_applied(0, 0, 0);
            }
            self.idle_cleared = false;
            self.idle_since = None;
            self.sync_status();
            return;
        }

        // Auto-apply disabled: never (re)apply on boot/wake; leave any manually
        // applied state untouched (suspend/disable clears above already ran).
        if !(force_apply || self.auto) {
            self.sync_status();
            return;
        }

        // Idle-cleared: wait for the GPU to become busy before re-applying.
        if self.idle_cleared {
            if now - self.last_poll >= IDLE_POLL_SEC {
                self.poll_and_maybe_reapply(io, now);
            }
            self.sync_status();
            return;
        }

        // Desired changed since our last apply -> (re)apply now.
        if self.applied_offset != self.desired_offset
            || self.applied_max != self.desired_max
            || self.applied_mem != self.desired_mem
        {
            self.do_apply(io, now);
            self.sync_status();
            return;
        }

        // Applied and matching: poll for idle-clear.
        if now - self.last_poll >= IDLE_POLL_SEC {
            self.poll_and_maybe_idle_clear(io, now);
        }
        self.sync_status();
    }

    /// Mirror of `reset_legacy_mem_pin`: drop a memory pin left by an older
    /// build, only while the dGPU is known awake. Best effort.
    pub fn reset_legacy_mem_pin(&mut self, io: &mut dyn Io, awake: bool) {
        if !awake {
            return;
        }
        if let Err(err) = io.reset_mem_pin() {
            io.log(&format!("reset-mem-pin failed: {err}"));
        }
    }

    fn status_pairs(&self) -> Vec<(String, Json)> {
        vec![
            ("supported".into(), opt_bool(self.status.supported)),
            ("mem_offset_api".into(), opt_bool(self.status.mem_offset_api)),
            ("device".into(), opt_str(&self.status.device)),
            ("runtime".into(), opt_str(&self.status.runtime)),
            ("power_state".into(), opt_str(&self.status.power_state)),
            ("applied".into(), Json::Bool(self.status.applied)),
            ("offset_mhz".into(), opt_i64(self.status.offset_mhz)),
            ("max_clock_mhz".into(), opt_i64(self.status.max_clock_mhz)),
            ("mem_offset_mhz".into(), opt_i64(self.status.mem_offset_mhz)),
            ("util".into(), opt_i64(self.status.util)),
            ("enabled".into(), Json::Bool(self.status.enabled)),
            ("desired_offset".into(), Json::Num(self.status.desired_offset)),
            (
                "desired_max_clock".into(),
                Json::Num(self.status.desired_max_clock),
            ),
            (
                "desired_mem_offset".into(),
                Json::Num(self.status.desired_mem_offset),
            ),
            ("auto".into(), Json::Bool(self.status.auto)),
            ("last_error".into(), opt_str(&self.status.last_error)),
            ("applied_offset".into(), Json::Num(self.applied_offset)),
            ("applied_max".into(), Json::Num(self.applied_max)),
            ("applied_mem".into(), Json::Num(self.applied_mem)),
            ("idle_cleared".into(), Json::Bool(self.idle_cleared)),
        ]
    }

    /// Exact key set of the Python state file (`write_state` snapshot), with
    /// `ts` so consumers can tell when it was written.
    pub fn status_json(&self) -> String {
        let mut pairs = self.status_pairs();
        pairs.push(("ts".into(), Json::Float(self.ts)));
        Json::Obj(pairs).render()
    }

    /// Change-detection signature: the same payload **without** `ts`, so a
    /// steady tuner does not rewrite the state file every tick.
    pub fn status_signature(&self) -> String {
        Json::Obj(self.status_pairs()).render()
    }

    fn adopt(&mut self, desired: &Desired) {
        let changed = desired.offset_mhz != self.desired_offset
            || desired.max_clock_mhz != self.desired_max
            || desired.mem_offset_mhz != self.desired_mem;

        self.desired_offset = desired.offset_mhz;
        self.desired_max = desired.max_clock_mhz;
        self.desired_mem = desired.mem_offset_mhz;
        self.desired_enabled = desired.enabled;
        self.auto = desired.auto;

        self.status.desired_offset = desired.offset_mhz;
        self.status.desired_max_clock = desired.max_clock_mhz;
        self.status.desired_mem_offset = desired.mem_offset_mhz;
        self.status.auto = desired.auto;
        self.status.enabled = desired.enabled;

        // An explicit change should take effect immediately, even if we had
        // idle-cleared; the idle logic will clear again if still idle.
        if changed {
            self.idle_cleared = false;
            self.idle_since = None;
        }
    }

    fn applied_any(&self) -> bool {
        self.applied_offset != 0 || self.applied_max != 0 || self.applied_mem != 0
    }

    fn set_applied(&mut self, offset: i64, max_clock: i64, mem_offset: i64) {
        self.applied_offset = offset;
        self.applied_max = max_clock;
        self.applied_mem = mem_offset;
        self.status.offset_mhz = if offset != 0 { Some(offset) } else { None };
        self.status.max_clock_mhz = if max_clock != 0 { Some(max_clock) } else { None };
        self.status.mem_offset_mhz = if mem_offset != 0 { Some(mem_offset) } else { None };
    }

    fn sync_status(&mut self) {
        self.status.applied = self.applied_any();
    }

    fn do_apply(&mut self, io: &mut dyn Io, now: f64) {
        if now - self.last_apply_fail < RETRY_BACKOFF_SEC {
            return;
        }
        let offset = self.desired_offset;
        let max_clock = self.desired_max;
        let mem_offset = self.desired_mem;
        match io.apply(offset, max_clock, mem_offset) {
            Ok(result) if result.truthy_key("ok") => {
                // If a clock lock failed, record the offset but keep that clock
                // at 0 so we retry (and surface the error) instead of pretending
                // it applied.
                let max_err = result
                    .get_str("max_clock_error")
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                let mem_err = result
                    .get_str("mem_offset_error")
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                let applied_max = if max_err.is_some() { 0 } else { max_clock };
                let applied_mem = if mem_err.is_some() { 0 } else { mem_offset };
                self.set_applied(offset, applied_max, applied_mem);
                self.idle_cleared = false;
                self.last_poll = now;
                self.status.last_error = mem_err.or(max_err);
            }
            Ok(result) => {
                self.last_apply_fail = now;
                self.status.last_error = Some(
                    result
                        .get_str("error")
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "apply failed".to_string()),
                );
            }
            Err(err) => {
                self.last_apply_fail = now;
                self.status.last_error = Some(err);
            }
        }
    }

    fn poll_and_maybe_idle_clear(&mut self, io: &mut dyn Io, now: f64) {
        self.last_poll = now;
        match io.get() {
            Ok(result) if result.truthy_key("ok") => {
                let util = result.get_i64("util");
                self.status.util = util;
                // Only idle-clear when the dGPU is genuinely idle: no process
                // holds it open. A held dGPU is in use even at 0 % util, so
                // keep the tuning.
                if util == Some(0) && !io.gpu_in_use() {
                    if self.idle_since.is_none() {
                        self.idle_since = Some(now);
                    } else if now - self.idle_since.unwrap_or(now) >= IDLE_CLEAR_SEC {
                        let _ = io.clear();
                        self.set_applied(0, 0, 0);
                        self.idle_cleared = true;
                        self.idle_since = None;
                    }
                } else {
                    self.idle_since = None;
                }
            }
            Ok(result) => {
                self.status.last_error =
                    result.get_str("error").map(|s| s.to_string());
            }
            Err(err) => {
                self.status.last_error = Some(err);
            }
        }
    }

    fn poll_and_maybe_reapply(&mut self, io: &mut dyn Io, now: f64) {
        self.last_poll = now;
        // A process holding the dGPU open means it is in use: re-apply without
        // waiting for the utilisation threshold (and without an NVML read).
        if io.gpu_in_use() {
            self.do_apply(io, now);
            return;
        }
        match io.get() {
            Ok(result) if result.truthy_key("ok") => {
                let util = result.get_i64("util").unwrap_or(0);
                self.status.util = Some(util);
                if util >= IDLE_UTIL_REAPPLY {
                    self.do_apply(io, now);
                }
            }
            Ok(result) => {
                self.status.last_error =
                    result.get_str("error").map(|s| s.to_string());
            }
            Err(err) => {
                self.status.last_error = Some(err);
            }
        }
    }
}

fn clamp(value: i64, min: i64, max: i64) -> i64 {
    value.max(min).min(max)
}

fn opt_bool(value: Option<bool>) -> Json {
    value.map(Json::Bool).unwrap_or(Json::Null)
}

fn opt_i64(value: Option<i64>) -> Json {
    value.map(Json::Num).unwrap_or(Json::Null)
}

fn opt_str(value: &Option<String>) -> Json {
    value
        .as_ref()
        .map(|s| Json::Str(s.clone()))
        .unwrap_or(Json::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeIo {
        t: f64,
        probe: HelperJson,
        get: HelperJson,
        apply: HelperJson,
        power: Option<String>,
        in_use: bool,
        calls: Vec<String>,
        apply_args: Vec<(i64, i64, i64)>,
    }

    impl FakeIo {
        fn new(t: f64) -> Self {
            FakeIo {
                t,
                probe: HelperJson::obj(vec![
                    ("ok", HelperJson::Bool(true)),
                    ("supported", HelperJson::Bool(true)),
                    ("device", HelperJson::Str("0000:01:00.0".into())),
                ]),
                get: HelperJson::obj(vec![
                    ("ok", HelperJson::Bool(true)),
                    ("util", HelperJson::Int(0)),
                ]),
                apply: HelperJson::obj(vec![("ok", HelperJson::Bool(true))]),
                power: None,
                in_use: false,
                calls: Vec::new(),
                apply_args: Vec::new(),
            }
        }
    }

    impl Io for FakeIo {
        fn probe(&mut self) -> Result<HelperJson, String> {
            self.calls.push("probe".into());
            Ok(self.probe.clone())
        }

        fn get(&mut self) -> Result<HelperJson, String> {
            self.calls.push("get".into());
            Ok(self.get.clone())
        }

        fn apply(&mut self, offset: i64, max: i64, mem: i64) -> Result<HelperJson, String> {
            self.calls.push("apply".into());
            self.apply_args.push((offset, max, mem));
            Ok(self.apply.clone())
        }

        fn clear(&mut self) -> Result<HelperJson, String> {
            self.calls.push("clear".into());
            Ok(HelperJson::obj(vec![("ok", HelperJson::Bool(true))]))
        }

        fn reset_mem_pin(&mut self) -> Result<HelperJson, String> {
            self.calls.push("reset-mem-pin".into());
            Ok(HelperJson::obj(vec![("ok", HelperJson::Bool(true))]))
        }

        fn now(&mut self) -> f64 {
            self.t
        }

        fn sleep(&mut self, secs: f64) {
            self.t += secs;
        }

        fn log(&mut self, _msg: &str) {}

        fn gpu_in_use(&mut self) -> bool {
            self.in_use
        }

        fn power_state(&mut self) -> Option<String> {
            self.power.clone()
        }
    }

    fn desired(offset: i64) -> Desired {
        Desired {
            offset_mhz: offset,
            max_clock_mhz: 0,
            mem_offset_mhz: 0,
            auto: true,
            enabled: offset > 0,
        }
    }

    fn count(io: &FakeIo, call: &str) -> usize {
        io.calls.iter().filter(|c| c.as_str() == call).count()
    }

    #[test]
    fn desired_vs_applied_triggers_apply() {
        let mut io = FakeIo::new(1000.0);
        let mut tuner = Tuner::new();
        tuner.tick(&mut io, &desired(100), false, false);
        assert_eq!(io.apply_args, vec![(100, 0, 0)]);
        assert_eq!(tuner.status().applied, true);
        assert_eq!(tuner.status().offset_mhz, Some(100));
    }

    #[test]
    fn matching_desired_does_not_reapply() {
        let mut io = FakeIo::new(1000.0);
        let mut tuner = Tuner::new();
        tuner.tick(&mut io, &desired(100), false, false);
        io.t += 1.0;
        tuner.tick(&mut io, &desired(100), false, false);
        assert_eq!(count(&io, "apply"), 1);
    }

    #[test]
    fn idle_clear_then_reapply_after_utilization() {
        let mut io = FakeIo::new(1000.0);
        let mut tuner = Tuner::new();
        tuner.tick(&mut io, &desired(100), false, false);

        // First idle probe starts the idle clock.
        io.t = 1060.0;
        tuner.tick(&mut io, &desired(100), false, false);
        assert_eq!(count(&io, "clear"), 0);

        // A full idle window clears the tuning.
        io.t = 1120.0;
        tuner.tick(&mut io, &desired(100), false, false);
        assert_eq!(count(&io, "clear"), 1);
        assert_eq!(tuner.status().applied, false);

        // Busy again: re-apply after the next poll.
        io.get = HelperJson::obj(vec![
            ("ok", HelperJson::Bool(true)),
            ("util", HelperJson::Int(50)),
        ]);
        io.t = 1180.0;
        tuner.tick(&mut io, &desired(100), false, false);
        assert_eq!(count(&io, "apply"), 2);
        assert_eq!(tuner.status().applied, true);
    }

    #[test]
    fn signature_ignores_the_timestamp() {
        let mut io = FakeIo::new(1000.0);
        let mut tuner = Tuner::new();
        let d = desired(0);
        tuner.tick(&mut io, &d, false, false);
        let first = tuner.status_signature();
        io.t = 1300.0;
        tuner.tick(&mut io, &d, false, false);
        assert_eq!(first, tuner.status_signature());
        assert!(tuner.status_json().contains("\"ts\":"));
    }

    #[test]
    fn probe_is_cached_until_forced() {
        let mut io = FakeIo::new(1000.0);
        let mut tuner = Tuner::new();
        let d = desired(0); // apply disabled: pure cache test

        tuner.tick(&mut io, &d, false, false);
        assert_eq!(count(&io, "probe"), 1);
        io.t = 1061.0;
        tuner.tick(&mut io, &d, false, false);
        io.t = 1122.0;
        tuner.tick(&mut io, &d, false, false);
        assert_eq!(count(&io, "probe"), 1, "warm cache must not spawn the helper");
        tuner.tick(&mut io, &d, false, true);
        assert_eq!(count(&io, "probe"), 2, "force_apply must refresh it");
    }

    #[test]
    fn force_apply_on_wake() {
        let mut io = FakeIo::new(1000.0);
        let mut tuner = Tuner::new();
        let mut d = desired(100);
        d.auto = false;

        tuner.tick(&mut io, &d, false, false);
        assert_eq!(count(&io, "apply"), 0);

        tuner.tick(&mut io, &d, false, true);
        assert_eq!(count(&io, "apply"), 1);

        // Suspend forgets the applied state; a forced wake re-applies it.
        io.t = 1001.0;
        tuner.tick(&mut io, &d, true, false);
        assert_eq!(tuner.status().applied, false);
        io.t = 1002.0;
        tuner.tick(&mut io, &d, false, true);
        assert_eq!(count(&io, "apply"), 2);
    }

    #[test]
    fn clear_when_disabled() {
        let mut io = FakeIo::new(1000.0);
        let mut tuner = Tuner::new();
        tuner.tick(&mut io, &desired(100), false, false);
        io.t = 1001.0;
        tuner.tick(&mut io, &desired(0), false, false);
        assert_eq!(count(&io, "clear"), 1);
        assert_eq!(tuner.status().applied, false);
        assert_eq!(tuner.status().offset_mhz, None);
    }

    #[test]
    fn backoff_prevents_retry_storm() {
        let mut io = FakeIo::new(1000.0);
        io.apply = HelperJson::obj(vec![
            ("ok", HelperJson::Bool(false)),
            ("error", HelperJson::Str("nvml busy".into())),
        ]);
        let mut tuner = Tuner::new();
        tuner.tick(&mut io, &desired(100), false, false);
        assert_eq!(count(&io, "apply"), 1);

        io.apply = HelperJson::obj(vec![("ok", HelperJson::Bool(true))]);
        io.t = 1010.0;
        tuner.tick(&mut io, &desired(200), false, false);
        assert_eq!(count(&io, "apply"), 1);

        io.t = 1031.0;
        tuner.tick(&mut io, &desired(200), false, false);
        assert_eq!(count(&io, "apply"), 2);
    }

    #[test]
    fn status_json_has_python_state_file_keys() {
        let mut io = FakeIo::new(1234.5);
        let mut tuner = Tuner::new();
        tuner.tick(&mut io, &desired(100), false, false);

        let parsed = HelperJson::parse(&tuner.status_json()).expect("valid JSON");
        let mut keys: Vec<&str> = match &parsed {
            HelperJson::Object(pairs) => pairs.iter().map(|(k, _)| k.as_str()).collect(),
            _ => panic!("status is an object"),
        };
        keys.sort_unstable();

        let mut expected = vec![
            "applied",
            "applied_max",
            "applied_mem",
            "applied_offset",
            "auto",
            "desired_max_clock",
            "desired_mem_offset",
            "desired_offset",
            "device",
            "enabled",
            "idle_cleared",
            "last_error",
            "max_clock_mhz",
            "mem_offset_api",
            "mem_offset_mhz",
            "offset_mhz",
            "power_state",
            "runtime",
            "supported",
            "ts",
            "util",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected);

        assert_eq!(parsed.get_bool("applied"), Some(true));
        assert_eq!(parsed.get_bool("enabled"), Some(true));
        assert_eq!(parsed.get_bool("idle_cleared"), Some(false));
        assert_eq!(parsed.get_i64("desired_offset"), Some(100));
        assert_eq!(parsed.get_i64("applied_offset"), Some(100));
        assert!(matches!(parsed.get("ts"), Some(HelperJson::Float(_))));
        assert!(matches!(parsed.get("util"), Some(HelperJson::Null)));
    }

    #[test]
    fn parse_round_trips_helper_json() {
        let text = r#"{"ok": true, "util": 0, "error": null, "name": "a\"b"}"#;
        let parsed = HelperJson::parse(text).expect("parses");
        assert_eq!(parsed.get_bool("ok"), Some(true));
        assert_eq!(parsed.get_i64("util"), Some(0));
        assert_eq!(parsed.get_str("name"), Some("a\"b"));
        assert!(matches!(parsed.get("error"), Some(HelperJson::Null)));
    }
}
