//! System power profile bridge (port of `system_power.py`'s PPD paths).
//!
//! Uses `zbus::blocking` on the system bus for `org.freedesktop.UPower.PowerProfiles`
//! and `org.freedesktop.systemd1` unit state checks, falling back to
//! `powerprofilesctl` and sysfs `platform_profile` only when D-Bus calls fail.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use gigamate_common::wake_pipe::WakePipe;

pub const PROFILES: [&str; 3] = ["power-saver", "balanced", "performance"];

const PPD_DEST: &str = "org.freedesktop.UPower.PowerProfiles";
const PPD_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const PPD_INTERFACE: &str = "org.freedesktop.UPower.PowerProfiles";
const DBUS_PROPS_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const SYSTEMD_DEST: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const SYSTEMD_MANAGER_INTERFACE: &str = "org.freedesktop.systemd1.Manager";
const SYSTEMD_UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";

/// GigaMate fan profile → system profile name.
pub fn name_for_fan_profile(profile_id: i64) -> &'static str {
    match profile_id {
        0 => "power-saver",
        1 => "balanced",
        _ => "performance",
    }
}

/// Reverse mapping used by follow-system mode: system → GigaMate profile.
pub fn fan_profile_for_name(name: &str) -> Option<i64> {
    match name.trim().to_lowercase().as_str() {
        "power-saver" | "low-power" => Some(0),
        "balanced" => Some(1),
        "performance" => Some(2),
        _ => None,
    }
}

fn normalize_profile(raw: &str) -> Option<String> {
    let v = raw.trim().to_lowercase();
    if PROFILES.contains(&v.as_str()) {
        Some(v)
    } else {
        None
    }
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok().map(|s| s.trim().to_string())
}

pub(crate) fn platform_profile() -> Option<String> {
    std::fs::read_to_string("/sys/firmware/acpi/platform_profile")
        .ok()
        .map(|s| s.trim().to_string())
}

fn dbus_get_active_profile() -> Option<String> {
    let conn = zbus::blocking::Connection::system().ok()?;
    let proxy = zbus::blocking::Proxy::new(&conn, PPD_DEST, PPD_PATH, DBUS_PROPS_INTERFACE).ok()?;
    let val: zbus::zvariant::OwnedValue = proxy
        .call("Get", &(PPD_INTERFACE, "ActiveProfile"))
        .ok()?;
    let s = String::try_from(val).ok()?;
    normalize_profile(&s)
}

fn dbus_set_active_profile(name: &str) -> bool {
    let Ok(conn) = zbus::blocking::Connection::system() else {
        return false;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(&conn, PPD_DEST, PPD_PATH, DBUS_PROPS_INTERFACE)
    else {
        return false;
    };
    let val = zbus::zvariant::Value::from(name);
    proxy
        .call::<_, _, ()>("Set", &(PPD_INTERFACE, "ActiveProfile", val))
        .is_ok()
}

/// Current system profile (`power-saver` / `balanced` / `performance`).
pub fn active_profile() -> Option<String> {
    if let Some(v) = dbus_get_active_profile() {
        return Some(v);
    }
    if let Some(v) = run("powerprofilesctl", &["get"]).and_then(|s| normalize_profile(&s)) {
        return Some(v);
    }
    match platform_profile().as_deref() {
        Some("low-power") => Some("power-saver".into()),
        Some("balanced") => Some("balanced".into()),
        Some("performance") => Some("performance".into()),
        _ => None,
    }
}

/// Set the system profile. Returns false when no backend accepted it.
pub fn set_profile(name: &str) -> bool {
    if !PROFILES.contains(&name) {
        return false;
    }
    if dbus_set_active_profile(name) {
        return true;
    }
    if run("powerprofilesctl", &["set", name]).is_some() {
        return true;
    }
    let sysfs = std::path::Path::new("/sys/firmware/acpi/platform_profile");
    if sysfs.exists() {
        let mapped = match name {
            "power-saver" => "low-power",
            other => other,
        };
        return crate::world::write_value(sysfs, mapped).is_ok();
    }
    false
}

/// Follow-system decision: the system profile mapped to a GigaMate id.
pub fn follow_system_profile() -> Option<i64> {
    active_profile().and_then(|n| fan_profile_for_name(&n))
}

fn is_systemd_unit_active(conn: &zbus::blocking::Connection, unit: &str) -> bool {
    let Ok(mgr) = zbus::blocking::Proxy::new(
        conn,
        SYSTEMD_DEST,
        SYSTEMD_PATH,
        SYSTEMD_MANAGER_INTERFACE,
    ) else {
        return false;
    };
    let Ok(unit_path) = mgr.call::<_, _, zbus::zvariant::OwnedObjectPath>("GetUnit", &(unit,))
    else {
        return false;
    };
    let Ok(props) =
        zbus::blocking::Proxy::new(conn, SYSTEMD_DEST, unit_path, DBUS_PROPS_INTERFACE)
    else {
        return false;
    };
    let Ok(val) = props.call::<_, _, zbus::zvariant::OwnedValue>(
        "Get",
        &(SYSTEMD_UNIT_INTERFACE, "ActiveState"),
    ) else {
        return false;
    };
    String::try_from(val)
        .map(|state| state.trim() == "active")
        .unwrap_or(false)
}

fn ppd_bus_owner_present(conn: &zbus::blocking::Connection) -> bool {
    let Ok(dbus) = zbus::blocking::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) else {
        return false;
    };
    dbus.call::<_, _, bool>("NameHasOwner", &(PPD_DEST,))
        .unwrap_or(false)
}

