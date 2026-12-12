//! Debounced per-profile `nvidia-powerd.service` orchestrator.
//!
//! `nvidia-powerd` implements NVIDIA Dynamic Boost (extra GPU wattage on AC in
//! Performance / Gaming). On battery or in Quiet / Balanced profiles it does
//! nothing useful, yet leaving it running forces `gigamate-dgpu-gate` to wake
//! an asleep dGPU to D0 and wait ~20 s for RTD3 on every rail-off.
//!
//! This controller settles for `POWERD_SETTLE_SEC` (45 s) after any profile or
//! AC change so rapid profile cycling never thrashes `nvidia-powerd`, and
//! defers whenever a dGPU gate transition or auto-gate-on-battery is pending.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use super::gate_actions;

/// Settle delay before starting/stopping `nvidia-powerd.service` after a
/// profile or AC change (prevents thrashing during rapid profile cycling).
pub const POWERD_SETTLE_SEC: f64 = 45.0;

/// Minimum retry interval after an orchestration attempt (P8 bounded writes).
const POWERD_BACKOFF_SEC: f64 = 60.0;

#[derive(Debug, Clone, Copy)]
pub struct PowerdOrchInputs<'a> {
    pub now: f64,
    pub ac_online: bool,
    pub active_profile: i64,
    pub gpu_present: bool,
    pub gated: bool,
    pub transition_running: bool,
    pub boot_settle_active: bool,
    pub auto_gate_pending: bool,
    pub bdf: Option<&'a str>,
}

pub struct NvidiaPowerdOrchestrator {
    last_want: Option<bool>,
    changed_at: f64,
    last_attempt_at: f64,
    in_flight: Arc<AtomicBool>,
}

impl NvidiaPowerdOrchestrator {
    pub fn new() -> Self {
        Self {
            last_want: None,
            changed_at: 0.0,
            last_attempt_at: -POWERD_BACKOFF_SEC,
            in_flight: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn tick(&mut self, inputs: PowerdOrchInputs<'_>) {
        if !inputs.gpu_present
            || inputs.gated
            || inputs.transition_running
            || inputs.boot_settle_active
            || inputs.auto_gate_pending
            || self.in_flight.load(Ordering::Acquire)
        {
            return;
        }
        let Some(bdf) = inputs.bdf else {
            return;
        };

        let want = inputs.ac_online && inputs.active_profile >= 2;
        if self.last_want != Some(want) {
            self.last_want = Some(want);
            self.changed_at = inputs.now;
            return;
        }

        if inputs.now - self.changed_at < POWERD_SETTLE_SEC {
            return;
        }
        if inputs.now - self.last_attempt_at < POWERD_BACKOFF_SEC {
            return;
        }

        let live = gate_actions::nvidia_powerd_is_active();
        if live == want {
            return;
        }

        self.last_attempt_at = inputs.now;
        self.in_flight.store(true, Ordering::Release);
        let in_flight = self.in_flight.clone();
        let bdf_owned = bdf.to_string();
        let _ = thread::Builder::new()
            .name("gigamate-powerd-orch".into())
            .spawn(move || {
                if want {
                    let _ = std::process::Command::new("systemctl")
                        .args(["start", "nvidia-powerd.service"])
                        .status();
                } else {
                    let _ = gate_actions::stop_nvidia_powerd_safely(&bdf_owned);
                }
                in_flight.store(false, Ordering::Release);
            });
    }
}
