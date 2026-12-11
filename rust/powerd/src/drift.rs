//! Conflict & Drift Guard plus the static conflict scanner.
//!
//! For every managed knob the guard tracks `(desired, observed, drift_count,
//! suspected_actor)`. Transient resets (resume, USB/PCI reconnect) are healed at
//! most twice per 60 s; a third drift in the window transitions the knob to
//! `Conflict` and **stops writing** so two actors can never write-loop (P8).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gigamate_common::json::JsonValue;

use crate::knobs::{self, KnobError, KNOBS};
use crate::policy::PowerPolicy;

/// Sliding window for drift accounting.
pub const DRIFT_WINDOW: Duration = Duration::from_secs(60);
/// Auto-heal cap per window; the next drift is a conflict, not another write.
pub const MAX_AUTO_HEALS: usize = 2;
/// A healed knob returns to `Ok` after this long with no further drift.
pub const HEALED_CLEAR: Duration = Duration::from_secs(120);

const CONFLICTING_UNITS: [&str; 6] = [
    "tlp.service",
    "tlp-pd.service",
    "power-profiles-daemon.service",
    "tuned.service",
    "tuned-ppd.service",
    "auto-cpufreq.service",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnobState {
    Ok,
    Healed,
    Conflict,
    Unsupported,
    Error,
}

impl KnobState {
    pub fn as_str(self) -> &'static str {
        match self {
            KnobState::Ok => "ok",
            KnobState::Healed => "healed",
            KnobState::Conflict => "conflict",
            KnobState::Unsupported => "unsupported",
            KnobState::Error => "error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct KnobStatus {
    pub id: String,
    pub label: String,
    pub supported: bool,
    pub desired: String,
    pub observed: String,
    pub state: KnobState,
    pub drift_count: usize,
    pub last_drifted_ts: i64,
    pub suspected_actor: String,
    pub remediation_hint: String,
}

impl KnobStatus {
    fn blank(id: &str) -> Self {
        Self {
            id: id.to_string(),
            label: knobs::label(id).to_string(),
            supported: true,
            desired: String::new(),
            observed: String::new(),
            state: KnobState::Ok,
            drift_count: 0,
            last_drifted_ts: 0,
            suspected_actor: String::new(),
            remediation_hint: String::new(),
        }
    }

    pub fn needs_attention(&self) -> bool {
        matches!(self.state, KnobState::Conflict | KnobState::Error)
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("id", JsonValue::Str(self.id.clone())),
            ("label", JsonValue::Str(self.label.clone())),
            ("supported", JsonValue::Bool(self.supported)),
            ("desired", JsonValue::Str(self.desired.clone())),
            ("observed", JsonValue::Str(self.observed.clone())),
            ("state", JsonValue::Str(self.state.as_str().into())),
            ("drift_count", JsonValue::Int(self.drift_count as i64)),
            ("last_drifted_ts", JsonValue::Int(self.last_drifted_ts)),
            (
                "suspected_actor",
                JsonValue::Str(self.suspected_actor.clone()),
            ),
            (
                "remediation_hint",
                JsonValue::Str(self.remediation_hint.clone()),
            ),
        ])
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn default_hint(knob: &str) -> &'static str {
    match knob {
        "cpu_epp" | "cpu_governor" | "cpu_boost" => {
            "Another power manager (TLP, PPD, tuned, udev) is rewriting CPU settings. Stop it or click Re-apply."
        }
        "amdgpu_abm" => {
            "Another actor is rewriting AMDGPU panel power savings. Stop it or click Re-apply."
        }
        "wifi_ps" => {
            "NetworkManager or TLP is toggling Wi-Fi power save. Fix the conflicting config or click Re-apply."
        }
        "pcie_aspm" => {
            "BIOS may lock ASPM; otherwise a power manager is rewriting the policy. Check pcie_aspm=force only if hardware supports it."
        }
        "pci_runtime_pm" | "usb_autosuspend" => {
            "A udev rule or power manager is re-enabling runtime PM. Inspect /etc/udev/rules.d and TLP."
        }
        "audio_ps" => "TLP or a udev rule is resetting HD-audio power_save.",
        _ => "Stop the competing power manager or click Re-apply All.",
    }
}

/// Run `systemctl is-active --quiet` for one unit. The daemon runs as root, so
/// the system bus is always reachable via systemctl when systemd is the init.
fn unit_active(unit: &str) -> bool {
    std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn active_conflicting_units() -> Vec<&'static str> {
    CONFLICTING_UNITS
        .iter()
        .copied()
        .filter(|unit| unit_active(unit))
        .collect()
}

fn nm_wifi_powersave_files() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/etc/NetworkManager/conf.d") else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("conf") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "wifi.powersave" && matches!(v.trim(), "2" | "3") {
                    out.push((
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("?")
                            .to_string(),
                        v.trim().to_string(),
                    ));
                }
            }
        }
    }
    out
}

