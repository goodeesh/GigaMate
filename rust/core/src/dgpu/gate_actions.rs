//! Gate operations for `gigamate-core`: build the same helper argv as
//! `dgpu_gate._build_gate_off_args` / `_gate_on_locked` and run it.
//!
//! Resolved values come from the gate state file (written by the helper) and
//! the `dgpu_gate` config section. If they are missing this module returns an
//! error and NEVER guesses a path or method.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gigamate_common::json::JsonValue;
use gigamate_common::world;

use super::holders::{self, HolderScanContext};
use super::power_view::ProcessIdentity;
use super::{run_helper_result, GATE_HELPER};

pub const CLOSE_TERM_GRACE_SEC: f64 = 3.0;
pub const CLOSE_KILL_GRACE_SEC: f64 = 2.0;

/// Progress emitted while closing confirmed holder identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseEvent {
    Started { targets: usize },
    UnitStopping { unit: String },
    TermSent { pid: u32, start_ticks: u64 },
    KillSent { pid: u32, start_ticks: u64 },
    TargetGone { pid: u32, start_ticks: u64 },
    TargetFailed { pid: u32, message: String },
}

/// Progress emitted by `gate_off` / `gate_on` from inside the worker job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatePhase {
    Update {
        phase: &'static str,
        detail: Option<String>,
    },
    Done,
    Failed(String),
}

pub struct GateSpec {
    pub bdf: String,
    pub path: String,
    pub off_method: String,
    pub on_method: String,
    pub sta_method: String,
    pub audio_bdf: Option<String>,
    pub bridge_bdf: Option<String>,
    pub quirks: Vec<String>,
    pub stopped_powerd: bool,
}

fn pci_sysfs_dir() -> std::path::PathBuf {
    std::env::var("GIGAMATE_PCI_SYSFS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/sys/bus/pci/devices"))
}

fn cfg_gate() -> Option<JsonValue> {
    world::read_json(&world::config_path()).and_then(|c| c.get("dgpu_gate").cloned())
}

fn sibling_audio_bdf(bdf: &str) -> Option<String> {
    let (bus, rest) = bdf.split_once(':')?;
    let (slot, _func) = rest.split_once('.')?;
    let candidate = format!("{bus}:{slot}.1");
    let dir = pci_sysfs_dir().join(&candidate);
    if dir.is_dir() {
        Some(candidate)
    } else {
        None
    }
}

fn bridge_bdf(bdf: &str) -> Option<String> {
    let dev = pci_sysfs_dir().join(bdf);
    let real = std::fs::canonicalize(dev).ok()?;
    let parent = real.parent()?;
    let name = parent.file_name()?.to_string_lossy().to_string();
    if name.contains(':') {
        Some(name)
    } else {
        None
    }
}

/// Auto-discover ACPI power-gate path + methods from sysfs `firmware_node` and
/// its parent (PCIe root port) `power_resources_*` directories, matching
/// Python's `find_dgpu_topology` + `resolve_gate_config`.
///
/// Returns `(acpi_path, off_method, on_method, sta_method, quirks)`.
fn discover_from_sysfs(bdf: &str) -> Option<(String, String, String, String, Vec<String>)> {
    let fw_link = pci_sysfs_dir().join(bdf).join("firmware_node");
    let fw_dir = std::fs::canonicalize(&fw_link).ok()?;

    let mut dirs_to_scan = vec![fw_dir.clone()];
    if let Some(parent) = fw_dir.parent() {
        dirs_to_scan.push(parent.to_path_buf());
    }

    let mut power_resources: Vec<String> = Vec::new();
    for dir in &dirs_to_scan {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("power_resources_") {
                continue;
            }
            let Ok(subs) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            for sub in subs.flatten() {
                if let Some(p) = world::read_trim(&sub.path().join("path")) {
                    if !p.is_empty() && !power_resources.contains(&p) {
                        power_resources.push(p);
                    }
                }
            }
        }
    }

    if !power_resources.is_empty() {
        // Prefer PG00 (matches Python `_rank` in `resolve_gate_config`).
        power_resources.sort_by_key(|p| {
            let upper = p.to_ascii_uppercase();
            (if upper.contains("PG00") { 0u8 } else { 1u8 }, upper)
        });
        let best = power_resources.into_iter().next()?;
        return Some((
            best,
            "_OFF".to_string(),
            "_ON".to_string(),
            "_STA".to_string(),
            vec!["remove_before_off".to_string()],
        ));
    }

    // Fallback: device firmware_node _PS3/_PS0/_PSC.
    let fw_path = world::read_trim(&fw_dir.join("path"))?;
    if fw_path.is_empty() {
        return None;
    }
    Some((
        fw_path,
        "_PS3".to_string(),
        "_PS0".to_string(),
        "_PSC".to_string(),
        vec!["remove_before_off".to_string()],
    ))
}

/// True when dGPU power gating is actionable on this system (spec resolves,
/// ACPI eval backend exists, and helper binary is present).
pub fn is_supported() -> bool {
    if resolve().is_none() {
        return false;
    }
    let has_acpi_backend = std::path::Path::new("/sys/devices/platform/gigamate_acpi/acpi_eval")
        .exists()
        || std::path::Path::new("/proc/acpi/call").exists();
    if !has_acpi_backend {
        return false;
    }
    if !world::is_root()
        && (!std::path::Path::new(GATE_HELPER).is_file()
            || !std::path::Path::new("/usr/bin/pkexec").exists())
    {
        return false;
    }
    true
}

