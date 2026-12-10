//! D-Bus client for the native power engine (`gigamate-powerd`).
//!
//! `gigamate-core` owns user intent (`config.json["system_power"]`) and pushes
//! it to `org.gigamate.Power1`. It also listens for `ProfileRequested`, emitted
//! when KDE/GNOME/GameMode set `UPower.PowerProfiles.ActiveProfile`, so the
//! GigaMate profile follows the desktop slider immediately.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use gigamate_common::json::JsonValue;
use gigamate_common::wake_pipe::WakePipe;

pub const POWER_DEST: &str = "org.gigamate.Power1";
pub const POWER_PATH: &str = "/org/gigamate/Power1";
pub const POWER_INTERFACE: &str = "org.gigamate.Power1";

fn system_conn() -> Option<zbus::blocking::Connection> {
    zbus::blocking::Connection::system().ok()
}

/// Does any process own `name` on the system bus?
pub fn name_has_owner(conn: &zbus::blocking::Connection, name: &str) -> bool {
    let Ok(proxy) = zbus::blocking::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) else {
        return false;
    };
    proxy
        .call::<_, _, bool>("NameHasOwner", &(name,))
        .unwrap_or(false)
}

pub fn daemon_reachable() -> bool {
    system_conn()
        .map(|conn| name_has_owner(&conn, POWER_DEST))
        .unwrap_or(false)
}

pub fn get_status() -> Result<JsonValue, String> {
    let conn = system_conn().ok_or("system D-Bus unavailable")?;
    let proxy = zbus::blocking::Proxy::new(&conn, POWER_DEST, POWER_PATH, POWER_INTERFACE)
        .map_err(|e| e.to_string())?;
    let reply: String = proxy.call("GetStatus", &()).map_err(|e| e.to_string())?;
    JsonValue::parse(&reply).ok_or_else(|| "invalid status JSON".to_string())
}

pub fn apply_policy(policy: &JsonValue) -> Result<JsonValue, String> {
    let raw = policy.render();
    let conn = system_conn().ok_or("system D-Bus unavailable")?;
    let proxy = zbus::blocking::Proxy::new(&conn, POWER_DEST, POWER_PATH, POWER_INTERFACE)
        .map_err(|e| e.to_string())?;
    let reply: String = proxy
        .call("ApplyPolicy", &(raw.as_str(),))
        .map_err(|e| e.to_string())?;
    JsonValue::parse(&reply).ok_or_else(|| "invalid status JSON".to_string())
}

pub fn reapply_all() -> Result<JsonValue, String> {
    let conn = system_conn().ok_or("system D-Bus unavailable")?;
    let proxy = zbus::blocking::Proxy::new(&conn, POWER_DEST, POWER_PATH, POWER_INTERFACE)
        .map_err(|e| e.to_string())?;
    let reply: String = proxy.call("ReapplyAll", &()).map_err(|e| e.to_string())?;
    JsonValue::parse(&reply).ok_or_else(|| "invalid status JSON".to_string())
}

/// True when GigaMate's own daemon serves `UPower.PowerProfiles`.
pub fn ppd_owned_by_powerd() -> bool {
    get_status()
        .ok()
        .and_then(|s| s.get_bool("ppd_owned"))
        .unwrap_or(false)
}

/// The JSON object pushed to the daemon: the user's `system_power` intent plus
/// the current ACPI profile id (the daemon's primary axis). Only the id is
/// sent — `powerd` derives the PPD name itself, and a legacy
/// `active_profile` string would override the id on merge.
pub fn policy_from_config(cfg: &JsonValue) -> JsonValue {
    let mut pairs = match cfg.get("system_power") {
        Some(JsonValue::Object(pairs)) => pairs.clone(),
        _ => Vec::new(),
    };
    pairs.retain(|(k, _)| k != "active_profile" && k != "active_profile_id");
    if let Some(profile) = cfg.get_i64("acpi_profile") {
        pairs.push(("active_profile_id".into(), JsonValue::Int(profile)));
    }
    JsonValue::Object(pairs)
}

/// Push `config.json["system_power"]` + active profile. No-op when the daemon
/// is not installed/running, so a GigaMate install without the power package
/// keeps working.
pub fn push_config(cfg: &JsonValue) -> bool {
    if !daemon_reachable() {
        return false;
    }
    apply_policy(&policy_from_config(cfg)).is_ok()
}

/// Subscribe to `org.gigamate.Power1.ProfileRequested`. The requested profile
/// is stored in `slot` and the core wake pipe is poked.
pub fn spawn_profile_request_watcher(
    wake: WakePipe,
    stop: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<String>>>,
) -> Option<JoinHandle<()>> {
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    let conn = zbus::blocking::Connection::system().ok()?;
    if !name_has_owner(&conn, POWER_DEST) {
        return None;
    }
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::MessageType::Signal)
        .interface(POWER_INTERFACE)
        .and_then(|b| b.member("ProfileRequested"))
        .map(|b| b.build())
        .ok()?;
    thread::Builder::new()
        .name("gigamate-powerd-signals".into())
        .spawn(move || {
            let Ok(iter) =
                zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(8))
            else {
                return;
            };
            for msg in iter.flatten() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok((profile,)) = msg.body().deserialize::<(String,)>() {
                    if let Ok(mut slot) = slot.lock() {
                        *slot = Some(profile);
                    }
                    wake.wake();
                }
            }
        })
        .ok()
}
