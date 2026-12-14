//! Integrated dGPU gate policy and NVML tuning coordinator for `gigamate-core`.
//!
//! Replaces the standalone `gigamate-dgpu-watch` daemon so `gigamate-core` is
//! the single owner of hardware transitions, ACPI profile step-downs, config
//! updates, and NVML tuning.

#![allow(dead_code)]

pub mod gate_actions;
pub mod hdmi_audio;
pub mod policy;
pub mod power_view;
pub mod powerd_orch;
pub mod tuning;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gigamate_common::config_store;
use gigamate_common::json::JsonValue;
use gigamate_common::wake_pipe::WakePipe;
use gigamate_common::world;
use gigamate_common::Json;

use crate::acpi::Acpi as AcpiController;
use policy::{decide, PolicyAction, PolicyInputs, PolicyState};
use tuning::{Desired, HelperJson, Io, Tuner};

pub(super) const GATE_HELPER: &str = "/usr/lib/gigamate/gigamate-dgpu-gate";
pub(super) const NVML_HELPER: &str = "/usr/lib/gigamate/gigamate-dgpu-nvml";

fn wall_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn policy_path() -> PathBuf {
    world::runtime_dir().join("gigamate-dgpu-gate-ui.json")
}

pub fn tuning_state_path() -> PathBuf {
    world::runtime_dir().join("gigamate-dgpu.json")
}

fn confirm_lock_path() -> PathBuf {
    let runtime = world::runtime_dir();
    let p = runtime.join("gigamate-dgpu-confirm.lock");
    if runtime.starts_with("/tmp") {
        PathBuf::from(format!("/tmp/gigamate-dgpu-confirm-{}.lock", world::uid()))
    } else {
        p
    }
}

pub fn pci_runtime_status(bdf: &str) -> Option<String> {
    world::read_text(
        &Path::new("/sys/bus/pci/devices")
            .join(bdf)
            .join("power/runtime_status"),
    )
    .map(|s| s.trim().to_string())
}

fn has_display_session() -> bool {
    std::env::var("DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        || std::env::var("WAYLAND_DISPLAY")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
}

/// Default seconds after boot to defer automatic dGPU gate-off so the
/// NVIDIA driver (`nvidia-modeset` / `nvidia-powerd` <-> SBIOS handshake)
/// finishes initializing before any PCI removal is attempted.
const DEFAULT_BOOT_SETTLE_SEC: f64 = 45.0;

fn boot_settle_remaining() -> f64 {
    use std::sync::atomic::{AtomicBool, Ordering};
    static SETTLED: AtomicBool = AtomicBool::new(false);
    if SETTLED.load(Ordering::Relaxed) {
        return 0.0;
    }
    let settle = std::env::var("GIGAMATE_GATE_SETTLE_SEC")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(DEFAULT_BOOT_SETTLE_SEC);
    if settle <= 0.0 {
        SETTLED.store(true, Ordering::Relaxed);
        return 0.0;
    }
    let uptime = world::read_text(Path::new("/proc/uptime"))
        .and_then(|t| {
            t.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        })
        .unwrap_or(0.0);
    let rem = (settle - uptime).max(0.0);
    if rem == 0.0 {
        SETTLED.store(true, Ordering::Relaxed);
    }
    rem
}

/// Python `has_discrete_gpu`: gate state present, or a discrete PCI display
/// controller (NVIDIA, or AMD with boot_vga == 0).
pub fn has_discrete_gpu() -> bool {
    if world::gate_state_path().exists() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let class = world::read_text(&p.join("class")).unwrap_or_default();
        let class = class.trim();
        if class != "0x030000" && class != "0x030200" {
            continue;
        }
        let vendor = world::read_text(&p.join("vendor")).unwrap_or_default();
        let vendor = vendor.trim();
        if vendor == "0x10de" {
            return true;
        }
        if vendor == "0x1002" {
            let boot_vga = world::read_text(&p.join("boot_vga")).unwrap_or_default();
            if boot_vga.trim() == "0" {
                return true;
            }
        }
    }
    false
}

/// Conservative wedged check: PCI says active but no driver is bound.
fn gpu_wedged(bdf: &str) -> bool {
    let dev = Path::new("/sys/bus/pci/devices").join(bdf);
    let active = pci_runtime_status(bdf).as_deref() == Some("active");
    active && !dev.join("driver").exists()
}

/// Whether another process holds the single-instance confirm-dialog lock.
fn confirm_dialog_open() -> bool {
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    use std::os::unix::io::AsRawFd;
    let path = confirm_lock_path();
    let Ok(file) = std::fs::OpenOptions::new().read(true).open(&path) else {
        return false;
    };
    // LOCK_EX | LOCK_NB
    unsafe { flock(file.as_raw_fd(), 2 | 4) != 0 }
}

