//! Published dGPU power view schema (`gpu.power.view` and `snapshot.dgpu.power`).
//!
//! Field names and string codes are normative from the power-session spec
//! §3.2. Serialization is manual (`JsonValue`) because the project has no
//! serde dependency.

#![allow(dead_code)]

use gigamate_common::json::JsonValue;

/// Schema version embedded in every published [`PowerView`].
pub const POWER_VIEW_SCHEMA: u32 = 1;

/// `desired` values.
pub const DESIRED_ON: &str = "on";
pub const DESIRED_OFF: &str = "off";

/// `gate_block_reason` values (besides `null`).
pub const GATE_BLOCK_UNSUPPORTED: &str = "unsupported";
pub const GATE_BLOCK_WEDGED: &str = "wedged";
pub const GATE_BLOCK_BOOT_SETTLE: &str = "boot_settle";
pub const GATE_BLOCK_EXTERNAL_TRANSITION: &str = "external_transition";

/// Outcome reason codes from §3.2.
pub const REASON_COMPLETED: &str = "completed";
pub const REASON_KEPT_ON: &str = "kept_on";
pub const REASON_AC_ONLINE: &str = "ac_online";
pub const REASON_MODE_CHANGED: &str = "mode_changed";
pub const REASON_DISMISSED: &str = "dismissed";
pub const REASON_NEW_HOLDER: &str = "new_holder";
pub const REASON_PROTECTED_HOLDER: &str = "protected_holder";
pub const REASON_UNATTRIBUTED: &str = "unattributed";
pub const REASON_UNVERIFIED: &str = "unverified";
pub const REASON_DISPLAY_CONNECTED: &str = "display_connected";
pub const REASON_CLOSE_FAILED: &str = "close_failed";
pub const REASON_WAIT_RELEASE_TIMEOUT: &str = "wait_release_timeout";
pub const REASON_WAIT_SUSPEND_TIMEOUT: &str = "wait_suspend_timeout";
pub const REASON_RAIL_FAILED: &str = "rail_failed";
pub const REASON_WEDGED: &str = "wedged";

/// Normative operation step IDs.
pub const STEP_VALIDATE: &str = "validate";
pub const STEP_CLOSE_APPS: &str = "close_apps";
pub const STEP_WAIT_RELEASE: &str = "wait_release";
pub const STEP_WAIT_SUSPEND: &str = "wait_suspend";
pub const STEP_CUT_RAIL: &str = "cut_rail";
pub const STEP_VERIFY_OFF: &str = "verify_off";
pub const STEP_VERIFY_INPUTS: &str = "verify_inputs";
pub const STEP_RESTORE_RAIL: &str = "restore_rail";
pub const STEP_RESCAN_PCI: &str = "rescan_pci";
pub const STEP_VERIFY_ON: &str = "verify_on";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HolderSource {
    ProcFd,
    ProcMaps,
    DrmClients,
    NvidiaClients,
    Nvml,
}

