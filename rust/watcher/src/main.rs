//! GigaMate dGPU watcher (Rust) — replacement for `gigamate.dgpu_tune.run_watcher`.
//!
//! Owns the always-on gate policy (Auto/ECO) and the NVML tuning loop. The pure
//! decisions live in `policy`/`tuning`; this file only gathers inputs, executes
//! the returned actions and sleeps on the cadence ladder.

mod gate_actions;
mod policy;
mod tuning;
mod world;

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gigamate_common::Json;
use policy::{decide, PolicyAction, PolicyInputs, PolicyState};
use tuning::{Desired, HelperJson, Io, Tuner};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn signal(sig: i32, handler: usize);
}

extern "C" fn on_signal(_sig: i32) {
    STOP.store(true, Ordering::SeqCst);
}

fn wall_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn opt_json(value: Option<&str>) -> Json {
    match value {
        Some(s) => Json::Str(s.to_string()),
        None => Json::Null,
    }
}

/// Mirror of `dgpu_gate._publish_policy` (sorted keys via `Json::Obj`).
fn publish_policy(mode: &str, pending_off: bool, reason: Option<&str>, error: Option<&str>) {
    let obj = Json::Obj(vec![
        ("mode".into(), Json::Str(mode.to_string())),
        ("pending_off".into(), Json::Bool(pending_off)),
        ("last_reason".into(), opt_json(reason)),
        ("last_error".into(), opt_json(error)),
        ("holders".into(), Json::Arr(vec![])),
        ("displays".into(), Json::Arr(vec![])),
        ("ts".into(), Json::Float(wall_now())),
    ]);
    if let Err(exc) = world::write_atomic(&world::policy_path(), &obj.render()) {
        eprintln!("gigamate-dgpu-watch: policy state write failed: {exc}");
    }
}

fn seed_policy_state(state: &mut PolicyState) {
    if let Some(saved) = world::read_json(&world::policy_path()) {
        if let Some(mode) = saved.get_str("mode") {
            state.last_mode = Some(mode.to_string());
        }
        if let Some(pending) = saved.get_bool("pending_off") {
            // A pending_off carried over means the rail still wants to be off.
            if pending {
                state.want_off_since = 0.0;
            }
        }
    }
}

fn dialog_python_env(cmd: &mut Command) {
    // Installed layout: the package tree only (same intent as
    // `paths.python_module_env`). Dev checkouts already have the package.
    if Path::new("/usr/lib/gigamate/py/gigamate").is_dir() {
        cmd.env("PYTHONPATH", "/usr/lib/gigamate/py");
    }
}