fn properties_changed_affects_active_profile(
    interface: &str,
    changed: &HashMap<String, zbus::zvariant::OwnedValue>,
    invalidated: &[String],
) -> bool {
    if interface != PPD_INTERFACE {
        return false;
    }
    changed.contains_key("ActiveProfile") || invalidated.iter().any(|k| k == "ActiveProfile")
}

/// Spawn a background D-Bus signal listener for PPD `ActiveProfile` changes.
///
/// Calls `wake.wake()` whenever `org.freedesktop.UPower.PowerProfiles`'s
/// `ActiveProfile` property changes. Returns `None` if `stop` is already set,
/// the system bus is unavailable, or PPD is not running on the system bus.
pub fn spawn_ppd_watcher(wake: WakePipe, stop: Arc<AtomicBool>) -> Option<JoinHandle<()>> {
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    let conn = zbus::blocking::Connection::system().ok()?;
    if !ppd_bus_owner_present(&conn) {
        return None;
    }
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::MessageType::Signal)
        .interface(DBUS_PROPS_INTERFACE)
        .and_then(|b| b.member("PropertiesChanged"))
        .and_then(|b| b.path(PPD_PATH))
        .map(|b| b.build())
        .ok()?;
    thread::Builder::new()
        .name("gigamate-ppd".into())
        .spawn(move || {
            let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(8))
            else {
                return;
            };
            for msg in iter.flatten() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok((iface, changed, invalidated)) = msg.body().deserialize::<(
                    String,
                    HashMap<String, zbus::zvariant::OwnedValue>,
                    Vec<String>,
                )>() {
                    if properties_changed_affects_active_profile(&iface, &changed, &invalidated) {
                        wake.wake();
                    }
                }
            }
        })
        .ok()
}

pub(crate) fn ppd_bus_active() -> bool {
    let Ok(conn) = zbus::blocking::Connection::system() else {
        return false;
    };
    ppd_bus_owner_present(&conn)
}

/// True when GigaMate's own `gigamate-powerd` serves
/// `org.freedesktop.UPower.PowerProfiles`. `Set(ActiveProfile)` is then
/// synchronous in-process, so the `sync_until` settle grace is unnecessary.
pub(crate) fn native_ppd_owner() -> bool {
    crate::powerd_client::ppd_owned_by_powerd()
}

pub(crate) fn systemd_units_active(units: &[&str]) -> Vec<String> {
    let mut active = Vec::new();
    if let Ok(conn) = zbus::blocking::Connection::system() {
        for unit in units {
            if is_systemd_unit_active(&conn, unit) {
                active.push((*unit).to_string());
            }
        }
    }
    active
}

pub(crate) fn read_tlp_effective_config() -> Vec<(String, String)> {
    let mut cfg: Vec<(String, String)> = Vec::new();
    let mut files = Vec::new();
    // TLP 1.11 reads defaults.conf, then /etc/tlp.d/*.conf, then
    // /etc/tlp.conf last. Later assignments win, so /etc/tlp.conf can
    // override a drop-in. Mirror that order here or GigaMate will report
    // the opposite effective value.
    if let Ok(entries) = std::fs::read_dir("/etc/tlp.d") {
        let mut dropins: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("conf"))
            .collect();
        dropins.sort();
        files.extend(dropins);
    }
    let conf = std::path::Path::new("/etc/tlp.conf");
    if conf.is_file() {
        files.push(conf.to_path_buf());
    }
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim().to_string();
                let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
                if key.is_empty() {
                    continue;
                }
                if let Some(slot) = cfg.iter_mut().find(|(ek, _)| ek == &key) {
                    slot.1 = val;
                } else {
                    cfg.push((key, val));
                }
            }
        }
    }
    cfg
}