impl HolderSource {
    pub const ALL: [HolderSource; 5] = [
        HolderSource::ProcFd,
        HolderSource::ProcMaps,
        HolderSource::DrmClients,
        HolderSource::NvidiaClients,
        HolderSource::Nvml,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HolderSource::ProcFd => "proc_fd",
            HolderSource::ProcMaps => "proc_maps",
            HolderSource::DrmClients => "drm_clients",
            HolderSource::NvidiaClients => "nvidia_clients",
            HolderSource::Nvml => "nvml",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanCompleteness {
    Complete,
    Partial,
    Unavailable,
}

impl ScanCompleteness {
    pub fn as_str(self) -> &'static str {
        match self {
            ScanCompleteness::Complete => "complete",
            ScanCompleteness::Partial => "partial",
            ScanCompleteness::Unavailable => "unavailable",
        }
    }
}

impl Default for ScanCompleteness {
    fn default() -> Self {
        ScanCompleteness::Unavailable
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_ticks: u64,
}

impl Default for ProcessIdentity {
    fn default() -> Self {
        Self {
            pid: 0,
            start_ticks: 0,
        }
    }
}

impl ProcessIdentity {
    pub fn new(pid: u32, start_ticks: u64) -> Self {
        Self { pid, start_ticks }
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("pid", JsonValue::Int(self.pid as i64)),
            ("start_ticks", JsonValue::Int(self.start_ticks as i64)),
        ])
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderProcess {
    pub pid: u32,
    pub start_ticks: u64,
    pub uid: u32,
    pub name: String,
    pub exe: Option<String>,
    pub cmdline: String,
    pub protected: bool,
    pub sources: Vec<HolderSource>,
}

impl HolderProcess {
    pub fn identity(&self) -> ProcessIdentity {
        ProcessIdentity::new(self.pid, self.start_ticks)
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("pid", JsonValue::Int(self.pid as i64)),
            ("start_ticks", JsonValue::Int(self.start_ticks as i64)),
            ("uid", JsonValue::Int(self.uid as i64)),
            ("name", JsonValue::Str(self.name.clone())),
            ("exe", opt_str(&self.exe)),
            ("cmdline", JsonValue::Str(self.cmdline.clone())),
            ("protected", JsonValue::Bool(self.protected)),
            ("sources", sources_json(&self.sources)),
        ])
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderApp {
    pub key: String,
    pub name: String,
    pub unit: Option<String>,
    pub protected: bool,
    pub closable: bool,
    pub processes: Vec<HolderProcess>,
}

impl HolderApp {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("key", JsonValue::Str(self.key.clone())),
            ("name", JsonValue::Str(self.name.clone())),
            ("unit", opt_str(&self.unit)),
            ("protected", JsonValue::Bool(self.protected)),
            ("closable", JsonValue::Bool(self.closable)),
            (
                "processes",
                JsonValue::Array(self.processes.iter().map(HolderProcess::to_json).collect()),
            ),
        ])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderScan {
    pub captured_at_ms: i64,
    pub age_ms: i64,
    pub completeness: ScanCompleteness,
    pub missing_sources: Vec<HolderSource>,
    pub unattributed: bool,
    pub apps: Vec<HolderApp>,
}

impl Default for HolderScan {
    fn default() -> Self {
        Self::empty()
    }
}

impl HolderScan {
    pub fn empty() -> Self {
        Self {
            captured_at_ms: 0,
            age_ms: 0,
            completeness: ScanCompleteness::Unavailable,
            missing_sources: Vec::new(),
            unattributed: false,
            apps: Vec::new(),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("captured_at_ms", JsonValue::Int(self.captured_at_ms)),
            ("age_ms", JsonValue::Int(self.age_ms)),
            (
                "completeness",
                JsonValue::Str(self.completeness.as_str().into()),
            ),
            ("missing_sources", sources_json(&self.missing_sources)),
            ("unattributed", JsonValue::Bool(self.unattributed)),
            (
                "apps",
                JsonValue::Array(self.apps.iter().map(HolderApp::to_json).collect()),
            ),
        ])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionTrigger {
    AutoBattery,
    ManualOff,
}

impl Default for SessionTrigger {
    fn default() -> Self {
        SessionTrigger::AutoBattery
    }
}

impl SessionTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionTrigger::AutoBattery => "auto_battery",
            SessionTrigger::ManualOff => "manual_off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionState {
    Prompt,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl Default for SessionState {
    fn default() -> Self {
        SessionState::Prompt
    }
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Prompt => "prompt",
            SessionState::Running => "running",
            SessionState::Succeeded => "succeeded",
            SessionState::Failed => "failed",
            SessionState::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionBlocker {
    Display,
    Protected,
    Unattributed,
    Unverified,
}

impl SessionBlocker {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionBlocker::Display => "display",
            SessionBlocker::Protected => "protected",
            SessionBlocker::Unattributed => "unattributed",
            SessionBlocker::Unverified => "unverified",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptView {
    pub blockers: Vec<SessionBlocker>,
    pub can_confirm: bool,
    pub can_close_apps: bool,
    pub closing_apps: Vec<String>,
    pub notice: Option<String>,
}

impl PromptView {
    pub fn new(blockers: Vec<SessionBlocker>) -> Self {
        Self {
            can_confirm: blockers.is_empty(),
            blockers,
            can_close_apps: false,
            closing_apps: Vec::new(),
            notice: None,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("blockers", blockers_json(&self.blockers)),
            ("can_confirm", JsonValue::Bool(self.can_confirm)),
            ("can_close_apps", JsonValue::Bool(self.can_close_apps)),
            ("closing_apps", str_array_json(&self.closing_apps)),
            ("notice", opt_str(&self.notice)),
        ])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepStatus {
    Pending,
    Active,
    Done,
    Failed,
    Skipped,
}

impl Default for StepStatus {
    fn default() -> Self {
        StepStatus::Pending
    }
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Pending => "pending",
            StepStatus::Active => "active",
            StepStatus::Done => "done",
            StepStatus::Failed => "failed",
            StepStatus::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepView {
    pub id: String,
    pub label: String,
    pub status: StepStatus,
    pub detail: Option<String>,
}

impl Default for StepView {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            status: StepStatus::Pending,
            detail: None,
        }
    }
}

impl StepView {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            status: StepStatus::Pending,
            detail: None,
        }
    }

    pub fn with_status(mut self, status: StepStatus) -> Self {
        self.status = status;
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("id", JsonValue::Str(self.id.clone())),
            ("label", JsonValue::Str(self.label.clone())),
            ("status", JsonValue::Str(self.status.as_str().into())),
            ("detail", opt_str(&self.detail)),
        ])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationKind {
    Off,
    On,
}

impl Default for OperationKind {
    fn default() -> Self {
        OperationKind::Off
    }
}

impl OperationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OperationKind::Off => "off",
            OperationKind::On => "on",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationPhase {
    Queued,
    Validate,
    CloseApps,
    WaitRelease,
    WaitSuspend,
    CutRail,
    VerifyOff,
    VerifyInputs,
    RestoreRail,
    RescanPci,
    VerifyOn,
    Done,
}

impl Default for OperationPhase {
    fn default() -> Self {
        OperationPhase::Queued
    }
}

impl OperationPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            OperationPhase::Queued => "queued",
            OperationPhase::Validate => STEP_VALIDATE,
            OperationPhase::CloseApps => STEP_CLOSE_APPS,
            OperationPhase::WaitRelease => STEP_WAIT_RELEASE,
            OperationPhase::WaitSuspend => STEP_WAIT_SUSPEND,
            OperationPhase::CutRail => STEP_CUT_RAIL,
            OperationPhase::VerifyOff => STEP_VERIFY_OFF,
            OperationPhase::VerifyInputs => STEP_VERIFY_INPUTS,
            OperationPhase::RestoreRail => STEP_RESTORE_RAIL,
            OperationPhase::RescanPci => STEP_RESCAN_PCI,
            OperationPhase::VerifyOn => STEP_VERIFY_ON,
            OperationPhase::Done => "done",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationView {
    pub id: String,
    pub kind: OperationKind,
    pub phase: OperationPhase,
    pub started_at_ms: i64,
    pub steps: Vec<StepView>,
}

impl Default for OperationView {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: OperationKind::Off,
            phase: OperationPhase::Queued,
            started_at_ms: 0,
            steps: Vec::new(),
        }
    }
}

