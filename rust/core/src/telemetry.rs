//! Live power/thermal meter for the Overview: owns the read-only
//! `gigamate-telemetry` helper subprocess and publishes the latest sample
//! through the `perf` object in `snapshot` replies.
//!
//! The meter is deliberately dumb about hardware: it decides *whether* to
//! sample based on config, AC state, active profile and the Overview
//! foreground lease, and lets the helper enforce the no-wake rule (NVML is
//! only touched when the dGPU's sysfs `runtime_status` is already `active`).
//!
//! Foreground lease: the dashboard passes `overview: true` with its `snapshot`
//! RPC every 1.5 s while the Overview page is visible and the window is not
//! minimized. Window focus is deliberately NOT required, so sampling continues
//! while a fullscreen game covers the window. A lease older than
//! `FOREGROUND_LEASE_SEC` (or an explicit `false`) stops the helper, so tab
//! switches, minimizes and Center crashes all stop sampling without extra
//! signalling.

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use crate::cfg_bool;
use crate::json::JsonValue;
use crate::world;

const TELEMETRY_HELPER: &str = "/usr/lib/gigamate/gigamate-telemetry";
const PKEXEC: &str = "/usr/bin/pkexec";

/// `overview` leases older than this stop the helper (dashboard polls 1.5 s).
const FOREGROUND_LEASE_SEC: f64 = 5.0;
/// Helper ticks at 1 s.
const HELPER_TICK_MS: u64 = 1000;
/// A sample older than this is reported as `stale`.
const STALE_SEC: f64 = 4.0;
/// Restart backoff after a failed/hung spawn.
const RETRY_SEC: f64 = 30.0;
/// Kill a freshly started helper that produces no sample within this window.
const START_TIMEOUT_SEC: f64 = 5.0;

/// Flags of the helper instance currently running.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Flags {
    rapl: bool,
    nvml: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Off,
    Starting,
    Active,
    Missing,
    Unauthorized,
    Error,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Off => "off",
            Status::Starting => "starting",
            Status::Active => "active",
            Status::Missing => "missing",
            Status::Unauthorized => "unauthorized",
            Status::Error => "error",
        }
    }
}

pub(crate) struct PowerMeter {
    foreground_at: f64,
    running: Option<(Child, ChildStdin)>,
    rx: Option<Receiver<JsonValue>>,
    running_flags: Option<Flags>,
    started_at: f64,
    latest: Option<JsonValue>,
    latest_at: f64,
    status: Status,
    /// Gate explanation for the dGPU half, mirrored into `perf.dgpu_gate`.
    dgpu_gate: &'static str,
    /// Set while a retry backoff blocks respawning.
    retry_at: Option<f64>,
    /// Last flags seen by `sync`, to reset the backoff on any change.
    last_wanted: Option<Flags>,
}

impl PowerMeter {
    pub(crate) fn new() -> Self {
        PowerMeter {
            foreground_at: f64::NEG_INFINITY,
            running: None,
            rx: None,
            running_flags: None,
            started_at: 0.0,
            latest: None,
            latest_at: 0.0,
            status: Status::Off,
            dgpu_gate: "not_foreground",
            retry_at: None,
            last_wanted: None,
        }
    }

    /// Record the Overview's foreground state. Only `Some(true)` refreshes
    /// the lease; `Some(false)` clears it; `None` leaves it untouched. A
    /// *transition* into foreground (not a lease refresh) clears the retry
    /// backoff, so a declined pkexec cannot prompt-storm at the dashboard's
    /// 1.5 s cadence.
    pub(crate) fn set_foreground(&mut self, fg: bool, now: f64) {
        let was_fg = self.foreground(now);
        self.foreground_at = if fg { now } else { f64::NEG_INFINITY };
        if fg && !was_fg {
            self.retry_at = None;
        }
    }

    fn foreground(&self, now: f64) -> bool {
        now - self.foreground_at < FOREGROUND_LEASE_SEC
    }

