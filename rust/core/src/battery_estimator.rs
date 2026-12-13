//! Battery rate smoothing and time-to-empty/full estimation (Overview v4 T6).
//!
//! The raw sysfs rate jumps with every transient load, so `sample` keeps a
//! rolling window of 15 s readings, uses the median as the representative
//! rate and smooths that with an EMA (~5 min constant). The ETA is derived
//! from the smoothed rate against the charge actually available and the
//! configured cap, then rate limited so the number settles instead of
//! twitching. AC plug/unplug, charge completion and big load jumps restart
//! the window; the estimate recovers within ~1 min (3 samples). State lives
//! in `Runtime`, so Center restarts never reset the smoothing.

use std::collections::VecDeque;
use std::path::Path;

use crate::json::JsonValue;
use crate::world::read_trim;

const POWER_SUPPLY_SYSFS: &str = "/sys/class/power_supply";
/// Rolling-window length: 15 s ticks → ~75 s of history.
const WINDOW: usize = 5;
/// Nominal tick cadence (matches `POLL_BATTERY_SEC` in main.rs).
const SAMPLE_SEC: f64 = 15.0;
/// EMA time constant: alpha = 1 - exp(-SAMPLE_SEC / EMA_TAU_SEC) ≈ 0.049.
const EMA_TAU_SEC: f64 = 300.0;
/// Samples required before the estimate is trusted.
const READY_SAMPLES: usize = 2;
/// Wall-clock gap beyond which the window is stale (suspend, long skip).
const GAP_SEC: f64 = 90.0;
/// An instantaneous jump beyond this fraction of the current rate restarts.
/// Set above brief app-launch spikes (e.g. opening GigaMate Center) so the
/// median filter absorbs transient bursts instead of resetting to "Estimating…".
const JUMP_FRAC: f64 = 1.2;
/// Below this rate the ETA would explode; report none instead.
const MIN_RATE_W: f64 = 0.1;

/// Smoothed battery rate + ETA state, ticked once per `POLL_BATTERY_SEC`.
pub struct BatteryEstimator {
    /// Rolling `(wall clock, signed watts)` samples, newest last.
    samples: VecDeque<(f64, f64)>,
    /// EMA of the per-tick median (sign kept: negative = draining).
    ema_w: Option<f64>,
    /// Normalized status at the last tick, for transition resets.
    last_status: String,
    /// Last displayed ETA minutes, for the ±10 %/tick rate limit.
    last_eta_min: Option<f64>,
    /// Last rendered estimate, served to the snapshot RPC between ticks.
    last: JsonValue,
}

/// One 15 s battery tick. Grouped so `sample` stays within clippy's
/// argument limit while carrying everything the ETA needs.
pub(crate) struct EstimateTick {
    pub now: f64,
    pub power_w: Option<f64>,
    pub status: String,
    pub capacity: i64,
    pub charge_full_uah: Option<i64>,
    pub voltage_uv: Option<i64>,
    pub target_pct: i64,
}

impl BatteryEstimator {
    pub fn new() -> Self {
        BatteryEstimator {
            samples: VecDeque::new(),
            ema_w: None,
            last_status: String::new(),
            last_eta_min: None,
            last: JsonValue::obj(vec![
                ("power_w", JsonValue::Null),
                ("drain_w", JsonValue::Null),
                ("eta_minutes", JsonValue::Null),
                ("target_pct", JsonValue::Int(100)),
                ("state", JsonValue::Str("unknown".into())),
                ("confidence", JsonValue::Str("warming_up".into())),
            ]),
        }
    }

    /// Fold one 15 s tick in and return the fresh estimate. `power_w` is the
    /// signed sysfs rate (negative while discharging); `None` keeps the
    /// smoothed state and only re-renders. `charge_full_uah`/`voltage_uv`
    /// are the µAh/µV sysfs values; `target_pct` is the configured cap.
    pub fn sample(&mut self, tick: EstimateTick) -> JsonValue {
        let EstimateTick {
            now,
            power_w,
            status,
            capacity,
            charge_full_uah,
            voltage_uv,
            target_pct,
        } = tick;
        let key = normalize_status(&status);
        // AC plug/unplug, charge completion or a long gap (suspend) make the
        // window history meaningless: start over so the ETA re-converges.
        let gap = self
            .samples
            .back()
            .is_some_and(|(t, _)| now - t > GAP_SEC);
        if gap || (!self.last_status.is_empty() && self.last_status != key) {
            self.samples.clear();
            self.ema_w = None;
            self.last_eta_min = None;
        }
        self.last_status = key.to_string();
        if let Some(power) = power_w.filter(|p| p.is_finite()) {
            // A big instantaneous jump means the old rate describes a
            // different workload: restart the smoothing from this sample.
            if let Some(prev) = self.ema_w {
                if (power - prev).abs() > JUMP_FRAC * prev.abs().max(1.0) {
                    self.samples.clear();
                    self.ema_w = None;
                    self.last_eta_min = None;
                }
            }
            self.samples.push_back((now, power));
            while self.samples.len() > WINDOW {
                self.samples.pop_front();
            }
            let rates: Vec<f64> = self.samples.iter().map(|(_, p)| *p).collect();
            let representative = median(&rates);
            let alpha = 1.0 - (-SAMPLE_SEC / EMA_TAU_SEC).exp();
            self.ema_w = Some(match self.ema_w {
                Some(prev) => alpha * representative + (1.0 - alpha) * prev,
                None => representative,
            });
        }
        let estimate = self.render(capacity, charge_full_uah, voltage_uv, target_pct, key);
        self.last = estimate.clone();
        estimate
    }