impl OperationView {
    pub fn new(
        id: impl Into<String>,
        kind: OperationKind,
        started_at_ms: i64,
        steps: Vec<StepView>,
    ) -> Self {
        Self {
            id: id.into(),
            kind,
            phase: OperationPhase::Queued,
            started_at_ms,
            steps,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("id", JsonValue::Str(self.id.clone())),
            ("kind", JsonValue::Str(self.kind.as_str().into())),
            ("phase", JsonValue::Str(self.phase.as_str().into())),
            ("started_at_ms", JsonValue::Int(self.started_at_ms)),
            (
                "steps",
                JsonValue::Array(self.steps.iter().map(StepView::to_json).collect()),
            ),
        ])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutcomeKind {
    Succeeded,
    Failed,
    Cancelled,
}

impl OutcomeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeKind::Succeeded => "succeeded",
            OutcomeKind::Failed => "failed",
            OutcomeKind::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub kind: OutcomeKind,
    pub reason: String,
    pub message: String,
    pub retryable: bool,
    pub at_ms: i64,
}

impl Outcome {
    pub fn new(
        kind: OutcomeKind,
        reason: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        at_ms: i64,
    ) -> Self {
        Self {
            kind,
            reason: reason.into(),
            message: message.into(),
            retryable,
            at_ms,
        }
    }

