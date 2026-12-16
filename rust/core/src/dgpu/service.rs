//! Daemon-owned dGPU power session, non-blocking view publication and the
//! background service loop. The core main loop never performs dGPU I/O.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gigamate_common::config_store;
use gigamate_common::json::JsonValue;
use gigamate_common::world;

use super::gate_actions::{self, CloseEvent, GatePhase};
use super::holders::{self, HolderScanContext};
use super::power_view::*;
use super::tuning::{Desired, HelperJson, Io, Tuner};
use super::{hdmi_audio, powerd_orch, window_open, NVML_HELPER};

pub const AC_DEBOUNCE_MS: u64 = 1500;
pub const HOLDER_REFRESH_ACTIVE_MS: u64 = 1000;
pub const HOLDER_REFRESH_IDLE_MS: u64 = 5000;
pub const WAIT_RELEASE_SEC: u64 = 15;
pub const D3COLD_AUTO_GATE_MS: u64 = 10_000;
pub const UNATTRIBUTED_PROMPT_MS: u64 = 25_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn cancellation_outcome() -> (String, String) {
    if world::ac_online() {
        (
            REASON_AC_ONLINE.to_string(),
            "Charger connected — dGPU stays on.".to_string(),
        )
    } else {
        (
            REASON_MODE_CHANGED.to_string(),
            "dGPU power mode changed — power-off cancelled.".to_string(),
        )
    }
}

fn current_runtime_status() -> Option<String> {
    world::dgpu_bdf().and_then(|b| super::pci_runtime_status(&b))
}

fn current_displays() -> Vec<String> {
    world::dgpu_bdf()
        .map(|b| world::dgpu_displays(&b))
        .unwrap_or_default()
}

fn scan_current() -> HolderScan {
    let bdf = world::dgpu_bdf();
    let rstatus = current_runtime_status();
    let mut scan = holders::scan_holders(&HolderScanContext {
        dgpu_bdf: bdf,
        runtime_status: rstatus,
    });
    scan.age_ms = 0;
    scan
}

#[derive(Clone, Debug)]
pub struct DgpuCommand {
    pub(crate) inner: PowerCommand,
}

#[derive(Clone, Debug)]
pub(crate) enum PowerCommand {
    Confirm { session_id: String, revision: u64 },
    CloseApp { session_id: String, revision: u64, app_key: String },
    KeepOn { session_id: String, revision: u64 },
    Retry { session_id: String, revision: u64 },
    Dismiss { session_id: String, revision: u64 },
    RequestOff,
    RequestOn,
    ShowWindow,
    ApplyTuning,
    ResetTuning,
    Suspend,
    Resume,
    UsbcInputs { needs_powerd: bool, gpu_clock_cap_mhz: Option<i64> },
}

impl DgpuCommand {
    pub fn confirm(session_id: impl Into<String>, revision: u64) -> Self {
        Self { inner: PowerCommand::Confirm { session_id: session_id.into(), revision } }
    }
    pub fn close_app(session_id: impl Into<String>, revision: u64, app_key: impl Into<String>) -> Self {
        Self { inner: PowerCommand::CloseApp { session_id: session_id.into(), revision, app_key: app_key.into() } }
    }
    pub fn keep_on(session_id: impl Into<String>, revision: u64) -> Self {
        Self { inner: PowerCommand::KeepOn { session_id: session_id.into(), revision } }
    }
    pub fn retry(session_id: impl Into<String>, revision: u64) -> Self {
        Self { inner: PowerCommand::Retry { session_id: session_id.into(), revision } }
    }
    pub fn dismiss(session_id: impl Into<String>, revision: u64) -> Self {
        Self { inner: PowerCommand::Dismiss { session_id: session_id.into(), revision } }
    }
    pub fn request_off() -> Self { Self { inner: PowerCommand::RequestOff } }
    pub fn request_on() -> Self { Self { inner: PowerCommand::RequestOn } }
    pub fn show_window() -> Self { Self { inner: PowerCommand::ShowWindow } }
    pub fn apply_tuning() -> Self { Self { inner: PowerCommand::ApplyTuning } }
    pub fn reset_tuning() -> Self { Self { inner: PowerCommand::ResetTuning } }
    pub fn suspend() -> Self { Self { inner: PowerCommand::Suspend } }
    pub fn resume() -> Self { Self { inner: PowerCommand::Resume } }
    pub fn usbc_inputs(needs_powerd: bool, gpu_clock_cap_mhz: Option<i64>) -> Self {
        Self { inner: PowerCommand::UsbcInputs { needs_powerd, gpu_clock_cap_mhz } }
    }
}

#[derive(Clone, Debug)]
pub enum DgpuEffect {
    StepDownProfile,
    AfterRestore { mode: String },
    WakeMain,
}

pub struct PublishedDgpu {
    pub view: PowerView,
    pub view_rpc_json: String,
    pub aux: JsonValue,
}

#[derive(Clone)]
pub struct DgpuViewHandle {
    inner: Arc<RwLock<Arc<PublishedDgpu>>>,
}

impl DgpuViewHandle {
    fn new() -> Self {
        let mut view = PowerView::empty();
        view.generated_at_ms = now_ms();
        let aux = JsonValue::obj(vec![
            ("present", JsonValue::Bool(false)),
            ("gated", JsonValue::Bool(false)),
            ("transitioning", JsonValue::Bool(false)),
            ("holders", JsonValue::Array(vec![])),
            ("displays", JsonValue::Array(vec![])),
            ("tuning", JsonValue::Object(vec![])),
        ]);
        let published = PublishedDgpu {
            view_rpc_json: view.to_rpc_json().render(),
            view,
            aux,
        };
        Self { inner: Arc::new(RwLock::new(Arc::new(published))) }
    }

    pub fn current(&self) -> Arc<PublishedDgpu> {
        self.inner.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn store(&self, value: PublishedDgpu) {
        let mut w = self.inner.write().unwrap_or_else(|p| p.into_inner());
        *w = Arc::new(value);
    }

    pub fn power_rpc_json(&self) -> String {
        self.current().view_rpc_json.clone()
    }

    pub fn snapshot_json(&self) -> JsonValue {
        let p = self.current();
        let mut pairs: Vec<(String, JsonValue)> = match p.aux.clone() {
            JsonValue::Object(v) => v,
            _ => Vec::new(),
        };
        let put = |pairs: &mut Vec<(String, JsonValue)>, key: &str, value: JsonValue| {
            if let Some((_, slot)) = pairs.iter_mut().find(|(k, _)| k == key) {
                *slot = value;
            } else {
                pairs.push((key.to_string(), value));
            }
        };
        put(&mut pairs, "power", p.view.to_json());
        JsonValue::Object(pairs)
    }
}

#[derive(Clone)]
pub struct DgpuHandle {
    tx: Sender<ServiceInput>,
    view: DgpuViewHandle,
    has_dgpu: bool,
}

impl DgpuHandle {
    pub fn disabled() -> Self {
        let (tx, _rx) = mpsc::channel();
        // The receiver is dropped; sends simply report false.
        Self { tx, view: DgpuViewHandle::new(), has_dgpu: false }
    }

    pub fn view(&self) -> DgpuViewHandle {
        self.view.clone()
    }

    pub fn send(&self, cmd: DgpuCommand) -> bool {
        self.tx.send(ServiceInput::Command(cmd)).is_ok()
    }

    pub fn has_dgpu(&self) -> bool {
        self.has_dgpu
    }

    pub fn is_transitioning(&self) -> bool {
        let p = self.view.current();
        p.view.session.as_ref().is_some_and(|s| s.state == SessionState::Running)
            || p.aux
                .get_bool("transition_running")
                .or_else(|| p.aux.get_bool("transitioning"))
                .unwrap_or(false)
            || world::transition_running()
    }

    pub fn snapshot_json(&self) -> JsonValue {
        self.view.snapshot_json()
    }

    /// Quiesce check combined with the caller's live AC/mode reading so a GPU
    /// or USB-C write cannot slip through between AC-removal and the next
    /// asynchronous service publication.
    pub fn gpu_quiesce_for(&self, ac_online: bool, mode: &str) -> bool {
        let p = self.view.current();
        !ac_online
            && matches!(mode.to_ascii_lowercase().as_str(), "auto" | "eco")
            && !p.view.gated
            && !p.view.deferral
            && !p.aux.get_bool("failure_fence").unwrap_or(false)
            && p.view.displays.is_empty()
            && p.view.holders.apps.is_empty()
    }
}

pub fn parse_power_command(cmd: &str, payload: &JsonValue) -> Option<Result<DgpuCommand, &'static str>> {
    let get_id = |p: &JsonValue| -> Result<(String, u64), &'static str> {
        let id = p.get_str("session_id").ok_or("missing session_id")?.to_string();
        let rev = p.get_i64("revision").filter(|v| *v >= 0).ok_or("missing revision")? as u64;
        Ok((id, rev))
    };
    let result = match cmd {
        "gpu.power.confirm" => get_id(payload).map(|(id, rev)| DgpuCommand::confirm(id, rev)),
        "gpu.power.close_app" => match get_id(payload) {
            Ok((id, rev)) => match payload.get_str("app_key") {
                Some(key) => Ok(DgpuCommand::close_app(id, rev, key)),
                None => Err("missing app_key"),
            },
            Err(e) => Err(e),
        },
        "gpu.power.keep_on" => get_id(payload).map(|(id, rev)| DgpuCommand::keep_on(id, rev)),
        "gpu.power.retry" => get_id(payload).map(|(id, rev)| DgpuCommand::retry(id, rev)),
        "gpu.power.dismiss" => get_id(payload).map(|(id, rev)| DgpuCommand::dismiss(id, rev)),
        "gpu.power.request_off" => Ok(DgpuCommand::request_off()),
        "gpu.power.request_on" => Ok(DgpuCommand::request_on()),
        "gpu.power.show_window" => Ok(DgpuCommand::show_window()),
        _ => return None,
    };
    Some(result)
}

