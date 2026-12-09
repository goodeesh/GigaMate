//! Ported module (worker task).
//! Pure AC/Battery and Follow-System power-profile decision logic.
//!
//! Mirrors `daemon._run_profile_automation`,
//! `daemon._hold_pending_ac_profile` and the `_profile_sync_until` grace from
//! `daemon._mark_profile_synced`. No I/O: the caller executes every returned
//! action.

use crate::json::JsonValue;
use gigamate_common::config_store;

/// Deferral budget for a high-power AC profile while the dGPU rail settles.
///
/// The budget counts settled time only: a cold gate-on can outlive it, and
/// `poll_tick` cannot run automation while the transition holds the ACPI/EC,
/// so the pending target would otherwise expire unseen.
const AC_PROFILE_DEFER_SEC: f64 = 20.0;

/// Hold `follow_system` after a GigaMate-initiated switch: `tlp-pd` spawns a
/// detached `tlp` asynchronously on `Set(ActiveProfile)`, so
/// `Get(ActiveProfile)` can return the previous profile for ~0.5-2 s.
const PROFILE_SYNC_GRACE_SEC: f64 = 4.0;

pub struct AutomationInputs {
    pub cfg: JsonValue,
    pub ac_online: Option<bool>,
    pub game_running: bool,
    pub high_power_allowed: bool,
    pub gate_mode: String,                     // "optimus" | "eco" | "auto"
    pub discovered_ids: Vec<i64>,              // profiles the BIOS exposes
    pub follow_system_profile: Option<String>, // "power-saver"|"balanced"|"performance"
    pub conflicts: Vec<String>,                // external power-manager ids
    pub has_external_switching: bool,
}

#[derive(Clone, Copy)]
struct PendingProfile {
    profile_id: i64,
    sync_system: bool,
    deadline: f64,
    game: bool,
}

#[derive(Default)]
pub struct AutomationState {
    applied: Option<i64>,
    last_ac: Option<bool>,
    pending: Option<PendingProfile>,
    saved_profile: Option<i64>,
    last_game: bool,
    notified: Vec<String>,
    sync_until: f64,
    last_seen_system_profile: Option<String>,
    /// True when `gigamate-powerd` owns the PPD D-Bus name: profile reads are
    /// immediate, so the `sync_until` settle grace is bypassed.
    native_ppd_owner: bool,
}

pub enum AutomationAction {
    Apply { profile_id: i64, sync_system: bool },
    Notify { title: String, body: String },
}

fn is_high_power(profile: i64) -> bool {
    matches!(profile, 2 | 3)
}

fn system_profile_for(profile: i64) -> Option<&'static str> {
    match profile {
        0 => Some("power-saver"),
        1 => Some("balanced"),
        2 | 3 => Some("performance"),
        _ => None,
    }
}

fn map_system_profile(profile: &str) -> Option<i64> {
    match profile {
        "power-saver" => Some(0),
        "balanced" => Some(1),
        "performance" => Some(2),
        _ => None,
    }
}

/// `config._sanitize_disabled_profiles` for the ids the automation accepts.
fn disabled_ids(cfg: &JsonValue) -> Vec<i64> {
    match cfg.get("disabled_profiles") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                JsonValue::Int(n) => Some(*n),
                JsonValue::Float(f) if f.is_finite() => Some(*f as i64),
                _ => None,
            })
            .filter(|n| (0..=7).contains(n))
            .collect(),
        _ => Vec::new(),
    }
}

/// `config.enabled_acpi_profiles`: discovered ids minus user-disabled ids,
/// always keeping at least one profile when the BIOS exposes any.
fn enabled_profiles(discovered: &[i64], cfg: &JsonValue) -> Vec<i64> {
    let disabled = disabled_ids(cfg);
    let filtered: Vec<i64> = discovered
        .iter()
        .copied()
        .filter(|id| !disabled.contains(id))
        .collect();
    if filtered.is_empty() && !discovered.is_empty() {
        discovered.to_vec()
    } else {
        filtered
    }
}

/// Disabled-target fallback: prefer Balanced (1), else the lowest enabled id.
fn fallback_profile(enabled: &[i64]) -> Option<i64> {
    if enabled.contains(&1) {
        Some(1)
    } else {
        enabled.iter().copied().min()
    }
}

impl AutomationState {
    pub fn new(applied: Option<i64>) -> Self {
        AutomationState {
            applied,
            ..Default::default()
        }
    }

    pub fn applied(&self) -> Option<i64> {
        self.applied
    }

