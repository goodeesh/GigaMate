//! Pure port of `dgpu_gate.watcher_tick` / `_sync_policy_locked`.
//!
//! The module owns no I/O: sysfs reads, clock reads, helper subprocesses and
//! JSON publishing all happen in `main.rs`, which feeds the observed values in
//! through [`PolicyInputs`] and executes the returned [`PolicyAction`]s.
//!
//! Kept close to the Python flow on purpose (including the firmware-quirk
//! comments): the Python watcher stays installed as a fallback for one release.

/// `dgpu_gate.MODE_OPTIMUS`
pub const MODE_OPTIMUS: &str = "optimus";
/// `dgpu_gate.MODE_ECO`
pub const MODE_ECO: &str = "eco";
/// `dgpu_gate.MODE_AUTO`
pub const MODE_AUTO: &str = "auto";

/// `dgpu_gate._RETRY_BACKOFF_SEC`: wait before retrying a failed gate attempt.
const RETRY_BACKOFF_SEC: f64 = 15.0;
/// `_SUPPORT_CACHE_TTL_SEC`: how long a support probe result is trusted.
const SUPPORT_CACHE_TTL_SEC: f64 = 60.0;
/// Policy-state publishes are throttled while the policy is unchanged.
const POLICY_PUBLISH_THROTTLE_SEC: f64 = 10.0;
/// How long `want_off` must hold before the first automatic gate-off/prompt.
const WANT_OFF_DEBOUNCE_SEC: f64 = 12.0;
/// Minimum gap between confirmation-dialog re-launches.
const CONFIRM_RETRY_SEC: f64 = 2.0;

/// `dgpu_gate.TRANSITION_STALE_SEC`: a transition record is only trusted while
/// it keeps being refreshed. A record left behind by a killed process must not
/// cover every GigaMate window with a busy overlay forever.
pub const TRANSITION_STALE_SEC: f64 = 150.0;

/// Everything the policy needs for one tick, observed by `main.rs`.
pub struct PolicyInputs {
    pub mode: String,
    pub ac_online: bool,
    /// Rail currently off.
    pub gated: bool,
    /// A gate transition owns the hardware.
    pub transitioning: bool,
    pub confirm_open: bool,
    pub supported: bool,
    pub displays: Vec<String>,
    pub holders: Vec<String>,
    pub rstatus: Option<String>,
    /// Monotonic seconds.
    pub now: f64,
    pub boot_settle_remaining: f64,
    pub has_display_session: bool,
    pub last_attempt_rstatus: Option<String>,
    pub last_policy_publish: f64,
}

/// Edge-tracking state carried between ticks (Python `_watcher_state`).
#[derive(Default)]
pub struct PolicyState {
    pub last_mode: Option<String>,
    pub last_ac: Option<bool>,
    pub last_event_mtime: Option<f64>,
    pub last_attempt_at: f64,
    pub last_attempt_rstatus: Option<String>,
    pub last_policy_publish: f64,
    pub awaiting_confirm_at: f64,
    pub want_off_since: f64,
    pub boot_prompted: bool,
    pub supported_cache: Option<bool>,
    pub supported_checked_at: f64,
}

/// One side effect for `main.rs` to perform.
#[derive(Debug, Clone, PartialEq)]
pub enum PolicyAction {
    Publish {
        mode: String,
        pending_off: bool,
        last_reason: Option<String>,
        last_error: Option<String>,
    },
    GateOff {
        requested_by: String,
    },
    GateOn {
        requested_by: String,
    },
    SpawnConfirm {
        trigger: String,
        target_mode: String,
        prev_mode: String,
    },
    /// How long `main.rs` may sleep (2/5/30 ladder).
    SleepHint {
        seconds: f64,
    },
}

const WAIT_CONFIRM_MSG: &str =
    "Waiting for confirmation to power off dGPU on battery.";
fn publish(mode: &str, pending_off: bool) -> PolicyAction {
    PolicyAction::Publish {
        mode: mode.to_string(),
        pending_off,
        last_reason: None,
        last_error: None,
    }
}

fn publish_with(
    mode: &str,
    pending_off: bool,
    reason: &str,
    error: Option<&str>,
) -> PolicyAction {
    PolicyAction::Publish {
        mode: mode.to_string(),
        pending_off,
        last_reason: Some(reason.to_string()),
        last_error: error.map(str::to_string),
    }
}