/// Best-effort culprit identification for a knob stuck in `Conflict`.
pub fn attribute_conflict(knob: &str, desired: &str) -> String {
    let mut actors: Vec<String> = active_conflicting_units()
        .into_iter()
        .map(|u| u.trim_end_matches(".service").to_string())
        .collect();
    if knob == "wifi_ps" {
        for (file, mode) in nm_wifi_powersave_files() {
            actors.push(format!("NetworkManager {file} wifi.powersave={mode}"));
        }
    }
    if std::path::Path::new("/etc/tlp.conf").exists()
        && actors.iter().any(|a| a == "tlp" || a == "tlp-pd")
    {
        actors.push("/etc/tlp.conf".to_string());
    }
    // udev rules that write the same sysfs attribute can silently fight us.
    let sysfs_fragment = match knob {
        "pci_runtime_pm" | "usb_autosuspend" => Some("power/control"),
        "wifi_ps" => Some("power_save"),
        "audio_ps" => Some("power_save"),
        "pcie_aspm" => Some("pcie_aspm"),
        "cpu_epp" => Some("energy_performance_preference"),
        "cpu_governor" => Some("scaling_governor"),
        "cpu_boost" => Some("cpufreq/boost"),
        _ => None,
    };
    if let (Some(fragment), Ok(entries)) = (sysfs_fragment, std::fs::read_dir("/etc/udev/rules.d")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rules") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                let matches_rule = text.lines().any(|raw| {
                    let line = raw.trim();
                    if line.is_empty() || line.starts_with('#') || !line.contains(fragment) {
                        return false;
                    }
                    match knob {
                        // Don't blame USB-only rules (e.g. 51-xow-power.rules) or rules
                        // that set the same power/control value GigaMate already wants.
                        "pci_runtime_pm" => {
                            !line.contains("SUBSYSTEM==\"usb\"")
                                && !line.contains(&format!("ATTR{{power/control}}=\"{desired}\""))
                        }
                        // Don't blame PCI-only rules, single-device VID/PID USB keep-awake
                        // rules, or rules setting the same value GigaMate wants.
                        "usb_autosuspend" => {
                            !line.contains("SUBSYSTEM==\"pci\"")
                                && !line.contains("ATTR{idVendor}")
                                && !line.contains("ATTRS{idVendor}")
                                && !line.contains(&format!("ATTR{{power/control}}=\"{desired}\""))
                        }
                        _ => true,
                    }
                });
                if matches_rule {
                    actors.push(format!(
                        "udev rule {}",
                        path.file_name().and_then(|n| n.to_str()).unwrap_or("?")
                    ));
                }
            }
        }
    }
    if actors.is_empty() {
        "unknown (no active power manager or udev rule detected)".into()
    } else {
        actors.sort();
        actors.dedup();
        actors.join("; ")
    }
}

/// One entry of the static conflict list (`GetStatus().static_conflicts`).
pub struct StaticConflict {
    pub id: String,
    pub name: String,
    pub scope: String,
    pub detail: String,
}

impl StaticConflict {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("id", JsonValue::Str(self.id.clone())),
            ("name", JsonValue::Str(self.name.clone())),
            ("scope", JsonValue::Str(self.scope.clone())),
            ("detail", JsonValue::Str(self.detail.clone())),
        ])
    }
}

