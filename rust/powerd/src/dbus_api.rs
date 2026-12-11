//! D-Bus API for `gigamate-powerd` and the shared `Engine` that owns policy,
//! drift state and the last published status.
//!
//! Two interfaces are served:
//! - `org.gigamate.Power1` at `/org/gigamate/Power1` (policy + status).
//! - `org.freedesktop.UPower.PowerProfiles` at
//!   `/org/freedesktop/UPower/PowerProfiles` (and the legacy
//!   `net.hadess.PowerProfiles` alias) when uncontested and enabled.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use gigamate_common::json::JsonValue;
use gigamate_common::world;
use zbus::object_server::SignalContext;
use zbus::zvariant::{OwnedValue, Value};

use crate::drift::{scan_static_conflicts, StaticConflict, DriftTracker};
use crate::idle_diag::{read_idle_diag, CpuIdleSnapshot};
use crate::knobs::{self, KNOBS};
use crate::policy::{ppd_name_for_id, profile_id_for_ppd, PowerPolicy, PROFILES};

pub const POWER_PATH: &str = "/org/gigamate/Power1";
pub const POWER_INTERFACE: &str = "org.gigamate.Power1";
pub const PPD_DEST: &str = "org.freedesktop.UPower.PowerProfiles";
pub const PPD_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
pub const PPD_INTERFACE: &str = "org.freedesktop.UPower.PowerProfiles";
pub const LEGACY_PPD_DEST: &str = "net.hadess.PowerProfiles";
pub const LEGACY_PPD_PATH: &str = "/net/hadess/PowerProfiles";

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct Hold {
    pub cookie: u32,
    pub profile: String,
    pub reason: String,
    pub application_id: String,
}

/// Daemon state shared by the D-Bus interfaces and the event loop.
pub struct Engine {
    pub policy: PowerPolicy,
    pub ac_online: bool,
    pub profile: String,
    pub tracker: DriftTracker,
    pub static_conflicts: Vec<StaticConflict>,
    pub idle_diag: JsonValue,
    pub ppd_owned: bool,
    /// Increments whenever the published status JSON changes.
    pub status_revision: u64,
    /// Increments whenever the active profile changes (PPD PropertiesChanged).
    pub profile_revision: u64,
    /// Set by the PPD `ActiveProfile` setter / holds; the event loop emits
    /// `ProfileRequested` and clears it.
    pub pending_profile_request: Option<String>,
    pub holds: Vec<Hold>,
    /// Profile (PPD name) active just before the first hold was taken;
    /// restored when the last hold is released.
    pub pre_hold_profile: Option<(String, i64)>,
    /// Set when a D-Bus caller changed the profile; the event loop reconciles.
    pub needs_reconcile: bool,
    next_cookie: u32,
    last_status_json: String,
    last_reconcile_unix: i64,
    last_reason: String,
    last_static_scan: Option<Instant>,
    prev_cpuidle: Option<CpuIdleSnapshot>,
}

impl Engine {
    pub fn new() -> Self {
        let policy = PowerPolicy::load();
        let mut engine = Self {
            ac_online: world::ac_online(),
            profile: ppd_name_for_id(policy.active_profile_id).to_string(),
            policy,
            tracker: DriftTracker::new(),
            static_conflicts: Vec::new(),
            idle_diag: JsonValue::Object(Vec::new()),
            ppd_owned: false,
            status_revision: 0,
            profile_revision: 0,
            pending_profile_request: None,
            holds: Vec::new(),
            pre_hold_profile: None,
            needs_reconcile: false,
            next_cookie: 1,
            last_status_json: String::new(),
            last_reconcile_unix: 0,
            last_reason: "init".into(),
            last_static_scan: None,
            prev_cpuidle: None,
        };
        engine.refresh_readonly();
        engine.idle_diag = read_idle_diag(&engine.policy, &mut engine.prev_cpuidle);
        engine.static_conflicts = scan_static_conflicts();
        engine.last_static_scan = Some(Instant::now());
        engine.refresh_status();
        engine
    }

    /// Read every knob and update status without writing anything.
    pub fn refresh_readonly(&mut self) {
        self.ac_online = world::ac_online();
        for (knob, _) in KNOBS {
            let desired = knobs::desired(&self.policy, self.ac_online, knob);
            let observed = knobs::read(knob, &self.policy);
            self.tracker
                .observe_readonly(knob, &desired, observed, self.policy.enabled);
        }
        self.refresh_status();
    }

