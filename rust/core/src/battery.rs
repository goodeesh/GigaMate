//! Battery care: charge thresholds and the calibration state machine.
//!
//! Port of `gigamate.battery` (`BatteryManager`, `evaluate_calibration_state`).
//! No external crates; sysfs charge writes are allowed here, config writes are
//! not — `evaluate` returns the patch the caller should persist.

use std::path::{Path, PathBuf};

use crate::json::JsonValue;
use crate::world::{read_trim, write_value};

const POWER_SUPPLY_SYSFS: &str = "/sys/class/power_supply";
const GIGAMATE_ACPI_SYSFS: &str = "/sys/devices/platform/gigamate_acpi";

const MIN_LIMIT: i64 = 40;
const MAX_LIMIT: i64 = 100;
const TOPUP_TIMEOUT_SECS: i64 = 86_400;
const FULL_UPDATE_INTERVAL_SECS: i64 = 3_600;

/// Snapshot of the battery state the calibration logic and UI care about.
#[derive(Clone, Debug)]
pub struct BatteryInfo {
    pub present: bool,
    pub name: String,
    pub capacity: i64,
    pub ac_online: bool,
    pub status: String,
    pub cycle_count: Option<i64>,
    pub health_percent: Option<f64>,
    pub charge_full: Option<i64>,
    pub charge_full_design: Option<i64>,
}

impl Default for BatteryInfo {
    fn default() -> Self {
        BatteryInfo {
            present: false,
            name: "BAT0".to_string(),
            capacity: 0,
            ac_online: false,
            status: "Unknown".to_string(),
            cycle_count: None,
            health_percent: None,
            charge_full: None,
            charge_full_design: None,
        }
    }
}