/// Detect active competing power managers and conflicting NM Wi-Fi config.
pub fn scan_static_conflicts() -> Vec<StaticConflict> {
    let mut out = Vec::new();
    for unit in active_conflicting_units() {
        let id = unit.trim_end_matches(".service").replace('.', "_");
        out.push(StaticConflict {
            id: id.clone(),
            name: unit.trim_end_matches(".service").to_string(),
            scope: "system".into(),
            detail: format!("{unit} is active"),
        });
    }
    for (file, mode) in nm_wifi_powersave_files() {
        out.push(StaticConflict {
            id: "networkmanager_wifi_ps".into(),
            name: "NetworkManager".into(),
            scope: "system".into(),
            detail: format!("/etc/NetworkManager/conf.d/{file}: wifi.powersave={mode}"),
        });
    }
    if std::path::Path::new("/etc/tlp.conf").exists()
        && out.iter().any(|c| c.id == "tlp" || c.id == "tlp_pd")
    {
        out.push(StaticConflict {
            id: "tlp_conf".into(),
            name: "TLP configuration".into(),
            scope: "system".into(),
            detail: "/etc/tlp.conf is active and rewrites power knobs".into(),
        });
    }
    out
}

/// Per-knob drift tracker. One instance lives in the daemon `Engine`.
pub struct DriftTracker {
    statuses: HashMap<String, KnobStatus>,
    drifts: HashMap<String, Vec<Instant>>,
    healed_at: HashMap<String, Instant>,
    /// Total auto-heal writes performed (surfaced for diagnostics/tests).
    pub writes: u64,
}

impl Default for DriftTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DriftTracker {
    pub fn new() -> Self {
        let statuses = KNOBS
            .iter()
            .map(|(id, _)| (id.to_string(), KnobStatus::blank(id)))
            .collect();
        Self {
            statuses,
            drifts: HashMap::new(),
            healed_at: HashMap::new(),
            writes: 0,
        }
    }

    fn purge(&mut self, knob: &str, now: Instant) -> usize {
        let window = self.drifts.entry(knob.to_string()).or_default();
        window.retain(|ts| now.duration_since(*ts) < DRIFT_WINDOW);
        window.len()
    }

    /// Reconcile one knob through the drift state machine.
    ///
    /// `apply` performs the single bounded write; it is only called while the
    /// knob has had at most `MAX_AUTO_HEALS` drifts in the current window.
    pub fn evaluate(
        &mut self,
        knob: &str,
        desired: &str,
        observed: Result<String, KnobError>,
        policy: &PowerPolicy,
        planned: bool,
        apply: impl FnOnce(&str) -> Result<(), KnobError>,
    ) -> KnobStatus {
        let now = Instant::now();
        let count_in_window = self.purge(knob, now);
        let status = self
            .statuses
            .entry(knob.to_string())
            .or_insert_with(|| KnobStatus::blank(knob));
        status.desired = desired.to_string();

        let observed = match observed {
            Ok(v) => v,
            Err(err) => {
                status.observed = err.message().to_string();
                status.supported = !matches!(err, KnobError::Unsupported(_));
                status.state = match err {
                    KnobError::Unsupported(_) => KnobState::Unsupported,
                    _ => KnobState::Error,
                };
                status.remediation_hint = err.hint();
                status.drift_count = count_in_window;
                if status.state == KnobState::Unsupported {
                    status.suspected_actor = "hardware/BIOS".into();
                }
                return status.clone();
            }
        };
        status.observed = observed.clone();
        status.supported = true;
        status.drift_count = count_in_window;

        if knobs::matches(knob, &observed, desired) {
            if status.state == KnobState::Healed {
                let clear = self
                    .healed_at
                    .get(knob)
                    .map(|t| now.duration_since(*t) >= HEALED_CLEAR)
                    .unwrap_or(true);
                if clear {
                    status.state = KnobState::Ok;
                    status.suspected_actor.clear();
                    status.remediation_hint.clear();
                    self.drifts.remove(knob);
                    self.healed_at.remove(knob);
                }
            } else if status.state == KnobState::Conflict && count_in_window == 0 {
                // The competing actor stopped and the 60 s window drained.
                status.state = KnobState::Ok;
                status.suspected_actor.clear();
                status.remediation_hint.clear();
            } else if status.state != KnobState::Conflict {
                status.state = KnobState::Ok;
            }
            return status.clone();
        }

        // Drift: record it, then decide heal vs. conflict.
        status.last_drifted_ts = unix_now();
        let window = self.drifts.entry(knob.to_string()).or_default();
        window.push(now);
        let count = window.len();
        status.drift_count = count;

        if count > MAX_AUTO_HEALS {
            // Write cap reached: stop writing, attribute the culprit (P8).
            status.state = KnobState::Conflict;
            status.suspected_actor = attribute_conflict(knob, desired);
            status.remediation_hint = default_hint(knob).to_string();
            return status.clone();
        }

        match apply(desired) {
            Ok(()) => {
                self.writes += 1;
                let recheck = knobs::read(knob, policy);
                match recheck {
                    Ok(after) if knobs::matches(knob, &after, desired) => {
                        status.observed = after;
                        if planned {
                            status.state = KnobState::Ok;
                            status.suspected_actor.clear();
                            status.remediation_hint.clear();
                            self.healed_at.remove(knob);
                        } else {
                            status.state = KnobState::Healed;
                            status.suspected_actor = attribute_conflict(knob, desired);
                            status.remediation_hint = default_hint(knob).to_string();
                            self.healed_at.insert(knob.to_string(), now);
                        }
                    }
                    Ok(after) => {
                        status.observed = after;
                        status.state = KnobState::Error;
                        status.remediation_hint =
                            "The write was accepted but the hardware value did not change."
                                .to_string();
                    }
                    Err(err) => {
                        status.observed = err.message().to_string();
                        status.state = if matches!(err, KnobError::Unsupported(_)) {
                            KnobState::Unsupported
                        } else {
                            KnobState::Error
                        };
                        status.remediation_hint = err.hint();
                    }
                }
            }
            Err(err) => {
                status.observed = err.message().to_string();
                status.state = match err {
                    KnobError::Unsupported(_) => KnobState::Unsupported,
                    _ => KnobState::Error,
                };
                status.remediation_hint = err.hint();
            }
        }
        status.clone()
    }