    /// Level-triggered reconcile: re-read source state, apply every knob
    /// through the drift guard, refresh static conflicts and idle telemetry.
    pub fn reconcile(&mut self, reason: &str) {
        self.ac_online = world::ac_online();
        self.last_reason = reason.to_string();
        self.last_reconcile_unix = unix_now();
        if self.policy.enabled {
            knobs::ensure_dgpu_siblings_auto();
            let planned = matches!(
                reason,
                "startup" | "resume" | "apply_policy" | "profile_change" | "reapply"
            );
            for (knob, _) in KNOBS {
                let desired = knobs::desired(&self.policy, self.ac_online, knob);
                let observed = knobs::read(knob, &self.policy);
                let policy = &self.policy;
                self.tracker
                    .evaluate(knob, &desired, observed, policy, planned, |value| {
                        knobs::apply(knob, value, policy)
                    });
            }
        } else {
            self.refresh_readonly();
        }
        let now = Instant::now();
        let due = self
            .last_static_scan
            .map(|t| now.duration_since(t).as_secs() >= 10)
            .unwrap_or(true);
        if due || matches!(reason, "startup" | "reapply" | "apply_policy") {
            self.static_conflicts = scan_static_conflicts();
            self.last_static_scan = Some(now);
        }
        self.idle_diag = read_idle_diag(&self.policy, &mut self.prev_cpuidle);
        self.refresh_status();
    }

    /// Merge a `system_power` JSON object pushed by `gigamate-core`.
    pub fn apply_policy_json(&mut self, raw: &str) -> Result<(), String> {
        let parsed = JsonValue::parse(raw).ok_or_else(|| "invalid policy JSON".to_string())?;
        if parsed.as_object().is_none() {
            return Err("policy must be a JSON object".to_string());
        }
        self.policy = PowerPolicy::merge(self.policy.clone(), &parsed);
        if self.holds.is_empty() {
            self.pre_hold_profile = None;
        }
        self.profile = ppd_name_for_id(self.policy.active_profile_id).to_string();
        self.pending_profile_request = None;
        self.profile_revision += 1;
        let _ = self.policy.save();
        Ok(())
    }

    pub fn reapply_all(&mut self) {
        self.tracker.reset();
        self.reconcile("reapply");
    }

    /// External `UPower.PowerProfiles.ActiveProfile` set (KDE/GNOME/GameMode).
    pub fn request_profile(&mut self, name: &str) {
        if !PROFILES.contains(&name) {
            return;
        }
        self.profile = name.to_string();
        self.policy.active_profile_id = profile_id_for_ppd(name).unwrap_or(1);
        self.pending_profile_request = Some(name.to_string());
        self.profile_revision += 1;
        self.needs_reconcile = true;
        self.refresh_status();
    }

    pub fn take_profile_request(&mut self) -> Option<String> {
        self.pending_profile_request.take()
    }

    pub fn hold_profile(&mut self, profile: &str, reason: &str, app: &str) -> u32 {
        if self.holds.is_empty() {
            // Remember both PPD name and exact ACPI profile ID (preserving ids >= 3).
            self.pre_hold_profile = Some((self.profile.clone(), self.policy.active_profile_id));
        }
        let cookie = self.next_cookie;
        self.next_cookie = self.next_cookie.wrapping_add(1).max(1);
        self.holds.push(Hold {
            cookie,
            profile: profile.to_string(),
            reason: reason.to_string(),
            application_id: app.to_string(),
        });
        if let Some(top) = self.effective_hold_profile() {
            self.request_profile(&top);
        }
        cookie
    }

    pub fn release_profile(&mut self, cookie: u32) {
        self.holds.retain(|h| h.cookie != cookie);
        if let Some(top) = self.effective_hold_profile() {
            self.request_profile(&top);
        } else if let Some((pre_name, pre_id)) = self.pre_hold_profile.take() {
            // Last hold gone: restore the exact pre-hold profile ID and PPD name.
            self.request_profile(&pre_name);
            self.policy.active_profile_id = pre_id;
            self.refresh_status();
        }
    }

    fn effective_hold_profile(&self) -> Option<String> {
        for profile in ["performance", "balanced", "power-saver"] {
            if self.holds.iter().any(|h| h.profile == profile) {
                return Some(profile.to_string());
            }
        }
        None
    }

    pub fn status_json(&self) -> String {
        if self.last_status_json.is_empty() {
            self.build_status_json().render()
        } else {
            self.last_status_json.clone()
        }
    }

    pub fn refresh_status(&mut self) {
        let rendered = self.build_status_json().render();
        if rendered != self.last_status_json {
            self.last_status_json = rendered;
            self.status_revision += 1;
        }
    }

