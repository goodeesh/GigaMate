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

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use gigamate_common::world;

use super::gate_actions;

/// Settle delay before starting/stopping `nvidia-powerd.service` after a
/// profile or AC change (prevents thrashing during rapid profile cycling).
pub const POWERD_SETTLE_SEC: f64 = 45.0;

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
    pub usbc_needs_powerd: bool,
    pub bdf: Option<&'a str>,
}

pub struct NvidiaPowerdOrchestrator {
    last_want: Option<bool>,
    changed_at: f64,
    attempted_for_want: Option<bool>,
    in_flight: Arc<AtomicBool>,
}

impl NvidiaPowerdOrchestrator {
    pub fn new() -> Self {
        Self {
            last_want: None,
            changed_at: 0.0,
            attempted_for_want: None,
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

        let want = inputs.usbc_needs_powerd || (inputs.ac_online && inputs.active_profile >= 2);
        if self.last_want != Some(want) {
            self.last_want = Some(want);
            self.changed_at = inputs.now;
            self.attempted_for_want = None;
            return;
        }

        if inputs.now - self.changed_at < POWERD_SETTLE_SEC {
            return;
        }
        // Only attempt once per settled `(profile, ac_online)` transition so a
        // blocked stop (e.g. external display or active game) never spams pkexec.
        if self.attempted_for_want == Some(want) {
            return;
        }

        let rstatus_path = Path::new("/sys/bus/pci/devices")
            .join(bdf)
            .join("power/runtime_status");
        let rstatus = world::read_trim(&rstatus_path);
        if matches!(rstatus.as_deref(), Some("suspending") | Some("resuming")) {
            return;
        }

        let live = gate_actions::nvidia_powerd_is_active();
        if live == want {
            self.attempted_for_want = Some(want);
            return;
        }

        self.attempted_for_want = Some(want);
        let gpu_active = rstatus.as_deref() == Some("active");
        if !want && !gpu_active {
            // The GPU is asleep: stopping nvidia-powerd via prepare-off would
            // wake it to D0. Leave the service alone; the gate path stops it
            // through systemd when a rail cut or AC event actually needs it.
            return;
        }
        self.in_flight.store(true, Ordering::Release);
        let in_flight = self.in_flight.clone();
        let _ = thread::Builder::new()
            .name("gigamate-powerd-orch".into())
            .spawn(move || {
                if want {
                    let _ = std::process::Command::new("systemctl")
                        .args(["start", "nvidia-powerd.service"])
                        .status();
                } else {
                    // GPU is already in D0: stop nvidia-powerd directly via
                    // systemd (passwordless via 50-gigamate.rules, no pkexec,
                    // works even while apps/displays are using the dGPU).
                    let _ = std::process::Command::new("systemctl")
                        .args(["stop", "nvidia-powerd.service"])
                        .status();
                }
                in_flight.store(false, Ordering::Release);
            });
    }
}