    /// `daemon._mark_profile_synced`: a user-initiated switch holds
    /// follow-system for the grace window and seeds the seen profile.
    pub fn mark_synced(&mut self, profile_id: i64, now: f64) {
        self.applied = Some(profile_id);
        if let Some(mapped) = system_profile_for(profile_id) {
            self.last_seen_system_profile = Some(mapped.to_string());
        }
        self.sync_until = now + PROFILE_SYNC_GRACE_SEC;
    }

    /// Native GigaMate PPD owner: `Set(ActiveProfile)` is synchronous
    /// in-process, so the settle grace (and its stale-read workaround) is
    /// skipped entirely.
    pub fn set_native_ppd_owner(&mut self, native: bool) {
        self.native_ppd_owner = native;
        if native {
            self.sync_until = 0.0;
        }
    }

    /// Keep a deferred AC profile alive while a rail transition owns the EC.
    pub fn hold_pending(&mut self, now: f64, grace_sec: f64) {
        if let Some(pending) = self.pending {
            self.pending = Some(PendingProfile {
                deadline: pending.deadline.max(now + grace_sec),
                ..pending
            });
        }
    }

    pub fn tick(&mut self, inp: &AutomationInputs, now: f64) -> Vec<AutomationAction> {
        let mut actions = Vec::new();
        let mode = inp.cfg.get_str("ac_profile_mode").unwrap_or("off");
        let game = config_store::game_mode_config(&inp.cfg);
        let game_active = inp.game_running && game.enabled && inp.ac_online == Some(true);
        let game_started = game_active && !self.last_game;
        let game_stopped = !game_active && self.last_game;
        let mut restore_profile = None;
        if game_started {
            self.saved_profile = self.applied;
            self.pending = None;
        }
        if game_stopped {
            restore_profile = self.saved_profile.take();
            self.pending = None;
        }

        let mut target: Option<i64> = None;
        let mut sync_sys = true;
        let mut game_target = false;

        if mode != "switch" && self.pending.map(|pending| !pending.game).unwrap_or(false) {
            // A deferred AC target only exists for switch mode; never apply it
            // after the user picks Off or Follow System. Game deferrals are
            // independent of the AC automation mode.
            self.pending = None;
        }

        if mode == "switch" {
            if inp.conflicts.is_empty() {
                self.notified.clear();
            } else {
                let new_ids: Vec<String> = inp
                    .conflicts
                    .iter()
                    .filter(|id| !self.notified.contains(id))
                    .cloned()
                    .collect();
                if !new_ids.is_empty() {
                    self.notified.extend(new_ids);
                    actions.push(AutomationAction::Notify {
                        title: "GigaMate — External Power Manager Detected".to_string(),
                        body: "An external power manager re-enabled AC auto-switching. \
                               OS profile pushes are paused until resolved in Automation."
                            .to_string(),
                    });
                }
            }

            let edge = match (self.last_ac, inp.ac_online) {
                (Some(prev), Some(ac)) => Some((prev, ac)),
                _ => None,
            };
            if let Some((prev, ac)) = edge {
                if ac != prev {
                    target = Some(if ac {
                        inp.cfg.get_i64("ac_profile_id").unwrap_or(1)
                    } else {
                        inp.cfg.get_i64("battery_profile_id").unwrap_or(0)
                    });
                    sync_sys = !inp.has_external_switching;
                }
            }
        } else if mode == "follow_system" {
            if let Some((mapped, sync)) = self.follow_target(inp, now) {
                target = Some(mapped);
                sync_sys = sync;
            }
        }

        if let Some(t) = target {
            let enabled = enabled_profiles(&inp.discovered_ids, &inp.cfg);
            if disabled_ids(&inp.cfg).contains(&t) {
                target = fallback_profile(&enabled);
            }
        }

        if game_active {
            // AC/DC edges are ignored while a game owns the active profile.
            target = None;
            if game_started {
                target = Some(game.mode_id);
                sync_sys = true;
                game_target = true;
            }
        } else if game_stopped {
            target = restore_profile;
            sync_sys = true;
        }

        match inp.ac_online {
            Some(false) => {
                self.pending = None;
                if is_high_power(target.unwrap_or(-1))
                    && (inp.gate_mode == "auto" || inp.gate_mode == "eco")
                {
                    let enabled = enabled_profiles(&inp.discovered_ids, &inp.cfg);
                    target = if enabled.contains(&0) {
                        Some(0)
                    } else if enabled.contains(&1) {
                        Some(1)
                    } else {
                        enabled
                            .iter()
                            .copied()
                            .filter(|id| !is_high_power(*id))
                            .min()
                    };
                }
            }
            Some(true) => {
                if (mode == "switch" || game_target)
                    && target.map(is_high_power).unwrap_or(false)
                    && !inp.high_power_allowed
                {
                    self.pending = Some(PendingProfile {
                        profile_id: target.unwrap(),
                        sync_system: sync_sys,
                        deadline: now + AC_PROFILE_DEFER_SEC,
                        game: game_target,
                    });
                    target = None;
                } else if target.is_none() {
                    if let Some(pending) = self.pending {
                        if now > pending.deadline {
                            self.pending = None;
                        } else if inp.high_power_allowed {
                            self.pending = None;
                            target = Some(pending.profile_id);
                            sync_sys = pending.sync_system;
                        }
                    }
                }
            }
            None => {}
        }

        if target.map(is_high_power).unwrap_or(false) && !inp.high_power_allowed {
            target = None;
        }

        if let Some(profile_id) = target {
            actions.push(AutomationAction::Apply {
                profile_id,
                sync_system: sync_sys,
            });
            self.applied = Some(profile_id);
            if sync_sys {
                self.sync_until = now + PROFILE_SYNC_GRACE_SEC;
            }
        }

        // Only automation may advance the AC shadow (the first `Some` value
        // just seeds it, so the initial observation is never an edge).
        if inp.ac_online.is_some() {
            self.last_ac = inp.ac_online;
        }
        self.last_game = game_active;

        actions
    }