fn power_supply_entries_in(power_supply_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(power_supply_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    paths.sort();
    paths
}

fn power_supply_entries() -> Vec<PathBuf> {
    power_supply_entries_in(Path::new(POWER_SUPPLY_SYSFS))
}

fn type_of(path: &Path) -> Option<String> {
    read_trim(&path.join("type")).map(|s| s.to_lowercase())
}

fn battery_paths_in(power_supply_dir: &Path) -> Vec<PathBuf> {
    power_supply_entries_in(power_supply_dir)
        .into_iter()
        .filter(|p| type_of(p).as_deref() == Some("battery"))
        .collect()
}

/// First battery that is not explicitly `present=0`, falling back to the first.
fn detect_battery_in(power_supply_dir: &Path) -> Option<PathBuf> {
    let batteries = battery_paths_in(power_supply_dir);
    for path in &batteries {
        if read_trim(&path.join("present")).as_deref() == Some("0") {
            continue;
        }
        return Some(path.clone());
    }
    batteries.into_iter().next()
}

fn detect_battery() -> Option<PathBuf> {
    detect_battery_in(Path::new(POWER_SUPPLY_SYSFS))
}

fn detect_ac() -> Option<PathBuf> {
    power_supply_entries()
        .into_iter()
        .find(|p| matches!(type_of(p).as_deref(), Some("mains" | "ac" | "usb" | "usb_pd")))
}

fn is_available(battery: &Path) -> bool {
    let present = battery.join("present");
    if present.exists() {
        if let Some(value) = read_trim(&present) {
            return value != "0";
        }
    }
    true
}

fn ac_online() -> bool {
    if let Some(ac) = detect_ac() {
        if let Some(value) = read_trim(&ac.join("online")) {
            return value == "1";
        }
    }
    // Fallback: any mains-like supply online (ignore unrelated USB gadgets).
    for path in power_supply_entries() {
        if !matches!(
            type_of(&path).as_deref(),
            Some("mains" | "ac" | "usb" | "usb_pd")
        ) {
            continue;
        }
        if read_trim(&path.join("online")).as_deref() == Some("1") {
            return true;
        }
    }
    false
}

fn read_int(path: &Path) -> Option<i64> {
    read_trim(path).and_then(|s| s.parse::<i64>().ok())
}

fn read_str(path: &Path) -> Option<String> {
    read_trim(path)
}

/// Read the current battery/AC snapshot from sysfs.
pub fn read_info() -> BatteryInfo {
    let ac_online = ac_online();
    let Some(battery) = detect_battery() else {
        return BatteryInfo {
            ac_online,
            ..BatteryInfo::default()
        };
    };
    if !is_available(&battery) {
        return BatteryInfo {
            ac_online,
            ..BatteryInfo::default()
        };
    }
    let cycle_count = read_int(&battery.join("cycle_count")).filter(|&c| c >= 0);
    // Health calculation: strictly match units (µWh vs µWh, or µAh vs µAh).
    let e_full = read_int(&battery.join("energy_full")).filter(|&v| v > 0);
    let e_design = read_int(&battery.join("energy_full_design")).filter(|&v| v > 0);
    let c_full = read_int(&battery.join("charge_full")).filter(|&v| v > 0);
    let c_design = read_int(&battery.join("charge_full_design")).filter(|&v| v > 0);
    let (charge_full, charge_full_design) = match (e_full, e_design) {
        (Some(f), Some(d)) => (Some(f), Some(d)),
        _ => match (c_full, c_design) {
            (Some(f), Some(d)) => (Some(f), Some(d)),
            _ => (e_full.or(c_full), e_design.or(c_design)),
        },
    };
    let health_percent = match (charge_full, charge_full_design) {
        (Some(f), Some(d)) if d > 0 => {
            let pct = ((f as f64) / (d as f64) * 100.0).clamp(0.0, 100.0);
            Some((pct * 10.0).round() / 10.0)
        }
        _ => None,
    };
    BatteryInfo {
        present: true,
        name: battery
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("BAT0")
            .to_string(),
        capacity: read_int(&battery.join("capacity")).unwrap_or(0),
        ac_online,
        status: read_str(&battery.join("status")).unwrap_or_else(|| "Unknown".to_string()),
        cycle_count,
        health_percent,
        charge_full,
        charge_full_design,
    }
}

fn is_writable(path: &Path) -> bool {
    std::fs::OpenOptions::new().write(true).open(path).is_ok()
}

fn probe_charge_limit_at(acpi_dir: &Path, battery: Option<&Path>) -> Option<i64> {
    let acpi_file = acpi_dir.join("charge_limit");
    if acpi_file.exists() {
        if let Some(value) = read_int(&acpi_file) {
            if value > 0 && value <= MAX_LIMIT && is_writable(&acpi_file) {
                return Some(value);
            }
        }
    }

    if let Some(battery) = battery {
        let std_file = battery.join("charge_control_end_threshold");
        if std_file.exists() && is_writable(&std_file) {
            return read_int(&std_file);
        }
    }
    None
}

#[cfg_attr(not(test), allow(dead_code))]
fn charge_limit_supported_at(acpi_dir: &Path, battery: Option<&Path>) -> bool {
    probe_charge_limit_at(acpi_dir, battery).is_some()
}

/// Read the live charge limit if a writable sysfs backend is available.
pub(crate) fn probe_charge_limit_in(acpi_dir: &Path, power_supply_dir: &Path) -> Option<i64> {
    probe_charge_limit_at(acpi_dir, detect_battery_in(power_supply_dir).as_deref())
}

/// Whether the given sysfs roots expose a writable charge limit attribute.
pub(crate) fn charge_limit_supported_in(acpi_dir: &Path, power_supply_dir: &Path) -> bool {
    probe_charge_limit_in(acpi_dir, power_supply_dir).is_some()
}

/// Whether this process can actually set a charge limit.
pub fn charge_limit_supported() -> bool {
    charge_limit_supported_in(Path::new(GIGAMATE_ACPI_SYSFS), Path::new(POWER_SUPPLY_SYSFS))
}

/// Validate a requested limit. Python's `set_charge_limit` rejects values
/// outside 40..=100 rather than clamping them.
fn validate_limit(limit: i64) -> Option<i64> {
    if (MIN_LIMIT..=MAX_LIMIT).contains(&limit) {
        Some(limit)
    } else {
        None
    }
}

fn apply_charge_limit_at(limit: i64, acpi_dir: &Path, batteries: &[PathBuf]) -> bool {
    let Some(limit) = validate_limit(limit) else {
        return false;
    };
    let acpi_file = acpi_dir.join("charge_limit");
    if acpi_file.exists() && write_value(&acpi_file, &limit.to_string()).is_ok() {
        return true;
    }

    let mut success = false;
    for battery in batteries {
        let std_file = battery.join("charge_control_end_threshold");
        if std_file.exists() && write_value(&std_file, &limit.to_string()).is_ok() {
            success = true;
        }
    }
    success
}

/// Apply a charge limit (40..=100) using explicit sysfs roots.
pub(crate) fn apply_charge_limit_in(
    limit: i64,
    acpi_dir: &Path,
    power_supply_dir: &Path,
) -> bool {
    let mut batteries = battery_paths_in(power_supply_dir);
    if batteries.is_empty() {
        if let Some(battery) = detect_battery_in(power_supply_dir) {
            batteries.push(battery);
        }
    }
    apply_charge_limit_at(limit, acpi_dir, &batteries)
}

/// Apply a charge limit (40..=100), same backends/order as the Python manager.
pub fn apply_charge_limit(limit: i64) -> bool {
    apply_charge_limit_in(
        limit,
        Path::new(GIGAMATE_ACPI_SYSFS),
        Path::new(POWER_SUPPLY_SYSFS),
    )
}

/// Remove the cap (100%) using explicit sysfs roots.
pub(crate) fn disable_charge_limit_in(acpi_dir: &Path, power_supply_dir: &Path) -> bool {
    apply_charge_limit_in(MAX_LIMIT, acpi_dir, power_supply_dir)
}

/// Remove the cap: Python treats 100 as standard/unlimited.
#[allow(dead_code)]
pub fn disable_charge_limit() -> bool {
    apply_charge_limit(MAX_LIMIT)
}

/// Effectively full, matching the Python helper.
pub fn is_effectively_full(info: &BatteryInfo) -> bool {
    info.present
        && info.capacity >= 99
        && matches!(info.status.as_str(), "Full" | "Not charging" | "Unknown")
}

/// What (if anything) the calibration state machine did this evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationEvent {
    None,
    AutoStarted,
    Completed,
    Timeout,
    TopupFinished,
}