pub fn resolve() -> Option<GateSpec> {
    let state = world::read_json(&world::gate_state_path());
    let cfg = cfg_gate();
    let bdf = state
        .as_ref()
        .and_then(|s| s.get_str("bdf"))
        .map(|s| s.to_string())
        .or_else(world::dgpu_bdf)?;

    let explicit_path = state
        .as_ref()
        .and_then(|s| s.get_str("acpi_path"))
        .map(|s| s.to_string())
        .or_else(|| {
            cfg.as_ref()
                .and_then(|c| c.get_str("path"))
                .map(|s| s.to_string())
        });

    let discovered = if explicit_path.is_none() {
        discover_from_sysfs(&bdf)
    } else {
        None
    };

    let (path, default_off, default_on, default_sta, default_quirks) = match explicit_path {
        Some(p) => (
            p,
            "_OFF".to_string(),
            "_ON".to_string(),
            "_STA".to_string(),
            Vec::new(),
        ),
        None => discovered?,
    };

    let off_method = cfg
        .as_ref()
        .and_then(|c| c.get_str("method"))
        .map(|s| s.to_string())
        .unwrap_or(default_off);
    let on_method = state
        .as_ref()
        .and_then(|s| s.get_str("on_method"))
        .map(|s| s.to_string())
        .or_else(|| {
            cfg.as_ref()
                .and_then(|c| c.get_str("on_method"))
                .map(|s| s.to_string())
        })
        .unwrap_or(default_on);
    let sta_method = state
        .as_ref()
        .and_then(|s| s.get_str("sta_method"))
        .map(|s| s.to_string())
        .or_else(|| {
            cfg.as_ref()
                .and_then(|c| c.get_str("sta_method"))
                .map(|s| s.to_string())
        })
        .unwrap_or(default_sta);
    // Derive the HDMI-audio sibling (.1) and the upstream bridge from sysfs
    // when the state file predates them (Python uses `find_dgpu_topology`).
    let derived_audio = sibling_audio_bdf(&bdf);
    let derived_bridge = bridge_bdf(&bdf);
    let audio_bdf = state
        .as_ref()
        .and_then(|s| s.get_str("audio_bdf"))
        .map(|s| s.to_string())
        .or_else(|| {
            cfg.as_ref()
                .and_then(|c| c.get_str("audio_bdf"))
                .map(|s| s.to_string())
        })
        .or(derived_audio);
    let bridge_bdf = state
        .as_ref()
        .and_then(|s| s.get_str("bridge_bdf"))
        .map(|s| s.to_string())
        .or_else(|| {
            cfg.as_ref()
                .and_then(|c| c.get_str("bridge_bdf"))
                .map(|s| s.to_string())
        })
        .or(derived_bridge);
    let mut quirks = Vec::new();
    if let Some(JsonValue::Array(items)) = cfg.as_ref().and_then(|c| c.get("quirks")) {
        for item in items {
            if let JsonValue::Str(s) = item {
                quirks.push(s.clone());
            }
        }
    } else {
        quirks = default_quirks;
    }
    let stopped_powerd = state
        .as_ref()
        .and_then(|s| s.get_bool("stopped_nvidia_powerd"))
        .unwrap_or(false);
    Some(GateSpec {
        bdf,
        path,
        off_method,
        on_method,
        sta_method,
        audio_bdf,
        bridge_bdf,
        quirks,
        stopped_powerd,
    })
}

fn run(args: &[String], timeout_secs: u64) -> Result<JsonValue, String> {
    run_helper_result(GATE_HELPER, args, Duration::from_secs(timeout_secs))
        .map_err(|e| e.to_string())
        .and_then(|res| {
            if res.get_bool("ok") == Some(true) {
                Ok(res)
            } else {
                Err(res
                    .get_str("error")
                    .or_else(|| res.get_str("reason"))
                    .unwrap_or("gate_failed")
                    .to_string())
            }
        })
}

fn wall_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn publish_transition(
    kind: &str,
    phase: &str,
    running: bool,
    requested_by: &str,
    detail: Option<&str>,
    error: Option<&str>,
    started_at: f64,
) {
    let rec = gigamate_common::Json::Obj(vec![
        ("kind".into(), gigamate_common::Json::Str(kind.to_string())),
        ("phase".into(), gigamate_common::Json::Str(phase.to_string())),
        ("running".into(), gigamate_common::Json::Bool(running)),
        ("mode".into(), gigamate_common::Json::Null),
        (
            "pid".into(),
            gigamate_common::Json::Num(std::process::id() as i64),
        ),
        (
            "requested_by".into(),
            gigamate_common::Json::Str(requested_by.to_string()),
        ),
        ("started_at".into(), gigamate_common::Json::Float(started_at)),
        ("updated_at".into(), gigamate_common::Json::Float(wall_now())),
        (
            "detail".into(),
            detail
                .map(|s| gigamate_common::Json::Str(s.to_string()))
                .unwrap_or(gigamate_common::Json::Null),
        ),
        (
            "error".into(),
            error
                .map(|s| gigamate_common::Json::Str(s.to_string()))
                .unwrap_or(gigamate_common::Json::Null),
        ),
    ]);
    let _ = world::write_atomic(&world::transition_state_path(), &rec.render());
}

struct TransitionGuard {
    lock_file: Option<std::fs::File>,
    kind: &'static str,
    requested_by: String,
    started_at: f64,
}