/// Adaptive cadence ported from `dgpu_tune._watcher_sleep_interval`, extended
/// with the steady-Optimus idle rung: 2 s during transitions/confirm, 5 s while
/// gated or suspended, 30 s in a steady Optimus session, else 2 s.
fn sleep_hint(inputs: &PolicyInputs) -> f64 {
    if inputs.transitioning || inputs.confirm_open {
        return 2.0;
    }
    let idle = matches!(
        inputs.rstatus.as_deref(),
        None | Some("gated_off") | Some("suspended")
    );
    if inputs.gated || idle {
        return 5.0;
    }
    if inputs.mode == MODE_OPTIMUS {
        return 30.0;
    }
    2.0
}

fn done(mut actions: Vec<PolicyAction>, inputs: &PolicyInputs) -> Vec<PolicyAction> {
    actions.push(PolicyAction::SleepHint {
        seconds: sleep_hint(inputs),
    });
    actions
}

/// `_sync_policy_locked`: reconcile the rail with the configured mode.
fn sync_policy(
    mode: &str,
    inputs: &PolicyInputs,
    reason: &str,
    out: &mut Vec<PolicyAction>,
) {
    if mode == MODE_OPTIMUS {
        out.push(publish(mode, false));
        return;
    }
    // The watcher already gates on the support cache; a fresh false here (e.g.
    // the cache went stale between ticks) stays a silent no-op like Python.
    if !inputs.supported {
        // Python returns before publishing anything when the gate is
        // unsupported; drop whatever this tick queued.
        out.clear();
        return;
    }

    if mode == MODE_ECO && inputs.ac_online {
        // ECO is battery-only. On AC it silently falls back to Optimus; an
        // already-gated rail must be restored first.
        if inputs.gated {
            out.push(PolicyAction::GateOn {
                requested_by: reason.to_string(),
            });
        } else {
            out.push(publish(MODE_OPTIMUS, false));
        }
        return;
    }

    let want_off = match mode {
        MODE_ECO => true,
        MODE_AUTO => !inputs.ac_online,
        _ => false, // Optimus returned above.
    };
    if want_off && !inputs.gated {
        out.push(PolicyAction::GateOff {
            requested_by: reason.to_string(),
        });
    } else if !want_off && inputs.gated {
        out.push(PolicyAction::GateOn {
            requested_by: reason.to_string(),
        });
    } else {
        out.push(publish(mode, false));
    }
}