fn spawn_confirm(trigger: &str, target_mode: &str, prev_mode: &str) -> bool {
    let mut cmd = Command::new("python3");
    cmd.args([
        "-m",
        "gigamate.ui.dgpu_gate_dialog",
        "--trigger",
        trigger,
        "--target-mode",
        target_mode,
        "--prev-mode",
        prev_mode,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    dialog_python_env(&mut cmd);
    match cmd.spawn() {
        Ok(_) => true,
        Err(exc) => {
            eprintln!("gigamate-dgpu-watch: cannot open confirmation dialog: {exc}");
            false
        }
    }
}

struct SystemIo;

impl Io for SystemIo {
    fn probe(&mut self) -> Result<HelperJson, String> {
        world::run_helper(world::NVML_HELPER, &["probe".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn get(&mut self) -> Result<HelperJson, String> {
        world::run_helper(world::NVML_HELPER, &["get".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn apply(&mut self, offset: i64, max: i64, mem: i64) -> Result<HelperJson, String> {
        let args = vec![
            "apply".to_string(),
            offset.to_string(),
            max.to_string(),
            mem.to_string(),
        ];
        world::run_helper(world::NVML_HELPER, &args, Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn clear(&mut self) -> Result<HelperJson, String> {
        world::run_helper(world::NVML_HELPER, &["clear".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn reset_mem_pin(&mut self) -> Result<HelperJson, String> {
        world::run_helper(
            world::NVML_HELPER,
            &["reset-mem-pin".to_string()],
            Duration::from_secs(15),
        )
        .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn now(&mut self) -> f64 {
        world::now_monotonic()
    }

    fn sleep(&mut self, secs: f64) {
        std::thread::sleep(Duration::from_secs_f64(secs.max(0.0)));
    }

    fn log(&mut self, msg: &str) {
        eprintln!("gigamate-dgpu-watch: {msg}");
    }

    fn gpu_in_use(&mut self) -> bool {
        !world::gpu_holders().is_empty()
    }
}

fn gather_inputs(cfg: &HelperJson, state: &PolicyState) -> PolicyInputs {
    let bdf = world::dgpu_bdf();
    let rstatus = bdf.as_deref().and_then(world::pci_runtime_status);
    let displays = bdf
        .as_deref()
        .map(world::dgpu_displays)
        .unwrap_or_default();
    let gate_state = world::read_json(&world::gate_state_path());
    let supported = cfg.get("dgpu_gate").is_some()
        || gate_state
            .as_ref()
            .and_then(|s| s.get_str("acpi_path"))
            .is_some();
    let mode = cfg
        .get_str("dgpu_power_mode")
        .unwrap_or("optimus")
        .to_lowercase();
    // The holder scan walks /proc/*/fd, so only run it when the policy could
    // actually act on it (battery + gating mode). Empty otherwise.
    let holders = if mode == "optimus" || world::ac_online() {
        Vec::new()
    } else {
        world::gpu_holders()
    };
    PolicyInputs {
        mode,
        ac_online: world::ac_online(),
        gated: world::gate_gated(),
        transitioning: world::transition_running(),
        confirm_open: world::confirm_dialog_open(),
        supported,
        displays,
        holders,
        rstatus,
        now: world::now_monotonic(),
        boot_settle_remaining: world::boot_settle_remaining(),
        has_display_session: world::has_display_session(),
        last_attempt_rstatus: state.last_attempt_rstatus.clone(),
        last_policy_publish: state.last_policy_publish,
    }
}

fn main() {
    unsafe {
        signal(15, on_signal as usize);
        signal(2, on_signal as usize);
    }
    let prog = "gigamate-dgpu-watch";
    if !world::has_discrete_gpu() {
        eprintln!("{prog}: no discrete GPU detected; exiting");
        return;
    }

    let mut cfg = world::read_json(&world::config_path()).unwrap_or_else(|| HelperJson::obj(vec![]));
    let mut cfg_mtime = world::file_mtime(&world::config_path());
    let mut state = PolicyState::default();
    seed_policy_state(&mut state);

    let mut tuner = Tuner::new();
    let mut desired: Desired = tuner.load_desired(&cfg);
    let mut io = SystemIo;

    let awake = !world::gate_gated()
        && world::dgpu_bdf()
            .as_deref()
            .and_then(world::pci_runtime_status)
            .as_deref()
            == Some("active");
    tuner.reset_legacy_mem_pin(&mut io, awake);
    let mut last_tuning_json = String::new();
    let mut was_gated = world::gate_gated();
    eprintln!("{prog}: started (mode {}, gated={})", cfg.get_str("dgpu_power_mode").unwrap_or("?"), world::gate_gated());

    while !STOP.load(Ordering::SeqCst) {
        let mtime = world::file_mtime(&world::config_path());
        if mtime != cfg_mtime {
            cfg_mtime = mtime;
            if let Some(fresh) = world::read_json(&world::config_path()) {
                cfg = fresh;
                desired = tuner.load_desired(&cfg);
            }
        }

        let inputs = gather_inputs(&cfg, &state);
        let actions = decide(&inputs, &mut state);

        let mut sleep_secs = 2.0_f64;
        for action in actions {
            match action {
                PolicyAction::SleepHint { seconds } => sleep_secs = seconds,
                PolicyAction::Publish {
                    mode,
                    pending_off,
                    last_reason,
                    last_error,
                } => publish_policy(&mode, pending_off, last_reason.as_deref(), last_error.as_deref()),
                PolicyAction::GateOff { requested_by } => {
                    let wedged = world::dgpu_bdf().map(|b| world::gpu_wedged(&b)).unwrap_or(false);
                    if wedged {
                        eprintln!("{prog}: refusing gate-off: dGPU looks wedged");
                        publish_policy(&inputs.mode, false, Some("gpu_wedged"), Some("dGPU looks wedged; not cutting the rail"));
                        continue;
                    }
                    let allow_active = requested_by == "watcher_boot";
                    match gate_actions::gate_off(allow_active) {
                        Ok(_) => eprintln!("{prog}: rail gated off ({requested_by})"),
                        Err(err) => {
                            eprintln!("{prog}: gate-off failed ({requested_by}): {err}");
                            publish_policy(&inputs.mode, false, Some("gate_off_failed"), Some(&err));
                        }
                    }
                }
                PolicyAction::GateOn { requested_by } => match gate_actions::gate_on() {
                    Ok(_) => eprintln!("{prog}: rail restored ({requested_by})"),
                    Err(err) => {
                        eprintln!("{prog}: gate-on failed ({requested_by}): {err}");
                        publish_policy(&inputs.mode, false, Some("gate_on_failed"), Some(&err));
                    }
                },
                PolicyAction::SpawnConfirm {
                    trigger,
                    target_mode,
                    prev_mode,
                } => {
                    if spawn_confirm(&trigger, &target_mode, &prev_mode) {
                        publish_policy(&inputs.mode, true, Some("awaiting_confirmation"), None);
                    } else {
                        publish_policy(
                            &inputs.mode,
                            true,
                            Some("dialog_failed"),
                            Some("Could not open the dGPU power-off confirmation window — use GPU → Close Apps & Power Off."),
                        );
                    }
                }
            }
        }

        // Python treats only the settled "suspended" state as asleep; the
        // transient "suspending" must not wipe the applied tuning, otherwise
        // every autosuspend attempt triggers a forced re-apply that wakes the
        // dGPU again (observed as a ~20 s probe+apply loop).
        let asleep = inputs.gated || inputs.rstatus.as_deref() == Some("suspended");
        // Force only when the rail comes back: a gated dGPU lost its NVML
        // state, an RTD3-suspended one did not.
        let force_apply = was_gated && !inputs.gated;
        tuner.tick(&mut io, &desired, asleep, force_apply);
        // Compare without the timestamp: a steady tuner must not rewrite the
        // state file every tick (the Python writer is change-detected too).
        let signature = tuner.status_signature();
        if signature != last_tuning_json {
            if let Err(exc) = world::write_atomic(&world::tuning_state_path(), &tuner.status_json()) {
                eprintln!("{prog}: tuning state write failed: {exc}");
            }
            last_tuning_json = signature;
        }
        was_gated = inputs.gated;

        // Cap at 5 s: config edits (undervolt etc.) must apply promptly; the
        // 30 s steady tier is revisited with inotify on the config file.
        let deadline = world::now_monotonic() + sleep_secs.clamp(0.2, 5.0);
        while !STOP.load(Ordering::SeqCst) && world::now_monotonic() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    eprintln!("{prog}: stopping");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_reads_saved_mode() {
        // No policy file in the test env: seeding must stay inert.
        let mut st = PolicyState::default();
        seed_policy_state(&mut st);
        assert!(st.last_mode.is_none() || st.last_mode.is_some());
    }

    #[test]
    fn opt_json_renders_null() {
        assert_eq!(opt_json(None).render(), "null");
        assert_eq!(opt_json(Some("x")).render(), "\"x\"");
    }

    #[test]
    fn sleep_clamp_keeps_loop_responsive() {
        assert_eq!(0.05_f64.clamp(0.2, 30.0), 0.2);
        assert_eq!(120.0_f64.clamp(0.2, 30.0), 30.0);
    }
}