    /// Start/stop/restart the helper for the current conditions. Never blocks:
    /// `spawn()` returns immediately and failures are detected in `poll`.
    pub(crate) fn sync(
        &mut self,
        cfg: &JsonValue,
        ac_online: bool,
        profile: Option<i64>,
        discovered: &[i64],
        suspended: bool,
        now: f64,
    ) {
        let fg = !suspended && self.foreground(now);
        let cpu_cfg = cfg_bool(cfg, "overview_cpu_power_enabled", false);
        let dgpu_cfg = cfg_bool(cfg, "overview_dgpu_telemetry_enabled", false);

        self.dgpu_gate = if !dgpu_cfg {
            "off_setting"
        } else if !fg {
            "not_foreground"
        } else if !ac_online {
            "on_battery"
        } else if profile.is_none() {
            "unknown_profile"
        } else if !allowed_profiles(cfg, discovered).contains(&profile.unwrap()) {
            "profile"
        } else if world::gate_gated() {
            "gated"
        } else {
            // Sampling is wanted in both the `active` and `asleep` cases so
            // values appear the moment the dGPU wakes on its own; the helper
            // enforces the no-wake rule per tick.
            match world::gpu_bdf().as_deref().and_then(dgpu_runtime_status) {
                Some(status) if status == "active" => "active",
                Some(_) => "asleep",
                None => "absent",
            }
        };

        let want_rapl = cpu_cfg && fg;
        let want_nvml = matches!(self.dgpu_gate, "active" | "asleep");
        let wanted = if want_rapl || want_nvml {
            Some(Flags {
                rapl: want_rapl,
                nvml: want_nvml,
            })
        } else {
            None
        };

        if wanted != self.last_wanted {
            self.retry_at = None;
            self.last_wanted = wanted;
        }
        if self.running_flags == wanted {
            if wanted.is_none() {
                // Settings were turned off after a failure: stop reporting
                // the stale error/unauthorized state.
                self.status = Status::Off;
            }
            return; // already running the right helper (or correctly stopped)
        }
        if let Some(at) = self.retry_at {
            if now < at {
                return;
            }
            self.retry_at = None;
        }
        self.stop();

        let Some(flags) = wanted else {
            self.status = Status::Off;
            return;
        };
        match self.spawn(flags) {
            Some((child, stdin, rx)) => {
                self.running = Some((child, stdin));
                self.rx = Some(rx);
                self.running_flags = Some(flags);
                self.started_at = now;
                self.status = Status::Starting;
            }
            None => {
                self.status = Status::Missing;
                self.retry_at = Some(now + RETRY_SEC);
            }
        }
    }