pub(crate) fn read_tlp_auto_switch() -> String {
    read_tlp_effective_config()
        .into_iter()
        .find(|(k, _)| k == "TLP_AUTO_SWITCH")
        .map(|(_, v)| v)
        .unwrap_or_else(|| "2".to_string())
}

pub(crate) fn read_powerdevil_ac_profiles() -> Vec<(String, String)> {
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        return Vec::new();
    }
    let rc = std::path::Path::new(&home).join(".config/powerdevilrc");
    let Ok(text) = std::fs::read_to_string(rc) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            section = line.to_string();
        } else if let Some(val) = line.strip_prefix("PowerProfile=") {
            if matches!(
                section.as_str(),
                "[AC][Performance]"
                    | "[Battery][Performance]"
                    | "[LowBattery][Performance]"
                    | "[AC]"
                    | "[Battery]"
            ) {
                found.push((section.clone(), val.trim().to_string()));
            }
        }
    }
    found
}

fn has_powerdevil_ac_profiles() -> bool {
    !read_powerdevil_ac_profiles().is_empty()
}

/// External power managers that re-enable AC auto-switching (matching
/// `system_power.detect_power_managers`).
pub fn conflicts() -> (Vec<String>, bool) {
    const UNITS: [&str; 3] = ["tlp.service", "tlp-pd.service", "auto-cpufreq.service"];
    let mut active = Vec::new();
    if let Ok(conn) = zbus::blocking::Connection::system() {
        for unit in UNITS {
            if is_systemd_unit_active(&conn, unit) {
                active.push(unit.trim_end_matches(".service").to_string());
            }
        }
    }
    let mut found = Vec::new();
    if (active.iter().any(|u| u == "tlp" || u == "tlp-pd")) && read_tlp_auto_switch() != "0" {
        found.push("tlp".to_string());
    }
    if has_powerdevil_ac_profiles() {
        found.push("powerdevil".to_string());
    }
    if active.iter().any(|u| u == "auto-cpufreq") {
        found.push("auto_cpufreq".to_string());
    }
    let external_ac = !found.is_empty();
    (found, external_ac)
}

/// Sleep helper so callers can rate-limit detection.
// Retained for the upcoming UI/IPC detection loop.
#[allow(dead_code)]
pub fn detect_backoff() -> Duration {
    Duration::from_secs(5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mappings_are_symmetric() {
        for (id, name) in [
            (0, "power-saver"),
            (1, "balanced"),
            (2, "performance"),
            (3, "performance"),
        ] {
            assert_eq!(name_for_fan_profile(id), name);
        }
        assert_eq!(fan_profile_for_name("power-saver"), Some(0));
        assert_eq!(fan_profile_for_name("low-power"), Some(0));
        assert_eq!(fan_profile_for_name("performance"), Some(2));
        assert_eq!(fan_profile_for_name("unknown"), None);
    }

    #[test]
    fn rejects_unknown_profiles() {
        assert!(!set_profile("turbo"));
    }

    #[test]
    fn normalizes_known_profiles_and_rejects_invalid() {
        assert_eq!(normalize_profile("  Balanced \n"), Some("balanced".into()));
        assert_eq!(normalize_profile("POWER-SAVER"), Some("power-saver".into()));
        assert_eq!(normalize_profile("performance"), Some("performance".into()));
        assert_eq!(normalize_profile("turbo"), None);
        assert_eq!(normalize_profile(""), None);
    }

    #[test]
    fn properties_changed_filter_matches_active_profile_only() {
        let mut changed: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
        changed.insert(
            "ActiveProfile".to_string(),
            zbus::zvariant::Value::from("balanced")
                .try_to_owned()
                .unwrap(),
        );
        assert!(properties_changed_affects_active_profile(
            PPD_INTERFACE,
            &changed,
            &[]
        ));
        assert!(!properties_changed_affects_active_profile(
            "org.freedesktop.Other",
            &changed,
            &[]
        ));

        let empty: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::new();
        assert!(properties_changed_affects_active_profile(
            PPD_INTERFACE,
            &empty,
            &["ActiveProfile".to_string()]
        ));
        assert!(!properties_changed_affects_active_profile(
            PPD_INTERFACE,
            &empty,
            &["PerformanceDegraded".to_string()]
        ));
    }

    #[test]
    fn spawn_ppd_watcher_exits_immediately_when_stopped() {
        let wake = WakePipe::new().expect("wake pipe");
        let stop = Arc::new(AtomicBool::new(true));
        assert!(spawn_ppd_watcher(wake, stop).is_none());
    }
}