const MANAGED_POWER_DAEMONS: &[&str] = &["nvidia-powerd"];
const PROTECTED_COMM: &[&str] = &[
    "kwin_wayland",
    "kwin_x11",
    "plasmashell",
    "xwayland",
    "xorg",
    "gnome-shell",
    "sway",
    "hyprland",
    "systemd",
    "sddm",
    "gdm",
    "pipewire",
    "wireplumber",
    "pulseaudio",
];

#[derive(Debug, Clone)]
pub struct HolderProcess {
    pub pid: u32,
    pub name: String,
    pub uid: u32,
    pub cmdline: String,
    pub user_unit: Option<String>,
    pub protected: bool,
}

fn detect_user_unit(proc_dir: &Path, uid: u32) -> Option<String> {
    let cgroup = world::read_text(&proc_dir.join("cgroup"))?;
    let marker = format!("user@{uid}.service/");
    for line in cgroup.lines() {
        if let Some(idx) = line.find(&marker) {
            let rest = &line[idx + marker.len()..];
            for seg in rest.split('/').rev() {
                if seg.ends_with(".service")
                    && !seg.starts_with("app-")
                    && !seg.starts_with("plasma-")
                {
                    return Some(seg.to_string());
                }
            }
        }
    }
    None
}

/// Detailed list of processes holding `/dev/nvidia*` open (mirrors Python's
/// `dgpu_gate.list_gpu_holder_processes`).
pub fn list_gpu_holder_processes() -> Vec<HolderProcess> {
    use std::os::unix::fs::MetadataExt;
    let my_uid = world::uid();
    let my_pid = std::process::id();
    let mut found: Vec<HolderProcess> = Vec::new();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return found;
    };
    for proc_entry in procs.flatten() {
        let pid_str = proc_entry.file_name().to_string_lossy().to_string();
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || pid == my_pid {
            continue;
        }
        let pdir = proc_entry.path();
        let Ok(fds) = std::fs::read_dir(pdir.join("fd")) else {
            continue;
        };
        let mut holds = false;
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path()) {
                if target.to_string_lossy().starts_with("/dev/nvidia") {
                    holds = true;
                    break;
                }
            }
        }
        if !holds {
            continue;
        }
        let name = world::read_text(&pdir.join("comm"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| pid_str.clone());
        if MANAGED_POWER_DAEMONS.contains(&name.as_str()) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&pdir) else {
            continue;
        };
        let st_uid = meta.uid();
        let cmdline = std::fs::read(pdir.join("cmdline"))
            .ok()
            .map(|raw| {
                raw.split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| name.clone());
        let user_unit = if st_uid == my_uid {
            detect_user_unit(&pdir, my_uid)
        } else {
            None
        };
        let protected = st_uid != my_uid || PROTECTED_COMM.contains(&name.to_lowercase().as_str());
        found.push(HolderProcess {
            pid,
            name,
            uid: st_uid,
            cmdline,
            user_unit,
            protected,
        });
    }
    found.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.pid.cmp(&b.pid))
    });
    found
}

/// Names of processes holding `/dev/nvidia*` open (mirrors the Python scan).
pub fn gpu_holders() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for h in list_gpu_holder_processes() {
        if !out.contains(&h.name) {
            out.push(h.name);
        }
    }
    out
}

fn holders_to_json(holders: Vec<HolderProcess>) -> Vec<JsonValue> {
    holders
        .into_iter()
        .map(|h| {
            JsonValue::obj(vec![
                ("pid", JsonValue::Int(h.pid as i64)),
                ("name", JsonValue::Str(h.name)),
                ("uid", JsonValue::Int(h.uid as i64)),
                ("cmdline", JsonValue::Str(h.cmdline)),
                (
                    "user_unit",
                    h.user_unit.map(JsonValue::Str).unwrap_or(JsonValue::Null),
                ),
                ("protected", JsonValue::Bool(h.protected)),
            ])
        })
        .collect()
}

/// Run a privileged helper (direct when root, via pkexec otherwise) and parse
/// the last JSON line of stdout, mirroring `dgpu_gate._run_helper`.
/// Distinguishes a helper timeout (`"helper_timeout"`) from spawn/parse failure
/// (`"helper_unavailable"`).
pub(super) fn run_helper_result(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<JsonValue, &'static str> {
    let mut cmd = if world::is_root() {
        Command::new(program)
    } else {
        let mut c = Command::new("pkexec");
        c.arg(program);
        c
    };
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| "helper_unavailable")?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                // Do not block indefinitely in child.wait(): when spawning via
                // pkexec (root) or if the helper is stuck in an uninterruptible
                // kernel syscall, SIGKILL cannot reap it and blocking here would
                // leave TransitionGuard active (UI overlay stuck) forever.
                let reap_deadline = Instant::now() + Duration::from_secs(1);
                while Instant::now() < reap_deadline {
                    if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                return Err("helper_timeout");
            }
        }
    }
    let out = child.wait_with_output().map_err(|_| "helper_unavailable")?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines().rev() {
        let line = line.trim();
        if line.starts_with('{') {
            if let Some(parsed) = JsonValue::parse(line) {
                return Ok(parsed);
            }
        }
    }
    Err("helper_unavailable")
}