impl TransitionGuard {
    fn acquire(
        kind: &'static str,
        phase: &str,
        detail: &str,
        requested_by: &str,
    ) -> Result<Self, String> {
        extern "C" {
            fn flock(fd: i32, op: i32) -> i32;
        }
        use std::os::unix::io::AsRawFd;
        let lock_path = world::transition_lock_path();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .ok();
        if let Some(ref f) = file {
            if unsafe { flock(f.as_raw_fd(), 2 | 4) != 0 } {
                return Err("Another dGPU power transition is in progress.".to_string());
            }
        }
        let started_at = wall_now();
        publish_transition(
            kind,
            phase,
            true,
            requested_by,
            Some(detail),
            None,
            started_at,
        );
        Ok(TransitionGuard {
            lock_file: file,
            kind,
            requested_by: requested_by.to_string(),
            started_at,
        })
    }

    fn finish(self, ok: bool, error: Option<&str>) {
        publish_transition(
            self.kind,
            if ok { "done" } else { "failed" },
            false,
            &self.requested_by,
            None,
            error,
            self.started_at,
        );
        if let Some(ref f) = self.lock_file {
            extern "C" {
                fn flock(fd: i32, op: i32) -> i32;
            }
            use std::os::unix::io::AsRawFd;
            unsafe { flock(f.as_raw_fd(), 8) };
        }
    }
}

fn pause_audio_units() -> Vec<&'static str> {
    // Stop pipewire-pulse.socket + pipewire.socket together with the services
    // so desktop Pulse clients cannot socket-activate them back mid-transition.
    const CANDIDATES: &[&str] = &[
        "pipewire-pulse.socket",
        "pipewire.socket",
        "pipewire-pulse.service",
        "wireplumber.service",
        "pipewire.service",
    ];
    let mut active = Vec::new();
    for &unit in CANDIDATES {
        let is_active = std::process::Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", unit])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if is_active {
            active.push(unit);
        }
    }
    if active.is_empty() {
        return active;
    }
    let mut args = vec!["--user", "stop"];
    args.extend(active.iter().copied());
    let ok = std::process::Command::new("systemctl")
        .args(&args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        std::thread::sleep(Duration::from_millis(150));
        active
    } else {
        Vec::new()
    }
}

fn resume_audio_units(units: &[&str]) {
    if units.is_empty() {
        return;
    }
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "reset-failed"])
        .args(units)
        .status();
    // Start sockets before pipewire.service before wireplumber/pipewire-pulse.
    const ORDER: &[&str] = &[
        "pipewire.socket",
        "pipewire-pulse.socket",
        "pipewire.service",
        "wireplumber.service",
        "pipewire-pulse.service",
    ];
    for &unit in ORDER {
        if units.contains(&unit) {
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "start", unit])
                .status();
        }
    }
    // KDE Plasma's `plasma-pa` volume-key handler runs inside `kded6` and can
    // lose its PulseAudio event subscription when pipewire-pulse restarts
    // underneath it (causing volume keys to step ±5% from a stale cached level).
    // Kick `plasma-kded6.service` if active so it reconnects cleanly.
    if units.contains(&"pipewire-pulse.service") || units.contains(&"pipewire.service") {
        let kded_active = std::process::Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", "plasma-kded6.service"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if kded_active {
            std::thread::sleep(Duration::from_millis(300));
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "restart", "plasma-kded6.service"])
                .status();
        }
    }
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

fn pidfd_open_raw(pid: u32) -> Result<i32, i32> {
    let res = unsafe {
        libc::syscall(
            libc::SYS_pidfd_open,
            pid as libc::c_long,
            0 as libc::c_long,
        )
    };
    if res >= 0 {
        Ok(res as i32)
    } else {
        Err(last_errno())
    }
}