    fn spawn(&self, flags: Flags) -> Option<(Child, ChildStdin, Receiver<JsonValue>)> {
        if !std::path::Path::new(TELEMETRY_HELPER).exists() {
            return None;
        }
        let mut args: Vec<String> = vec!["--tick-ms".into(), HELPER_TICK_MS.to_string()];
        if flags.rapl {
            args.push("--rapl".into());
        }
        if flags.nvml {
            args.push("--nvml".into());
        }
        // RAPL needs root (powercap `energy_uj` is mode 0400); NVML reads do
        // not. Privileged runs reuse the pkexec + polkit pattern of the other
        // helpers; everything else spawns directly as the user.
        let mut cmd = if flags.rapl {
            if !std::path::Path::new(PKEXEC).exists() {
                return None;
            }
            let mut c = Command::new(PKEXEC);
            c.arg(TELEMETRY_HELPER);
            c
        } else {
            Command::new(TELEMETRY_HELPER)
        };
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().ok()?;
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let (tx, rx): (Sender<JsonValue>, Receiver<JsonValue>) = channel();
        // Reader thread: forward one JSON line per sample. EOF (helper exit
        // or core dropping the pipe) simply ends the thread.
        let _ = thread::Builder::new()
            .name("telemetry-reader".into())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(value) = JsonValue::parse(&line) {
                        if tx.send(value).is_err() {
                            break;
                        }
                    }
                }
            });
        Some((child, stdin, rx))
    }

    fn stop(&mut self) {
        // Drop stdin first: the helper exits on EOF, kill() is the backstop.
        if let Some((mut child, _stdin)) = self.running.take() {
            let _ = child.kill();
            // Reap on a detached thread: try_wait() right after kill() often
            // returns Ok(None) and dropping the handle would leave a zombie.
            let _ = thread::Builder::new()
                .name("telemetry-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        self.rx = None; // reader thread ends on pipe EOF
        self.running_flags = None;
        self.latest = None;
        self.latest_at = 0.0;
        if self.status != Status::Missing
            && self.status != Status::Unauthorized
            && self.status != Status::Error
        {
            self.status = Status::Off;
        }
    }

    /// Drain samples and detect dead/hung helpers. Called from the main loop.
    pub(crate) fn poll(&mut self, now: f64) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        let mut got = false;
        while let Ok(value) = rx.try_recv() {
            self.latest = Some(value);
            self.latest_at = now;
            got = true;
        }
        self.rx = Some(rx);
        if got {
            self.status = Status::Active;
            return;
        }
        if self.running.is_none() {
            return;
        }
        // Detect a helper that exited (pkexec denial) or hung before the
        // first sample. `try_wait` never blocks the main loop.
        let exited = self
            .running
            .as_mut()
            .map(|(child, _)| matches!(child.try_wait(), Ok(Some(_))))
            .unwrap_or(false);
        if exited || (self.status == Status::Starting && now - self.started_at > START_TIMEOUT_SEC)
        {
            let privileged = self.running_flags.map(|f| f.rapl).unwrap_or(false);
            self.stop();
            self.status = if exited && privileged {
                // pkexec was declined (polkit rule absent or denied).
                Status::Unauthorized
            } else {
                Status::Error
            };
            self.retry_at = Some(now + RETRY_SEC);
        }
    }

    /// The `perf` object merged into `snapshot` replies.
    pub(crate) fn snapshot(&self, now: f64) -> JsonValue {
        let latest = self.latest.as_ref();
        let read_f64 = |key: &str| {
            latest
                .and_then(|v| v.get_f64(key))
                .map(JsonValue::Float)
                .unwrap_or(JsonValue::Null)
        };
        let read_temp = || {
            latest
                .and_then(|v| v.get_i64("dgpu_temp_c"))
                .map(JsonValue::Int)
                .unwrap_or(JsonValue::Null)
        };
        let fresh = self.latest_at > 0.0;
        let stale = !fresh || (now - self.latest_at) > STALE_SEC;
        let age_ms = if fresh {
            ((now - self.latest_at).max(0.0) * 1000.0) as i64
        } else {
            -1
        };
        JsonValue::obj(vec![
            ("cpu_w", read_f64("cpu_w")),
            ("dgpu_temp_c", read_temp()),
            ("dgpu_w", read_f64("dgpu_w")),
            ("stale", JsonValue::Bool(stale)),
            ("meter", JsonValue::Str(self.status.as_str().into())),
            (
                "dgpu_gate",
                JsonValue::Str(self.dgpu_gate.into()),
            ),
            ("updated_ms", JsonValue::Int(age_ms)),
        ])
    }

    /// Best-effort kill on daemon shutdown; stdin EOF ends the helper anyway.
    pub(crate) fn shutdown(&mut self) {
        self.stop();
    }
}

/// Profile ids allowed to read dGPU telemetry. Explicit list from config;
/// absent key defaults to the high-performance end of the discovered set
/// (ids >= 2, i.e. Performance + Gaming on 4-profile machines, the top id
/// otherwise).
fn allowed_profiles(cfg: &JsonValue, discovered: &[i64]) -> Vec<i64> {
    if let Some(items) = cfg.get_array("overview_dgpu_profiles") {
        let ids: Vec<i64> = items
            .iter()
            .filter_map(|v| match v {
                JsonValue::Int(n) => Some(*n),
                _ => None,
            })
            .collect();
        if !ids.is_empty() {
            return ids;
        }
    }
    let hi: Vec<i64> = discovered.iter().copied().filter(|id| *id >= 2).collect();
    if !hi.is_empty() {
        return hi;
    }
    discovered.iter().copied().max().into_iter().collect()
}

fn dgpu_runtime_status(bdf: &str) -> Option<String> {
    let path = format!("/sys/bus/pci/devices/{bdf}/power/runtime_status");
    world::read_trim(std::path::Path::new(&path)).map(|s| s.trim().to_string())
}