    pub fn succeeded(
        reason: impl Into<String>,
        message: impl Into<String>,
        at_ms: i64,
    ) -> Self {
        Self::new(OutcomeKind::Succeeded, reason, message, false, at_ms)
    }

    pub fn failed(
        reason: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        at_ms: i64,
    ) -> Self {
        Self::new(OutcomeKind::Failed, reason, message, retryable, at_ms)
    }

    pub fn cancelled(
        reason: impl Into<String>,
        message: impl Into<String>,
        at_ms: i64,
    ) -> Self {
        Self::new(OutcomeKind::Cancelled, reason, message, false, at_ms)
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("kind", JsonValue::Str(self.kind.as_str().into())),
            ("reason", JsonValue::Str(self.reason.clone())),
            ("message", JsonValue::Str(self.message.clone())),
            ("retryable", JsonValue::Bool(self.retryable)),
            ("at_ms", JsonValue::Int(self.at_ms)),
        ])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerSession {
    pub id: String,
    pub revision: u64,
    pub trigger: SessionTrigger,
    pub target_mode: String,
    pub state: SessionState,
    pub prompt: Option<PromptView>,
    pub operation: Option<OperationView>,
    pub outcome: Option<Outcome>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl Default for PowerSession {
    fn default() -> Self {
        Self {
            id: String::new(),
            revision: 0,
            trigger: SessionTrigger::AutoBattery,
            target_mode: String::new(),
            state: SessionState::Prompt,
            prompt: None,
            operation: None,
            outcome: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }
}

impl PowerSession {
    pub fn new(
        id: impl Into<String>,
        trigger: SessionTrigger,
        target_mode: impl Into<String>,
        created_at_ms: i64,
    ) -> Self {
        Self {
            id: id.into(),
            revision: 0,
            trigger,
            target_mode: target_mode.into(),
            state: SessionState::Prompt,
            prompt: None,
            operation: None,
            outcome: None,
            created_at_ms,
            updated_at_ms: created_at_ms,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("id", JsonValue::Str(self.id.clone())),
            ("revision", JsonValue::Int(self.revision as i64)),
            ("trigger", JsonValue::Str(self.trigger.as_str().into())),
            ("target_mode", JsonValue::Str(self.target_mode.clone())),
            ("state", JsonValue::Str(self.state.as_str().into())),
            (
                "prompt",
                opt_json(&self.prompt, PromptView::to_json),
            ),
            (
                "operation",
                opt_json(&self.operation, OperationView::to_json),
            ),
            ("outcome", opt_json(&self.outcome, Outcome::to_json)),
            ("created_at_ms", JsonValue::Int(self.created_at_ms)),
            ("updated_at_ms", JsonValue::Int(self.updated_at_ms)),
        ])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerView {
    pub schema: u32,
    pub revision: u64,
    pub generated_at_ms: i64,
    pub ac_online: bool,
    pub mode: String,
    pub desired: String,
    pub deferral: bool,
    pub gate_ready: bool,
    pub gate_block_reason: Option<String>,
    /// Milliseconds remaining before the automatic D3cold power-off, when the
    /// battery auto-off countdown is running.
    pub auto_off_in_ms: Option<i64>,
    pub gated: bool,
    pub runtime_status: Option<String>,
    pub displays: Vec<String>,
    pub holders: HolderScan,
    pub session: Option<PowerSession>,
    pub last_result: Option<Outcome>,
}

impl Default for PowerView {
    fn default() -> Self {
        Self::empty()
    }
}

impl PowerView {
    /// Minimal schema-valid view with no session or scan results.
    pub fn empty() -> Self {
        Self {
            schema: POWER_VIEW_SCHEMA,
            revision: 0,
            generated_at_ms: 0,
            ac_online: false,
            mode: "auto".to_string(),
            desired: DESIRED_ON.to_string(),
            deferral: false,
            gate_ready: false,
            gate_block_reason: None,
            auto_off_in_ms: None,
            gated: false,
            runtime_status: None,
            displays: Vec::new(),
            holders: HolderScan::empty(),
            session: None,
            last_result: None,
        }
    }

    fn fields(&self) -> Vec<(&'static str, JsonValue)> {
        vec![
            ("schema", JsonValue::Int(self.schema as i64)),
            ("revision", JsonValue::Int(self.revision as i64)),
            ("generated_at_ms", JsonValue::Int(self.generated_at_ms)),
            ("ac_online", JsonValue::Bool(self.ac_online)),
            ("mode", JsonValue::Str(self.mode.clone())),
            ("desired", JsonValue::Str(self.desired.clone())),
            ("deferral", JsonValue::Bool(self.deferral)),
            ("gate_ready", JsonValue::Bool(self.gate_ready)),
            ("gate_block_reason", opt_str(&self.gate_block_reason)),
            (
                "auto_off_in_ms",
                self.auto_off_in_ms
                    .map(JsonValue::Int)
                    .unwrap_or(JsonValue::Null),
            ),
            ("gated", JsonValue::Bool(self.gated)),
            ("runtime_status", opt_str(&self.runtime_status)),
            ("displays", str_array_json(&self.displays)),
            ("holders", self.holders.to_json()),
            (
                "session",
                opt_json(&self.session, PowerSession::to_json),
            ),
            (
                "last_result",
                opt_json(&self.last_result, Outcome::to_json),
            ),
        ]
    }

    /// The `PowerView` object embedded in snapshots (`snapshot.dgpu.power`).
    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(self.fields())
    }

    /// Full fast RPC response for `gpu.power.view`: `{ "ok": true, ...PowerView }`.
    pub fn to_rpc_json(&self) -> JsonValue {
        let mut pairs = vec![("ok", JsonValue::Bool(true))];
        pairs.extend(self.fields());
        JsonValue::obj(pairs)
    }
}

fn opt_str(value: &Option<String>) -> JsonValue {
    match value {
        Some(s) => JsonValue::Str(s.clone()),
        None => JsonValue::Null,
    }
}

fn opt_json<T>(value: &Option<T>, f: impl FnOnce(&T) -> JsonValue) -> JsonValue {
    match value {
        Some(v) => f(v),
        None => JsonValue::Null,
    }
}

fn str_array_json(items: &[String]) -> JsonValue {
    JsonValue::Array(
        items
            .iter()
            .map(|s| JsonValue::Str(s.clone()))
            .collect(),
    )
}

fn sources_json(items: &[HolderSource]) -> JsonValue {
    JsonValue::Array(
        items
            .iter()
            .map(|s| JsonValue::Str(s.as_str().into()))
            .collect(),
    )
}

fn blockers_json(items: &[SessionBlocker]) -> JsonValue {
    JsonValue::Array(
        items
            .iter()
            .map(|b| JsonValue::Str(b.as_str().into()))
            .collect(),
    )
}