    fn build_status_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("ok", JsonValue::Bool(true)),
            ("daemon", JsonValue::Str("gigamate-powerd".into())),
            ("version", JsonValue::Str(env!("CARGO_PKG_VERSION").into())),
            ("ac_online", JsonValue::Bool(self.ac_online)),
            (
                "active_profile",
                JsonValue::Str(self.profile.clone()),
            ),
            (
                "active_profile_id",
                JsonValue::Int(self.policy.active_profile_id),
            ),
            ("capabilities", knobs::probe_capabilities(&self.policy)),
            ("policy", self.policy.to_json()),
            ("enabled", JsonValue::Bool(self.policy.enabled)),
            ("ppd_owned", JsonValue::Bool(self.ppd_owned)),
            ("knobs", self.tracker.statuses_json()),
            (
                "conflict_count",
                JsonValue::Int(self.tracker.conflict_count() as i64),
            ),
            (
                "attention_count",
                JsonValue::Int(self.tracker.attention_count() as i64),
            ),
            (
                "static_conflicts",
                JsonValue::Array(self.static_conflicts.iter().map(|c| c.to_json()).collect()),
            ),
            ("idle_diag", self.idle_diag.clone()),
            ("last_reconcile", JsonValue::Int(self.last_reconcile_unix)),
            ("last_reason", JsonValue::Str(self.last_reason.clone())),
        ])
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

fn lock(engine: &Arc<Mutex<Engine>>) -> MutexGuard<'_, Engine> {
    engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn err_response(message: impl Into<String>) -> String {
    JsonValue::obj(vec![
        ("ok", JsonValue::Bool(false)),
        ("error", JsonValue::Str(message.into())),
    ])
    .render()
}

/// `org.gigamate.Power1` implementation.
pub struct PowerService {
    pub engine: Arc<Mutex<Engine>>,
}

#[zbus::interface(name = "org.gigamate.Power1")]
impl PowerService {
    /// Merge and persist a `system_power` policy object, then reconcile.
    /// Returns the updated status JSON.
    async fn apply_policy(
        &self,
        policy_json: &str,
        #[zbus(signal_context)] ctxt: SignalContext<'_>,
    ) -> String {
        let status = {
            let mut engine = lock(&self.engine);
            if let Err(err) = engine.apply_policy_json(policy_json) {
                return err_response(err);
            }
            engine.reconcile("apply_policy");
            engine.status_json()
        };
        Self::status_changed(&ctxt, &status).await.ok();
        status
    }

    async fn get_status(&self) -> String {
        lock(&self.engine).status_json()
    }

    /// Clear every conflict lockout and re-apply all knobs once.
    async fn reapply_all(&self, #[zbus(signal_context)] ctxt: SignalContext<'_>) -> String {
        let status = {
            let mut engine = lock(&self.engine);
            engine.reapply_all();
            engine.status_json()
        };
        Self::status_changed(&ctxt, &status).await.ok();
        status
    }

    /// Event nudge from the NetworkManager dispatcher or udev rule.
    async fn trigger_event(&self, reason: &str) -> bool {
        let mut engine = lock(&self.engine);
        engine.reconcile(if reason.trim().is_empty() {
            "trigger"
        } else {
            reason
        });
        true
    }

    #[zbus(signal)]
    async fn status_changed(
        ctxt: &SignalContext<'_>,
        status_json: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn profile_requested(
        ctxt: &SignalContext<'_>,
        profile: &str,
    ) -> zbus::Result<()>;
}

fn owned_str(value: &str) -> OwnedValue {
    OwnedValue::try_from(Value::from(value.to_string()))
        .unwrap_or_else(|_| OwnedValue::try_from(Value::from(String::new())).expect("owned string"))
}

fn profile_map(profile: &str) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();
    map.insert("Profile".into(), owned_str(profile));
    map.insert("Driver".into(), owned_str("gigamate"));
    map.insert("PlatformDriver".into(), owned_str("gigamate-powerd"));
    map.insert("PerformanceDegraded".into(), owned_str(""));
    map
}