/// One policy tick. Mirrors `dgpu_gate.watcher_tick` minus the I/O.
pub fn decide(inputs: &PolicyInputs, state: &mut PolicyState) -> Vec<PolicyAction> {
    let mut out: Vec<PolicyAction> = Vec::new();
    let mode = inputs.mode.as_str();

    let prev_ac = state.last_ac;
    let mode_changed = state.last_mode.as_deref() != Some(mode);
    let ac_changed = prev_ac.is_some() && prev_ac != Some(inputs.ac_online);
    // The AC event file mtime is not part of the pure input set: an AC event
    // reaches the policy as the `ac_online` edge it announces.
    let ev_changed = false;

    state.last_mode = Some(inputs.mode.clone());
    state.last_ac = Some(inputs.ac_online);
    // `last_attempt_*` / `last_policy_publish` are also carried in the inputs so
    // a fresh process can seed the state from its persisted snapshot.
    if state.last_attempt_rstatus.is_none() {
        state.last_attempt_rstatus = inputs.last_attempt_rstatus.clone();
    }
    if state.last_policy_publish == 0.0 {
        state.last_policy_publish = inputs.last_policy_publish;
    }
    if ac_changed || mode_changed {
        state.boot_prompted = false;
    }

    let last_attempt_at = state.last_attempt_at;
    let last_policy_publish = state.last_policy_publish;
    let awaiting_confirm_at = state.awaiting_confirm_at;

    if mode == MODE_OPTIMUS {
        // Safe no-op: leave manual `gpu power off` and kernel runtime PM alone.
        if awaiting_confirm_at != 0.0 {
            state.awaiting_confirm_at = 0.0;
        }
        state.want_off_since = 0.0;
        state.boot_prompted = false;
        if mode_changed {
            out.push(publish(mode, false));
        }
        return done(out, inputs);
    }

    let currently_off = inputs.gated;

    let mut supported_cache = state.supported_cache;
    if supported_cache.is_none()
        || mode_changed
        || ac_changed
        || ev_changed
        || inputs.now < state.supported_checked_at
        || (inputs.now - state.supported_checked_at >= SUPPORT_CACHE_TTL_SEC)
    {
        supported_cache = Some(inputs.supported);
        state.supported_cache = supported_cache;
        state.supported_checked_at = inputs.now;
    }
    if !supported_cache.unwrap_or(false) {
        return done(out, inputs);
    }

    let want_off = !inputs.ac_online && (mode == MODE_ECO || mode == MODE_AUTO);

    if !want_off {
        if awaiting_confirm_at != 0.0 {
            state.awaiting_confirm_at = 0.0;
        }
        state.want_off_since = 0.0;
        state.boot_prompted = false;
        if (currently_off || mode == MODE_ECO)
            && (ac_changed
                || ev_changed
                || mode_changed
                || (inputs.now - last_attempt_at >= RETRY_BACKOFF_SEC))
        {
            state.last_attempt_at = inputs.now;
            sync_policy(mode, inputs, "watcher_restore", &mut out);
        } else if mode_changed || ac_changed || ev_changed {
            out.push(publish(mode, false));
        }
        return done(out, inputs);
    }

    // want_off == true
    if currently_off {
        if awaiting_confirm_at != 0.0 {
            state.awaiting_confirm_at = 0.0;
        }
        state.want_off_since = 0.0;
        state.boot_prompted = false;
        if mode_changed || ac_changed || ev_changed {
            out.push(publish(mode, false));
        }
        return done(out, inputs);
    }

    if state.want_off_since == 0.0 {
        state.want_off_since = inputs.now;
    }
    let want_off_since = state.want_off_since;
    let boot_prompted = state.boot_prompted;

    if inputs.confirm_open || inputs.transitioning {
        return done(out, inputs);
    }

    let ac_disconnected = (ac_changed && !inputs.ac_online)
        || (ev_changed && !inputs.ac_online && (prev_ac == Some(true) || awaiting_confirm_at == 0.0));

    if mode == MODE_AUTO && inputs.has_display_session {
        let retry_due =
            awaiting_confirm_at != 0.0 && (inputs.now - awaiting_confirm_at >= CONFIRM_RETRY_SEC);
        if (ac_disconnected
            && (awaiting_confirm_at == 0.0
                || inputs.now - awaiting_confirm_at >= CONFIRM_RETRY_SEC))
            || retry_due
        {
            out.push(PolicyAction::SpawnConfirm {
                trigger: "auto_ac_unplug".to_string(),
                target_mode: MODE_AUTO.to_string(),
                prev_mode: MODE_AUTO.to_string(),
            });
            state.awaiting_confirm_at = inputs.now;
            state.last_policy_publish = inputs.now;
            // The dialog is spawned by main.rs; this tick assumes it launched and
            // publishes the awaiting state. A failed spawn may be overwritten by
            // main.rs with `dialog_failed`.
            out.push(publish_with(mode, true, "awaiting_confirmation", Some(WAIT_CONFIRM_MSG)));
            return done(out, inputs);
        }
        if awaiting_confirm_at != 0.0 {
            return done(out, inputs);
        }
    }

    // Need to gate off: inspect runtime_status BEFORE asking main.rs to spawn the
    // helper, so the watcher never pkexecs on an active GPU tick.
    let rstatus = inputs.rstatus.as_deref();

    // Right after boot the nvidia-powerd <-> SBIOS Dynamic Boost handshake is
    // still settling; a rail cut in that window can wedge the GPU resume.
    // Defer the first automatic gate-off until the window passes.
    let settle = inputs.boot_settle_remaining;
    if settle > 0.0 {
        if mode_changed
            || ac_changed
            || ev_changed
            || (inputs.now - last_policy_publish >= POLICY_PUBLISH_THROTTLE_SEC)
        {
            state.last_policy_publish = inputs.now;
            out.push(publish_with(
                mode,
                true,
                "boot_settle",
                Some(&format!(
                    "Waiting {}s after boot for the NVIDIA power handshake to settle before gating off the dGPU.",
                    settle as i64 + 1
                )),
            ));
        }
        return done(out, inputs);
    }

    // A wedged GPU is detected in main.rs (vendor/powerd probes are I/O); it
    // stands down before calling decide, so this module sees no wedged state.

    let last_attempt_rstatus = state.last_attempt_rstatus.clone();
    let mut should_attempt = false;
    if inputs.displays.is_empty() && rstatus == Some("suspended") {
        // Python gates a suspended dGPU immediately; the 12 s debounce is
        // only for the "active" boot-prompt branch below.
        if mode_changed
            || ac_changed
            || ev_changed
            || last_attempt_rstatus.as_deref() != Some("suspended")
            || (inputs.now - last_attempt_at >= RETRY_BACKOFF_SEC)
        {
            should_attempt = true;
        }
    }

    if should_attempt {
        state.last_attempt_at = inputs.now;
        state.last_attempt_rstatus = inputs.rstatus.clone();
        state.last_policy_publish = inputs.now;
        sync_policy(mode, inputs, "watcher_gate_off", &mut out);
        return done(out, inputs);
    }

    if rstatus == Some("active")
        && inputs.displays.is_empty()
        && (inputs.now - want_off_since >= WANT_OFF_DEBOUNCE_SEC)
        && !boot_prompted
    {
        state.boot_prompted = true;
        state.last_attempt_at = inputs.now;
        if inputs.holders.is_empty() {
            out.push(PolicyAction::GateOff {
                requested_by: "watcher_boot".to_string(),
            });
            return done(out, inputs);
        }
        if inputs.has_display_session && awaiting_confirm_at == 0.0 {
            out.push(PolicyAction::SpawnConfirm {
                trigger: "boot_battery".to_string(),
                target_mode: mode.to_string(),
                prev_mode: mode.to_string(),
            });
            state.awaiting_confirm_at = inputs.now;
            state.last_policy_publish = inputs.now;
            out.push(publish_with(
                mode,
                true,
                "awaiting_confirmation",
                Some(WAIT_CONFIRM_MSG),
            ));
            return done(out, inputs);
        }
    }

    // If the GPU is already suspended with no displays attached, we are only
    // waiting out the retry backoff after a helper failure — preserve the real
    // error published by sync_policy() instead of overwriting it with
    // "Waiting for dGPU to suspend".
    if inputs.displays.is_empty() && rstatus == Some("suspended") {
        return done(out, inputs);
    }

    // Keep the policy UI state updated about why we are still waiting (throttled).
    if mode_changed
        || ac_changed
        || ev_changed
        || (inputs.now - last_policy_publish >= POLICY_PUBLISH_THROTTLE_SEC)
    {
        state.last_attempt_rstatus = inputs.rstatus.clone();
        state.last_policy_publish = inputs.now;
        let (reason, err) = if !inputs.displays.is_empty() {
            (
                "display_connected",
                format!(
                    "Cannot power off dGPU while display output is connected ({}).",
                    inputs.displays.join(", ")
                ),
            )
        } else {
            let holder_str = if inputs.holders.is_empty() {
                String::new()
            } else {
                format!(" (held by: {})", inputs.holders.join(", "))
            };
            (
                "gpu_active",
                format!("Waiting for dGPU to suspend{} before cutting power.", holder_str),
            )
        };
        out.push(publish_with(mode, true, reason, Some(&err)));
    }

    done(out, inputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(mode: &str) -> PolicyInputs {
        PolicyInputs {
            mode: mode.to_string(),
            ac_online: false,
            gated: false,
            transitioning: false,
            confirm_open: false,
            supported: true,
            displays: Vec::new(),
            holders: Vec::new(),
            rstatus: Some("active".to_string()),
            now: 100.0,
            boot_settle_remaining: 0.0,
            has_display_session: false,
            last_attempt_rstatus: None,
            last_policy_publish: 0.0,
        }
    }

    fn steady_state(mode: &str, ac_online: bool) -> PolicyState {
        PolicyState {
            last_mode: Some(mode.to_string()),
            last_ac: Some(ac_online),
            supported_cache: Some(true),
            supported_checked_at: 100.0,
            ..Default::default()
        }
    }

    fn without_sleep(actions: &[PolicyAction]) -> Vec<&PolicyAction> {
        actions
            .iter()
            .filter(|a| !matches!(a, PolicyAction::SleepHint { .. }))
            .collect()
    }

    fn sleep_seconds(actions: &[PolicyAction]) -> f64 {
        match actions.last() {
            Some(PolicyAction::SleepHint { seconds }) => *seconds,
            _ => panic!("missing SleepHint"),
        }
    }

    #[test]
    fn optimus_is_a_noop() {
        let i = inputs(MODE_OPTIMUS);
        let mut st = steady_state(MODE_OPTIMUS, true);
        let actions = decide(&i, &mut st);
        assert!(without_sleep(&actions).is_empty());
        assert_eq!(sleep_seconds(&actions), 30.0);
    }

    #[test]
    fn unsupported_stays_silent() {
        let mut i = inputs(MODE_ECO);
        i.supported = false;
        let mut st = steady_state(MODE_ECO, false);
        st.supported_cache = None; // force the fresh support probe
        let actions = decide(&i, &mut st);
        assert!(without_sleep(&actions).is_empty());
    }

    #[test]
    fn auto_battery_display_spawns_with_two_second_retry() {
        let mut i = inputs(MODE_AUTO);
        i.has_display_session = true;
        i.displays = vec!["HDMI-A-1".to_string()];
        let mut st = steady_state(MODE_AUTO, true);

        let first = decide(&i, &mut st);
        assert!(matches!(
            first[0],
            PolicyAction::SpawnConfirm { ref trigger, .. } if trigger == "auto_ac_unplug"
        ));
        assert!(first.iter().any(|a| matches!(
            a,
            PolicyAction::Publish { pending_off: true, ref last_reason, .. }
                if last_reason.as_deref() == Some("awaiting_confirmation")
        )));

        i.now = 101.0;
        let second = decide(&i, &mut st);
        assert!(!second
            .iter()
            .any(|a| matches!(a, PolicyAction::SpawnConfirm { .. })));

        i.now = 102.5;
        let third = decide(&i, &mut st);
        assert!(matches!(
            third[0],
            PolicyAction::SpawnConfirm { ref trigger, .. } if trigger == "auto_ac_unplug"
        ));
    }

    #[test]
    fn auto_battery_headless_suspended_gates_immediately() {
        // Python gates a suspended dGPU as soon as it sees it (no 12 s
        // debounce); the debounce only guards the "active" boot prompt.
        let mut i = inputs(MODE_AUTO);
        i.rstatus = Some("suspended".to_string());
        let mut st = steady_state(MODE_AUTO, false);

        let first = decide(&i, &mut st);
        assert!(first.iter().any(|a| matches!(
            a,
            PolicyAction::GateOff { ref requested_by } if requested_by == "watcher_gate_off"
        )));
        assert_eq!(sleep_seconds(&first), 5.0);
    }

    #[test]
    fn gated_on_ac_restores_the_rail() {
        let mut i = inputs(MODE_AUTO);
        i.ac_online = true;
        i.gated = true;
        let mut st = steady_state(MODE_AUTO, true);
        let actions = decide(&i, &mut st);
        assert!(actions.iter().any(|a| matches!(
            a,
            PolicyAction::GateOn { ref requested_by } if requested_by == "watcher_restore"
        )));
        assert_eq!(sleep_seconds(&actions), 5.0);
    }

    #[test]
    fn boot_settle_publishes_pending_off() {
        let mut i = inputs(MODE_AUTO);
        i.boot_settle_remaining = 20.0;
        let mut st = steady_state(MODE_AUTO, false);
        let actions = decide(&i, &mut st);
        assert!(actions.iter().any(|a| matches!(
            a,
            PolicyAction::Publish { pending_off: true, ref last_reason, ref last_error, .. }
                if last_reason.as_deref() == Some("boot_settle")
                    && last_error.as_deref().unwrap_or("").contains("21s")
        )));
        assert_eq!(st.last_policy_publish, 100.0);
    }

    #[test]
    fn suspended_attempt_waits_out_retry_backoff() {
        let mut i = inputs(MODE_AUTO);
        i.rstatus = Some("suspended".to_string());
        let mut st = steady_state(MODE_AUTO, false);
        st.want_off_since = 50.0;
        st.last_attempt_at = 100.0;
        st.last_attempt_rstatus = Some("suspended".to_string());

        i.now = 110.0;
        let backoff = decide(&i, &mut st);
        assert!(!backoff
            .iter()
            .any(|a| matches!(a, PolicyAction::GateOff { .. })));

        i.now = 116.0;
        let retried = decide(&i, &mut st);
        assert!(retried.iter().any(|a| matches!(
            a,
            PolicyAction::GateOff { ref requested_by } if requested_by == "watcher_gate_off"
        )));
    }

    #[test]
    fn sleep_ladder_values() {
        let mut i = inputs(MODE_ECO);

        i.transitioning = true;
        assert_eq!(sleep_hint(&i), 2.0);

        i.transitioning = false;
        i.confirm_open = true;
        assert_eq!(sleep_hint(&i), 2.0);

        i.confirm_open = false;
        i.gated = true;
        assert_eq!(sleep_hint(&i), 5.0);

        i.gated = false;
        i.rstatus = Some("suspended".to_string());
        assert_eq!(sleep_hint(&i), 5.0);

        i.rstatus = Some("active".to_string());
        i.mode = MODE_OPTIMUS.to_string();
        assert_eq!(sleep_hint(&i), 30.0);

        i.mode = MODE_ECO.to_string();
        assert_eq!(sleep_hint(&i), 2.0);
    }
}