fn pidfd_send_signal_raw(fd: i32, sig: i32) -> Result<(), i32> {
    let res = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd as libc::c_long,
            sig as libc::c_long,
            0 as libc::c_long,
            0 as libc::c_long,
        )
    };
    if res == 0 {
        Ok(())
    } else {
        Err(last_errno())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalOutcome {
    Sent,
    Gone,
    Protected,
}

fn send_signal_if_identity_matched(
    id: ProcessIdentity,
    sig: i32,
) -> Result<SignalOutcome, String> {
    let Some(live) = holders::read_live_process(id.pid) else {
        return Ok(SignalOutcome::Gone);
    };
    if live.start_ticks != id.start_ticks {
        return Ok(SignalOutcome::Gone);
    }
    if live.protected || live.uid != world::uid() {
        return Ok(SignalOutcome::Protected);
    }

    match pidfd_open_raw(id.pid) {
        Ok(fd) => {
            let outcome = match holders::read_live_process(id.pid) {
                None => SignalOutcome::Gone,
                Some(recheck) if recheck.start_ticks != id.start_ticks => {
                    SignalOutcome::Gone
                }
                Some(recheck) if recheck.protected || recheck.uid != world::uid() => {
                    SignalOutcome::Protected
                }
                Some(_) => match pidfd_send_signal_raw(fd, sig) {
                    Ok(()) => SignalOutcome::Sent,
                    Err(errno) if errno == libc::ESRCH => SignalOutcome::Gone,
                    Err(errno) => {
                        unsafe { libc::close(fd) };
                        return Err(format!(
                            "pidfd_send_signal({}, {sig}) failed: {}",
                            id.pid,
                            std::io::Error::from_raw_os_error(errno)
                        ));
                    }
                },
            };
            unsafe { libc::close(fd) };
            Ok(outcome)
        }
        Err(errno) if errno == libc::ESRCH => Ok(SignalOutcome::Gone),
        Err(errno) if errno == libc::ENOSYS || errno == libc::EINVAL => {
            // Kernel without pidfd support: re-check identity immediately
            // before signalling; never send a PID-only signal.
            let Some(recheck) = holders::read_live_process(id.pid) else {
                return Ok(SignalOutcome::Gone);
            };
            if recheck.start_ticks != id.start_ticks {
                return Ok(SignalOutcome::Gone);
            }
            if recheck.protected || recheck.uid != world::uid() {
                return Ok(SignalOutcome::Protected);
            }
            let res = unsafe { libc::kill(id.pid as i32, sig) };
            if res == 0 {
                Ok(SignalOutcome::Sent)
            } else {
                let errno = last_errno();
                if errno == libc::ESRCH {
                    Ok(SignalOutcome::Gone)
                } else {
                    Err(format!(
                        "kill({}, {sig}) failed: {}",
                        id.pid,
                        std::io::Error::from_raw_os_error(errno)
                    ))
                }
            }
        }
        Err(errno) => Err(format!(
            "pidfd_open({}) failed: {}",
            id.pid,
            std::io::Error::from_raw_os_error(errno)
        )),
    }
}

fn identity_alive(id: ProcessIdentity) -> bool {
    holders::read_live_process(id.pid)
        .map(|live| live.start_ticks == id.start_ticks)
        .unwrap_or(false)
}

/// Close confirmed target identities politely: stop user units where
/// applicable, SIGTERM, wait `CLOSE_TERM_GRACE_SEC`, then SIGKILL and wait
/// `CLOSE_KILL_GRACE_SEC`. Identity and protection are re-read before every
/// signal; protected or other-UID processes are never signalled.
pub fn close_targets(
    targets: &[ProcessIdentity],
    progress: &mut dyn FnMut(CloseEvent),
) -> Result<(), String> {
    if targets.is_empty() {
        return Ok(());
    }
    let mut ids: Vec<ProcessIdentity> = Vec::new();
    for &id in targets {
        if id.pid <= 1 {
            return Err("invalid pid".to_string());
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    progress(CloseEvent::Started {
        targets: ids.len(),
    });

    let mut candidates: Vec<ProcessIdentity> = Vec::new();
    for &id in &ids {
        match holders::read_live_process(id.pid) {
            Some(live) if live.start_ticks == id.start_ticks => {
                if live.protected || live.uid != world::uid() {
                    progress(CloseEvent::TargetFailed {
                        pid: id.pid,
                        message: "protected process".to_string(),
                    });
                } else {
                    candidates.push(id);
                }
            }
            Some(_) => progress(CloseEvent::TargetGone {
                pid: id.pid,
                start_ticks: id.start_ticks,
            }),
            None => progress(CloseEvent::TargetGone {
                pid: id.pid,
                start_ticks: id.start_ticks,
            }),
        }
    }

    let mut stopped_units: Vec<String> = Vec::new();
    for &id in &candidates {
        let Some(live) = holders::read_live_process(id.pid) else {
            continue;
        };
        if live.start_ticks != id.start_ticks {
            continue;
        }
        if let Some(unit) = live.user_unit {
            if !stopped_units.contains(&unit) {
                progress(CloseEvent::UnitStopping { unit: unit.clone() });
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "stop", "--no-block", &unit])
                    .status();
                stopped_units.push(unit);
            }
        }
    }

    for &id in &candidates {
        match send_signal_if_identity_matched(id, libc::SIGTERM) {
            Ok(SignalOutcome::Sent) => progress(CloseEvent::TermSent {
                pid: id.pid,
                start_ticks: id.start_ticks,
            }),
            Ok(SignalOutcome::Gone) => progress(CloseEvent::TargetGone {
                pid: id.pid,
                start_ticks: id.start_ticks,
            }),
            Ok(SignalOutcome::Protected) => progress(CloseEvent::TargetFailed {
                pid: id.pid,
                message: "protected process".to_string(),
            }),
            Err(err) => progress(CloseEvent::TargetFailed {
                pid: id.pid,
                message: err,
            }),
        }
    }
    let term_deadline =
        std::time::Instant::now() + Duration::from_secs_f64(CLOSE_TERM_GRACE_SEC);
    while std::time::Instant::now() < term_deadline {
        if candidates.iter().all(|id| !identity_alive(*id)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    for &id in &candidates {
        if !identity_alive(id) {
            continue;
        }
        match send_signal_if_identity_matched(id, libc::SIGKILL) {
            Ok(SignalOutcome::Sent) => progress(CloseEvent::KillSent {
                pid: id.pid,
                start_ticks: id.start_ticks,
            }),
            Ok(SignalOutcome::Gone) => progress(CloseEvent::TargetGone {
                pid: id.pid,
                start_ticks: id.start_ticks,
            }),
            Ok(SignalOutcome::Protected) => progress(CloseEvent::TargetFailed {
                pid: id.pid,
                message: "protected process".to_string(),
            }),
            Err(err) => progress(CloseEvent::TargetFailed {
                pid: id.pid,
                message: err,
            }),
        }
    }
    let kill_deadline =
        std::time::Instant::now() + Duration::from_secs_f64(CLOSE_KILL_GRACE_SEC);
    while std::time::Instant::now() < kill_deadline {
        if candidates.iter().all(|id| !identity_alive(*id)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let mut remaining: Vec<String> = Vec::new();
    for &id in &ids {
        if let Some(live) = holders::read_live_process(id.pid) {
            if live.start_ticks == id.start_ticks {
                remaining.push(format!("{} ({})", id.pid, if live.protected || live.uid != world::uid() { "protected" } else { "still running" }));
                progress(CloseEvent::TargetFailed {
                    pid: id.pid,
                    message: if live.protected || live.uid != world::uid() {
                        "protected process remains".to_string()
                    } else {
                        "process still running".to_string()
                    },
                });
            } else {
                progress(CloseEvent::TargetGone {
                    pid: id.pid,
                    start_ticks: id.start_ticks,
                });
            }
        } else {
            progress(CloseEvent::TargetGone {
                pid: id.pid,
                start_ticks: id.start_ticks,
            });
        }
    }
    if remaining.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "confirmed process identity remains: {}",
            remaining.join(", ")
        ))
    }
}

/// Terminate a single non-protected holder PID by resolving its live identity
/// and delegating to [`close_targets`] (never a PID-only signal path).
pub fn close_single_holder(pid: u32) -> Result<(), String> {
    if pid <= 1 {
        return Err("invalid pid".to_string());
    }
    let bdf = world::dgpu_bdf();
    let runtime_status = bdf.as_deref().and_then(super::pci_runtime_status);
    let scan = holders::scan_holders(&HolderScanContext {
        dgpu_bdf: bdf,
        runtime_status,
    });
    let proc = scan
        .apps
        .iter()
        .flat_map(|app| app.processes.iter())
        .find(|p| p.pid == pid)
        .ok_or_else(|| format!("pid {pid} is not holding the dGPU"))?;
    if proc.protected || proc.uid != world::uid() {
        return Err("Cannot kill protected process".to_string());
    }
    close_targets(&[proc.identity()], &mut |_| {})
}

pub(crate) fn nvidia_powerd_is_active() -> bool {
    std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", "nvidia-powerd.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Stop `nvidia-powerd` through systemd without invoking the `prepare-off`
/// helper, which deliberately wakes the dGPU to D0. Safe while the GPU is
/// already active or suspended; callers recheck runtime state afterwards.
pub(crate) fn stop_nvidia_powerd_direct() -> bool {
    if !nvidia_powerd_is_active() {
        return true;
    }
    let stopped = std::process::Command::new("systemctl")
        .args(["stop", "nvidia-powerd.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    stopped || !nvidia_powerd_is_active()
}

fn audio_card_index(audio_bdf: &str) -> Option<String> {
    let sound_dir = pci_sysfs_dir().join(audio_bdf).join("sound");
    for entry in std::fs::read_dir(sound_dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(suffix) = name.strip_prefix("card") {
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                return Some(suffix.to_string());
            }
        }
    }
    None
}

fn nvidia_audio_card_has_holders(audio_bdf: &str) -> bool {
    let Some(idx) = audio_card_index(audio_bdf) else {
        return false;
    };
    let prefixes = [
        format!("/dev/snd/controlC{idx}"),
        format!("/dev/snd/pcmC{idx}"),
    ];
    let own_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let target = target.to_string_lossy();
            for prefix in &prefixes {
                if let Some(rest) = target.strip_prefix(prefix.as_str()) {
                    if rest.is_empty()
                        || !rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn run_pactl_card_off(card: &str) -> bool {
    let mut child = match std::process::Command::new("pactl")
        .args(["set-card-profile", card, "off"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return false,
        }
    }
}

fn find_pipewire_alsa_device_ids(audio_bdf: &str) -> Vec<u32> {
    let Ok(out) = std::process::Command::new("pw-cli")
        .args(["ls", "Device"])
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    // `pw-cli ls Device` prints `device.name = "alsa_card.pci-0000_64_00.1"`,
    // not `device.bus-path`. Match `device.name` (with `:` replaced by `_`).
    let needle = format!(
        "device.name = \"alsa_card.pci-{}\"",
        audio_bdf.to_ascii_lowercase().replace(':', "_")
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ids = Vec::new();
    let mut cur_id: Option<u32> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("id ") {
            cur_id = rest
                .split(',')
                .next()
                .and_then(|s| s.trim().parse::<u32>().ok());
        } else if trimmed.to_ascii_lowercase().contains(&needle) {
            if let Some(id) = cur_id.take() {
                ids.push(id);
            }
        }
    }
    ids
}

fn run_pw_cli_destroy(id: u32) -> bool {
    let mut child = match std::process::Command::new("pw-cli")
        .args(["destroy", &id.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return false,
        }
    }
}

pub fn release_nvidia_audio_card(audio_bdf: &str) -> bool {
    // Fast path: if WirePlumber already disabled the NVIDIA HDMI card (or
    // nothing holds `/dev/snd/controlC*` open), skip pw-cli/pactl and never
    // trigger `pause_audio_units()`.
    if !nvidia_audio_card_has_holders(audio_bdf) {
        return true;
    }
    // Prefer `pw-cli destroy <id>` on the exact PipeWire ALSA device matching
    // `device.bus-path = "pci-<audio_bdf>"`: unlike `pactl set-card-profile off`,
    // this makes both pipewire and wireplumber close `/dev/snd/controlC*`
    // immediately without touching speakers, Bluetooth AirPods, or kded6.
    let pw_ids = find_pipewire_alsa_device_ids(audio_bdf);
    let mut attempted = false;
    for id in pw_ids {
        if run_pw_cli_destroy(id) {
            attempted = true;
        }
    }
    if !attempted {
        let card = format!("alsa_card.pci-{}", audio_bdf.replace(':', "_"));
        if !run_pactl_card_off(&card) {
            return false;
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        if !nvidia_audio_card_has_holders(audio_bdf) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    !nvidia_audio_card_has_holders(audio_bdf)
}

fn wait_for_dgpu_suspend(bdf: &str, timeout: Duration, cancel: &AtomicBool) -> bool {
    let path = pci_sysfs_dir().join(bdf).join("power/runtime_status");
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        if world::read_trim(&path).as_deref() == Some("suspended") {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    false
}

/// Safely stop `nvidia-powerd.service` via `prepare-off` (wakes GPU to D0 if
/// needed, stops `nvidia-powerd`, and immediately restores `power/control=auto`).
pub(crate) fn stop_nvidia_powerd_safely(bdf: &str) -> Result<JsonValue, String> {
    let args = vec![
        "prepare-off".to_string(),
        "--bdf".to_string(),
        bdf.to_string(),
        "--allow-active".to_string(),
    ];
    run(&args, 90)
}

pub fn gate_off(
    progress: &mut dyn FnMut(GatePhase),
    cancel: &AtomicBool,
) -> Result<JsonValue, String> {
    let spec = resolve().ok_or_else(|| "gate_config_unresolved".to_string())?;
    let guard = TransitionGuard::acquire(
        "off",
        "cutting",
        "Cutting the dGPU power rail (audio units and powerd preparation)…",
        "core",
    )?;
    if cancel.load(Ordering::SeqCst) {
        guard.finish(false, Some("cancelled_before_cut"));
        return Err("cancelled_before_cut".to_string());
    }
    progress(GatePhase::Update {
        phase: "preparing",
        detail: Some("Preparing the dGPU power rail…".to_string()),
    });

    let audio_bdf = spec.audio_bdf.clone();
    // Release only the NVIDIA HDMI ALSA card early (zero impact on other audio
    // devices) so `.1` can runtime-suspend immediately and never delay `.0`'s
    // RTD3 entry. Full `pause_audio_units()` fallback still waits until after
    // D3cold so audio is never down during the RTD3 wait.
    progress(GatePhase::Update {
        phase: "preparing",
        detail: Some("Releasing NVIDIA HDMI audio…".to_string()),
    });
    let mut audio_released = audio_bdf
        .as_deref()
        .map(release_nvidia_audio_card)
        .unwrap_or(true);

    let mut stopped_powerd = spec.stopped_powerd;
    let mut stopped_here = false;
    let restore_powerd = |stopped_here: bool| {
        if stopped_here && world::ac_online() {
            let profile = gigamate_common::config_store::load_config()
                .get_i64("acpi_profile")
                .unwrap_or(1);
            if profile >= 2 {
                let _ = std::process::Command::new("systemctl")
                    .args(["start", "nvidia-powerd.service"])
                    .status();
            }
        }
    };
    let rstatus_path = pci_sysfs_dir().join(&spec.bdf).join("power/runtime_status");
    let stop_powerd_without_wake = |progress: &mut dyn FnMut(GatePhase),
                                    stopped_powerd: &mut bool,
                                    stopped_here: &mut bool|
     -> Result<(), String> {
        if cancel.load(Ordering::SeqCst) || world::ac_online() {
            return Err("cancelled_before_cut".to_string());
        }
        progress(GatePhase::Update {
            phase: "preparing",
            detail: Some("Stopping nvidia-powerd without waking the dGPU…".to_string()),
        });
        if !stop_nvidia_powerd_direct() {
            return Err(
                "Could not stop nvidia-powerd without waking the dGPU; not cutting the power rail."
                    .to_string(),
            );
        }
        *stopped_powerd = true;
        *stopped_here = true;
        Ok(())
    };

    if nvidia_powerd_is_active() {
        if let Err(err) = stop_powerd_without_wake(progress, &mut stopped_powerd, &mut stopped_here) {
            if err == "cancelled_before_cut" {
                restore_powerd(stopped_here);
                guard.finish(false, Some(&err));
                return Err(err);
            }
            progress(GatePhase::Failed(err.clone()));
            guard.finish(false, Some(&err));
            return Err(err);
        }
    }

    // Never rely on the caller having stopped powerd or waited for D3cold:
    // verify and wait for a genuinely suspended GPU before any rail cut.
    if world::read_trim(&rstatus_path).as_deref() != Some("suspended") {
        progress(GatePhase::Update {
            phase: "waiting_sleep",
            detail: Some("Waiting for discrete GPU to enter D3cold sleep…".to_string()),
        });
        let suspended = wait_for_dgpu_suspend(&spec.bdf, Duration::from_secs(20), cancel);
        if cancel.load(Ordering::SeqCst) || world::ac_online() {
            restore_powerd(stopped_here);
            guard.finish(false, Some("cancelled_before_cut"));
            return Err("cancelled_before_cut".to_string());
        }
        if !suspended || world::read_trim(&rstatus_path).as_deref() != Some("suspended") {
            let err = "The dGPU did not enter D3cold sleep; not cutting the power rail.";
            restore_powerd(stopped_here);
            progress(GatePhase::Failed(err.to_string()));
            guard.finish(false, Some(err));
            return Err(err.to_string());
        }
    }
    // A service manager or powerd orchestrator could have restarted
    // nvidia-powerd while we waited. Stop it again and re-verify D3cold.
    if nvidia_powerd_is_active() {
        if let Err(err) = stop_powerd_without_wake(progress, &mut stopped_powerd, &mut stopped_here) {
            if err == "cancelled_before_cut" {
                restore_powerd(stopped_here);
                guard.finish(false, Some(&err));
                return Err(err);
            }
            progress(GatePhase::Failed(err.clone()));
            guard.finish(false, Some(&err));
            return Err(err);
        }
        if world::read_trim(&rstatus_path).as_deref() != Some("suspended") {
            progress(GatePhase::Update {
                phase: "waiting_sleep",
                detail: Some("Waiting for discrete GPU to enter D3cold sleep…".to_string()),
            });
            let suspended = wait_for_dgpu_suspend(&spec.bdf, Duration::from_secs(20), cancel);
            if cancel.load(Ordering::SeqCst) || world::ac_online() {
                restore_powerd(stopped_here);
                guard.finish(false, Some("cancelled_before_cut"));
                return Err("cancelled_before_cut".to_string());
            }
            if !suspended || world::read_trim(&rstatus_path).as_deref() != Some("suspended") {
                let err = "The dGPU did not enter D3cold sleep after nvidia-powerd stopped; not cutting the power rail.";
                restore_powerd(stopped_here);
                progress(GatePhase::Failed(err.to_string()));
                guard.finish(false, Some(err));
                return Err(err.to_string());
            }
        }
    }

    let mut paused: Vec<&'static str> = Vec::new();
    if audio_bdf.is_some() && !audio_released {
        // Re-check once after D3cold before falling back to pausing PipeWire.
        audio_released = audio_bdf
            .as_deref()
            .map(release_nvidia_audio_card)
            .unwrap_or(true);
        if !audio_released {
            progress(GatePhase::Update {
                phase: "preparing",
                detail: Some("Pausing audio units…".to_string()),
            });
            paused = pause_audio_units();
        }
    }

    let mut args: Vec<String> = vec![
        "gate-off".into(),
        "--bdf".into(),
        spec.bdf,
        "--path".into(),
        spec.path,
        "--method".into(),
        spec.off_method,
        "--sta-method".into(),
        spec.sta_method,
        "--on-method".into(),
        spec.on_method,
    ];
    if let Some(a) = &spec.audio_bdf {
        args.push("--audio-bdf".into());
        args.push(a.clone());
    }
    if let Some(b) = &spec.bridge_bdf {
        args.push("--bridge-bdf".into());
        args.push(b.clone());
    }
    for q in &spec.quirks {
        args.push("--quirk".into());
        args.push(q.clone());
    }
    if stopped_powerd {
        args.push("--stopped-nvidia-powerd".into());
    }
    if cancel.load(Ordering::SeqCst) || world::ac_online() {
        if !paused.is_empty() {
            resume_audio_units(&paused);
        }
        restore_powerd(stopped_here);
        guard.finish(false, Some("cancelled_before_cut"));
        return Err("cancelled_before_cut".to_string());
    }
    if nvidia_powerd_is_active() {
        if !paused.is_empty() {
            resume_audio_units(&paused);
        }
        restore_powerd(stopped_here);
        let err = "nvidia-powerd restarted before the rail cut; refusing to cut.";
        progress(GatePhase::Failed(err.to_string()));
        guard.finish(false, Some(err));
        return Err(err.to_string());
    }
    if world::read_trim(&rstatus_path).as_deref() != Some("suspended") {
        if !paused.is_empty() {
            resume_audio_units(&paused);
        }
        restore_powerd(stopped_here);
        let err = "The dGPU left D3cold before the rail cut; refusing to cut.";
        progress(GatePhase::Failed(err.to_string()));
        guard.finish(false, Some(err));
        return Err(err.to_string());
    }
    progress(GatePhase::Update {
        phase: "cutting",
        detail: Some("Cutting the dGPU power rail…".to_string()),
    });
    let mut res = run(&args, 90);
    let needs_retry = paused.is_empty()
        && audio_bdf.is_some()
        && matches!(&res, Err(e) if e.contains("audio_card_busy"));
    if needs_retry {
        // `cmd_gate_off`'s `restore_after_abort` restarts `nvidia-powerd` if
        // `--stopped-nvidia-powerd` was set; drop that flag so the retry lets
        // `cmd_gate_off` handle `nvidia-powerd` cleanly instead of aborting.
        args.retain(|a| a != "--stopped-nvidia-powerd");
        progress(GatePhase::Update {
            phase: "cutting",
            detail: Some("Retrying after pausing audio units…".to_string()),
        });
        paused = pause_audio_units();
        res = run(&args, 90);
    }
    if !paused.is_empty() {
        resume_audio_units(&paused);
    }
    match &res {
        Ok(_) => {
            progress(GatePhase::Done);
            guard.finish(true, None)
        }
        Err(err) => {
            progress(GatePhase::Failed(err.clone()));
            guard.finish(false, Some(err))
        }
    }
    res
}

pub fn gate_on(progress: &mut dyn FnMut(GatePhase)) -> Result<JsonValue, String> {
    let spec = resolve().ok_or_else(|| "gate_config_unresolved".to_string())?;
    let guard = TransitionGuard::acquire(
        "on",
        "powering_on",
        "Waking the dGPU and rebinding its driver — this can take up to ~30 s…",
        "core",
    )?;
    progress(GatePhase::Update {
        phase: "waking",
        detail: Some("Restoring the dGPU power rail and rescanning PCI…".to_string()),
    });
    let mut args: Vec<String> = vec![
        "gate-on".into(),
        "--path".into(),
        spec.path,
        "--method".into(),
        spec.on_method,
        "--sta-method".into(),
        spec.sta_method,
    ];
    if let Some(b) = &spec.bridge_bdf {
        args.push("--bridge-bdf".into());
        args.push(b.clone());
    }
    // NVIDIA Dynamic Boost is only useful on AC in Performance/Gaming (id >= 2).
    // Skip restarting nvidia-powerd in Quiet/Balanced or on battery so rail-off
    // never has to wake an asleep dGPU just to stop an idle daemon.
    let active_profile = gigamate_common::config_store::load_config()
        .get_i64("acpi_profile")
        .unwrap_or(1);
    if spec.stopped_powerd && world::ac_online() && active_profile >= 2 {
        args.push("--restart-nvidia-powerd".into());
    }
    let res = run(&args, 45);
    match &res {
        Ok(_) => {
            progress(GatePhase::Done);
            guard.finish(true, None)
        }
        Err(err) => {
            progress(GatePhase::Failed(err.clone()));
            guard.finish(false, Some(err))
        }
    }
    res
}

/// Re-check the ACPI power rail after suspend/resume when the dGPU is supposed
/// to be gated off. Firmware can re-power `PG00` across sleep while the PCI
/// device remains absent, causing ~15 W silent drain; if so, re-apply `_OFF`.
/// Returns `Ok(true)` if the rail had to be re-cut, `Ok(false)` if it was
/// already off (or not gated).
pub fn reverify_gated_rail() -> Result<bool, String> {
    if !world::gate_gated() {
        return Ok(false);
    }
    let spec = resolve().ok_or_else(|| "gate_config_unresolved".to_string())?;
    let args: Vec<String> = vec![
        "reapply-off".into(),
        "--path".into(),
        spec.path,
        "--method".into(),
        spec.off_method,
        "--sta-method".into(),
        spec.sta_method,
    ];
    let res = run(&args, 20)?;
    Ok(res.get_bool("reapplied").unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn unresolved_config_is_an_error_not_a_guess() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_cfg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_state = std::env::var_os("GIGAMATE_GATE_STATE_FILE");
        let prev_pci = std::env::var_os("GIGAMATE_PCI_SYSFS");
        // Hermetic: no gate state, no config, no sysfs firmware_node.
        std::env::set_var("XDG_CONFIG_HOME", "/tmp/gigamate-no-such-config");
        std::env::set_var(
            "GIGAMATE_GATE_STATE_FILE",
            "/tmp/gigamate-no-such-state.json",
        );
        std::env::set_var("GIGAMATE_PCI_SYSFS", "/tmp/gigamate-no-such-pci");
        let spec = resolve();
        let err = gate_off(&mut |_| {}, &AtomicBool::new(false)).unwrap_err();
        match prev_cfg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_state {
            Some(v) => std::env::set_var("GIGAMATE_GATE_STATE_FILE", v),
            None => std::env::remove_var("GIGAMATE_GATE_STATE_FILE"),
        }
        match prev_pci {
            Some(v) => std::env::set_var("GIGAMATE_PCI_SYSFS", v),
            None => std::env::remove_var("GIGAMATE_PCI_SYSFS"),
        }
        assert!(spec.is_none());
        assert_eq!(err, "gate_config_unresolved".to_string());
    }

    #[test]
    fn discovers_pg00_power_resource_from_parent_firmware_node() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!(
            "gigamate-gate-discover-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let root_port = root.join("acpi/LNXSYSTM:00/GPP9");
        let fw_dir = root_port.join("PEGP");
        let pr_dir = root_port.join("power_resources_D0/LNXPOWER:07");
        let pci_dev = root.join("pci/0000:64:00.0");
        std::fs::create_dir_all(&fw_dir).unwrap();
        std::fs::create_dir_all(&pr_dir).unwrap();
        std::fs::create_dir_all(&pci_dev).unwrap();
        std::fs::write(fw_dir.join("path"), "\\_SB_.PCI0.GPP9.PEGP\n").unwrap();
        std::fs::write(pr_dir.join("path"), "\\_SB_.PCI0.GPP9.PG00\n").unwrap();
        std::os::unix::fs::symlink(&fw_dir, pci_dev.join("firmware_node")).unwrap();

        let prev_pci = std::env::var_os("GIGAMATE_PCI_SYSFS");
        std::env::set_var("GIGAMATE_PCI_SYSFS", root.join("pci"));
        let found = discover_from_sysfs("0000:64:00.0");
        match prev_pci {
            Some(v) => std::env::set_var("GIGAMATE_PCI_SYSFS", v),
            None => std::env::remove_var("GIGAMATE_PCI_SYSFS"),
        }
        let _ = std::fs::remove_dir_all(&root);

        let (path, off, on, sta, quirks) = found.expect("should discover PG00");
        assert_eq!(path, "\\_SB_.PCI0.GPP9.PG00");
        assert_eq!(off, "_OFF");
        assert_eq!(on, "_ON");
        assert_eq!(sta, "_STA");
        assert_eq!(quirks, vec!["remove_before_off".to_string()]);
    }
}