/// `org.freedesktop.UPower.PowerProfiles` implementation.
pub struct PpdService {
    pub engine: Arc<Mutex<Engine>>,
}

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl PpdService {
    #[zbus(property)]
    async fn active_profile(&self) -> String {
        lock(&self.engine).profile.clone()
    }

    #[zbus(property)]
    async fn set_active_profile(&self, name: String) {
        lock(&self.engine).request_profile(&name);
    }

    #[zbus(property)]
    async fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        PROFILES.iter().map(|p| profile_map(p)).collect()
    }

    #[zbus(property)]
    async fn performance_degraded(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn version(&self) -> String {
        "0.21".into()
    }

    #[zbus(property)]
    async fn actions(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    async fn active_profile_holds(&self) -> Vec<HashMap<String, OwnedValue>> {
        lock(&self.engine)
            .holds
            .iter()
            .map(|h| {
                let mut map = HashMap::new();
                map.insert("Profile".into(), owned_str(&h.profile));
                map.insert("Reason".into(), owned_str(&h.reason));
                map.insert("ApplicationId".into(), owned_str(&h.application_id));
                map
            })
            .collect()
    }

    async fn hold_profile(&self, profile: &str, reason: &str, application_id: &str) -> u32 {
        lock(&self.engine).hold_profile(profile, reason, application_id)
    }

    async fn release_profile(&self, cookie: u32) {
        lock(&self.engine).release_profile(cookie);
    }
}

/// Emit signals queued in the engine from the (non-executor) event loop.
pub fn emit_pending(
    conn: &zbus::blocking::Connection,
    engine: &Arc<Mutex<Engine>>,
    last_status_rev: &mut u64,
    last_profile_rev: &mut u64,
) {
    let (status_rev, status_json, profile_rev, profile, request, ppd_owned) = {
        let e = lock(engine);
        (
            e.status_revision,
            e.status_json(),
            e.profile_revision,
            e.profile.clone(),
            e.pending_profile_request.clone(),
            e.ppd_owned,
        )
    };

    if status_rev != *last_status_rev {
        let _ = conn.emit_signal(
            None::<&str>,
            POWER_PATH,
            POWER_INTERFACE,
            "StatusChanged",
            &(status_json.as_str(),),
        );
        *last_status_rev = status_rev;
    }

    if profile_rev != *last_profile_rev {
        if ppd_owned {
            let mut changed: HashMap<String, Value<'static>> = HashMap::new();
            changed.insert("ActiveProfile".into(), Value::from(profile.clone()));
            let invalidated: Vec<String> = Vec::new();
            let _ = conn.emit_signal(
                None::<&str>,
                PPD_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(PPD_INTERFACE, changed, invalidated),
            );
        }
        *last_profile_rev = profile_rev;
    }

    if let Some(profile) = request {
        let _ = conn.emit_signal(
            None::<&str>,
            POWER_PATH,
            POWER_INTERFACE,
            "ProfileRequested",
            &(profile.as_str(),),
        );
        lock(engine).take_profile_request();
    }
}

/// Does another process currently own `name` on the bus?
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_json_has_stable_shape() {
        let engine = Engine::new();
        let parsed = JsonValue::parse(&engine.status_json()).expect("valid json");
        assert_eq!(parsed.get_bool("ok"), Some(true));
        for key in [
            "ac_online",
            "active_profile",
            "ppd_owned",
            "knobs",
            "static_conflicts",
            "idle_diag",
            "conflict_count",
        ] {
            assert!(parsed.get(key).is_some(), "missing {key}");
        }
        assert_eq!(parsed.get_array("knobs").map(|k| k.len()), Some(KNOBS.len()));
    }

    #[test]
    fn apply_policy_merges_and_keeps_unset_fields() {
        let mut engine = Engine::new();
        let before_aspm = engine
            .policy
            .profiles
            .get("1")
            .map(|p| p.common.pcie_aspm.clone())
            .unwrap_or_default();
        engine
            .apply_policy_json(
                r#"{"active_profile_id":2,"profiles":{"1":{"common":{"wifi_ps":false}}}}"#,
            )
            .expect("valid policy");
        assert_eq!(engine.profile, "performance");
        let entry = engine.policy.profiles.get("1").expect("profile 1");
        assert_eq!(entry.common.wifi_ps, false);
        assert_eq!(entry.common.pcie_aspm, before_aspm);
    }

    #[test]
    fn apply_policy_rejects_non_object() {
        let mut engine = Engine::new();
        assert!(engine.apply_policy_json("[1,2]").is_err());
        assert!(engine.apply_policy_json("nope").is_err());
    }

    #[test]
    fn ppd_request_sets_pending_profile() {
        let mut engine = Engine::new();
        engine.request_profile("power-saver");
        assert_eq!(engine.profile, "power-saver");
        assert_eq!(engine.take_profile_request().as_deref(), Some("power-saver"));
        assert!(engine.take_profile_request().is_none());
        // Invalid profiles are ignored.
        engine.request_profile("turbo");
        assert_eq!(engine.profile, "power-saver");
        assert!(engine.take_profile_request().is_none());
    }

    #[test]
    fn holds_apply_priority_and_release() {
        let mut engine = Engine::new();
        engine.request_profile("power-saver");
        let cookie = engine.hold_profile("balanced", "test", "app");
        assert_eq!(engine.profile, "balanced");
        let perf = engine.hold_profile("performance", "game", "gamemode");
        assert_eq!(engine.profile, "performance");
        engine.release_profile(perf);
        assert_eq!(engine.profile, "balanced");
        engine.release_profile(cookie);
        // Last hold released: the pre-hold profile is restored.
        assert_eq!(engine.profile, "power-saver");
    }
}