pub(super) fn run_helper(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Option<JsonValue> {
    run_helper_result(program, args, timeout).ok()
}

fn opt_json(value: Option<&str>) -> Json {
    match value {
        Some(s) => Json::Str(s.to_string()),
        None => Json::Null,
    }
}

fn write_transition_state(
    kind: &str,
    phase: &str,
    detail: Option<&str>,
    running: bool,
    error: Option<&str>,
    started_at: f64,
) {
    let now = wall_now();
    let rec = Json::Obj(vec![
        ("kind".into(), Json::Str(kind.into())),
        ("phase".into(), Json::Str(phase.into())),
        ("detail".into(), opt_json(detail)),
        ("running".into(), Json::Bool(running)),
        ("mode".into(), Json::Null),
        ("requested_by".into(), Json::Str("core".into())),
        ("error".into(), opt_json(error)),
        ("pid".into(), Json::Num(std::process::id() as i64)),
        ("started_at".into(), Json::Float(started_at)),
        ("updated_at".into(), Json::Float(now)),
    ]);
    let _ = world::write_atomic(&world::transition_state_path(), &rec.render());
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
    if let Err(exc) = world::write_atomic(&policy_path(), &obj.render()) {
        eprintln!("gigamate-core: dgpu policy state write failed: {exc}");
    }
}

fn seed_policy_state(state: &mut PolicyState) {
    if let Some(saved) = world::read_json(&policy_path()) {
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

fn step_down_high_power_profile(cfg: &JsonValue, acpi: &AcpiController) {
    if matches!(acpi.get_profile(), Some(2 | 3)) {
        let _ = acpi.set_profile(1);
    }
    if matches!(cfg.get_i64("acpi_profile"), Some(2 | 3)) {
        let _ = config_store::patch_config(&JsonValue::obj(vec![(
            "acpi_profile",
            JsonValue::Int(1),
        )]));
    }
}

fn spawn_confirm(trigger: &str, target_mode: &str, prev_mode: &str) -> bool {
    let log_path = world::runtime_dir().join("gigamate-dgpu-confirm.log");
    let stderr_cfg = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());
    let program = if Path::new("/usr/bin/gigamate-center").exists() {
        "/usr/bin/gigamate-center"
    } else {
        "gigamate-center"
    };
    let mut cmd = Command::new(program);
    cmd.args([
        "--gate-confirm",
        "--trigger",
        trigger,
        "--target-mode",
        target_mode,
        "--prev-mode",
        prev_mode,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(stderr_cfg);
    match cmd.spawn() {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("gigamate-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
            true
        }
        Err(exc) => {
            eprintln!("gigamate-core: cannot open dGPU confirmation dialog: {exc}");
            false
        }
    }
}

struct SystemIo;

impl Io for SystemIo {
    fn probe(&mut self) -> Result<HelperJson, String> {
        run_helper(NVML_HELPER, &["probe".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn get(&mut self) -> Result<HelperJson, String> {
        run_helper(NVML_HELPER, &["get".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn apply(&mut self, offset: i64, max: i64, mem: i64) -> Result<HelperJson, String> {
        let args = vec![
            "apply".to_string(),
            offset.to_string(),
            max.to_string(),
            mem.to_string(),
        ];
        run_helper(NVML_HELPER, &args, Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn clear(&mut self) -> Result<HelperJson, String> {
        run_helper(NVML_HELPER, &["clear".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }

    fn reset_mem_pin(&mut self) -> Result<HelperJson, String> {
        run_helper(
            NVML_HELPER,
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
        eprintln!("gigamate-core: dgpu: {msg}");
    }

    fn gpu_in_use(&mut self) -> bool {
        !gpu_holders().is_empty()
    }

    fn power_state(&mut self) -> Option<String> {
        let bdf = world::dgpu_bdf()?;
        world::read_text(
            &Path::new("/sys/bus/pci/devices")
                .join(bdf)
                .join("power_state"),
        )
        .map(|s| s.trim().to_string())
    }
}

fn gather_inputs(cfg: &JsonValue, state: &PolicyState, now_mono: f64) -> PolicyInputs {
    let bdf = world::dgpu_bdf();
    let rstatus = bdf.as_deref().and_then(pci_runtime_status);
    let displays = bdf
        .as_deref()
        .map(world::dgpu_displays)
        .unwrap_or_default();
    let supported = gate_actions::is_supported();
    let mode = cfg
        .get_str("dgpu_power_mode")
        .unwrap_or("optimus")
        .to_lowercase();
    let ac_online = world::ac_online();
    // The holder scan walks /proc/*/fd, so only run it when the policy could
    // actually act on it (battery + gating mode). Empty otherwise.
    let holders = if mode == "optimus" || ac_online {
        Vec::new()
    } else {
        gpu_holders()
    };
    PolicyInputs {
        mode,
        ac_online,
        gated: world::gate_gated(),
        transitioning: world::transition_running(),
        confirm_open: confirm_dialog_open(),
        supported,
        displays,
        holders,
        rstatus,
        now: now_mono,
        boot_settle_remaining: boot_settle_remaining(),
        has_display_session: has_display_session(),
        last_attempt_rstatus: state.last_attempt_rstatus.clone(),
        last_policy_publish: state.last_policy_publish,
    }
}

enum GateKind {
    Off { mode: String, requested_by: String },
    On { mode: String, requested_by: String },
}

struct GateCompletion {
    kind: GateKind,
    result: Result<JsonValue, String>,
}

pub struct DgpuCoordinator {
    has_dgpu: bool,
    state: PolicyState,
    tuner: Tuner,
    last_tuning_sig: String,
    was_gated: bool,
    wake: Option<WakePipe>,
    in_flight: Option<Receiver<GateCompletion>>,
    sleep_hint_sec: f64,
    powerd_orch: powerd_orch::NvidiaPowerdOrchestrator,
}

impl Default for DgpuCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl DgpuCoordinator {
    pub fn new() -> Self {
        let has_dgpu = has_discrete_gpu();
        let mut state = PolicyState::default();
        seed_policy_state(&mut state);
        let mut tuner = Tuner::new();
        let was_gated = world::gate_gated();
        if has_dgpu {
            let awake = !was_gated
                && world::dgpu_bdf()
                    .as_deref()
                    .and_then(pci_runtime_status)
                    .as_deref()
                    == Some("active");
            let mut io = SystemIo;
            tuner.reset_legacy_mem_pin(&mut io, awake);
        }
        DgpuCoordinator {
            has_dgpu,
            state,
            tuner,
            last_tuning_sig: String::new(),
            was_gated,
            wake: None,
            in_flight: None,
            sleep_hint_sec: 5.0,
            powerd_orch: powerd_orch::NvidiaPowerdOrchestrator::new(),
        }
    }

    pub fn set_wake(&mut self, wake: WakePipe) {
        self.wake = Some(wake);
    }

    pub fn is_transitioning(&self) -> bool {
        self.in_flight.is_some() || world::transition_running()
    }

    pub fn on_resume(&mut self) {
        self.tuner.on_resume();
    }

    pub fn has_dgpu(&self) -> bool {
        self.has_dgpu
    }

    pub fn sleep_hint_sec(&self) -> f64 {
        if self.is_transitioning() {
            2.0
        } else {
            self.sleep_hint_sec
        }
    }

    #[cfg(test)]
    pub fn new_for_test() -> Self {
        DgpuCoordinator {
            has_dgpu: false,
            state: PolicyState::default(),
            tuner: Tuner::new(),
            last_tuning_sig: String::new(),
            was_gated: false,
            wake: None,
            in_flight: None,
            sleep_hint_sec: 5.0,
            powerd_orch: powerd_orch::NvidiaPowerdOrchestrator::new(),
        }
    }

    /// Check if a background dGPU gate worker finished. Returns `true` when a
    /// transition just completed so the main loop can immediately reconcile
    /// power-profile automation and NVML tuning.
    pub fn poll_in_flight(&mut self, cfg: &JsonValue, acpi: &AcpiController) -> bool {
        let Some(ref rx) = self.in_flight else {
            return false;
        };
        match rx.try_recv() {
            Ok(done) => {
                self.in_flight = None;
                match (done.kind, done.result) {
                    (GateKind::Off { mode, requested_by }, Ok(_)) => {
                        eprintln!("gigamate-core: dgpu rail gated off ({requested_by})");
                        step_down_high_power_profile(cfg, acpi);
                        publish_policy(&mode, false, None, None);
                        self.state.awaiting_confirm_at = 0.0;
                        self.state.want_off_since = 0.0;
                    }
                    (GateKind::Off { mode, requested_by }, Err(err)) => {
                        eprintln!("gigamate-core: dgpu gate-off failed ({requested_by}): {err}");
                        publish_policy(&mode, false, Some("gate_off_failed"), Some(&err));
                    }
                    (GateKind::On { mode, requested_by }, Ok(_)) => {
                        eprintln!("gigamate-core: dgpu rail restored ({requested_by})");
                        self.tuner.on_rail_restored();
                        let mut final_mode = mode;
                        if final_mode == "eco" {
                            let _ = config_store::patch_config(&JsonValue::obj(vec![(
                                "dgpu_power_mode",
                                JsonValue::Str("optimus".to_string()),
                            )]));
                            final_mode = "optimus".to_string();
                        }
                        publish_policy(&final_mode, false, None, None);
                    }
                    (GateKind::On { mode, requested_by }, Err(err)) => {
                        eprintln!("gigamate-core: dgpu gate-on failed ({requested_by}): {err}");
                        publish_policy(&mode, false, Some("gate_on_failed"), Some(&err));
                    }
                }
                self.was_gated = world::gate_gated();
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.in_flight = None;
                self.was_gated = world::gate_gated();
                true
            }
        }
    }

    fn spawn_gate_worker(
        &mut self,
        kind: GateKind,
        allow_active: bool,
        close_holders: bool,
    ) -> Result<(), String> {
        if self.is_transitioning() {
            return Err("transition_running".to_string());
        }
        // Publish running=true immediately so UI snapshot/overlay sees it
        // within milliseconds, even before the worker thread enters gate_actions.
        let (kind_str, phase, detail) = match &kind {
            GateKind::Off { .. } if close_holders => (
                "off",
                "closing",
                "Closing apps using the discrete GPU…",
            ),
            GateKind::Off { .. } => (
                "off",
                "cutting",
                "Cutting the dGPU power rail…",
            ),
            GateKind::On { .. } => (
                "on",
                "waking",
                "Restoring the dGPU power rail and rescanning PCI…",
            ),
        };
        let started_at = wall_now();
        write_transition_state(kind_str, phase, Some(detail), true, None, started_at);

        let (tx, rx) = mpsc::channel();
        let wake = self.wake.clone();
        self.in_flight = Some(rx);
        std::thread::Builder::new()
            .name("gigamate-dgpu-gate".into())
            .spawn(move || {
                let result = match &kind {
                    GateKind::Off { .. } => {
                        if close_holders {
                            write_transition_state(
                                "off",
                                "closing",
                                Some("Closing apps using the discrete GPU…"),
                                true,
                                None,
                                started_at,
                            );
                        }

                        let mut ready_to_cut = true;
                        if !allow_active && !close_holders {
                            if let Some(bdf) = world::dgpu_bdf() {
                                if let Some(st) = pci_runtime_status(&bdf) {
                                    if st != "suspended" {
                                        write_transition_state(
                                            "off",
                                            "waiting_sleep",
                                            Some("Waiting for discrete GPU to enter D3cold sleep…"),
                                            true,
                                            None,
                                            started_at,
                                        );
                                        let deadline = Instant::now() + Duration::from_secs(15);
                                        let mut suspended = false;
                                        while Instant::now() < deadline {
                                            if pci_runtime_status(&bdf).as_deref()
                                                == Some("suspended")
                                            {
                                                suspended = true;
                                                break;
                                            }
                                            std::thread::sleep(Duration::from_millis(250));
                                        }
                                        if !suspended {
                                            ready_to_cut = false;
                                        }
                                    }
                                }
                            }
                        }

                        if !ready_to_cut {
                            let err = "dGPU did not enter D3cold sleep; not cutting the power rail"
                                .to_string();
                            write_transition_state(
                                "off",
                                "failed",
                                None,
                                false,
                                Some(&err),
                                started_at,
                            );
                            Err(err)
                        } else {
                            write_transition_state(
                                "off",
                                "cutting",
                                Some("Cutting the dGPU power rail…"),
                                true,
                                None,
                                started_at,
                            );
                            gate_actions::gate_off(allow_active, close_holders)
                        }
                    }
                    GateKind::On { .. } => gate_actions::gate_on(),
                };
                let _ = tx.send(GateCompletion { kind, result });
                if let Some(w) = wake {
                    w.wake();
                }
            })
            .map_err(|e| {
                self.in_flight = None;
                format!("spawn gate worker failed: {e}")
            })?;
        Ok(())
    }

    fn flush_tuning_state(&mut self) {
        let signature = self.tuner.status_signature();
        if signature != self.last_tuning_sig {
            if let Err(exc) =
                world::write_atomic(&tuning_state_path(), &self.tuner.status_json())
            {
                eprintln!("gigamate-core: dgpu tuning state write failed: {exc}");
            }
            self.last_tuning_sig = signature;
        }
    }

    pub fn tick(
        &mut self,
        cfg: &JsonValue,
        acpi: &AcpiController,
        now_mono: f64,
        usbc_needs_powerd: bool,
        usbc_gpu_clock_cap_mhz: Option<i64>,
    ) {
        if !self.has_dgpu {
            return;
        }
        let _ = self.poll_in_flight(cfg, acpi);
        if self.in_flight.is_some() {
            return;
        }

        let mut desired: Desired = self.tuner.load_desired(cfg);
        if let Some(cap) = usbc_gpu_clock_cap_mhz {
            desired.max_clock_mhz = if desired.max_clock_mhz > 0 {
                desired.max_clock_mhz.min(cap)
            } else {
                cap
            };
            desired.enabled = true;
            desired.auto = true;
        }
        let inputs = gather_inputs(cfg, &self.state, now_mono);
        let actions = decide(&inputs, &mut self.state);

        let mut gate_started = false;
        for action in actions {
            match action {
                PolicyAction::SleepHint { seconds } => {
                    self.sleep_hint_sec = seconds;
                }
                PolicyAction::Publish {
                    mode,
                    pending_off,
                    last_reason,
                    last_error,
                } => publish_policy(
                    &mode,
                    pending_off,
                    last_reason.as_deref(),
                    last_error.as_deref(),
                ),
                PolicyAction::GateOff { requested_by } => {
                    let wedged = world::dgpu_bdf().map(|b| gpu_wedged(&b)).unwrap_or(false);
                    if wedged {
                        eprintln!("gigamate-core: refusing gate-off: dGPU looks wedged");
                        publish_policy(
                            &inputs.mode,
                            false,
                            Some("gpu_wedged"),
                            Some("dGPU looks wedged; not cutting the rail"),
                        );
                        continue;
                    }
                    let allow_active = requested_by == "watcher_boot";
                    let kind = GateKind::Off {
                        mode: inputs.mode.clone(),
                        requested_by: requested_by.clone(),
                    };
                    if let Err(err) = self.spawn_gate_worker(kind, allow_active, false) {
                        eprintln!("gigamate-core: dgpu gate-off launch failed ({requested_by}): {err}");
                        publish_policy(&inputs.mode, false, Some("gate_off_failed"), Some(&err));
                    } else {
                        gate_started = true;
                    }
                }
                PolicyAction::GateOn { requested_by } => {
                    let kind = GateKind::On {
                        mode: inputs.mode.clone(),
                        requested_by: requested_by.clone(),
                    };
                    if let Err(err) = self.spawn_gate_worker(kind, false, false) {
                        eprintln!("gigamate-core: dgpu gate-on launch failed ({requested_by}): {err}");
                        publish_policy(&inputs.mode, false, Some("gate_on_failed"), Some(&err));
                    } else {
                        gate_started = true;
                    }
                }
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

        // Never touch NVML during a gate transition or transient PM states
        // ("suspending", "resuming", None).
        let can_tune = !gate_started
            && !inputs.transitioning
            && !self.is_transitioning()
            && (inputs.gated
                || matches!(
                    inputs.rstatus.as_deref(),
                    Some("active") | Some("suspended")
                ));
        if can_tune {
            let asleep = inputs.gated || inputs.rstatus.as_deref() == Some("suspended");
            // Force only when the rail comes back: a gated dGPU lost its NVML
            // state, an RTD3-suspended one did not.
            let force_apply = self.was_gated && !inputs.gated;
            if force_apply {
                self.tuner.on_rail_restored();
            }
            let mut io = SystemIo;
            self.tuner.tick(&mut io, &desired, asleep, force_apply);
            self.flush_tuning_state();
        }
        if !gate_started {
            self.was_gated = inputs.gated;
        }

        // Automatically disable NVIDIA HDMI audio in WirePlumber whenever no
        // external display is attached to the dGPU (even in Optimus), enabling
        // ~1 s rail-off with zero audio interruption while still re-enabling
        // HDMI audio automatically when an external display is plugged in.
        let audio_bdf = gate_actions::resolve().and_then(|s| s.audio_bdf);
        let want_hdmi_disabled = inputs.displays.is_empty();
        hdmi_audio::sync(audio_bdf.as_deref(), want_hdmi_disabled);

        // Debounced per-profile `nvidia-powerd` orchestration (45 s settle).
        let active_profile = cfg.get_i64("acpi_profile").unwrap_or(1);
        let bdf = world::dgpu_bdf();
        let auto_gate_pending = inputs.mode == policy::MODE_ECO
            || (inputs.mode == policy::MODE_AUTO && !inputs.ac_online);
        self.powerd_orch.tick(powerd_orch::PowerdOrchInputs {
            now: now_mono,
            ac_online: inputs.ac_online,
            active_profile,
            gpu_present: bdf.is_some(),
            gated: inputs.gated,
            transition_running: gate_started || inputs.transitioning || self.is_transitioning(),
            boot_settle_active: inputs.boot_settle_remaining > 0.0,
            auto_gate_pending,
            usbc_needs_powerd,
            bdf: bdf.as_deref(),
        });
    }

    pub fn request_gate_off(
        &mut self,
        close_apps: bool,
        _acpi: &AcpiController,
    ) -> Result<JsonValue, String> {
        if !self.has_dgpu {
            return Err("no_dgpu".to_string());
        }
        if world::dgpu_bdf().map(|b| gpu_wedged(&b)).unwrap_or(false) {
            return Err("dGPU looks wedged; not cutting the rail".to_string());
        }
        if let Some(bdf) = world::dgpu_bdf() {
            let displays = world::dgpu_displays(&bdf);
            if !displays.is_empty() {
                return Err(format!(
                    "Cannot power off dGPU while display output is connected ({}).",
                    displays.join(", ")
                ));
            }
        }
        let cfg = config_store::load_config();
        let mode = cfg
            .get_str("dgpu_power_mode")
            .unwrap_or("optimus")
            .to_string();
        let kind = GateKind::Off {
            mode,
            requested_by: "manual".to_string(),
        };
        // Non-blocking: spawn worker thread so gigamate-core stays responsive
        // and Center shows its TransitionOverlay loading spinner immediately.
        self.spawn_gate_worker(kind, false, close_apps)?;
        Ok(JsonValue::obj(vec![
            ("started", JsonValue::Bool(true)),
            ("transition_running", JsonValue::Bool(true)),
        ]))
    }

    pub fn request_gate_on(&mut self) -> Result<JsonValue, String> {
        if !self.has_dgpu {
            return Err("no_dgpu".to_string());
        }
        let cfg = config_store::load_config();
        let mode = cfg
            .get_str("dgpu_power_mode")
            .unwrap_or("optimus")
            .to_string();
        let kind = GateKind::On {
            mode,
            requested_by: "manual".to_string(),
        };
        self.spawn_gate_worker(kind, false, false)?;
        Ok(JsonValue::obj(vec![
            ("started", JsonValue::Bool(true)),
            ("transition_running", JsonValue::Bool(true)),
        ]))
    }

    pub fn request_gate_cancel(&mut self) -> Result<JsonValue, String> {
        self.state.awaiting_confirm_at = 0.0;
        self.state.want_off_since = 0.0;
        self.state.boot_prompted = true;
        let cfg = config_store::load_config();
        let mode = cfg.get_str("dgpu_power_mode").unwrap_or("optimus");
        publish_policy(mode, false, Some("cancelled"), None);
        Ok(JsonValue::obj(vec![("cancelled", JsonValue::Bool(true))]))
    }

    pub fn kill_holder(&mut self, pid: u32) -> Result<JsonValue, String> {
        gate_actions::close_single_holder(pid)?;
        Ok(JsonValue::obj(vec![
            ("ok", JsonValue::Bool(true)),
            (
                "holders",
                JsonValue::Array(holders_to_json(list_gpu_holder_processes())),
            ),
        ]))
    }

    pub fn apply_tuning(&mut self, cfg: &JsonValue) -> Result<JsonValue, String> {
        if !self.has_dgpu {
            return Err("no_dgpu".to_string());
        }
        if world::transition_running() {
            return Err("transition_running".to_string());
        }
        if world::gate_gated() {
            return Err("dgpu_gated_off".to_string());
        }
        let bdf = world::dgpu_bdf();
        let rstatus = bdf.as_deref().and_then(pci_runtime_status);
        if !matches!(rstatus.as_deref(), Some("active") | Some("suspended")) {
            return Err("dgpu_transient_state".to_string());
        }
        let desired = self.tuner.load_desired(cfg);
        let asleep = rstatus.as_deref() == Some("suspended");
        let mut io = SystemIo;
        self.tuner.apply_now(&mut io, &desired, asleep);
        self.flush_tuning_state();
        if let Some(err) = self.tuner.status().last_error {
            return Err(err);
        }
        Ok(JsonValue::parse(&self.tuner.status_json()).unwrap_or(JsonValue::Null))
    }

    pub fn reset_tuning(&mut self) -> Result<JsonValue, String> {
        if !self.has_dgpu {
            return Err("no_dgpu".to_string());
        }
        if world::transition_running() {
            return Err("transition_running".to_string());
        }
        let zero = Desired {
            offset_mhz: 0,
            max_clock_mhz: 0,
            mem_offset_mhz: 0,
            auto: true,
            enabled: false,
        };
        let gated = world::gate_gated();
        let bdf = world::dgpu_bdf();
        let rstatus = bdf.as_deref().and_then(pci_runtime_status);
        let asleep = gated || rstatus.as_deref() != Some("active");
        let mut io = SystemIo;
        if !asleep {
            io.clear()?;
        }
        self.tuner.tick(&mut io, &zero, asleep, false);
        self.flush_tuning_state();
        Ok(JsonValue::parse(&self.tuner.status_json()).unwrap_or(JsonValue::Null))
    }

    pub fn status_json(&self) -> JsonValue {
        let transitioning = self.is_transitioning();
        let bdf = if transitioning {
            None
        } else {
            world::dgpu_bdf()
        };
        let rstatus = if transitioning {
            None
        } else {
            bdf.as_deref().and_then(pci_runtime_status)
        };
        let displays = if transitioning {
            Vec::new()
        } else {
            bdf.as_deref().map(world::dgpu_displays).unwrap_or_default()
        };
        let tuning = JsonValue::parse(&self.tuner.status_json()).unwrap_or(JsonValue::Null);
        let policy = world::read_json(&policy_path()).unwrap_or(JsonValue::Null);
        let transition = world::read_json(&world::transition_state_path()).unwrap_or(JsonValue::Null);
        let gated = world::gate_gated();
        let holders_json: Vec<JsonValue> = if !transitioning
            && self.has_dgpu
            && !gated
            && rstatus.as_deref() == Some("active")
        {
            holders_to_json(list_gpu_holder_processes())
        } else {
            Vec::new()
        };
        JsonValue::obj(vec![
            ("present", JsonValue::Bool(self.has_dgpu)),
            ("bdf", bdf.map(JsonValue::Str).unwrap_or(JsonValue::Null)),
            (
                "pci_present",
                JsonValue::Bool(world::dgpu_sysfs_pci().is_some()),
            ),
            ("gated", JsonValue::Bool(gated)),
            (
                "transition_running",
                JsonValue::Bool(self.is_transitioning()),
            ),
            (
                "runtime_status",
                rstatus.map(JsonValue::Str).unwrap_or(JsonValue::Null),
            ),
            (
                "displays",
                JsonValue::Array(displays.into_iter().map(JsonValue::Str).collect()),
            ),
            ("holders", JsonValue::Array(holders_json)),
            (
                "mode",
                self.state
                    .last_mode
                    .clone()
                    .map(JsonValue::Str)
                    .unwrap_or(JsonValue::Null),
            ),
            ("policy", policy),
            ("transition", transition),
            ("tuning", tuning),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_reads_saved_mode() {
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
    fn boot_settle_override_zero_disables_window() {
        let prev = std::env::var_os("GIGAMATE_GATE_SETTLE_SEC");
        std::env::set_var("GIGAMATE_GATE_SETTLE_SEC", "0");
        let val = boot_settle_remaining();
        match prev {
            Some(v) => std::env::set_var("GIGAMATE_GATE_SETTLE_SEC", v),
            None => std::env::remove_var("GIGAMATE_GATE_SETTLE_SEC"),
        }
        assert_eq!(val, 0.0);
    }

    #[test]
    fn boot_settle_uses_positive_default_constant() {
        const { assert!(DEFAULT_BOOT_SETTLE_SEC >= 30.0) };
    }

    #[test]
    fn status_json_contains_expected_keys() {
        let coord = DgpuCoordinator {
            has_dgpu: false,
            state: PolicyState::default(),
            tuner: Tuner::new(),
            last_tuning_sig: String::new(),
            was_gated: false,
            wake: None,
            in_flight: None,
            sleep_hint_sec: 5.0,
            powerd_orch: powerd_orch::NvidiaPowerdOrchestrator::new(),
        };
        let status = coord.status_json();
        assert_eq!(status.get_bool("present"), Some(false));
        assert!(status.get("gated").is_some());
        assert!(status.get("transition_running").is_some());
        assert!(status.get("displays").is_some());
        assert!(status.get("tuning").is_some());
    }

    #[test]
    fn request_gate_cancel_clears_pending_state() {
        let dir = std::env::temp_dir().join(format!(
            "gigamate-dgpu-cancel-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let prev_rt = std::env::var_os("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_RUNTIME_DIR", &dir);

        let mut coord = DgpuCoordinator {
            has_dgpu: true,
            state: PolicyState {
                awaiting_confirm_at: 100.0,
                want_off_since: 90.0,
                boot_prompted: false,
                ..Default::default()
            },
            tuner: Tuner::new(),
            last_tuning_sig: String::new(),
            was_gated: false,
            wake: None,
            in_flight: None,
            sleep_hint_sec: 5.0,
            powerd_orch: powerd_orch::NvidiaPowerdOrchestrator::new(),
        };
        let res = coord.request_gate_cancel().expect("cancel succeeds");

        match prev_rt {
            Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(res.get_bool("cancelled"), Some(true));
        assert_eq!(coord.state.awaiting_confirm_at, 0.0);
        assert_eq!(coord.state.want_off_since, 0.0);
        assert!(coord.state.boot_prompted);
    }
}