    /// Last computed estimate, for the `battery.estimate` snapshot field.
    pub fn snapshot(&self) -> JsonValue {
        self.last.clone()
    }

    fn render(
        &mut self,
        capacity: i64,
        charge_full_uah: Option<i64>,
        voltage_uv: Option<i64>,
        target_pct: i64,
        status_key: &str,
    ) -> JsonValue {
        let smooth = self.ema_w.filter(|w| w.is_finite());
        let ready = self.samples.len() >= READY_SAMPLES;
        let state = match status_key {
            "discharging" => "discharging",
            "charging" if capacity < target_pct => "charging",
            "charging" | "full" => "at_cap",
            _ => "unknown",
        };
        // Warm-up hides the ETA entirely (<3 samples); at the cap nothing is
        // left to wait for.
        let raw_eta = match state {
            "discharging" => smooth
                .filter(|w| w.abs() >= MIN_RATE_W)
                .zip(energy_wh(capacity as f64, charge_full_uah, voltage_uv))
                .map(|(w, wh)| wh / w.abs() * 60.0),
            "charging" => smooth
                .filter(|w| *w >= MIN_RATE_W)
                .zip(energy_wh((target_pct - capacity) as f64, charge_full_uah, voltage_uv))
                .map(|(w, wh)| wh / w * 60.0),
            "at_cap" => Some(0.0),
            _ => None,
        };
        let eta_minutes = if ready {
            raw_eta.map(|m| rate_limit_eta(m, self.last_eta_min))
        } else {
            None
        };
        self.last_eta_min = eta_minutes;
        // Magnitude of the smoothed power, for both discharge and charge.
        let drain_w = smooth.map(|w| (w.abs() * 100.0).round() / 100.0);
        JsonValue::obj(vec![
            (
                "power_w",
                smooth
                    .map(|w| JsonValue::Float((w * 100.0).round() / 100.0))
                    .unwrap_or(JsonValue::Null),
            ),
            (
                "drain_w",
                drain_w.map(JsonValue::Float).unwrap_or(JsonValue::Null),
            ),
            (
                "eta_minutes",
                eta_minutes
                    .map(|m| JsonValue::Float((m * 10.0).round() / 10.0))
                    .unwrap_or(JsonValue::Null),
            ),
            ("target_pct", JsonValue::Int(target_pct)),
            ("state", JsonValue::Str(state.to_string())),
            (
                "confidence",
                JsonValue::Str(if ready { "ready" } else { "warming_up" }.to_string()),
            ),
        ])
    }
}

/// One read per estimator tick: `<battery>/voltage_now` in µV.
pub fn read_voltage_uv(battery_name: &str) -> Option<i64> {
    let path = Path::new(POWER_SUPPLY_SYSFS)
        .join(battery_name)
        .join("voltage_now");
    read_trim(&path)
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|v| *v > 0)
}

/// Collapse the sysfs status string into the estimator's direction keys.
fn normalize_status(status: &str) -> &'static str {
    match status.trim().to_ascii_lowercase().as_str() {
        "discharging" => "discharging",
        "charging" => "charging",
        "full" | "not charging" => "full",
        _ => "unknown",
    }
}

/// Median of the window (mean of the middle pair for even counts).
fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

/// `pct` % of `charge_full` (µAh) at `voltage` (µV), in Wh.
fn energy_wh(pct: f64, charge_full_uah: Option<i64>, voltage_uv: Option<i64>) -> Option<f64> {
    if !pct.is_finite() || pct <= 0.0 {
        return None;
    }
    let full = charge_full_uah.filter(|v| *v > 0)? as f64;
    let volts = voltage_uv.filter(|v| *v > 0)? as f64;
    Some(pct / 100.0 * full * volts / 1e12)
}

/// The displayed ETA moves at most ±10 % per tick so the UI number settles;
/// zero (cap reached) and fresh windows pass through unclamped.
fn rate_limit_eta(new: f64, prev: Option<f64>) -> f64 {
    let Some(prev) = prev.filter(|p| *p > 0.0) else {
        return new;
    };
    if new <= 0.0 {
        return new;
    }
    new.clamp(prev * 0.9, prev * 1.1)
}