/// Serve `gpu.power.view` and enqueue `gpu.power.*` commands straight from an
/// IPC connection thread, never touching the core main loop.
pub fn handle_fast_ipc(cmd: &str, payload: &JsonValue, handle: &DgpuHandle) -> Option<String> {
    if cmd == "gpu.power.view" {
        return Some(handle.view().power_rpc_json());
    }
    if !cmd.starts_with("gpu.power.") {
        return None;
    }
    match parse_power_command(cmd, payload) {
        Some(Ok(c)) => {
            if handle.send(c) {
                Some("{\"ok\": true, \"accepted\": true}".to_string())
            } else {
                Some("{\"ok\": false, \"error\": \"daemon_stopping\"}".to_string())
            }
        }
        Some(Err(e)) => Some(
            JsonValue::obj(vec![
                ("ok", JsonValue::Bool(false)),
                ("error", JsonValue::Str(e.to_string())),
            ])
            .render(),
        ),
        None => None,
    }
}

struct ServiceIo;

impl Io for ServiceIo {
    fn probe(&mut self) -> Result<HelperJson, String> {
        super::run_helper(NVML_HELPER, &["probe".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }
    fn get(&mut self) -> Result<HelperJson, String> {
        super::run_helper(NVML_HELPER, &["get".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }
    fn apply(&mut self, offset: i64, max: i64, mem: i64) -> Result<HelperJson, String> {
        let args = vec!["apply".to_string(), offset.to_string(), max.to_string(), mem.to_string()];
        super::run_helper(NVML_HELPER, &args, Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }
    fn clear(&mut self) -> Result<HelperJson, String> {
        super::run_helper(NVML_HELPER, &["clear".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }
    fn reset_mem_pin(&mut self) -> Result<HelperJson, String> {
        super::run_helper(NVML_HELPER, &["reset-mem-pin".to_string()], Duration::from_secs(15))
            .ok_or_else(|| "helper_unavailable".to_string())
    }
    fn now(&mut self) -> f64 {
        world::now_monotonic()
    }
    fn sleep(&mut self, secs: f64) {
        thread::sleep(Duration::from_secs_f64(secs.max(0.0)));
    }
    fn log(&mut self, msg: &str) {
        eprintln!("gigamate-core: dgpu: {msg}");
    }
    fn gpu_in_use(&mut self) -> bool {
        !scan_current().apps.is_empty()
    }
    fn power_state(&mut self) -> Option<String> {
        let bdf = world::dgpu_bdf()?;
        world::read_text(&Path::new("/sys/bus/pci/devices").join(bdf).join("power_state"))
            .map(|s| s.trim().to_string())
    }
}

enum ServiceInput {
    Command(DgpuCommand),
    Op(OpMsg),
}

enum OpMsg {
    Phase { op_id: String, phase: OperationPhase, detail: Option<String> },
    NeedsPrompt { op_id: String, scan: HolderScan, reason: String, message: String },
    Cancelled { op_id: String, reason: String, message: String },
    Done { op_id: String, result: Result<(), (String, String, bool)> },
    CloseAppDone { job_id: String, app_key: String, scan: HolderScan, result: Result<(), String> },
}

struct ActiveOp {
    id: String,
    kind: OperationKind,
    cancel: Arc<AtomicBool>,
    mode: String,
}

struct CloseJob {
    id: String,
}

struct Service {
    handle_view: DgpuViewHandle,
    effect_tx: Sender<DgpuEffect>,
    inbound_tx: Sender<ServiceInput>,
    has_dgpu: bool,
    tuner: Tuner,
    last_tuning_sig: String,
    was_gated: bool,
    powerd_orch: powerd_orch::NvidiaPowerdOrchestrator,
    usbc_needs_powerd: bool,
    usbc_gpu_clock_cap_mhz: Option<i64>,
    suspended: bool,
    revision: u64,
    session_seq: u64,
    op_seq: u64,
    session: Option<PowerSession>,
    active_op: Option<ActiveOp>,
    close_job: Option<CloseJob>,
    last_result: Option<Outcome>,
    deferral: bool,
    failure_fence: bool,
    failed_operation_kind: Option<OperationKind>,
    ac_raw: bool,
    ac_since: Instant,
    gated: bool,
    runtime_status: Option<String>,
    displays: Vec<String>,
    holder_scan: HolderScan,
    holders_checked: Option<Instant>,
    urgent_scan: bool,
    active_idle_since: Option<Instant>,
    d3cold_since: Option<Instant>,
    powerd_stop_attempted_cycle: bool,
    powerd_stop_retry_at: Option<Instant>,
    last_mode: Option<String>,
    running_prompt_opened: bool,
    last_tune_at: Option<Instant>,
}

impl Service {
    fn new(
        handle_view: DgpuViewHandle,
        effect_tx: Sender<DgpuEffect>,
        inbound_tx: Sender<ServiceInput>,
    ) -> Self {
        let has_dgpu = super::has_discrete_gpu();
        let mut tuner = Tuner::new();
        let was_gated = world::gate_gated();
        if has_dgpu {
            let awake = !was_gated
                && world::dgpu_bdf()
                    .as_deref()
                    .and_then(super::pci_runtime_status)
                    .as_deref()
                    == Some("active");
            let mut io = ServiceIo;
            tuner.reset_legacy_mem_pin(&mut io, awake);
        }
        let ac = world::ac_online();
        Self {
            handle_view,
            effect_tx,
            inbound_tx,
            has_dgpu,
            tuner,
            last_tuning_sig: String::new(),
            was_gated,
            powerd_orch: powerd_orch::NvidiaPowerdOrchestrator::new(),
            usbc_needs_powerd: false,
            usbc_gpu_clock_cap_mhz: None,
            suspended: false,
            revision: 0,
            session_seq: 0,
            op_seq: 0,
            session: None,
            active_op: None,
            close_job: None,
            last_result: None,
            deferral: false,
            failure_fence: false,
            failed_operation_kind: None,
            ac_raw: ac,
            ac_since: Instant::now(),
            gated: was_gated,
            runtime_status: None,
            displays: Vec::new(),
            holder_scan: HolderScan::empty(),
            holders_checked: None,
            urgent_scan: true,
            active_idle_since: None,
            d3cold_since: None,
            powerd_stop_attempted_cycle: false,
            powerd_stop_retry_at: None,
            last_mode: None,
            running_prompt_opened: false,
            last_tune_at: None,
        }
    }

    fn ac_stable(&self, now: Instant) -> bool {
        self.ac_raw && now.duration_since(self.ac_since).as_millis() as u64 >= AC_DEBOUNCE_MS
    }

    fn battery_stable(&self, now: Instant) -> bool {
        !self.ac_raw && now.duration_since(self.ac_since).as_millis() as u64 >= AC_DEBOUNCE_MS
    }

    /// Hold back NVML/USB-C GPU activity while battery auto-off is waiting for
    /// an idle D3cold GPU. Once an app is attributed the user gets a prompt and
    /// tuning is allowed to resume if they keep the dGPU on.
    fn auto_off_quiesce(&self, mode: &str) -> bool {
        !self.ac_raw
            && matches!(mode, "auto" | "eco")
            && !self.gated
            && !self.deferral
            && !self.failure_fence
            && !self.suspended
            && self.displays.is_empty()
            && !self.holder_scan.has_primary_holders()
    }

    fn next_session_id(&mut self) -> String {
        self.session_seq += 1;
        format!("dgpu-{}-{}", now_ms() / 1000, self.session_seq)
    }

    fn next_op_id(&mut self) -> String {
        self.op_seq += 1;
        format!("op-{}", self.op_seq)
    }

    fn refresh_status(&mut self) {
        self.gated = world::gate_gated();
        self.runtime_status = current_runtime_status();
        self.displays = current_displays();
    }

    fn need_scan(&self, now: Instant) -> bool {
        if self.urgent_scan {
            return true;
        }
        let cadence = if self.session.as_ref().is_some_and(|s| s.state == SessionState::Prompt)
            || self.active_op.is_some()
            || self.runtime_status.as_deref() == Some("active")
        {
            HOLDER_REFRESH_ACTIVE_MS
        } else {
            HOLDER_REFRESH_IDLE_MS
        };
        self.holders_checked
            .map(|t| now.duration_since(t).as_millis() as u64 >= cadence)
            .unwrap_or(true)
    }

    fn refresh_holders(&mut self, now: Instant) {
        let mut scan = scan_current();
        scan.age_ms = 0;
        self.holder_scan = scan;
        self.holders_checked = Some(now);
        self.urgent_scan = false;
    }

    fn prompt_from_scan(scan: &HolderScan, displays: &[String], notice: Option<String>) -> PromptView {
        let mut blockers = Vec::new();
        if !displays.is_empty() {
            blockers.push(SessionBlocker::Display);
        }
        if scan.apps.iter().any(|a| {
            !a.closable || a.processes.iter().any(|p| p.protected)
        }) {
            blockers.push(SessionBlocker::Protected);
        }
        if scan.unattributed {
            blockers.push(SessionBlocker::Unattributed);
        }
        if scan.completeness != ScanCompleteness::Complete {
            blockers.push(SessionBlocker::Unverified);
        }
        PromptView {
            can_confirm: blockers.is_empty(),
            can_close_apps: scan.apps.iter().any(|a| a.closable),
            blockers,
            closing_apps: Vec::new(),
            notice,
        }
    }

    fn make_session(&mut self, trigger: SessionTrigger, mode: &str) -> PowerSession {
        let id = self.next_session_id();
        let mut s = PowerSession::new(id, trigger, mode, now_ms());
        self.session_seq = self.session_seq.max(s.revision);
        s.revision = 1;
        s
    }

    fn bump_session(&mut self, s: &mut PowerSession) {
        s.revision = s.revision.saturating_add(1);
        s.updated_at_ms = now_ms();
    }

    fn store_session(&mut self, mut s: PowerSession) {
        self.bump_session(&mut s);
        self.session = Some(s);
    }

    fn create_prompt(&mut self, trigger: SessionTrigger, mode: &str, scan: HolderScan, displays: Vec<String>, notice: Option<String>) {
        self.d3cold_since = None;
        self.active_idle_since = None;
        let mut s = self.make_session(trigger, mode);
        s.state = SessionState::Prompt;
        s.prompt = Some(Self::prompt_from_scan(&scan, &displays, notice));
        s.updated_at_ms = now_ms();
        self.session = Some(s);
        self.running_prompt_opened = false;
    }

    fn cancel_session(&mut self, reason: &str, message: String) {
        if let Some(mut s) = self.session.take() {
            let outcome = Outcome::cancelled(reason, message, now_ms());
            s.state = SessionState::Cancelled;
            s.prompt = None;
            if let Some(op) = s.operation.as_mut() {
                op.phase = OperationPhase::Done;
                for step in &mut op.steps {
                    if matches!(step.status, StepStatus::Active | StepStatus::Pending) {
                        step.status = StepStatus::Skipped;
                    }
                }
            }
            s.outcome = Some(outcome.clone());
            s.updated_at_ms = now_ms();
            self.last_result = Some(outcome);
            s.revision = s.revision.saturating_add(1);
            self.session = Some(s);
        }
        self.running_prompt_opened = false;
    }

    fn fail_session(&mut self, reason: &str, message: String, retryable: bool, automatic: bool) {
        let outcome = Outcome::failed(reason, message, retryable, now_ms());
        self.last_result = Some(outcome.clone());
        if let Some(mut s) = self.session.take() {
            s.state = SessionState::Failed;
            s.prompt = None;
            s.outcome = Some(outcome);
            s.updated_at_ms = now_ms();
            s.revision = s.revision.saturating_add(1);
            self.session = Some(s);
        }
        if automatic {
            self.failure_fence = true;
        }
        self.running_prompt_opened = false;
    }

    fn complete_session(&mut self, message: String) {
        let outcome = Outcome::succeeded(REASON_COMPLETED, message, now_ms());
        self.last_result = Some(outcome.clone());
        if let Some(mut s) = self.session.take() {
            s.state = SessionState::Succeeded;
            s.prompt = None;
            s.outcome = Some(outcome);
            s.updated_at_ms = now_ms();
            s.revision = s.revision.saturating_add(1);
            self.session = Some(s);
        }
        self.running_prompt_opened = false;
    }

    fn steps_for(kind: OperationKind) -> Vec<StepView> {
        let rows: &[(&str, &str)] = match kind {
            OperationKind::Off => &[
                (STEP_VALIDATE, "Checking that the dGPU can be powered off"),
                (STEP_CLOSE_APPS, "Closing confirmed applications"),
                (STEP_WAIT_RELEASE, "Waiting for applications to release the dGPU"),
                (STEP_WAIT_SUSPEND, "Waiting for the dGPU to enter D3cold"),
                (STEP_CUT_RAIL, "Cutting the dGPU power rail"),
                (STEP_VERIFY_OFF, "Verifying the dGPU is off"),
            ],
            OperationKind::On => &[
                (STEP_VERIFY_INPUTS, "Checking the requested power state"),
                (STEP_RESTORE_RAIL, "Restoring the dGPU power rail"),
                (STEP_RESCAN_PCI, "Rescanning the PCI bus"),
                (STEP_VERIFY_ON, "Verifying the dGPU is back"),
            ],
        };
        rows.iter().map(|(id, label)| StepView::new(*id, *label)).collect()
    }

    fn begin_operation(&mut self, kind: OperationKind, _mode: &str) -> OperationView {
        let id = self.next_op_id();
        let op = OperationView::new(id, kind, now_ms(), Self::steps_for(kind));
        if let Some(s) = self.session.as_mut() {
            s.state = SessionState::Running;
            s.prompt = None;
            s.operation = Some(op.clone());
            s.updated_at_ms = now_ms();
            s.revision = s.revision.saturating_add(1);
        }
        op
    }

    fn update_phase(&mut self, phase: OperationPhase, detail: Option<String>) {
        if let Some(op) = self.session.as_mut().and_then(|s| s.operation.as_mut()) {
            op.phase = phase;
            let target = phase.as_str();
            let mut reached = false;
            for step in &mut op.steps {
                if step.id == target {
                    step.status = StepStatus::Active;
                    if detail.is_some() {
                        step.detail = detail.clone();
                    }
                    reached = true;
                } else if !reached {
                    if step.status != StepStatus::Skipped {
                        step.status = StepStatus::Done;
                    }
                } else if step.status == StepStatus::Active {
                    step.status = StepStatus::Pending;
                }
            }
            if phase == OperationPhase::Done {
                for step in &mut op.steps {
                    if step.status != StepStatus::Skipped {
                        step.status = StepStatus::Done;
                    }
                }
            }
        }
    }

    fn skip_step(&mut self, id: &str) {
        if let Some(op) = self.session.as_mut().and_then(|s| s.operation.as_mut()) {
            for step in &mut op.steps {
                if step.id == id {
                    step.status = StepStatus::Skipped;
                }
            }
        }
    }

    fn mark_operation_failed(&mut self, message: &str) {
        if let Some(op) = self.session.as_mut().and_then(|s| s.operation.as_mut()) {
            op.phase = OperationPhase::Done;
            let mut marked = false;
            for step in &mut op.steps {
                if step.status == StepStatus::Active || (!marked && step.status == StepStatus::Pending) {
                    step.status = StepStatus::Failed;
                    step.detail = Some(message.to_string());
                    marked = true;
                }
            }
        }
    }

    fn spawn_off_job(&mut self, targets: Vec<ProcessIdentity>, cancel: Arc<AtomicBool>, op_id: String, automatic: bool) {
        let tx = self.inbound_tx.clone();
        let op_for_thread = op_id.clone();
        let _ = thread::Builder::new()
            .name("gigamate-dgpu-off".into())
            .spawn(move || {
                let fail = |reason: &str, msg: String, retryable: bool| {
                    let _ = tx.send(ServiceInput::Op(OpMsg::Done {
                        op_id: op_for_thread.clone(),
                        result: Err((reason.to_string(), msg, retryable)),
                    }));
                };
                let send_cancelled = || {
                    let (reason, message) = cancellation_outcome();
                    let _ = tx.send(ServiceInput::Op(OpMsg::Cancelled {
                        op_id: op_for_thread.clone(),
                        reason,
                        message,
                    }));
                };
                if cancel.load(Ordering::SeqCst) {
                    send_cancelled();
                    return;
                }
                if !targets.is_empty() {
                    let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                        op_id: op_for_thread.clone(),
                        phase: OperationPhase::CloseApps,
                        detail: Some("Closing confirmed applications…".to_string()),
                    }));
                    let mut progress = |ev: CloseEvent| {
                        let detail = match ev {
                            CloseEvent::Started { targets } => format!("Closing {targets} process(es)…"),
                            CloseEvent::UnitStopping { unit } => format!("Stopping {unit}…"),
                            CloseEvent::TermSent { pid, .. } => format!("Asked PID {pid} to close…"),
                            CloseEvent::KillSent { pid, .. } => format!("Force-closing PID {pid}…"),
                            CloseEvent::TargetGone { .. } => String::new(),
                            CloseEvent::TargetFailed { pid, message } => format!("PID {pid}: {message}"),
                        };
                        if !detail.is_empty() {
                            let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                                op_id: op_for_thread.clone(),
                                phase: OperationPhase::CloseApps,
                                detail: Some(detail),
                            }));
                        }
                    };
                    if let Err(err) = gate_actions::close_targets(&targets, &mut progress) {
                        fail(REASON_CLOSE_FAILED, err, false);
                        return;
                    }
                }
                let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                    op_id: op_for_thread.clone(),
                    phase: OperationPhase::WaitRelease,
                    detail: Some("Waiting for confirmed applications to exit…".to_string()),
                }));
                let deadline = Instant::now() + Duration::from_secs(WAIT_RELEASE_SEC);
                let mut clean_since: Option<Instant> = None;
                loop {
                    if cancel.load(Ordering::SeqCst) || world::ac_online() {
                        send_cancelled();
                        return;
                    }
                    let scan = scan_current();
                    let runtime = current_runtime_status();
                    let unexpected: Vec<&super::power_view::HolderProcess> = scan
                        .apps
                        .iter()
                        .flat_map(|a| a.processes.iter())
                        .filter(|p| {
                            !p.is_drm_only()
                                && !targets.iter().any(|id| {
                                    id.pid == p.pid && id.start_ticks == p.start_ticks
                                })
                        })
                        .collect();
                    if !unexpected.is_empty() {
                        let protected = unexpected.iter().any(|p| p.protected);
                        let msg = if protected {
                            "A protected process is holding the dGPU. Review the updated list.".to_string()
                        } else {
                            "A new application or process started using the dGPU after confirmation. Review the updated list.".to_string()
                        };
                        let _ = tx.send(ServiceInput::Op(OpMsg::NeedsPrompt {
                            op_id: op_for_thread.clone(),
                            scan,
                            reason: if protected { REASON_PROTECTED_HOLDER } else { REASON_NEW_HOLDER }.to_string(),
                            message: msg,
                        }));
                        return;
                    }
                    let clean = !scan.has_primary_holders()
                        && scan.completeness == ScanCompleteness::Complete
                        && !scan.unattributed;
                    if clean && runtime.as_deref() == Some("suspended") {
                        break;
                    }
                    if clean {
                        // Holders are gone; require a real D3cold suspend before
                        // handing the rail operation to gate_off.
                        let since = *clean_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(WAIT_RELEASE_SEC) {
                            if !scan.apps.is_empty() {
                                let protected = scan.apps.iter().any(|a| {
                                    !a.closable || a.processes.iter().any(|p| p.protected)
                                });
                                let _ = tx.send(ServiceInput::Op(OpMsg::NeedsPrompt {
                                    op_id: op_for_thread.clone(),
                                    scan,
                                    reason: if protected { REASON_PROTECTED_HOLDER } else { REASON_NEW_HOLDER }.to_string(),
                                    message: "A protected process kept the dGPU active after applications closed. Review the updated list.".to_string(),
                                }));
                                return;
                            }
                            fail(
                                REASON_WAIT_SUSPEND_TIMEOUT,
                                "The dGPU did not enter D3cold sleep after applications closed.".to_string(),
                                true,
                            );
                            return;
                        }
                    } else {
                        clean_since = None;
                        if Instant::now() >= deadline {
                            let (reason, msg) = if !scan.apps.is_empty() {
                                (
                                    REASON_WAIT_RELEASE_TIMEOUT,
                                    "Applications are still using the dGPU after the close request.".to_string(),
                                )
                            } else {
                                (
                                    REASON_WAIT_SUSPEND_TIMEOUT,
                                    "The dGPU remained active or its usage could not be verified.".to_string(),
                                )
                            };
                            fail(reason, msg, true);
                            return;
                        }
                    }
                    thread::sleep(Duration::from_millis(150));
                }
                if cancel.load(Ordering::SeqCst) || world::ac_online() {
                    send_cancelled();
                    return;
                }
                let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                    op_id: op_for_thread.clone(),
                    phase: OperationPhase::WaitSuspend,
                    detail: Some("Waiting for the dGPU to enter D3cold…".to_string()),
                }));
                let mut phase_cb = |p: GatePhase| match p {
                    GatePhase::Update { phase, detail } => {
                        // Only the final "cutting" phase advances the UI step
                        // to CutRail; preparation/wait phases remain cancellable.
                        let mapped = match phase {
                            "cutting" => OperationPhase::CutRail,
                            _ => OperationPhase::WaitSuspend,
                        };
                        let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                            op_id: op_for_thread.clone(),
                            phase: mapped,
                            detail,
                        }));
                    }
                    GatePhase::Done | GatePhase::Failed(_) => {}
                };
                match gate_actions::gate_off(&mut phase_cb, &cancel) {
                    Ok(_) => {
                        let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                            op_id: op_for_thread.clone(),
                            phase: OperationPhase::VerifyOff,
                            detail: Some("Verifying the rail is off…".to_string()),
                        }));
                        if world::gate_gated() {
                            let _ = tx.send(ServiceInput::Op(OpMsg::Done { op_id, result: Ok(()) }));
                        } else {
                            fail(REASON_RAIL_FAILED, "The gate helper returned success but the rail still reports on.".to_string(), true);
                        }
                    }
                    Err(err)
                        if cancel.load(Ordering::SeqCst)
                            || world::ac_online()
                            || err == "cancelled_before_cut" =>
                    {
                        send_cancelled();
                    }
                    Err(err) => fail(REASON_RAIL_FAILED, err, true),
                }
                let _ = automatic;
            });
    }

    fn spawn_on_job(&mut self, op_id: String) {
        let tx = self.inbound_tx.clone();
        let op_for_thread = op_id.clone();
        let _ = thread::Builder::new()
            .name("gigamate-dgpu-on".into())
            .spawn(move || {
                let mut phase_cb = |p: GatePhase| match p {
                    GatePhase::Update { detail, .. } => {
                        let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                            op_id: op_for_thread.clone(),
                            phase: OperationPhase::RestoreRail,
                            detail,
                        }));
                    }
                    GatePhase::Done | GatePhase::Failed(_) => {}
                };
                let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                    op_id: op_for_thread.clone(),
                    phase: OperationPhase::RestoreRail,
                    detail: Some("Restoring the dGPU power rail…".to_string()),
                }));
                match gate_actions::gate_on(&mut phase_cb) {
                    Ok(_) => {
                        let _ = tx.send(ServiceInput::Op(OpMsg::Phase {
                            op_id: op_for_thread.clone(),
                            phase: OperationPhase::VerifyOn,
                            detail: Some("Verifying the dGPU is back…".to_string()),
                        }));
                        if !world::gate_gated() {
                            let _ = tx.send(ServiceInput::Op(OpMsg::Done { op_id, result: Ok(()) }));
                        } else {
                            let _ = tx.send(ServiceInput::Op(OpMsg::Done {
                                op_id,
                                result: Err((
                                    REASON_RAIL_FAILED.to_string(),
                                    "The rail still reports gated off after restore.".to_string(),
                                    true,
                                )),
                            }));
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(ServiceInput::Op(OpMsg::Done {
                            op_id,
                            result: Err((REASON_RAIL_FAILED.to_string(), err, true)),
                        }));
                    }
                }
            });
    }

    fn start_on(&mut self, mode: &str) {
        if self.active_op.is_some() {
            return;
        }
        self.d3cold_since = None;
        self.active_idle_since = None;
        // A restore is a fresh background operation; never inherit a stale
        // off outcome or prompt into its session.
        let mut s = self.make_session(SessionTrigger::AutoBattery, mode);
        s.state = SessionState::Running;
        self.session = Some(s);
        self.running_prompt_opened = false;
        let op = self.begin_operation(OperationKind::On, mode);
        self.update_phase(OperationPhase::VerifyInputs, Some("Restoring the dGPU on demand…".to_string()));
        self.update_phase(OperationPhase::RestoreRail, Some("Restoring the dGPU power rail…".to_string()));
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_op = Some(ActiveOp {
            id: op.id.clone(),
            kind: OperationKind::On,
            cancel,
            mode: mode.to_string(),
        });
        self.spawn_on_job(op.id);
    }

    fn start_off_operation(&mut self, mode: &str, targets: Vec<ProcessIdentity>, automatic: bool) {
        if self.active_op.is_some() {
            return;
        }
        self.d3cold_since = None;
        self.active_idle_since = None;
        let op = self.begin_operation(OperationKind::Off, mode);
        self.update_phase(OperationPhase::Validate, Some("Checking power state and blockers…".to_string()));
        if targets.is_empty() {
            self.skip_step(STEP_CLOSE_APPS);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_op = Some(ActiveOp {
            id: op.id.clone(),
            kind: OperationKind::Off,
            cancel: cancel.clone(),
            mode: mode.to_string(),
        });
        self.spawn_off_job(targets, cancel, op.id, automatic);
    }

    fn note_prompt_change(&mut self, session_id: &str, revision: u64, message: &str) {
        if let Some(s) = self.session.as_mut() {
            if s.id == session_id && s.state == SessionState::Prompt {
                let changed = s.revision != revision;
                if let Some(p) = s.prompt.as_mut() {
                    p.notice = Some(message.to_string());
                }
                // A stale action always gets an explanatory revision bump; a
                // current action with a missing target does too.
                s.revision = s.revision.saturating_add(1);
                s.updated_at_ms = now_ms();
                let _ = changed;
            }
        }
    }

    fn start_close_app(&mut self, session_id: String, revision: u64, app_key: String) {
        if self.close_job.is_some() || self.active_op.is_some() {
            self.note_prompt_change(&session_id, revision, "Another action is already in progress.");
            return;
        }
        let Some(s) = self.session.as_ref() else { return; };
        if s.id != session_id || s.revision != revision || s.state != SessionState::Prompt {
            self.note_prompt_change(
                &session_id,
                revision,
                "This request changed; review the updated list before trying again.",
            );
            return;
        }
        let Some(app) = self.holder_scan.apps.iter().find(|a| a.key == app_key) else {
            self.note_prompt_change(
                &session_id,
                revision,
                "That application is no longer in the holder list.",
            );
            return;
        };
        let targets: Vec<ProcessIdentity> = app
            .processes
            .iter()
            .filter(|p| !p.protected)
            .map(|p| p.identity())
            .collect();
        if targets.is_empty() || app.protected {
            self.note_prompt_change(
                &session_id,
                revision,
                "That application is protected and cannot be closed automatically.",
            );
            return;
        }
        let job_id = self.next_op_id();
        let tx = self.inbound_tx.clone();
        self.close_job = Some(CloseJob { id: job_id.clone() });
        if let Some(s) = self.session.as_mut() {
            if let Some(p) = s.prompt.as_mut() {
                p.closing_apps.push(app_key.clone());
                p.can_confirm = false;
            }
            s.revision = s.revision.saturating_add(1);
            s.updated_at_ms = now_ms();
        }
        let job_for_thread = job_id.clone();
        let key_for_thread = app_key.clone();
        let _ = thread::Builder::new()
            .name("gigamate-dgpu-close-app".into())
            .spawn(move || {
                let mut noop = |_ev: CloseEvent| {};
                let res = gate_actions::close_targets(&targets, &mut noop);
                let scan = scan_current();
                let _ = tx.send(ServiceInput::Op(OpMsg::CloseAppDone {
                    job_id: job_for_thread,
                    app_key: key_for_thread,
                    scan,
                    result: res.map_err(|e| e.to_string()),
                }));
            });
    }

    fn maybe_start_prompt_off(&mut self, mode: &str, trigger: SessionTrigger, manual: bool) {
        self.refresh_status();
        self.refresh_holders(Instant::now());
        let _now = Instant::now();
        if mode == "optimus" || self.ac_raw {
            if manual {
                let message = if self.ac_raw {
                    "dGPU can only be powered off on battery power."
                } else {
                    "Switch the dGPU power mode away from Optimus before powering it off."
                };
                let outcome = Outcome::failed(REASON_RAIL_FAILED, message, false, now_ms());
                let mut s = self.make_session(trigger, mode);
                s.state = SessionState::Failed;
                s.outcome = Some(outcome.clone());
                s.updated_at_ms = now_ms();
                self.last_result = Some(outcome);
                self.session = Some(s);
            }
            return;
        }
        if manual {
            // Explicit intent overrides a battery-cycle deferral and any old failure fence.
            self.deferral = false;
            self.failure_fence = false;
        }
        let scan = self.holder_scan.clone();
        let displays = self.displays.clone();
        let mut blockers = Vec::new();
        if !displays.is_empty() { blockers.push(SessionBlocker::Display); }
        if scan.apps.iter().any(|a| {
            !a.closable || a.processes.iter().any(|p| p.protected)
        }) { blockers.push(SessionBlocker::Protected); }
        if scan.unattributed { blockers.push(SessionBlocker::Unattributed); }
        if scan.completeness != ScanCompleteness::Complete { blockers.push(SessionBlocker::Unverified); }
        if !manual && !blockers.is_empty() {
            self.create_prompt(trigger, mode, scan, displays, None);
            return;
        }
        if manual {
            self.create_prompt(trigger, mode, scan, displays, None);
            return;
        }
        let targets: Vec<ProcessIdentity> = scan.apps.iter()
            .flat_map(|a| a.processes.iter().filter(|p| !p.protected).map(|p| p.identity()))
            .collect();
        let mut s = self.make_session(trigger, mode);
        s.state = SessionState::Running;
        self.session = Some(s);
        let automatic = trigger == SessionTrigger::AutoBattery;
        self.start_off_operation(mode, targets, automatic);
    }

    fn open_current_prompt(&mut self) {
        if let Some(s) = self.session.as_ref() {
            if s.state == SessionState::Prompt && !self.running_prompt_opened {
                self.running_prompt_opened = true;
                window_open::raise_or_spawn_power_window();
            }
        }
    }

    fn confirm(&mut self, session_id: String, revision: u64) {
        if self.close_job.is_some() {
            return;
        }
        let Some(mut s) = self.session.take() else { return; };
        if s.id != session_id || s.revision != revision || s.state != SessionState::Prompt {
            if s.state == SessionState::Prompt {
                if let Some(p) = s.prompt.as_mut() {
                    p.notice = Some("This request changed; review the updated list before confirming.".to_string());
                }
                s.revision = s.revision.saturating_add(1);
                s.updated_at_ms = now_ms();
            }
            self.session = Some(s);
            return;
        }
        if self.ac_raw {
            self.session = Some(s);
            self.cancel_session(REASON_AC_ONLINE, "Charger connected — dGPU stays on.".to_string());
            return;
        }
        let mode = s.target_mode.clone();
        let trigger = s.trigger;
        let automatic = trigger == SessionTrigger::AutoBattery;
        self.session = Some(s);
        // The list the user is confirming is the last published scan. Compare
        // fresh identities against it so an app that appeared since the view
        // was rendered is never closed by this confirmation.
        let shown = self.holder_scan.clone();
        self.refresh_status();
        self.refresh_holders(Instant::now());
        let scan = self.holder_scan.clone();
        let displays = self.displays.clone();
        let has_new = scan.apps.iter().any(|a| {
            a.processes.iter().any(|p| {
                !shown
                    .apps
                    .iter()
                    .any(|old| old.processes.iter().any(|op| op.identity() == p.identity()))
            })
        });
        let bad = has_new
            || !displays.is_empty()
            || scan.completeness != ScanCompleteness::Complete
            || scan.unattributed
            || scan.apps.iter().any(|a| {
                !a.closable || a.processes.iter().any(|p| p.protected)
            });
        if bad {
            let msg = if has_new {
                "A new application or process started using the dGPU. Review the updated list before confirming.".to_string()
            } else if scan.completeness != ScanCompleteness::Complete {
                "GPU usage could not be fully verified. Review the updated list before confirming.".to_string()
            } else {
                "The blocker list changed. Review it before confirming.".to_string()
            };
            let mut s = self.session.take().unwrap();
            let prompt = Self::prompt_from_scan(&scan, &displays, Some(msg));
            s.prompt = Some(prompt);
            self.store_session(s);
            return;
        }
        let targets: Vec<ProcessIdentity> = scan.apps.iter()
            .flat_map(|a| a.processes.iter().filter(|p| !p.protected).map(|p| p.identity()))
            .collect();
        self.d3cold_since = None;
        self.active_idle_since = None;
        // Consume the prompt session into a running operation without losing its id.
        let mut sess = self.session.take().unwrap();
        sess.state = SessionState::Running;
        sess.operation = Some(OperationView::new(
            self.next_op_id(),
            OperationKind::Off,
            now_ms(),
            Self::steps_for(OperationKind::Off),
        ));
        sess.prompt = None;
        sess.revision = sess.revision.saturating_add(1);
        sess.updated_at_ms = now_ms();
        self.session = Some(sess);
        // begin_operation would create another id; start directly with the existing op.
        self.update_phase(OperationPhase::Validate, Some("Rechecking power state and blockers…".to_string()));
        if targets.is_empty() {
            self.skip_step(STEP_CLOSE_APPS);
        }
        let op_id = self.session.as_ref().and_then(|s| s.operation.as_ref()).map(|o| o.id.clone()).unwrap_or_default();
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_op = Some(ActiveOp {
            id: op_id.clone(),
            kind: OperationKind::Off,
            cancel: cancel.clone(),
            mode: mode.clone(),
        });
        self.spawn_off_job(targets, cancel, op_id, automatic);
    }

    fn keep_on(&mut self, session_id: String, revision: u64) {
        let Some(mut s) = self.session.take() else { return; };
        if s.id != session_id || s.revision != revision || s.state != SessionState::Prompt {
            self.session = Some(s);
            self.note_prompt_change(
                &session_id,
                revision,
                "This request changed; review the updated prompt before keeping the dGPU on.",
            );
            return;
        }
        self.deferral = true;
        self.d3cold_since = None;
        self.active_idle_since = None;
        let outcome = Outcome::cancelled(REASON_KEPT_ON, "dGPU will stay on for this battery cycle.", now_ms());
        s.state = SessionState::Cancelled;
        s.prompt = None;
        s.operation = None;
        s.outcome = Some(outcome.clone());
        s.revision = s.revision.saturating_add(1);
        s.updated_at_ms = now_ms();
        self.last_result = Some(outcome);
        self.session = Some(s);
        self.running_prompt_opened = false;
    }

    fn retry(&mut self, session_id: String, revision: u64) {
        let Some(s) = self.session.as_ref() else { return; };
        if s.id != session_id || s.revision != revision || s.state != SessionState::Failed {
            return;
        }
        let Some(outcome) = s.outcome.as_ref() else { return; };
        if !outcome.retryable {
            return;
        }
        let trigger = s.trigger;
        let mode = self.session.as_ref().map(|s| s.target_mode.clone()).unwrap_or_else(|| "auto".to_string());
        let saved = self.session.clone();
        self.failure_fence = false;
        self.session = None;
        if self.failed_operation_kind == Some(OperationKind::On) {
            self.failed_operation_kind = None;
            self.start_on(&mode);
        } else {
            self.maybe_start_prompt_off(&mode, trigger, false);
            if self.session.is_none() {
                // Revalidation rejected the retry (AC/Optimus); keep the failed
                // session visible instead of silently clearing it.
                self.session = saved;
                self.failure_fence = true;
            }
        }
    }

    fn dismiss(&mut self, session_id: String, revision: u64) {
        let matches = self.session.as_ref().is_some_and(|s| {
            s.id == session_id
                && s.revision == revision
                && matches!(s.state, SessionState::Succeeded | SessionState::Failed | SessionState::Cancelled)
        });
        if matches {
            self.session = None;
        }
    }

    fn handle_command(&mut self, cmd: DgpuCommand) {
        match cmd.inner {
            PowerCommand::Confirm { session_id, revision } => self.confirm(session_id, revision),
            PowerCommand::CloseApp { session_id, revision, app_key } => self.start_close_app(session_id, revision, app_key),
            PowerCommand::KeepOn { session_id, revision } => self.keep_on(session_id, revision),
            PowerCommand::Retry { session_id, revision } => self.retry(session_id, revision),
            PowerCommand::Dismiss { session_id, revision } => self.dismiss(session_id, revision),
            PowerCommand::RequestOff => {
                let mode = config_store::load_config().get_str("dgpu_power_mode").unwrap_or("optimus").to_string();
                if mode == "optimus" {
                    // Manual off still allowed; use auto as target label if needed.
                }
                self.failed_operation_kind = None;
                self.d3cold_since = None;
                self.active_idle_since = None;
                self.maybe_start_prompt_off(&mode, SessionTrigger::ManualOff, true);
                window_open::raise_or_spawn_power_window();
            }
            PowerCommand::RequestOn => {
                let mode = config_store::load_config().get_str("dgpu_power_mode").unwrap_or("optimus").to_string();
                if self.gated {
                    self.failure_fence = false;
                    self.failed_operation_kind = None;
                    self.d3cold_since = None;
                    self.active_idle_since = None;
                    self.start_on(&mode);
                }
            }
            PowerCommand::ShowWindow => window_open::raise_or_spawn_power_window(),
            PowerCommand::ApplyTuning => {
                let cfg = config_store::load_config();
                self.apply_tuning_now(&cfg);
            }
            PowerCommand::ResetTuning => self.reset_tuning_now(),
            PowerCommand::Suspend => {
                self.suspended = true;
                self.d3cold_since = None;
                self.active_idle_since = None;
                self.tuner.on_resume();
            }
            PowerCommand::Resume => {
                self.suspended = false;
                self.d3cold_since = None;
                self.active_idle_since = None;
                self.last_tune_at = None;
                self.tuner.on_resume();
                self.urgent_scan = true;
            }
            PowerCommand::UsbcInputs { needs_powerd, gpu_clock_cap_mhz } => {
                self.usbc_needs_powerd = needs_powerd;
                self.usbc_gpu_clock_cap_mhz = gpu_clock_cap_mhz;
            }
        }
    }

    fn apply_tuning_now(&mut self, cfg: &JsonValue) {
        self.refresh_status();
        self.refresh_holders(Instant::now());
        let mode = cfg.get_str("dgpu_power_mode").unwrap_or("optimus").to_lowercase();
        if !self.has_dgpu || self.gated || self.is_transitioning() || self.auto_off_quiesce(&mode) {
            return;
        }
        let desired = self.tuner.load_desired(cfg);
        let asleep = self.runtime_status.as_deref() == Some("suspended");
        let mut io = ServiceIo;
        self.tuner.apply_now(&mut io, &desired, asleep);
        self.flush_tuning();
    }

    fn reset_tuning_now(&mut self) {
        self.refresh_status();
        self.refresh_holders(Instant::now());
        let mode = config_store::load_config()
            .get_str("dgpu_power_mode")
            .unwrap_or("optimus")
            .to_lowercase();
        if !self.has_dgpu || self.is_transitioning() || self.auto_off_quiesce(&mode) {
            return;
        }
        let zero = Desired { offset_mhz: 0, max_clock_mhz: 0, mem_offset_mhz: 0, auto: true, enabled: false };
        let asleep = self.gated || self.runtime_status.as_deref() != Some("active");
        let mut io = ServiceIo;
        if !asleep {
            let _ = io.clear();
        }
        self.tuner.tick(&mut io, &zero, asleep, false);
        self.flush_tuning();
    }

    fn flush_tuning(&mut self) {
        let signature = self.tuner.status_signature();
        if signature != self.last_tuning_sig {
            if let Err(exc) = world::write_atomic(
                &super::tuning_state_path(),
                &self.tuner.status_json(),
            ) {
                eprintln!("gigamate-core: dgpu tuning state write failed: {exc}");
            }
            self.last_tuning_sig = signature;
        }
    }

    fn is_transitioning(&self) -> bool {
        self.active_op.is_some() || world::transition_running()
    }

    fn reconcile(&mut self) {
        let now = Instant::now();
        let cfg = config_store::load_config();
        let mode = cfg.get_str("dgpu_power_mode").unwrap_or("optimus").to_lowercase();
        let ac = world::ac_online();
        let mut dirty = false;
        if self.last_mode.as_deref() != Some(mode.as_str()) {
            if self.last_mode.is_some() {
                self.d3cold_since = None;
                self.active_idle_since = None;
                self.powerd_stop_attempted_cycle = false;
                self.powerd_stop_retry_at = None;
                dirty = true;
            }
            self.last_mode = Some(mode.clone());
        }
        if ac != self.ac_raw {
            self.ac_raw = ac;
            self.ac_since = now;
            self.d3cold_since = None;
            self.active_idle_since = None;
            self.powerd_stop_attempted_cycle = false;
            self.powerd_stop_retry_at = None;
            self.urgent_scan = true;
            dirty = true;
            if ac {
                self.deferral = false;
                self.failure_fence = false;
                self.failed_operation_kind = None;
                if let Some(op) = &self.active_op {
                    if op.kind == OperationKind::Off {
                        op.cancel.store(true, Ordering::SeqCst);
                    }
                }
                if self.session.as_ref().is_some_and(|s| s.state == SessionState::Prompt) {
                    self.cancel_session(REASON_AC_ONLINE, "Charger connected — dGPU stays on.".to_string());
                }
            }
        }
        if self.suspended {
            if dirty { self.publish(); }
            return;
        }
        // Refresh hardware status and (while relevant) holders on the service thread.
        let old_gated = self.gated;
        let old_runtime = self.runtime_status.clone();
        let old_displays = self.displays.clone();
        self.refresh_status();
        if self.runtime_status.as_deref() != Some("suspended") {
            self.d3cold_since = None;
        }
        let status_changed = old_gated != self.gated || old_runtime != self.runtime_status || old_displays != self.displays;
        if status_changed {
            dirty = true;
            self.urgent_scan = true;
        }
        if self.need_scan(now) {
            self.refresh_holders(now);
            dirty = true;
        }
        // Process active operation state.
        if self.active_op.is_some() {
            // AC return or switching away from an off-capable mode cancels an
            // off operation only before the cut phase. The worker checks this
            // flag before gate_off; an in-flight cut is never interrupted.
            let phase_before_cut = self.session.as_ref().and_then(|s| s.operation.as_ref())
                .is_some_and(|o| !matches!(o.phase, OperationPhase::CutRail | OperationPhase::VerifyOff));
            if phase_before_cut && (self.ac_raw || mode == "optimus") {
                if let Some(op) = &self.active_op {
                    if op.kind == OperationKind::Off {
                        op.cancel.store(true, Ordering::SeqCst);
                    }
                }
            }
            if dirty { self.publish(); }
            return;
        }
        if self.close_job.is_some() {
            if dirty { self.publish(); }
            return;
        }
        // A pending prompt is stable until answered; refresh its blockers in place.
        if self.session.as_ref().is_some_and(|s| s.state == SessionState::Prompt) {
            self.d3cold_since = None;
            self.active_idle_since = None;
            if mode == "optimus" {
                self.cancel_session(REASON_MODE_CHANGED, "dGPU mode changed; power-off prompt cancelled.".to_string());
                dirty = true;
            } else if self.ac_raw {
                self.cancel_session(REASON_AC_ONLINE, "Charger connected — dGPU stays on.".to_string());
                dirty = true;
            } else {
                // Refresh prompt contents without changing its semantics.
                let scan_ok = self.holder_scan.captured_at_ms != 0;
                if scan_ok {
                    let displays = self.displays.clone();
                    let scan = self.holder_scan.clone();
                    if let Some(s) = self.session.as_mut() {
                        let closing = s.prompt.as_ref().map(|p| p.closing_apps.clone()).unwrap_or_default();
                        let notice = s.prompt.as_ref().and_then(|p| p.notice.clone());
                        let mut prompt = Self::prompt_from_scan(&scan, &displays, notice);
                        prompt.closing_apps = closing;
                        if prompt != s.prompt.clone().unwrap_or_default() {
                            s.prompt = Some(prompt);
                            s.revision = s.revision.saturating_add(1);
                            s.updated_at_ms = now_ms();
                            dirty = true;
                        }
                    }
                }
            }
            if dirty { self.publish(); }
            return;
        }
        // Incident/terminal session remains visible until replaced; automatic
        // reconciliation continues as idle.
        let supported = gate_actions::is_supported();
        let bdf = world::dgpu_bdf();
        let wedged = bdf.as_deref().map(super::gpu_wedged_pub).unwrap_or(false);
        let boot_settle = super::boot_settle_remaining();
        let external_transition = self.active_op.is_none() && world::transition_running();

        if mode == "optimus" {
            self.d3cold_since = None;
            self.active_idle_since = None;
            if self.gated && !self.is_transitioning() && !self.failure_fence {
                self.start_on(&mode);
                dirty = true;
            }
            if dirty { self.publish(); }
            return;
        }
        if self.ac_raw {
            self.d3cold_since = None;
            self.active_idle_since = None;
            if self.gated && self.ac_stable(now) && !self.is_transitioning() && !self.failure_fence {
                self.start_on(&mode);
                dirty = true;
            }
            if dirty { self.publish(); }
            return;
        }
        if !self.battery_stable(now) {
            self.d3cold_since = None;
            self.active_idle_since = None;
            if dirty { self.publish(); }
            return;
        }
        if self.gated {
            self.d3cold_since = None;
            self.active_idle_since = None;
            if dirty { self.publish(); }
            return;
        }
        // On battery auto/eco, stop nvidia-powerd via systemd once per cycle
        // (never prepare-off, which would wake the GPU). This runs regardless
        // of prompt/display/deferral state; only USB-C PD budget keeps it.
        if !self.powerd_stop_attempted_cycle
            && !self.usbc_needs_powerd
            && matches!(mode.as_str(), "auto" | "eco")
            && self
                .powerd_stop_retry_at
                .map(|t| now >= t)
                .unwrap_or(true)
        {
            self.powerd_stop_retry_at = None;
            if !gate_actions::nvidia_powerd_is_active() {
                self.powerd_stop_attempted_cycle = true;
            } else if gate_actions::stop_nvidia_powerd_direct() {
                self.powerd_stop_attempted_cycle = true;
                self.urgent_scan = true;
                dirty = true;
            } else {
                self.powerd_stop_retry_at = Some(now + Duration::from_secs(5));
            }
        }
        if !supported || wedged || boot_settle > 0.0 || external_transition {
            self.d3cold_since = None;
            self.active_idle_since = None;
            if dirty { self.publish(); }
            return;
        }
        if self.deferral || self.failure_fence {
            self.d3cold_since = None;
            self.active_idle_since = None;
            if dirty { self.publish(); }
            return;
        }
        if !self.displays.is_empty() {
            self.d3cold_since = None;
            self.active_idle_since = None;
            if dirty { self.publish(); }
            return;
        }
        let auto_trigger = SessionTrigger::AutoBattery;
        // Fresh scan before a decision.
        if self.holders_checked.map(|t| now.duration_since(t).as_millis() as u64 >= HOLDER_REFRESH_ACTIVE_MS).unwrap_or(true) {
            self.refresh_holders(now);
            dirty = true;
        }
        let scan = self.holder_scan.clone();
        if scan.has_primary_holders() {
            // Attributed applications with real NVIDIA device-node evidence
            // need a decision now.
            self.d3cold_since = None;
            self.active_idle_since = None;
            self.create_prompt(auto_trigger, &mode, scan, self.displays.clone(), None);
            self.open_current_prompt();
            dirty = true;
            if dirty { self.publish(); }
            return;
        }
        let active_or_transient = matches!(
            self.runtime_status.as_deref(),
            Some("active") | Some("resuming") | Some("suspending")
        );
        // DRM-only clients (e.g. Xwayland holding a passive /dev/dri/cardN fd)
        // do not necessarily hold a runtime-PM wake reference. Give the dGPU
        // the same settle window as an unattributed active GPU so boot/resume
        // wakes can enter D3cold and silently gate off; only prompt if the GPU
        // stays stuck active past UNATTRIBUTED_PROMPT_MS.
        let drm_only_active = !scan.apps.is_empty();
        let unknown_active = drm_only_active
            || scan.unattributed
            || (scan.completeness != ScanCompleteness::Complete && active_or_transient);
        if unknown_active {
            // The AC-removal wake can leave the GPU active briefly with no
            // named holder. Do not prompt for it; wait for it to settle into
            // D3cold. Only a persistent unattributable active GPU is surfaced.
            self.d3cold_since = None;
            if self.active_idle_since.is_none() {
                self.active_idle_since = Some(now);
            }
            if now.duration_since(self.active_idle_since.unwrap()).as_millis() as u64
                >= UNATTRIBUTED_PROMPT_MS
            {
                self.active_idle_since = None;
                self.create_prompt(auto_trigger, &mode, scan, self.displays.clone(), None);
                self.open_current_prompt();
                dirty = true;
            }
            if dirty { self.publish(); }
            return;
        }
        self.active_idle_since = None;
        if scan.completeness != ScanCompleteness::Complete
            || self.runtime_status.as_deref() != Some("suspended")
        {
            self.d3cold_since = None;
            if dirty { self.publish(); }
            return;
        }
        // Count only continuous D3cold. Any wake, holder, AC return or state
        // change resets this timer earlier in the loop.
        let since = match self.d3cold_since {
            Some(t) => t,
            None => {
                self.d3cold_since = Some(now);
                dirty = true;
                now
            }
        };
        if now.duration_since(since).as_millis() as u64 >= D3COLD_AUTO_GATE_MS {
            self.d3cold_since = None;
            let mut s = self.make_session(auto_trigger, &mode);
            s.state = SessionState::Running;
            self.session = Some(s);
            self.failure_fence = false;
            self.begin_operation(OperationKind::Off, &mode);
            self.update_phase(OperationPhase::Validate, Some("Checking power state and blockers…".to_string()));
            self.skip_step(STEP_CLOSE_APPS);
            let op_id = self.session.as_ref().and_then(|s| s.operation.as_ref()).map(|o| o.id.clone()).unwrap_or_default();
            let cancel = Arc::new(AtomicBool::new(false));
            self.active_op = Some(ActiveOp { id: op_id.clone(), kind: OperationKind::Off, cancel: cancel.clone(), mode: mode.clone() });
            self.spawn_off_job(Vec::new(), cancel, op_id, true);
            dirty = true;
        }
        if dirty { self.publish(); }
    }

    fn handle_op_message(&mut self, msg: OpMsg) {
        match msg {
            OpMsg::Phase { op_id, phase, detail } => {
                if self.active_op.as_ref().is_some_and(|o| o.id == op_id) {
                    self.update_phase(phase, detail);
                }
            }
            OpMsg::NeedsPrompt { op_id, scan, reason, message } => {
                if self.active_op.as_ref().is_some_and(|o| o.id == op_id) {
                    self.active_op = None;
                    self.d3cold_since = None;
                    self.active_idle_since = None;
                    self.holder_scan = scan;
                    self.urgent_scan = true;
                    let displays = self.displays.clone();
                    let trigger = self.session.as_ref().map(|s| s.trigger).unwrap_or(SessionTrigger::AutoBattery);
                    let mode = self.session.as_ref().map(|s| s.target_mode.clone()).unwrap_or_else(|| "auto".to_string());
                    let mut s = self.session.take().unwrap_or_else(|| self.make_session(trigger, &mode));
                    s.state = SessionState::Prompt;
                    s.operation = None;
                    s.outcome = None;
                    s.target_mode = mode;
                    s.prompt = Some(Self::prompt_from_scan(&self.holder_scan, &displays, Some(message)));
                    let _ = reason;
                    s.updated_at_ms = now_ms();
                    self.store_session(s);
                    self.running_prompt_opened = false;
                    self.open_current_prompt();
                }
            }
            OpMsg::Cancelled { op_id, reason, message } => {
                if self.active_op.as_ref().is_some_and(|o| o.id == op_id) {
                    let op = self.active_op.take().unwrap();
                    self.d3cold_since = None;
                    self.active_idle_since = None;
                    self.cancel_session(&reason, message);
                    if op.kind == OperationKind::On && self.gated && self.ac_raw {
                        // Next reconcile queues the restore.
                    }
                    self.urgent_scan = true;
                }
            }
            OpMsg::Done { op_id, result } => {
                let Some(op) = self.active_op.take() else { return; };
                if op.id != op_id { self.active_op = Some(op); return; }
                self.d3cold_since = None;
                self.active_idle_since = None;
                match result {
                    Ok(()) if op.kind == OperationKind::Off => {
                        self.update_phase(OperationPhase::Done, None);
                        self.complete_session("The discrete GPU is powered off.".to_string());
                        self.failure_fence = false;
                        self.failed_operation_kind = None;
                        self.deferral = false;
                        let _ = self.effect_tx.send(DgpuEffect::StepDownProfile);
                        let _ = self.effect_tx.send(DgpuEffect::WakeMain);
                        self.refresh_status();
                        self.gated = true;
                    }
                    Ok(()) => {
                        self.update_phase(OperationPhase::Done, None);
                        self.complete_session("The discrete GPU is back on.".to_string());
                        self.failure_fence = false;
                        self.failed_operation_kind = None;
                        if op.mode == "eco" {
                            let _ = self.effect_tx.send(DgpuEffect::AfterRestore { mode: op.mode.clone() });
                        }
                        self.tuner.on_rail_restored();
                        let _ = self.effect_tx.send(DgpuEffect::WakeMain);
                        self.refresh_status();
                        self.gated = false;
                    }
                    Err((reason, message, retryable)) => {
                        // Any failed off/on attempt fences automatic retries
                        // until AC online, explicit Retry, or a manual request.
                        self.failed_operation_kind = Some(op.kind);
                        self.mark_operation_failed(&message);
                        self.fail_session(&reason, message, retryable, true);
                    }
                }
                self.was_gated = self.gated;
                self.urgent_scan = true;
            }
            OpMsg::CloseAppDone { job_id, app_key, scan, result } => {
                let Some(job) = self.close_job.take() else { return; };
                if job.id != job_id { self.close_job = Some(job); return; }
                self.holder_scan = scan;
                self.urgent_scan = false;
                self.holders_checked = Some(Instant::now());
                let displays = self.displays.clone();
                if let Some(s) = self.session.as_mut() {
                    if let Some(p) = s.prompt.as_mut() {
                        p.closing_apps.retain(|k| k != &app_key);
                    }
                    if s.state == SessionState::Prompt {
                        let notice = result.err();
                        let mut p = Self::prompt_from_scan(&self.holder_scan, &displays, notice);
                        if let Some(old) = s.prompt.as_ref() {
                            p.closing_apps = old.closing_apps.clone();
                        }
                        s.prompt = Some(p);
                        s.revision = s.revision.saturating_add(1);
                        s.updated_at_ms = now_ms();
                    }
                }
            }
        }
    }

    fn publish(&mut self) {
        let now = now_ms();
        self.revision = self.revision.saturating_add(1);
        let mode = config_store::load_config().get_str("dgpu_power_mode").unwrap_or("optimus").to_lowercase();
        let supported = gate_actions::is_supported();
        let bdf = world::dgpu_bdf();
        let wedged = bdf.as_deref().map(super::gpu_wedged_pub).unwrap_or(false);
        let boot_settle = super::boot_settle_remaining();
        let external = world::transition_running() && self.active_op.is_none();
        let (gate_ready, block) = if !self.has_dgpu || !supported {
            (false, Some(GATE_BLOCK_UNSUPPORTED.to_string()))
        } else if wedged {
            (false, Some(GATE_BLOCK_WEDGED.to_string()))
        } else if boot_settle > 0.0 {
            (false, Some(GATE_BLOCK_BOOT_SETTLE.to_string()))
        } else if external {
            (false, Some(GATE_BLOCK_EXTERNAL_TRANSITION.to_string()))
        } else {
            (true, None)
        };
        let desired = if mode == "optimus" || self.ac_raw { DESIRED_ON } else { DESIRED_OFF };
        let auto_off_in_ms = self.d3cold_since.map(|t| {
            (D3COLD_AUTO_GATE_MS as i64 - t.elapsed().as_millis() as i64).max(0)
        });
        let quiesce = self.auto_off_quiesce(&mode);
        let mut holders = self.holder_scan.clone();
        if holders.captured_at_ms > 0 {
            holders.age_ms = (now - holders.captured_at_ms).max(0);
        }
        let view = PowerView {
            schema: POWER_VIEW_SCHEMA,
            revision: self.revision,
            generated_at_ms: now,
            ac_online: self.ac_raw,
            mode: mode.clone(),
            desired: desired.to_string(),
            deferral: self.deferral,
            gate_ready,
            gate_block_reason: block.clone(),
            auto_off_in_ms,
            gated: self.gated,
            runtime_status: self.runtime_status.clone(),
            displays: self.displays.clone(),
            holders,
            session: self.session.clone(),
            last_result: self.last_result.clone(),
        };
        let mut flat_holders = Vec::new();
        for app in &view.holders.apps {
            for p in &app.processes {
                flat_holders.push(JsonValue::obj(vec![
                    ("pid", JsonValue::Int(p.pid as i64)),
                    ("name", JsonValue::Str(p.name.clone())),
                    ("uid", JsonValue::Int(p.uid as i64)),
                    ("cmdline", JsonValue::Str(p.cmdline.clone())),
                    ("user_unit", app.unit.clone().map(JsonValue::Str).unwrap_or(JsonValue::Null)),
                    ("protected", JsonValue::Bool(p.protected)),
                ]));
            }
        }
        let tuning = JsonValue::parse(&self.tuner.status_json()).unwrap_or(JsonValue::Null);
        let aux = JsonValue::obj(vec![
            ("present", JsonValue::Bool(self.has_dgpu)),
            ("bdf", bdf.clone().map(JsonValue::Str).unwrap_or(JsonValue::Null)),
            ("gated", JsonValue::Bool(self.gated)),
            ("runtime_status", self.runtime_status.clone().map(JsonValue::Str).unwrap_or(JsonValue::Null)),
            ("displays", JsonValue::Array(view.displays.iter().map(|d| JsonValue::Str(d.clone())).collect())),
            ("transition_running", JsonValue::Bool(self.active_op.is_some() || world::transition_running())),
            ("gpu_quiesce", JsonValue::Bool(quiesce)),
            ("failure_fence", JsonValue::Bool(self.failure_fence)),
            ("holders", JsonValue::Array(flat_holders)),
            ("tuning", tuning),
            (
                "policy",
                JsonValue::obj(vec![
                    ("mode", JsonValue::Str(mode)),
                    ("pending_off", JsonValue::Bool(self.session.as_ref().is_some_and(|s| s.state == SessionState::Prompt))),
                    (
                        "last_reason",
                        if gate_ready {
                            JsonValue::Null
                        } else {
                            block.clone().map(JsonValue::Str).unwrap_or(JsonValue::Null)
                        },
                    ),
                    ("last_error", self.last_result.as_ref().filter(|o| o.kind == OutcomeKind::Failed).map(|o| JsonValue::Str(o.message.clone())).unwrap_or(JsonValue::Null)),
                ]),
            ),
        ]);
        let response = view.to_rpc_json();
        self.handle_view.store(PublishedDgpu {
            view,
            view_rpc_json: response.render(),
            aux,
        });
    }

    fn run(mut self, rx: Receiver<ServiceInput>) {
        self.publish();
        loop {
            let timeout = if self.session.as_ref().is_some_and(|s| s.state == SessionState::Prompt)
                || self.active_op.is_some()
                || self.close_job.is_some()
            {
                Duration::from_millis(80)
            } else {
                Duration::from_millis(200)
            };
            match rx.recv_timeout(timeout) {
                Ok(ServiceInput::Command(cmd)) => {
                    self.handle_command(cmd);
                }
                Ok(ServiceInput::Op(msg)) => {
                    self.handle_op_message(msg);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    ServiceInput::Command(cmd) => self.handle_command(cmd),
                    ServiceInput::Op(msg) => self.handle_op_message(msg),
                }
            }
            // Reconcile first so AC transitions enter auto-off quiesce and
            // start/cancel operations before the NVML tuner considers a tick.
            self.reconcile();
            self.poll_tuning();
            self.publish();
        }
    }

    fn poll_tuning(&mut self) {
        if self.active_op.is_some() || self.suspended {
            return;
        }
        let now = Instant::now();
        if self
            .last_tune_at
            .map(|t| now.duration_since(t) < Duration::from_millis(1500))
            .unwrap_or(false)
        {
            return;
        }
        self.last_tune_at = Some(now);
        self.refresh_status();
        let cfg = config_store::load_config();
        let mode = cfg.get_str("dgpu_power_mode").unwrap_or("optimus").to_lowercase();
        let quiesce = self.auto_off_quiesce(&mode);
        if self.has_dgpu && !quiesce {
            let mut desired = self.tuner.load_desired(&cfg);
            if let Some(cap) = self.usbc_gpu_clock_cap_mhz {
                desired.max_clock_mhz = if desired.max_clock_mhz > 0 {
                    desired.max_clock_mhz.min(cap)
                } else {
                    cap
                };
                desired.enabled = true;
                desired.auto = true;
            }
            let can_tune = !self.is_transitioning()
                && (self.gated || matches!(self.runtime_status.as_deref(), Some("active") | Some("suspended")));
            if can_tune {
                let asleep = self.gated || self.runtime_status.as_deref() == Some("suspended");
                let force_apply = self.was_gated && !self.gated;
                if force_apply {
                    self.tuner.on_rail_restored();
                }
                let mut io = ServiceIo;
                self.tuner.tick(&mut io, &desired, asleep, force_apply);
                self.flush_tuning();
            }
        }
        self.was_gated = self.gated;
        let audio_bdf = gate_actions::resolve().and_then(|s| s.audio_bdf);
        let want_hdmi_disabled = self.displays.is_empty();
        hdmi_audio::sync(audio_bdf.as_deref(), want_hdmi_disabled);
        let active_profile = cfg.get_i64("acpi_profile").unwrap_or(1);
        let bdf = world::dgpu_bdf();
        let auto_gate_pending = self.session.as_ref().is_some_and(|s| s.state == SessionState::Prompt)
            || self.session.as_ref().is_some_and(|s| s.operation.as_ref().is_some_and(|o| o.kind == OperationKind::Off))
            || quiesce;
        self.powerd_orch.tick(powerd_orch::PowerdOrchInputs {
            now: world::now_monotonic(),
            ac_online: self.ac_raw,
            active_profile,
            gpu_present: bdf.is_some(),
            gated: self.gated,
            transition_running: self.active_op.is_some() || world::transition_running(),
            boot_settle_active: super::boot_settle_remaining() > 0.0,
            auto_gate_pending,
            usbc_needs_powerd: self.usbc_needs_powerd,
            bdf: bdf.as_deref(),
        });
    }
}

pub fn spawn(effect_tx: Sender<DgpuEffect>) -> DgpuHandle {
    let view = DgpuViewHandle::new();
    let (tx, rx) = mpsc::channel();
    let handle = DgpuHandle {
        tx: tx.clone(),
        view: view.clone(),
        has_dgpu: super::has_discrete_gpu(),
    };
    let service = Service::new(view, effect_tx, tx);
    let _ = thread::Builder::new()
        .name("gigamate-dgpu-service".into())
        .spawn(move || service.run(rx));
    handle
}