/// Calibration-relevant config values, parsed once from a config document.
#[derive(Clone, Debug)]
pub struct CalibrationState {
    pub topup_active: bool,
    pub topup_started_ts: i64,
    pub auto: bool,
    pub interval_days: i64,
    pub baseline_ts: i64,
    pub last_full_ts: i64,
    pub limit_enabled: bool,
    pub limit: i64,
}

impl CalibrationState {
    pub fn from_cfg(cfg: &JsonValue) -> Self {
        CalibrationState {
            topup_active: cfg.truthy_key("charge_topup_active"),
            topup_started_ts: cfg_int_or(cfg, "charge_topup_started_ts", 0),
            auto: cfg.truthy_key("charge_calibration_auto"),
            interval_days: cfg_int_or(cfg, "charge_calibration_interval_days", 30),
            baseline_ts: cfg_int_or(cfg, "charge_calibration_baseline_ts", 0),
            last_full_ts: cfg_int_or(cfg, "last_full_charge_ts", 0),
            limit_enabled: cfg.truthy_key("charge_limit_enabled"),
            limit: cfg_int(cfg, "charge_limit", 80),
        }
    }
}

/// `int(value)` for a config entry, falling back on missing/invalid values.
fn cfg_int(cfg: &JsonValue, key: &str, default: i64) -> i64 {
    match cfg.get(key) {
        Some(JsonValue::Int(n)) => *n,
        Some(JsonValue::Float(f)) if f.is_finite() => *f as i64,
        Some(JsonValue::Bool(b)) => *b as i64,
        Some(JsonValue::Str(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

/// `int(cfg.get(key, default) or default)`.
fn cfg_int_or(cfg: &JsonValue, key: &str, default: i64) -> i64 {
    let value = cfg_int(cfg, key, default);
    if value == 0 {
        default
    } else {
        value
    }
}

fn patch(pairs: Vec<(&str, JsonValue)>) -> JsonValue {
    JsonValue::obj(pairs)
}

fn topup_start_patch(now: i64) -> JsonValue {
    patch(vec![
        ("charge_topup_active", JsonValue::Bool(true)),
        ("charge_topup_started_ts", JsonValue::Int(now)),
    ])
}

fn topup_stop_patch() -> JsonValue {
    patch(vec![
        ("charge_topup_active", JsonValue::Bool(false)),
        ("charge_topup_started_ts", JsonValue::Int(0)),
    ])
}

/// Evaluate the calibration state machine. Returns the config patch to
/// persist (or `None`) plus the event for the caller.
pub fn evaluate(
    cfg: &JsonValue,
    info: &BatteryInfo,
    now_unix: f64,
) -> (Option<JsonValue>, CalibrationEvent) {
    let now = now_unix as i64;
    let state = CalibrationState::from_cfg(cfg);
    let full = is_effectively_full(info);

    // Top-up in progress: finish early when full, else time out.
    if state.topup_active {
        if full {
            return (
                Some(patch(vec![
                    ("charge_topup_active", JsonValue::Bool(false)),
                    ("charge_topup_started_ts", JsonValue::Int(0)),
                    ("last_full_charge_ts", JsonValue::Int(now)),
                ])),
                CalibrationEvent::TopupFinished,
            );
        }
        if state.topup_started_ts > 0
            && (now - state.topup_started_ts >= TOPUP_TIMEOUT_SECS || now < state.topup_started_ts)
        {
            return (Some(topup_stop_patch()), CalibrationEvent::Timeout);
        }
        return (None, CalibrationEvent::None);
    }

    // Record last_full_charge_ts on the full edge, throttled to once an hour.
    if full {
        if (now - state.last_full_ts).abs() > FULL_UPDATE_INTERVAL_SECS {
            return (
                Some(patch(vec![("last_full_charge_ts", JsonValue::Int(now))])),
                CalibrationEvent::Completed,
            );
        }
        return (None, CalibrationEvent::None);
    }

    // Periodic auto-calibration, only while capped and on AC.
    if state.limit_enabled && state.limit < MAX_LIMIT && state.auto && info.ac_online {
        let interval_secs = state.interval_days.saturating_mul(86_400);
        if state.last_full_ts <= 0 {
            if state.baseline_ts <= 0 {
                return (
                    Some(patch(vec![(
                        "charge_calibration_baseline_ts",
                        JsonValue::Int(now),
                    )])),
                    CalibrationEvent::None,
                );
            }
            if now - state.baseline_ts >= interval_secs {
                return (Some(topup_start_patch(now)), CalibrationEvent::AutoStarted);
            }
        } else if now - state.last_full_ts >= interval_secs {
            return (Some(topup_start_patch(now)), CalibrationEvent::AutoStarted);
        }
    }

    (None, CalibrationEvent::None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(capacity: i64, status: &str, ac_online: bool) -> BatteryInfo {
        BatteryInfo {
            present: true,
            name: "BAT0".to_string(),
            capacity,
            ac_online,
            status: status.to_string(),
            ..BatteryInfo::default()
        }
    }

    fn cfg(pairs: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::obj(pairs)
    }

    fn auto_cfg(last_full: i64, baseline: i64) -> JsonValue {
        cfg(vec![
            ("charge_limit_enabled", JsonValue::Bool(true)),
            ("charge_limit", JsonValue::Int(80)),
            ("charge_calibration_auto", JsonValue::Bool(true)),
            (
                "charge_calibration_interval_days",
                JsonValue::Int(30),
            ),
            ("charge_calibration_baseline_ts", JsonValue::Int(baseline)),
            ("last_full_charge_ts", JsonValue::Int(last_full)),
        ])
    }

    #[test]
    fn charge_limit_validation_rejects_out_of_range() {
        assert_eq!(validate_limit(39), None);
        assert_eq!(validate_limit(0), None);
        assert_eq!(validate_limit(-5), None);
        assert_eq!(validate_limit(101), None);
        assert_eq!(validate_limit(40), Some(40));
        assert_eq!(validate_limit(80), Some(80));
        assert_eq!(validate_limit(100), Some(100));
        assert!(!apply_charge_limit(39));
        assert!(!apply_charge_limit(101));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "gigamate-battery-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn apply_writes_acpi_first_then_standard_thresholds() {
        let root = temp_dir("acpi");
        let acpi = root.join("acpi");
        let battery = root.join("BAT0");
        std::fs::create_dir_all(&acpi).unwrap();
        std::fs::create_dir_all(&battery).unwrap();
        std::fs::write(acpi.join("charge_limit"), "80\n").unwrap();
        std::fs::write(battery.join("charge_control_end_threshold"), "80\n").unwrap();

        assert!(apply_charge_limit_at(
            85,
            &acpi,
            std::slice::from_ref(&battery)
        ));
        assert_eq!(
            std::fs::read_to_string(acpi.join("charge_limit")).unwrap(),
            "85\n"
        );
        // ACPI succeeded, so the per-battery attribute is left untouched.
        assert_eq!(
            std::fs::read_to_string(battery.join("charge_control_end_threshold")).unwrap(),
            "80\n"
        );

        // Invalid values write nothing.
        assert!(!apply_charge_limit_at(39, &acpi, &[battery]));
        assert_eq!(
            std::fs::read_to_string(acpi.join("charge_limit")).unwrap(),
            "85\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_falls_back_to_standard_threshold() {
        let root = temp_dir("sysfs");
        let acpi = root.join("acpi");
        let battery = root.join("BAT0");
        std::fs::create_dir_all(&acpi).unwrap();
        std::fs::create_dir_all(&battery).unwrap();
        let threshold = battery.join("charge_control_end_threshold");
        std::fs::write(&threshold, "100\n").unwrap();

        assert!(apply_charge_limit_at(70, &acpi, &[battery]));
        assert_eq!(std::fs::read_to_string(&threshold).unwrap(), "70\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn supported_checks_acpi_then_standard() {
        let root = temp_dir("supported");
        let acpi = root.join("acpi");
        let battery = root.join("BAT0");
        std::fs::create_dir_all(&acpi).unwrap();
        std::fs::create_dir_all(&battery).unwrap();

        // No attributes yet.
        assert!(!charge_limit_supported_at(&acpi, Some(&battery)));

        std::fs::write(acpi.join("charge_limit"), "0\n").unwrap();
        assert!(!charge_limit_supported_at(&acpi, Some(&battery)));

        std::fs::write(acpi.join("charge_limit"), "80\n").unwrap();
        assert!(charge_limit_supported_at(&acpi, Some(&battery)));

        std::fs::remove_file(acpi.join("charge_limit")).unwrap();
        std::fs::write(battery.join("charge_control_end_threshold"), "80\n").unwrap();
        assert!(charge_limit_supported_at(&acpi, Some(&battery)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_start_after_interval_using_last_full() {
        let now = 1_760_000_000.0;
        let cfg = auto_cfg((now as i64) - 31 * 86_400, 0);
        let (patch, event) = evaluate(&cfg, &info(50, "Discharging", true), now);
        assert_eq!(event, CalibrationEvent::AutoStarted);
        let patch = patch.expect("auto-start patch");
        assert_eq!(patch.get_bool("charge_topup_active"), Some(true));
        assert_eq!(
            patch.get_i64("charge_topup_started_ts"),
            Some(now as i64)
        );
    }

    #[test]
    fn auto_start_uses_baseline_without_last_full() {
        let baseline = 2_000_000i64;
        let now = baseline as f64 + 30.0 * 86_400.0;
        let cfg = auto_cfg(0, baseline);
        let (patch, event) = evaluate(&cfg, &info(50, "Discharging", true), now);
        assert_eq!(event, CalibrationEvent::AutoStarted);
        assert!(patch.is_some());
    }

    #[test]
    fn baseline_is_seeded_when_missing() {
        let cfg = auto_cfg(0, 0);
        let now = 3_000_000.0;
        let (patch, event) = evaluate(&cfg, &info(50, "Discharging", true), now);
        assert_eq!(event, CalibrationEvent::None);
        let patch = patch.expect("baseline patch");
        assert_eq!(
            patch.get_i64("charge_calibration_baseline_ts"),
            Some(now as i64)
        );
        assert!(patch.get("charge_topup_active").is_none());
    }

    #[test]
    fn auto_start_waits_for_interval_and_ac() {
        let now = 4_000_000.0;
        let cfg = auto_cfg((now as i64) - 29 * 86_400, 0);
        assert_eq!(
            evaluate(&cfg, &info(50, "Discharging", true), now).1,
            CalibrationEvent::None
        );
        let due = auto_cfg((now as i64) - 30 * 86_400, 0);
        assert_eq!(
            evaluate(&due, &info(50, "Discharging", false), now).1,
            CalibrationEvent::None
        );
    }

    #[test]
    fn topup_finishes_when_full_and_updates_last_full() {
        let now = 5_000_000.0;
        let cfg = cfg(vec![
            ("charge_topup_active", JsonValue::Bool(true)),
            ("charge_topup_started_ts", JsonValue::Int(4_999_000)),
        ]);
        let (patch, event) = evaluate(&cfg, &info(100, "Full", false), now);
        assert_eq!(event, CalibrationEvent::TopupFinished);
        let patch = patch.expect("topup finish patch");
        assert_eq!(patch.get_bool("charge_topup_active"), Some(false));
        assert_eq!(patch.get_i64("charge_topup_started_ts"), Some(0));
        assert_eq!(patch.get_i64("last_full_charge_ts"), Some(now as i64));
    }

    #[test]
    fn topup_times_out_after_a_day_or_clock_going_back() {
        let cfg = cfg(vec![
            ("charge_topup_active", JsonValue::Bool(true)),
            ("charge_topup_started_ts", JsonValue::Int(1_000)),
        ]);
        let discharge = info(50, "Discharging", true);

        let (patch, event) = evaluate(&cfg, &discharge, 1_000.0 + 86_400.0);
        assert_eq!(event, CalibrationEvent::Timeout);
        let patch = patch.expect("timeout patch");
        assert_eq!(patch.get_bool("charge_topup_active"), Some(false));
        assert_eq!(patch.get_i64("charge_topup_started_ts"), Some(0));

        assert_eq!(
            evaluate(&cfg, &discharge, 500.0).1,
            CalibrationEvent::Timeout
        );
    }

    #[test]
    fn topup_in_progress_does_nothing() {
        let cfg = cfg(vec![
            ("charge_topup_active", JsonValue::Bool(true)),
            ("charge_topup_started_ts", JsonValue::Int(1_000)),
        ]);
        let (patch, event) = evaluate(&cfg, &info(50, "Charging", true), 2_000.0);
        assert_eq!(event, CalibrationEvent::None);
        assert!(patch.is_none());
    }

    #[test]
    fn full_edge_records_completion_once_an_hour() {
        let base_cfg = cfg(vec![("last_full_charge_ts", JsonValue::Int(0))]);
        let (patch, event) = evaluate(&base_cfg, &info(100, "Full", false), 6_000.0);
        assert_eq!(event, CalibrationEvent::Completed);
        assert_eq!(
            patch.expect("last full patch").get_i64("last_full_charge_ts"),
            Some(6_000)
        );

        let recent = cfg(vec![("last_full_charge_ts", JsonValue::Int(5_900))]);
        let (patch, event) = evaluate(&recent, &info(99, "Not charging", false), 6_000.0);
        assert_eq!(event, CalibrationEvent::None);
        assert!(patch.is_none());
    }

    #[test]
    fn not_full_status_does_not_count_as_completion() {
        let cfg = auto_cfg(0, 0);
        let (patch, event) = evaluate(&cfg, &info(100, "Charging", true), 7_000.0);
        // Charging at 100% is not "effectively full": the baseline is seeded.
        assert_eq!(event, CalibrationEvent::None);
        assert_eq!(
            patch.expect("baseline patch").get_i64("charge_calibration_baseline_ts"),
            Some(7_000)
        );
    }
}