    /// Read-only observation used by `gigamate-powerd --status` and the CLI
    /// fallback: records desired/observed without ever writing.
    pub fn observe_readonly(
        &mut self,
        knob: &str,
        desired: &str,
        observed: Result<String, KnobError>,
        report_conflict: bool,
    ) -> KnobStatus {
        let status = self
            .statuses
            .entry(knob.to_string())
            .or_insert_with(|| KnobStatus::blank(knob));
        status.desired = desired.to_string();
        match observed {
            Ok(value) => {
                // When the engine is active, never hide drift behind a blind
                // `Ok`. When the engine is disabled (`report_conflict == false`),
                // report observed state without raising false conflicts.
                let matches = knobs::matches(knob, &value, desired);
                status.observed = value;
                status.supported = true;
                if matches || !report_conflict {
                    status.state = KnobState::Ok;
                    status.suspected_actor.clear();
                    status.remediation_hint.clear();
                } else {
                    status.state = KnobState::Conflict;
                    status.suspected_actor = attribute_conflict(knob, desired);
                    status.remediation_hint = default_hint(knob).to_string();
                    status.last_drifted_ts = unix_now();
                    status.drift_count += 1;
                }
            }
            Err(err) => {
                status.observed = err.message().to_string();
                status.supported = !matches!(err, KnobError::Unsupported(_));
                status.state = if status.supported {
                    KnobState::Error
                } else {
                    KnobState::Unsupported
                };
                status.remediation_hint = err.hint();
            }
        }
        status.clone()
    }

    /// User "Re-apply": clear the conflict lockout and drift window for every
    /// knob so one clean apply is allowed again.
    pub fn reset(&mut self) {
        self.drifts.clear();
        self.healed_at.clear();
        for status in self.statuses.values_mut() {
            if matches!(status.state, KnobState::Conflict | KnobState::Error) {
                status.state = KnobState::Ok;
                status.suspected_actor.clear();
                status.remediation_hint.clear();
            }
        }
    }

    pub fn statuses(&self) -> Vec<&KnobStatus> {
        KNOBS
            .iter()
            .filter_map(|(id, _)| self.statuses.get(*id))
            .collect()
    }

    pub fn conflict_count(&self) -> usize {
        self.statuses
            .values()
            .filter(|s| s.state == KnobState::Conflict)
            .count()
    }

    pub fn attention_count(&self) -> usize {
        self.statuses
            .values()
            .filter(|s| s.needs_attention())
            .count()
    }

    pub fn statuses_json(&self) -> JsonValue {
        JsonValue::Array(self.statuses().iter().map(|s| s.to_json()).collect())
    }
}