    fn follow_target(&mut self, inp: &AutomationInputs, now: f64) -> Option<(i64, bool)> {
        let sys_prof = inp.follow_system_profile.as_deref()?;
        let seen = self.applied.and_then(system_profile_for);

        if !self.native_ppd_owner && now < self.sync_until {
            if seen == Some(sys_prof) {
                self.sync_until = 0.0;
            }
            return None;
        }

        if self.last_seen_system_profile.is_none() {
            self.last_seen_system_profile = Some(sys_prof.to_string());
            return None;
        }
        if self.last_seen_system_profile.as_deref() == Some(sys_prof) {
            return None;
        }
        self.last_seen_system_profile = Some(sys_prof.to_string());

        let current = self.applied?;
        let mapped = map_system_profile(sys_prof);
        let already_matches = mapped == Some(current)
            || (sys_prof == "performance" && matches!(current, 2 | 3));
        match mapped {
            Some(profile) if !already_matches => Some((profile, false)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(mode: &str, ac: i64, battery: i64, disabled: &[i64]) -> JsonValue {
        JsonValue::obj(vec![
            ("ac_profile_mode", JsonValue::Str(mode.to_string())),
            ("ac_profile_id", JsonValue::Int(ac)),
            ("battery_profile_id", JsonValue::Int(battery)),
            (
                "disabled_profiles",
                JsonValue::Array(disabled.iter().map(|id| JsonValue::Int(*id)).collect()),
            ),
        ])
    }

    fn inputs(mode: &str, ac: i64, battery: i64) -> AutomationInputs {
        AutomationInputs {
            cfg: cfg(mode, ac, battery, &[]),
            ac_online: None,
            game_running: false,
            high_power_allowed: true,
            gate_mode: "optimus".to_string(),
            discovered_ids: vec![0, 1, 2, 3],
            follow_system_profile: None,
            conflicts: Vec::new(),
            has_external_switching: false,
        }
    }

    fn applied(actions: &[AutomationAction]) -> Option<(i64, bool)> {
        actions.iter().find_map(|action| match action {
            AutomationAction::Apply {
                profile_id,
                sync_system,
            } => Some((*profile_id, *sync_system)),
            _ => None,
        })
    }

    fn notified(actions: &[AutomationAction]) -> usize {
        actions
            .iter()
            .filter(|action| matches!(action, AutomationAction::Notify { .. }))
            .count()
    }

    #[test]
    fn ac_plug_applies_ac_profile() {
        let mut state = AutomationState::new(Some(0));
        let mut inp = inputs("switch", 1, 0);
        inp.ac_online = Some(false);
        assert!(state.tick(&inp, 0.0).is_empty());

        inp.ac_online = Some(true);
        assert_eq!(applied(&state.tick(&inp, 1.0)), Some((1, true)));
        assert_eq!(state.applied(), Some(1));
    }

    #[test]
    fn battery_applies_battery_profile() {
        let mut state = AutomationState::new(Some(1));
        let mut inp = inputs("switch", 1, 1);
        inp.ac_online = Some(true);
        assert!(state.tick(&inp, 0.0).is_empty());

        inp.ac_online = Some(false);
        assert_eq!(applied(&state.tick(&inp, 1.0)), Some((1, true)));
    }

    #[test]
    fn battery_high_power_clamps_to_zero() {
        let mut state = AutomationState::new(Some(1));
        let mut inp = inputs("switch", 1, 3);
        inp.gate_mode = "eco".to_string();
        inp.high_power_allowed = false;
        inp.ac_online = Some(true);
        assert!(state.tick(&inp, 0.0).is_empty());

        inp.ac_online = Some(false);
        assert_eq!(applied(&state.tick(&inp, 1.0)), Some((0, true)));
    }

    #[test]
    fn parked_ac_target_applies_when_high_power_allowed() {
        let mut state = AutomationState::new(Some(0));
        let mut inp = inputs("switch", 2, 0);
        inp.high_power_allowed = false;
        inp.ac_online = Some(false);
        assert!(state.tick(&inp, 0.0).is_empty());

        inp.ac_online = Some(true);
        assert!(state.tick(&inp, 1.0).is_empty());
        assert!(state.pending.is_some());

        inp.high_power_allowed = true;
        assert_eq!(applied(&state.tick(&inp, 5.0)), Some((2, true)));
        assert!(state.pending.is_none());
    }

    #[test]
    fn parked_target_expires() {
        let mut state = AutomationState::new(Some(0));
        let mut inp = inputs("switch", 2, 0);
        inp.high_power_allowed = false;
        inp.ac_online = Some(false);
        assert!(state.tick(&inp, 0.0).is_empty());

        inp.ac_online = Some(true);
        assert!(state.tick(&inp, 1.0).is_empty());

        inp.high_power_allowed = true;
        assert!(state.tick(&inp, 30.0).is_empty());
        assert!(state.pending.is_none());
    }

    #[test]
    fn disabled_target_falls_back() {
        let mut state = AutomationState::new(Some(2));
        let mut inp = inputs("switch", 1, 0);
        inp.cfg = cfg("switch", 1, 0, &[0]);
        inp.ac_online = Some(true);
        assert!(state.tick(&inp, 0.0).is_empty());

        inp.ac_online = Some(false);
        assert_eq!(applied(&state.tick(&inp, 1.0)), Some((1, true)));
    }

    #[test]
    fn conflict_notifies_once() {
        let mut state = AutomationState::new(Some(1));
        let mut inp = inputs("switch", 1, 1);
        inp.conflicts = vec!["tlp".to_string()];

        assert_eq!(notified(&state.tick(&inp, 0.0)), 1);
        assert_eq!(notified(&state.tick(&inp, 1.0)), 0);

        inp.conflicts.clear();
        assert!(state.tick(&inp, 2.0).is_empty());

        inp.conflicts = vec!["tlp".to_string()];
        assert_eq!(notified(&state.tick(&inp, 3.0)), 1);
    }

    #[test]
    fn follow_system_maps_profile() {
        let mut state = AutomationState::new(Some(1));
        let mut inp = inputs("follow_system", 1, 1);
        inp.follow_system_profile = Some("balanced".to_string());
        assert!(state.tick(&inp, 0.0).is_empty());

        inp.follow_system_profile = Some("performance".to_string());
        assert_eq!(applied(&state.tick(&inp, 1.0)), Some((2, false)));
    }

    #[test]
    fn follow_system_grace_clears_on_match_and_waits_on_change() {
        let mut state = AutomationState::new(Some(1));
        state.last_seen_system_profile = Some("balanced".to_string());
        state.sync_until = 10.0;
        let mut inp = inputs("follow_system", 1, 1);

        inp.follow_system_profile = Some("balanced".to_string());
        assert!(state.tick(&inp, 5.0).is_empty());
        assert_eq!(state.sync_until, 0.0);

        state.sync_until = 10.0;
        inp.follow_system_profile = Some("performance".to_string());
        assert!(state.tick(&inp, 5.0).is_empty());
        assert_eq!(state.sync_until, 10.0);

        assert_eq!(applied(&state.tick(&inp, 11.0)), Some((2, false)));
    }

    #[test]
    fn mode_off_does_nothing() {
        let mut state = AutomationState::new(Some(1));
        let mut inp = inputs("off", 2, 2);
        inp.high_power_allowed = false;
        inp.ac_online = Some(false);
        assert!(state.tick(&inp, 0.0).is_empty());
        inp.ac_online = Some(true);
        assert!(state.tick(&inp, 1.0).is_empty());
        assert_eq!(state.applied(), Some(1));
    }
}
