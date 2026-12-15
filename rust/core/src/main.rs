//! GigaMate core daemon (Rust) — owns the always-on automation and SNI tray.

mod acpi;
mod automation;
mod backlight;
mod battery;
mod battery_estimator;
mod cpu_power;
mod cpu_topology;
mod dgpu;
mod discovery;
mod display_refresh;
mod games;
mod hid;
mod hotkeys;
mod idle;
mod ipc;
mod json;
mod nvrm;
mod osd;
mod ppd;
mod powerd_client;
mod profiles;
mod rpc;
mod sleep;
mod sni;
mod telemetry;
mod updates;
mod usbc;
mod usbc_sysfs;
mod world;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gigamate_common::config_store;
use gigamate_common::inotify::InotifyWatcher;
use gigamate_common::wake_pipe::WakePipe;
use gigamate_common::Json;
use json::JsonValue;

pub(crate) const VERSION: &str = match option_env!("GIGAMATE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

const POLL_AC_SEC: f64 = 5.0;
const POLL_BATTERY_SEC: f64 = 15.0;
/// Cadence for the session-idle probe that gates the lights-off window
/// (`backlight::lights_off_idle_ms`); a Mutter/ScreenSaver GetIdletime call
/// is cheap but not free, and poll() wakes every few seconds.
const LIGHTS_OFF_IDLE_PROBE_SEC: f64 = 5.0;
const UPDATE_INTERVAL_SEC: f64 = 24.0 * 3600.0;
const BACKLIGHT_STEPS: [i64; 4] = [0, 15, 50, 100];

pub(crate) fn wall_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
pub(crate) fn monotonic() -> f64 {
    use std::sync::OnceLock;
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    BASE.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
}

fn local_minute() -> Option<u32> {
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as libc::time_t;
    unsafe {
        let mut local: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&timestamp, &mut local).is_null() {
            None
        } else {
            Some((local.tm_hour * 60 + local.tm_min) as u32)
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
/// Write side of the wake pipe; `-1` until main creates it. The signal handler
/// writes one byte so a `poll(2)` wait returns immediately on SIGTERM/SIGINT.
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x001;

extern "C" {
    fn signal(sig: i32, handler: usize);
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
}

extern "C" fn on_signal(_sig: i32) {
    STOP.store(true, Ordering::SeqCst);
    WakePipe::wake_raw(WAKE_FD.load(Ordering::Relaxed));
}

/// Unified event stream: listener channels are bridged into this one so the
/// main loop can block on a single queue instead of polling every 100 ms.
enum Event {
    Ipc(ipc::IpcRequest),
    Idle(idle::IdleEvent),
    Hotkey(String),
    Sleep(sleep::SleepEvent),
    Dgpu(dgpu::service::DgpuEffect),
}

fn bridge<T: Send + 'static>(
    rx: Receiver<T>,
    tx: Sender<Event>,
    wake: Option<WakePipe>,
    wrap: fn(T) -> Event,
) {
    let _ = std::thread::Builder::new()
        .name("gigamate-events".into())
        .spawn(move || {
            while let Ok(value) = rx.recv() {
                if tx.send(wrap(value)).is_err() {
                    break;
                }
                if let Some(ref w) = wake {
                    w.wake();
                }
            }
        });
}

// ──────────────────────────────────────────── config helpers ──

pub(crate) fn cfg_bool(cfg: &JsonValue, key: &str, default: bool) -> bool {
    cfg.get_bool(key).unwrap_or(default)
}
pub(crate) fn cfg_i64(cfg: &JsonValue, key: &str, default: i64) -> i64 {
    cfg.get_i64(key).unwrap_or(default)
}
pub(crate) fn cfg_str<'a>(cfg: &'a JsonValue, key: &str, default: &'a str) -> &'a str {
    cfg.get_str(key).unwrap_or(default)
}

// ──────────────────────────────────────────── runtime state ──

pub(crate) struct Runtime {
    pub(crate) cfg: JsonValue,
    pub(crate) automation: automation::AutomationState,
    pub(crate) backlight: backlight::BacklightState,
    pub(crate) acpi: acpi::Acpi,
    pub(crate) power_supply_dir: PathBuf,
    pub(crate) usbc: usbc::Usbc,
    pub(crate) dgpu: dgpu::service::DgpuHandle,
    pub(crate) meter: telemetry::PowerMeter,
    pub(crate) ecores: cpu_power::EfficiencyCoreController,
    pub(crate) profiles: Vec<profiles::ProfileInfo>,
    pub(crate) latest_version: Option<String>,
    update_checked_at: f64,
    last_usbc_poll: f64,
    last_dgpu_tick: f64,
    last_battery_eval: f64,
    tray: Option<sni::TrayHandle>,
    last_tooltip: String,
    last_icon: String,
    last_state_sig: String,
    pub(crate) last_charge_target: Option<i64>,
    last_ac_online: Option<bool>,
    idle_sig: Option<IdleSignature>,
    hotkey_specs: Option<Vec<hotkeys::HotkeySpec>>,
    last_idle_attempt: f64,
    last_hotkey_attempt: f64,
    last_acpi_attempt: f64,
    last_conflict_check: f64,
    conflicts: Vec<String>,
    external_switching: bool,
    suspended: bool,
    usbc_state_sig: String,
    bus: Option<zbus::blocking::Connection>,
    pub(crate) cached_capabilities: Option<JsonValue>,
    pub(crate) cached_lamparray_diag: Option<JsonValue>,
    pub(crate) idle_reset_pending: bool,
    /// Owned input-activity monitor: the idle-dim feature and the lights-off
    /// window both read idle time from it (see `probe_lights_idle_ms`).
    pub(crate) idle_monitor: Option<idle::IdleMonitor>,
    pub(crate) hotkeys: Option<hotkeys::HotkeyListener>,
    idle_tx: Sender<idle::IdleEvent>,
    hotkey_tx: Sender<String>,
    /// Cached session idle time for the lights-off window fallback (no evdev
    /// monitor), refreshed at most every `LIGHTS_OFF_IDLE_PROBE_SEC`.
    lights_idle_ms: Option<i64>,
    last_idle_probe: f64,
    pub(crate) last_battery_info: battery::BatteryInfo,
    /// Overview battery rate/ETA state (kept in the core so UI restarts
    /// never reset the smoothing window).
    pub(crate) battery_estimator: battery_estimator::BatteryEstimator,
    last_battery_sample: f64,
    /// AC/Battery internal display refresh-rate controller.
    pub(crate) display_refresh: display_refresh::DisplayRefresh,
    /// Profile requested by KDE/GNOME/GameMode through `gigamate-powerd`.
    pub(crate) powerd_request: Option<Arc<Mutex<Option<String>>>>,
    powerd_ppd_owned: bool,
    last_powerd_check: f64,
    last_powerd_sig: String,
}

/// The config values that decide whether the idle monitor must be restarted.
type IdleSignature = (bool, u32, bool, u16, u16, bool);

impl Runtime {
    fn new(idle_tx: Sender<idle::IdleEvent>, hotkey_tx: Sender<String>) -> Self {
        let cfg = config_store::load_config();
        let acpi = acpi::Acpi::new();
        let applied = acpi.get_profile().or_else(|| cfg.get_i64("acpi_profile"));
        let display_refresh = display_refresh::DisplayRefresh::from_config(&cfg);
        let mut rt = Runtime {
            cfg,
            automation: automation::AutomationState::new(applied),
            backlight: backlight::BacklightState::default(),
            acpi,
            power_supply_dir: PathBuf::from("/sys/class/power_supply"),
            usbc: usbc::Usbc::new(),
            dgpu: dgpu::service::DgpuHandle::disabled(),
            meter: telemetry::PowerMeter::new(),
            ecores: cpu_power::EfficiencyCoreController::new(cpu_topology::discover()),
            profiles: profiles::discover(),
            latest_version: None,
            update_checked_at: -UPDATE_INTERVAL_SEC,
            last_usbc_poll: 0.0,
            last_dgpu_tick: f64::NEG_INFINITY,
            last_battery_eval: 0.0,
            tray: None,
            last_tooltip: String::new(),
            last_icon: "gigamate".to_string(),
            last_state_sig: String::new(),
            last_charge_target: None,
            last_ac_online: None,
            idle_sig: None,
            hotkey_specs: None,
            last_idle_attempt: f64::NEG_INFINITY,
            last_hotkey_attempt: f64::NEG_INFINITY,
            last_acpi_attempt: f64::NEG_INFINITY,
            last_conflict_check: f64::NEG_INFINITY,
            conflicts: Vec::new(),
            external_switching: false,
            suspended: false,
            usbc_state_sig: String::new(),
            bus: None,
            cached_capabilities: None,
            cached_lamparray_diag: None,
            idle_reset_pending: false,
            idle_monitor: None,
            hotkeys: None,
            idle_tx,
            hotkey_tx,
            lights_idle_ms: None,
            last_idle_probe: f64::NEG_INFINITY,
            last_battery_info: battery::read_info(),
            battery_estimator: battery_estimator::BatteryEstimator::new(),
            last_battery_sample: f64::NEG_INFINITY,
            display_refresh,
            powerd_request: None,
            powerd_ppd_owned: false,
            last_powerd_check: f64::NEG_INFINITY,
            last_powerd_sig: String::new(),
        };
        rt.reload_config();
        // Startup apply: the EC may have reset to firmware defaults while the
        // daemon was down (Python's `_apply_on_startup`).
        rt.bootstrap();
        rt
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(acpi: acpi::Acpi, cfg: JsonValue) -> Self {
        let applied = acpi.get_profile().or_else(|| cfg.get_i64("acpi_profile"));
        let power_supply_dir = acpi.base_path().join("no-power-supply");
        let display_refresh = display_refresh::DisplayRefresh::from_config(&cfg);
        Runtime {
            cfg,
            automation: automation::AutomationState::new(applied),
            backlight: backlight::BacklightState::default(),
            acpi,
            power_supply_dir,
            usbc: usbc::Usbc::new(),
            dgpu: dgpu::service::DgpuHandle::disabled(),
            meter: telemetry::PowerMeter::new(),
            ecores: cpu_power::EfficiencyCoreController::new(cpu_topology::CpuTopology::default()),
            profiles: vec![
                profiles::ProfileInfo {
                    id: 0,
                    name: "Quiet".to_string(),
                    description: "Low fan noise".to_string(),
                },
                profiles::ProfileInfo {
                    id: 1,
                    name: "Balanced".to_string(),
                    description: "Balanced".to_string(),
                },
            ],
            latest_version: Some("9.9.9".to_string()),
            update_checked_at: 0.0,
            last_usbc_poll: 0.0,
            last_dgpu_tick: 0.0,
            last_battery_eval: 0.0,
            tray: None,
            last_tooltip: String::new(),
            last_icon: "gigamate".to_string(),
            last_state_sig: String::new(),
            last_charge_target: None,
            last_ac_online: None,
            idle_sig: None,
            hotkey_specs: None,
            last_idle_attempt: 0.0,
            last_hotkey_attempt: 0.0,
            last_acpi_attempt: 0.0,
            last_conflict_check: 0.0,
            conflicts: Vec::new(),
            external_switching: false,
            suspended: false,
            usbc_state_sig: String::new(),
            bus: None,
            cached_capabilities: None,
            cached_lamparray_diag: None,
            idle_reset_pending: false,
            idle_monitor: None,
            hotkeys: None,
            idle_tx: channel().0,
            hotkey_tx: channel().0,
            lights_idle_ms: None,
            last_idle_probe: f64::NEG_INFINITY,
            last_battery_info: battery::BatteryInfo::default(),
            battery_estimator: battery_estimator::BatteryEstimator::new(),
            last_battery_sample: f64::NEG_INFINITY,
            display_refresh,
            powerd_request: None,
            powerd_ppd_owned: false,
            last_powerd_check: f64::NEG_INFINITY,
            last_powerd_sig: String::new(),
        }
    }

    fn bootstrap(&mut self) {
        self.apply_hardware(false);
        let sync = cfg_bool(&self.cfg, "sync_system_power", false);
        // `daemon._current_acpi_profile` is seeded from config, and
        // `_apply_on_startup` passes it to `apply_hardware_settings`: the
        // persisted profile is re-applied even if the EC came up elsewhere.
        self.apply_profile_if_needed(sync);
        self.sync_ecores();
    }

    pub(crate) fn apply_cpu_power_for_profile(&self, profile_id: i64) {
        let _ = cpu_power::apply_for_profile(
            self.acpi.base_path(),
            &self.cfg,
            profile_id,
            self.usbc.active_cpu_budget_w(),
        );
    }

    pub(crate) fn sync_ecores(&mut self) {
        let on_battery = !self
            .last_ac_online
            .unwrap_or_else(gigamate_common::world::ac_online);
        self.ecores.sync(&self.cfg, on_battery);
    }

    pub(crate) fn request_quit(&self) {
        STOP.store(true, Ordering::SeqCst);
    }

    pub(crate) fn reload_config(&mut self) {
        self.cfg = config_store::load_config();
        self.display_refresh.reload(&self.cfg);
        if let Some(p) = self.cfg.get_i64("acpi_profile") {
            if (0..=3).contains(&p) && self.automation.applied() != Some(p) {
                self.automation.mark_synced(p, monotonic());
            }
        }
    }

    /// Force the next `sync_powerd` tick to push the policy to the daemon.
    pub(crate) fn push_powerd_config(&mut self) {
        self.last_powerd_sig.clear();
        self.sync_powerd(monotonic());
    }

    /// Push `system_power` intent to `gigamate-powerd` when it changed, and
    /// refresh the native-PPD ownership flag at most every 30 s.
    fn sync_powerd(&mut self, mono: f64) {
        let sig = format!(
            "{}:{}",
            self.cfg.get_i64("acpi_profile").unwrap_or(-1),
            self.cfg
                .get("system_power")
                .map(|v| v.render())
                .unwrap_or_default()
        );
        if sig != self.last_powerd_sig && powerd_client::push_config(&self.cfg) {
            self.last_powerd_sig = sig;
        }
        if mono - self.last_powerd_check >= 30.0 {
            self.last_powerd_check = mono;
            self.powerd_ppd_owned = ppd::native_ppd_owner();
            self.automation.set_native_ppd_owner(self.powerd_ppd_owned);
        }
    }

    /// Re-check native PPD ownership immediately (after a takeover).
    pub(crate) fn refresh_powerd_state(&mut self) {
        self.powerd_ppd_owned = ppd::native_ppd_owner();
        self.automation.set_native_ppd_owner(self.powerd_ppd_owned);
        self.last_powerd_check = monotonic();
    }

    /// Apply a profile requested by KDE/GNOME/GameMode through powerd.
    ///
    /// Never syncs back to the system profile: the request already came from
    /// the system, so echoing it would loop through `Set(ActiveProfile)`.
    fn handle_powerd_request(&mut self) {
        let Some(slot) = self.powerd_request.clone() else {
            return;
        };
        let requested = slot.lock().ok().and_then(|mut guard| guard.take());
        let Some(name) = requested else {
            return;
        };
        let Some(id) = ppd::fan_profile_for_name(&name) else {
            return;
        };
        let high_ok =
            !world::gate_gated() && cfg_str(&self.cfg, "dgpu_power_mode", "optimus") != "eco";
        if matches!(id, 2 | 3) && !high_ok {
            return;
        }
        self.apply_profile(id, false, false);
        self.automation.mark_synced(id, monotonic());
    }

    /// React to filesystem events drained from `InotifyWatcher`.
    /// Returns `true` when the main loop should wake immediately and run
    /// `poll()` + `sync_listeners()`.
    fn handle_inotify_events(&mut self, events: &[String]) -> bool {
        let mut ac_changed = false;
        let mut config_changed = false;
        for name in events {
            if name == "ac-event" {
                ac_changed = true;
            } else if name == "config.json" {
                config_changed = true;
            }
        }
        if !ac_changed && !config_changed {
            return false;
        }
        if config_changed {
            let prev_rgb = (
                backlight::is_enabled(&self.cfg),
                backlight::effective_hex(&self.cfg),
                backlight::effective_pct(&self.cfg),
            );
            self.reload_config();
            self.reconcile_lights_off();
            let next_rgb = (
                backlight::is_enabled(&self.cfg),
                backlight::effective_hex(&self.cfg),
                backlight::effective_pct(&self.cfg),
            );
            if next_rgb != prev_rgb && !self.backlight.dimmed {
                let action = if !next_rgb.0 {
                    backlight::BacklightAction::Off
                } else {
                    backlight::BacklightAction::Set {
                        hex: next_rgb.1,
                        pct: next_rgb.2.max(1),
                    }
                };
                self.apply_backlight(Some(action));
            }
            self.reconcile_charge_limit(false);
            self.last_usbc_poll = 0.0;
            self.last_dgpu_tick = f64::NEG_INFINITY;
        }
        if ac_changed {
            self.last_usbc_poll = 0.0;
            self.last_dgpu_tick = f64::NEG_INFINITY;
        }
        true
    }

    fn profile_name(&self, id: i64) -> String {
        profiles::name_for(&self.profiles, id)
    }

    pub(crate) fn open_center(&self) {
        if ipc::activate_center() {
            return;
        }
        spawn_center();
    }

    fn tooltip(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let cpu_pkg_w = self
            .meter
            .snapshot(monotonic())
            .get_f64("cpu_w")
            .filter(|w| w.is_finite());
        if !self.dgpu.is_transitioning() {
            if let Some(state) = self.acpi.read_state() {
                if let Some(t) = state.temp_cpu {
                    match cpu_pkg_w {
                        Some(w) => parts.push(format!("CPU: {t} C ({w:.1} W)")),
                        None => parts.push(format!("CPU: {t} C")),
                    }
                } else if let Some(t) = state.temp_socket {
                    match cpu_pkg_w {
                        Some(w) => parts.push(format!("Socket: {t} C ({w:.1} W)")),
                        None => parts.push(format!("Socket: {t} C")),
                    }
                } else if let Some(w) = cpu_pkg_w {
                    parts.push(format!("CPU: {w:.1} W"));
                }
                if let Some(f) = state.fan1_rpm {
                    parts.push(format!("Fan: {f} RPM"));
                }
                if let Some(d) = state.duty_cpu {
                    parts.push(format!("{d}%"));
                }
                if let Some(p) = state.profile {
                    parts.push(format!("Profile: {}", self.profile_name(p)));
                }
            }
        }
        let gpu = world::gpu_info();
        if gpu.present {
            parts.push(format!("dGPU: {}", gpu.short_status()));
        }
        let info = battery::read_info();
        if info.present {
            let ac = if info.ac_online { "AC" } else { "Bat" };
            let est = self.battery_estimator.snapshot();
            let rate_str = est
                .get_f64("rate_w")
                .filter(|w| w.is_finite() && w.abs() >= 0.1)
                .map(|w| {
                    if w > 0.0 {
                        format!("+{w:.1} W")
                    } else {
                        format!("{:.1} W", w.abs())
                    }
                });
            let eta_str = est
                .get_f64("eta_minutes")
                .filter(|m| m.is_finite() && *m >= 1.0)
                .map(|m| {
                    let mins = m.round() as i64;
                    let h = mins / 60;
                    let rem = mins % 60;
                    if h > 0 {
                        format!("{h}h {rem:02}m")
                    } else {
                        format!("{rem}m")
                    }
                });
            let mut detail = vec![ac.to_string()];
            if cfg_bool(&self.cfg, "charge_topup_active", false) {
                detail.push("100% Top-Up".to_string());
            }
            if let Some(r) = rate_str {
                detail.push(r);
            }
            if let Some(e) = eta_str {
                detail.push(e);
            }
            parts.push(format!("Batt: {}% ({})", info.capacity, detail.join(" · ")));
        }
        if parts.is_empty() {
            "GigaMate".into()
        } else {
            parts.join("  |  ")
        }
    }

    /// `daemon.tray_icon_key`: dGPU variant plus the update badge.
    fn icon_key(&self) -> &'static str {
        let base = world::gpu_info().icon_key();
        if self.latest_version.is_some() {
            match base {
                "gigamate" => "gigamate-update",
                "gigamate-nvidia" => "gigamate-nvidia-update",
                "gigamate-amd" => "gigamate-amd-update",
                other => other,
            }
        } else {
            base
        }
    }

    fn publish_state(&mut self) {
        let info = if self.dgpu.is_transitioning() {
            self.last_battery_info.clone()
        } else {
            battery::read_info()
        };
        let ac = if info.present { Some(info.ac_online) } else { None };
        let applied = if self.dgpu.is_transitioning() {
            Some(self.automation.applied().unwrap_or(0))
        } else {
            self.acpi.get_profile().or(Some(self.automation.applied().unwrap_or(0)))
        };
        let pairs = |wall: Option<f64>| {
            let mut items = vec![("version".to_string(), Json::Str(VERSION.to_string()))];
            if let Some(wall) = wall {
                items.push(("wall_ts".to_string(), Json::Float(wall)));
            }
            items.extend([
                (
                    "ac_online".to_string(),
                    match ac { Some(v) => Json::Bool(v), None => Json::Null },
                ),
                (
                    "profile_applied".to_string(),
                    match applied { Some(v) => Json::Num(v), None => Json::Null },
                ),
                ("pending_ac_profile".to_string(), Json::Null),
                ("idle_dimmed".to_string(), Json::Bool(self.backlight.dimmed)),
                ("lights_off".to_string(), Json::Bool(self.backlight.lights_off)),
                ("gated_off".to_string(), Json::Bool(world::gate_gated())),
                (
                    "transition_running".to_string(),
                    Json::Bool(world::transition_running()),
                ),
                (
                    "usbc_fast_poll".to_string(),
                    Json::Bool(self.usbc.fast_poll_needed()),
                ),
            ]);
            items
        };
        // Change detection: the state file is a signal, not a heartbeat.
        let sig = Json::Obj(pairs(None)).render();
        if sig == self.last_state_sig {
            return;
        }
        self.last_state_sig = sig;
        let obj = Json::Obj(pairs(Some(wall_now())));
        let _ = world::write_atomic(&world::state_path(), &obj.render());
    }

    fn apply_backlight(&self, action: Option<backlight::BacklightAction>) {
        let Some(action) = action else { return };
        let Some(keyboard) = hid::find_keyboard() else { return };
        // `reconcile_lights_off` is authoritative for `lights_off`: it already
        // knows about manual overrides and the idle gate, so do not re-derive
        // it from the wall clock here (that re-derivation is what used to
        // stomp manual sets inside the window).
        let lights_off = self.backlight.lights_off;
        match action {
            backlight::BacklightAction::Off => {
                let _ = keyboard.set_rgb(0, 0, 0, 0);
            }
            backlight::BacklightAction::Set { .. } if lights_off => {
                let _ = keyboard.set_rgb(0, 0, 0, 0);
            }
            backlight::BacklightAction::Set { hex, pct } => {
                if let Some((r, g, b)) = backlight::color_for(&hex) {
                    let _ = keyboard.set_rgb(r, g, b, pct);
                }
            }
        }
    }

    pub(crate) fn reconcile_lights_off(&mut self) {
        let Some(minute) = local_minute() else { return };
        let idle_ms = self.probe_lights_idle_ms();
        let action =
            backlight::reconcile_lights_off(&mut self.backlight, &self.cfg, minute, idle_ms);
        self.apply_backlight(action);
    }

    /// Restore an idle-dimmed backlight immediately when `idle_off_enabled` is
    /// turned off or `idle_keep_on_ac` is turned on while on AC (unless the
    /// daily lights-off window is currently holding it off).
    pub(crate) fn reconcile_idle_dim(&mut self) {
        if !self.backlight.dimmed || self.backlight.lights_off {
            return;
        }
        let idle_enabled = cfg_bool(&self.cfg, "idle_off_enabled", false);
        let keep_on_ac = cfg_bool(&self.cfg, "idle_keep_on_ac", false);
        let on_ac = world::ac_online();
        if !idle_enabled || (keep_on_ac && on_ac) {
            let action = backlight::on_active(&mut self.backlight, &self.cfg);
            self.apply_backlight(action);
        }
    }

    /// `hardware.apply_hardware_settings`: profile, charge cap and keyboard,
    /// with independent error domains (each block is best-effort).
    pub(crate) fn apply_hardware(&mut self, force_keyboard: bool) {
        self.reload_config();
        self.reconcile_lights_off();
        // Startup/resume always re-assert the cap: the EC may have forgotten it
        // across a power loss or suspend, and the in-process cache would skip it.
        self.reconcile_charge_limit(true);

        if cfg_bool(&self.cfg, "startup_apply", false) || force_keyboard {
            let Some(keyboard) = hid::find_keyboard() else { return };
            if !backlight::is_enabled(&self.cfg) || self.backlight.lights_off {
                let _ = keyboard.set_rgb(0, 0, 0, 0);
            } else {
                let pct = backlight::effective_pct(&self.cfg).max(1);
                if let Some((r, g, b)) = backlight::color_for(&backlight::effective_hex(&self.cfg)) {
                    let _ = keyboard.set_rgb(r, g, b, pct);
                }
            }
        }
    }

    /// Apply the persisted profile once (startup / resume parity). Skips the
    /// write when the EC already reports the target, like `hardware.py`.
    pub(crate) fn apply_profile_if_needed(&mut self, sync_system: bool) {
        let Some(target) = self.cfg.get_i64("acpi_profile") else {
            return;
        };
        if !(0..=3).contains(&target) {
            return;
        }
        let wrote = if self.acpi.get_profile() == Some(target) {
            false
        } else {
            self.acpi.set_profile(target)
        };
        if sync_system {
            ppd::set_profile(ppd::name_for_fan_profile(target));
        }
        if wrote && sync_system {
            self.automation.mark_synced(target, monotonic());
        }
        self.apply_cpu_power_for_profile(target);
    }

    /// Keep the EC's charge ceiling aligned with config (`hardware.py` §2).
    /// Reads the live sysfs ceiling before skipping so external or EC resets
    /// (e.g. a temporary 100% policy written outside this process) are healed
    /// on the next poll; `force` writes unconditionally (startup/resume/RPC).
    pub(crate) fn reconcile_charge_limit(&mut self, force: bool) {
        let acpi_dir = self.acpi.base_path();
        let Some(current) = battery::probe_charge_limit_in(acpi_dir, &self.power_supply_dir) else {
            return;
        };
        let topup = cfg_bool(&self.cfg, "charge_topup_active", false);
        let target = if topup {
            Some(100)
        } else if cfg_bool(&self.cfg, "charge_limit_enabled", false) {
            // Python applies the stored cap only while the limit is enabled;
            // auto-calibration alone never raises the ceiling.
            Some(cfg_i64(&self.cfg, "charge_limit", 80).clamp(40, 100))
        } else {
            None
        };
        let Some(target) = target else {
            self.last_charge_target = None;
            return;
        };
        if !force && current == target && self.last_charge_target == Some(target) {
            return;
        }
        if battery::apply_charge_limit_in(target, acpi_dir, &self.power_supply_dir) {
            self.last_charge_target = Some(target);
        }
    }

    pub(crate) fn apply_profile(&mut self, profile_id: i64, sync_system: bool, quiet: bool) {
        if !self.acpi.set_profile(profile_id) {
            return;
        }
        self.apply_cpu_power_for_profile(profile_id);
        let _ = config_store::patch_config(&JsonValue::obj(vec![(
            "acpi_profile",
            JsonValue::Int(profile_id),
        )]));
        if sync_system {
            ppd::set_profile(ppd::name_for_fan_profile(profile_id));
            self.automation.mark_synced(profile_id, monotonic());
        }
        if cfg_bool(&self.cfg, "profile_rgb_enabled", false)
            && backlight::is_enabled(&self.cfg)
        {
            let hex = backlight::profile_hex(&self.cfg, profile_id);
            let _ = config_store::patch_config(&JsonValue::obj(vec![(
                "rgb_hex",
                JsonValue::Str(hex.clone()),
            )]));
            self.reload_config();
            self.apply_backlight(Some(backlight::BacklightAction::Set {
                hex,
                pct: backlight::effective_pct(&self.cfg).max(1),
            }));
            // Keep the new profile colour visible for a full idle timeout.
            self.backlight.dimmed = false;
            self.idle_reset_pending = true;
        }
        if !quiet {
            let name = self.profile_name(profile_id);
            let desc = profiles::description_for(&self.profiles, profile_id);
            osd::show_profile(&name, &desc, "preferences-system-power-management");
        }
    }

    pub(crate) fn cycle_profile(&mut self) {
        let discovered: Vec<i64> = if self.profiles.is_empty() {
            let ids = self.acpi.capabilities().profile_ids;
            if ids.is_empty() {
                vec![0, 1, 2, 3]
            } else {
                ids
            }
        } else {
            self.profiles.iter().map(|p| p.id).collect()
        };
        let disabled = disabled_profiles(&self.cfg);
        let enabled = profiles::enabled_ids(&discovered, &disabled);
        if enabled.is_empty() {
            return;
        }
        let high_ok =
            !world::gate_gated() && cfg_str(&self.cfg, "dgpu_power_mode", "optimus") != "eco";
        let candidates: Vec<i64> = if high_ok {
            enabled
        } else {
            let filtered: Vec<i64> = enabled
                .iter()
                .copied()
                .filter(|p| !matches!(p, 2 | 3))
                .collect();
            if filtered.is_empty() {
                enabled
            } else {
                filtered
            }
        };
        let current = self.acpi.get_profile();
        let Some(next) = profiles::next_profile(&candidates, current) else {
            return;
        };
        let sync_sys = cfg_bool(&self.cfg, "sync_system_power", false)
            || cfg_str(&self.cfg, "ac_profile_mode", "off") == "switch";
        self.apply_profile(next, sync_sys, false);
    }

    pub(crate) fn cycle_backlight(&mut self) {
        let current = if !backlight::is_enabled(&self.cfg) {
            0
        } else {
            backlight::effective_pct(&self.cfg)
        };
        let next = BACKLIGHT_STEPS
            .iter()
            .copied()
            .find(|p| *p > current)
            .unwrap_or(0);
        // A manual cycle > 0 wins over the lights-off window for the rest of
        // it; cycling down to 0 clears the override and re-arms the schedule.
        self.backlight.lights_off_manual = next > 0;
        let mut patch = vec![
            ("rgb_enabled".to_string(), JsonValue::Bool(next > 0)),
            (
                "brightness".to_string(),
                JsonValue::Int(match next {
                    0 => 0,
                    1..=60 => 1,
                    _ => 2,
                }),
            ),
        ];
        if next > 0 {
            patch.push(("brightness_pct".to_string(), JsonValue::Int(next)));
        }
        let _ = config_store::patch_config(&JsonValue::Object(patch));
        self.reload_config();
        let _ = backlight::on_user_brightness(&mut self.backlight, next);
        if next > 0 {
            self.backlight.dimmed = false;
            self.idle_reset_pending = true;
        }
        self.apply_backlight(Some(backlight::BacklightAction::Set {
            hex: backlight::effective_hex(&self.cfg),
            pct: if next == 0 { 0 } else { next },
        }));
        osd::show_backlight(next, "input-keyboard-brightness");
    }

    pub(crate) fn apply_usbc_now(&mut self) -> JsonValue {
        let source = usbc_sysfs::detect_power_source();
        let cpu_pkg_w = self
            .meter
            .snapshot(monotonic())
            .get_f64("cpu_w")
            .filter(|w| w.is_finite());
        let mut io = usbc_sysfs::CoreUsbcIo {
            source,
            acpi: &self.acpi,
            cpu_pkg_w,
        };
        self.last_usbc_poll = monotonic();
        self.usbc.tick(&mut io);
        let state = self.usbc.state();
        let rendered = state.render();
        if rendered != self.usbc_state_sig {
            self.usbc_state_sig = rendered;
            let path = world::runtime_dir()
                .join(format!("gigamate-usbc-power-{}.json", world::uid()));
            let _ = world::write_atomic(&path, &self.usbc_state_sig);
        }
        state
    }

    /// Overview live-telemetry gate: `foreground` is `Some(bool)` when the
    /// dashboard reported its state with the `snapshot` RPC (only `Some(true)`
    /// refreshes the lease; `Some(false)` clears it). `None` re-evaluates
    /// AC/profile/config/suspend changes only.
    pub(crate) fn sync_power_meter(&mut self, foreground: Option<bool>) {
        let now = monotonic();
        if let Some(fg) = foreground {
            self.meter.set_foreground(fg, now);
        }
        self.meter.sync(
            &self.cfg,
            self.last_battery_info.ac_online,
            self.suspended,
            now,
        );
        self.meter.poll(now);
    }

    fn poll(&mut self) {
        let now = wall_now();
        let mono = monotonic();

        // Gate transitions own the kernel ACPI/EC & PCI locks: skip all live
        // battery/ACPI/EC reads meanwhile so gigamate-core answers IPC in <1 ms
        // and Center's loading overlay stays smooth without timing out.
        let transitioning = self.dgpu.is_transitioning();
        let info = if transitioning {
            self.last_battery_info.clone()
        } else {
            let fresh = battery::read_info();
            self.last_battery_info = fresh.clone();
            fresh
        };
        let ac_online = if info.present { Some(info.ac_online) } else { None };
        // Native power engine + display refresh (level-triggered on AC state).
        let ac_now = ac_online.unwrap_or_else(gigamate_common::world::ac_online);
        self.display_refresh.tick(ac_now);
        self.sync_powerd(mono);
        self.handle_powerd_request();

        // Config reload is cheap and keeps Center edits live.
        self.reload_config();
        self.reconcile_lights_off();

        // Self-heal: the kernel module may load after the session starts.
        if !transitioning && !self.acpi.available() && mono - self.last_acpi_attempt >= 30.0 {
            self.last_acpi_attempt = mono;
            self.acpi = acpi::Acpi::new();
            if self.acpi.available() && self.profiles.is_empty() {
                self.profiles = profiles::discover();
            }
        }

        // AC return restores an idle-dimmed panel immediately (`_reconcile`).
        if !transitioning
            && backlight::ac_return_needs_restore(
                &self.backlight,
                &self.cfg,
                self.last_ac_online,
                ac_online,
            )
        {
            let action = backlight::on_active(&mut self.backlight, &self.cfg);
            self.apply_backlight(action);
        }
        if ac_online.is_some() {
            self.last_ac_online = ac_online;
        }
        self.sync_ecores();

        // Charge ceiling follows config even when Center/CLI wrote it.
        if !transitioning {
            self.reconcile_charge_limit(false);
        }

        // Calibration once a minute.
        if !transitioning && mono - self.last_battery_eval >= 60.0 {
            self.last_battery_eval = mono;
            let (patch, event) = battery::evaluate(&self.cfg, &info, now);
            if let Some(patch) = patch {
                if matches!(patch, JsonValue::Object(_)) {
                    let _ = config_store::patch_config(&patch);
                    self.reload_config();
                }
                if !matches!(event, battery::CalibrationEvent::None) {
                    eprintln!("gigamate-core: calibration event {event:?}");
                }
                // Top-up start writes 100 %, finish/timeout restores the cap.
                self.reconcile_charge_limit(false);
            }
        }

        // Overview battery estimator: one median/EMA tick per 15 s (a power
        // scan plus a single `voltage_now` read, battery only).
        if !transitioning && mono - self.last_battery_sample >= POLL_BATTERY_SEC {
            self.last_battery_sample = mono;
            let target_pct = if cfg_bool(&self.cfg, "charge_limit_enabled", false) {
                cfg_i64(&self.cfg, "charge_limit", 80).clamp(40, 100)
            } else {
                100
            };
            self.battery_estimator.sample(battery_estimator::EstimateTick {
                now,
                power_w: discovery::read_battery_power_w(),
                status: info.status.clone(),
                capacity: info.capacity,
                charge_full_uah: info.charge_full,
                voltage_uv: battery_estimator::read_voltage_uv(&info.name),
                target_pct,
            });
        }

        // Gate transitions own the ACPI/EC: park any AC target meanwhile.
        if transitioning {
            self.automation.hold_pending(monotonic(), 20.0);
        } else {
            let mode = cfg_str(&self.cfg, "ac_profile_mode", "off");
            // Detect external power managers only in switch mode and cache the
            // systemd1 D-Bus check for 30 s.
            let (conflicts, external_ac) = if mode == "switch" {
                if mono - self.last_conflict_check >= 30.0 {
                    self.last_conflict_check = mono;
                    let (found, external) = ppd::conflicts();
                    self.conflicts = found;
                    self.external_switching = external;
                }
                (self.conflicts.clone(), self.external_switching)
            } else {
                (Vec::new(), false)
            };
            let follow = if mode == "follow_system" {
                ppd::follow_system_profile()
            } else {
                None
            };
            let discovered: Vec<i64> = if self.profiles.is_empty() {
                vec![0, 1, 2, 3]
            } else {
                self.profiles.iter().map(|p| p.id).collect()
            };
            let game_cfg = config_store::game_mode_config(&self.cfg);
            let game_running = ac_online == Some(true)
                && game_cfg.enabled
                && !game_cfg.names.is_empty()
                && games::any_running(&game_cfg.names);
            let inputs = automation::AutomationInputs {
                cfg: self.cfg.clone(),
                ac_online,
                game_running,
                high_power_allowed: !world::gate_gated()
                    && cfg_str(&self.cfg, "dgpu_power_mode", "optimus") != "eco",
                gate_mode: cfg_str(&self.cfg, "dgpu_power_mode", "optimus").to_string(),
                discovered_ids: discovered,
                follow_system_profile: follow.map(|id| match id {
                    0 => "power-saver".to_string(),
                    1 => "balanced".to_string(),
                    _ => "performance".to_string(),
                }),
                conflicts: conflicts.clone(),
                has_external_switching: external_ac,
            };
            let actions = self.automation.tick(&inputs, monotonic());
            for action in actions {
                match action {
                    automation::AutomationAction::Apply {
                        profile_id,
                        sync_system,
                    } => self.apply_profile(profile_id, sync_system, true),
                    automation::AutomationAction::Notify { title, body } => {
                        eprintln!("gigamate-core: {title}: {body}");
                        osd::notify_external(&title, &body);
                    }
                }
            }
        }

        // USB-C budget tick (skip during active dGPU transitions and while
        // battery auto-off is waiting for D3cold so GPU/EC writes cannot wake it).
        if !transitioning
            && !self.dgpu.gpu_quiesce_for(
                ac_now,
                cfg_str(&self.cfg, "dgpu_power_mode", "optimus"),
            )
        {
            let usbc_cadence = self.usbc.poll_cadence_sec().unwrap_or(POLL_AC_SEC);
            if mono - self.last_usbc_poll >= usbc_cadence {
                let prev_clk = self.usbc.gpu_clock_cap_mhz();
                let _ = self.apply_usbc_now();
                if self.usbc.gpu_clock_cap_mhz() != prev_clk {
                    self.last_dgpu_tick = 0.0;
                }
            }
        }

        // Feed USB-C inputs to the off-thread dGPU service. All gate policy,
        // holder scans and NVML tuning run there, never on this loop.
        self.dgpu.send(dgpu::service::DgpuCommand::usbc_inputs(
            self.usbc.needs_nvidia_powerd(),
            self.usbc.gpu_clock_cap_mhz(),
        ));

        // Overview live-telemetry meter: keep the helper in sync with AC,
        // profile, config and suspend changes; drain its samples.
        self.sync_power_meter(None);

        // Tooltip + tray icon.
        let tooltip = self.tooltip();
        let icon = self.icon_key();
        if tooltip != self.last_tooltip || icon != self.last_icon {
            self.last_tooltip = tooltip.clone();
            self.last_icon = icon.to_string();
            if let Some(tray) = &self.tray {
                tray.set(icon, &tooltip);
            }
        }

        self.publish_state();

        // Daily update check.
        if mono - self.update_checked_at >= UPDATE_INTERVAL_SEC {
            self.update_checked_at = mono;
            if let Some(latest) = updates::fetch_latest_version() {
                if updates::is_newer(&latest, VERSION) {
                    self.latest_version = Some(latest);
                }
            }
        }
    }

    /// Poll the session idle backend when evdev could not be opened
    /// (`daemon.poll_fallback_idle`). Mutter first, then ScreenSaver.
    fn session_idle_ms(&mut self) -> Option<i64> {
        if self.bus.is_none() {
            self.bus = zbus::blocking::Connection::session().ok();
        }
        let conn = self.bus.as_ref()?;
        if let Ok(proxy) = zbus::blocking::Proxy::new(
            conn,
            "org.gnome.Mutter.IdleMonitor",
            "/org/gnome/Mutter/IdleMonitor/Core",
            "org.gnome.Mutter.IdleMonitor",
        ) {
            if let Ok(ms) = proxy.call::<_, _, u64>("GetIdletime", &()) {
                return Some(ms as i64);
            }
        }
        for service in ["org.freedesktop.ScreenSaver", "org.kde.screensaver"] {
            if let Ok(proxy) = zbus::blocking::Proxy::new(
                conn,
                service,
                "/ScreenSaver",
                "org.freedesktop.ScreenSaver",
            ) {
                if let Ok(secs) = proxy.call::<_, _, u32>("GetSessionIdleTime", &()) {
                    return Some(secs as i64 * 1000);
                }
            }
        }
        None
    }

    /// Idle time for the lights-off window, milliseconds. The evdev monitor
    /// is the primary source (Wayland-safe, exact, sees keyboard and
    /// touchpad); without it, fall back to the cached Mutter/ScreenSaver
    /// session probe. `None` means no backend answered; the window then
    /// falls back to its legacy immediate force-off.
    fn probe_lights_idle_ms(&mut self) -> Option<i64> {
        if let Some(monitor) = &self.idle_monitor {
            if monitor.running() {
                return Some((monitor.idle_secs() * 1000.0) as i64);
            }
        }
        let mono = monotonic();
        if mono - self.last_idle_probe >= LIGHTS_OFF_IDLE_PROBE_SEC {
            self.last_idle_probe = mono;
            self.lights_idle_ms = self.session_idle_ms();
        }
        self.lights_idle_ms
    }

    fn poll_fallback_idle(&mut self) {
        let Some(ms) = self.session_idle_ms() else {
            return;
        };
        let timeout_ms = idle_config_from(&self.cfg)
            .map(|cfg| cfg.timeout_sec as i64 * 1000)
            .unwrap_or(60_000);
        if ms >= timeout_ms {
            let ac = battery::read_info().ac_online;
            let action = backlight::on_idle(&mut self.backlight, &self.cfg, Some(ac));
            self.apply_backlight(action);
        } else {
            let action = backlight::on_active(&mut self.backlight, &self.cfg);
            self.apply_backlight(action);
        }
    }
}

fn disabled_profiles(cfg: &JsonValue) -> Vec<i64> {
    match cfg.get("disabled_profiles") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                JsonValue::Int(n) => Some(*n),
                JsonValue::Str(s) => s.parse().ok(),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

// ──────────────────────────────────────────── main ──

/// Spawn Center detached and reap it off-thread: an unwaited `Child` would
/// stay a zombie until the core exits (one per tray click).
fn spawn_center() {
    let mut cmd = Command::new("gigamate");
    cmd.arg("center")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(mut child) = cmd.spawn() {
        let _ = std::thread::Builder::new()
            .name("gigamate-reap".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

fn main() {
    unsafe {
        signal(15, on_signal as *const () as usize);
        signal(2, on_signal as *const () as usize);
    }
    // The lock file handle is owned by main for the whole process lifetime.
    let Some(_instance_lock) = ipc::acquire_instance_lock() else {
        // Another tray/core instance owns the session: raise Center instead.
        if !ipc::activate_center() {
            spawn_center();
        }
        return;
    };

    let (ipc_tx, ipc_rx): (Sender<ipc::IpcRequest>, Receiver<ipc::IpcRequest>) = channel();
    let (idle_tx, idle_rx): (Sender<idle::IdleEvent>, Receiver<idle::IdleEvent>) = channel();
    let (hotkey_tx, hotkey_rx): (Sender<String>, Receiver<String>) = channel();
    let (sleep_tx, sleep_rx): (Sender<sleep::SleepEvent>, Receiver<sleep::SleepEvent>) = channel();
    let (event_tx, event_rx): (Sender<Event>, Receiver<Event>) = channel();

    // One wake pipe: listeners bridge into `event_rx` and poke the pipe, so the
    // main loop sleeps in poll(2) with zero idle wakeups and still reacts to
    // hotkeys/logind immediately. The signal handler pokes the same pipe.
    let wake = WakePipe::new().ok();
    WAKE_FD.store(
        wake.as_ref().map(|w| w.write_fd()).unwrap_or(-1),
        Ordering::SeqCst,
    );
    let (dgpu_effect_tx, dgpu_effect_rx) = channel();
    bridge(ipc_rx, event_tx.clone(), wake.clone(), Event::Ipc);
    bridge(idle_rx, event_tx.clone(), wake.clone(), Event::Idle);
    bridge(hotkey_rx, event_tx.clone(), wake.clone(), Event::Hotkey);
    bridge(sleep_rx, event_tx.clone(), wake.clone(), Event::Sleep);
    bridge(dgpu_effect_rx, event_tx, wake.clone(), Event::Dgpu);

    let mut rt = Runtime::new(idle_tx, hotkey_tx);
    rt.dgpu = dgpu::service::spawn(dgpu_effect_tx);
    let activate: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {
        if !ipc::activate_center() {
            spawn_center();
        }
    });
    rt.tray = sni::start("gigamate", "GigaMate starting…", activate);
    let mut ipc_server = ipc::IpcServer::start(ipc_tx, world::state_path(), rt.dgpu.clone());
    sync_listeners(&mut rt);
    let sleep_listener = sleep::SleepListener::start(sleep_tx);
    let ppd_stop = Arc::new(AtomicBool::new(false));
    let ppd_watcher = wake
        .clone()
        .and_then(|w| ppd::spawn_ppd_watcher(w, ppd_stop.clone()));
    let powerd_request = Arc::new(Mutex::new(None::<String>));
    let powerd_stop = Arc::new(AtomicBool::new(false));
    let _powerd_watcher = wake.clone().and_then(|w| {
        powerd_client::spawn_profile_request_watcher(
            w,
            powerd_stop.clone(),
            powerd_request.clone(),
        )
    });
    rt.powerd_request = Some(powerd_request);

    let mut inotify = InotifyWatcher::new().ok();
    if let Some(ref mut watcher) = inotify {
        let _ = watcher.watch_dir(Path::new("/run/gigamate"));
        let _ = watcher.watch_dir(&gigamate_common::world::config_dir());
    }

    eprintln!("gigamate-core: started (version {VERSION})");

    while !STOP.load(Ordering::SeqCst) {
        drain_events(&mut rt, &event_rx);
        if rt.idle_reset_pending {
            rt.idle_reset_pending = false;
            if let Some(monitor) = rt.idle_monitor.as_ref() {
                monitor.reset_idle_timer();
            }
        }

        rt.poll();
        sync_listeners(&mut rt);
        let idle_running = rt
            .idle_monitor
            .as_ref()
            .map(|monitor| monitor.running())
            .unwrap_or(false);
        // evdev unavailable: fall back to the session idle counter, unless the
        // user asked for internal devices only (Python made the same choice).
        if !idle_running
            && !rt.suspended
            && cfg_bool(&rt.cfg, "idle_off_enabled", false)
            && !cfg_bool(&rt.cfg, "idle_internal_only", false)
        {
            rt.poll_fallback_idle();
        }

        let ac = rt.last_ac_online;
        let mut interval = if let Some(usbc_sec) = rt.usbc.poll_cadence_sec() {
            usbc_sec
        } else if ac == Some(false) {
            POLL_BATTERY_SEC
        } else {
            POLL_AC_SEC
        };
        let deadline = monotonic() + interval;
        let Some(ref wake_pipe) = wake else {
            // No pipe: degrade to a plain sleep (events are handled next tick).
            while !STOP.load(Ordering::SeqCst) && monotonic() < deadline {
                std::thread::sleep(Duration::from_millis(200));
            }
            continue;
        };
        while !STOP.load(Ordering::SeqCst) {
            let remaining = deadline - monotonic();
            if remaining <= 0.0 {
                break;
            }
            let mut pfds = [
                PollFd {
                    fd: wake_pipe.read_fd(),
                    events: POLLIN,
                    revents: 0,
                },
                PollFd {
                    fd: inotify.as_ref().map(|w| w.fd()).unwrap_or(-1),
                    events: POLLIN,
                    revents: 0,
                },
            ];
            let nfds = if inotify.is_some() { 2 } else { 1 };
            let timeout_ms = (remaining * 1000.0).ceil().min(i32::MAX as f64) as i32;
            let ready = unsafe { poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
            if ready > 0 {
                let mut wake_loop = false;
                let mut saw_pollin = false;
                if (pfds[0].revents & POLLIN) != 0 {
                    saw_pollin = true;
                    wake_pipe.drain();
                    wake_loop = true;
                }
                if nfds == 2 && (pfds[1].revents & POLLIN) != 0 {
                    saw_pollin = true;
                    if let Some(ref watcher) = inotify {
                        let events = watcher.drain_events();
                        if rt.handle_inotify_events(&events) {
                            wake_loop = true;
                        }
                    }
                }
                if wake_loop || !saw_pollin {
                    break;
                }
                continue;
            }
            if ready == 0 {
                break;
            }
            // EINTR: recompute the remaining time and retry.
        }
    }

    WAKE_FD.store(-1, Ordering::SeqCst);

    // Shutdown hygiene: leave the panel lit and restore the stock ACPI profile.
    if rt.backlight.dimmed {
        let action = backlight::on_active(&mut rt.backlight, &rt.cfg);
        rt.apply_backlight(action);
    }
    let source = usbc_sysfs::detect_power_source();
    let mut io = usbc_sysfs::CoreUsbcIo {
        source,
        acpi: &rt.acpi,
        cpu_pkg_w: None,
    };
    rt.usbc.shutdown(&mut io, &rt.cfg);
    rt.ecores.cleanup();
    rt.meter.shutdown();

    if let Some(mut server) = ipc_server.take() {
        server.stop();
    }
    if let Some(mut monitor) = rt.idle_monitor.take() {
        monitor.stop();
    }
    ppd_stop.store(true, Ordering::SeqCst);
    drop(ppd_watcher);
    if let Some(listener) = sleep_listener {
        drop(listener);
    }
    if let Some(mut listener) = rt.hotkeys.take() {
        listener.stop();
    }
    eprintln!("gigamate-core: stopping");
}

/// Drain queued events. Returns true when at least one event was handled, so
/// the caller can poll immediately instead of waiting out the poll interval.
fn drain_events(rt: &mut Runtime, event_rx: &Receiver<Event>) -> bool {
    let mut handled = false;
    while let Ok(event) = event_rx.try_recv() {
        handled = true;
        match event {
            Event::Ipc(req) => match req.cmd {
                ipc::IpcCommand::Activate => rt.open_center(),
                ipc::IpcCommand::Quit => STOP.store(true, Ordering::SeqCst),
                ipc::IpcCommand::Snapshot => {}
                ipc::IpcCommand::Rpc { cmd, payload } => {
                    let resp = rpc::handle_rpc(rt, &cmd, &payload);
                    if let Some(reply) = req.reply {
                        let _ = reply.send(resp);
                    }
                }
            },
            Event::Idle(event) => match event {
                idle::IdleEvent::Idle => {
                    // Idle-dim only when the user opted in; the lights-off
                    // window reconciles from the idle state either way.
                    if cfg_bool(&rt.cfg, "idle_off_enabled", false) {
                        let ac = battery::read_info().ac_online;
                        let action = backlight::on_idle(&mut rt.backlight, &rt.cfg, Some(ac));
                        rt.apply_backlight(action);
                    }
                    rt.reconcile_lights_off();
                }
                idle::IdleEvent::Active => {
                    let action = backlight::on_active(&mut rt.backlight, &rt.cfg);
                    rt.apply_backlight(action);
                    // Fresh input: restore the light immediately when the
                    // lights-off window had dimmed it, without waiting for
                    // the next poll tick.
                    rt.reconcile_lights_off();
                }
            },
            Event::Hotkey(action) => match action.as_str() {
                hotkeys::ACTION_MODE_SWITCH => rt.cycle_profile(),
                hotkeys::ACTION_OPEN_CENTER => rt.open_center(),
                hotkeys::ACTION_BACKLIGHT_CYCLE => rt.cycle_backlight(),
                _ => {}
            },
            Event::Sleep(event) => match event {
                sleep::SleepEvent::Prepare => {
                    rt.suspended = true;
                    rt.dgpu.send(dgpu::service::DgpuCommand::suspend());
                    if let Some(mut monitor) = rt.idle_monitor.take() {
                        monitor.stop();
                    }
                    if let Some(mut listener) = rt.hotkeys.take() {
                        listener.stop();
                    }
                    rt.idle_sig = None;
                    rt.reload_config();
                    // `sleep_handler._do_suspend`: managed backlight goes dark.
                    // The lights-off window also force-offs right before sleep
                    // regardless of idle (a suspended machine is unattended);
                    // a manual override still wins, and resume restores the
                    // light only when the user is active.
                    if cfg_bool(&rt.cfg, "startup_apply", false) {
                        rt.apply_backlight(Some(backlight::BacklightAction::Off));
                    } else if local_minute()
                        .map(|m| backlight::lights_off_active(&rt.cfg, m))
                        .unwrap_or(false)
                        && !rt.backlight.lights_off_manual
                    {
                        rt.backlight.lights_off = true;
                        rt.apply_backlight(Some(backlight::BacklightAction::Off));
                    }
                    let source = usbc_sysfs::detect_power_source();
                    let mut io = usbc_sysfs::CoreUsbcIo {
                        source,
                        acpi: &rt.acpi,
                        cpu_pkg_w: None,
                    };
                    rt.usbc.shutdown(&mut io, &rt.cfg);
    rt.ecores.cleanup();
                }
                sleep::SleepEvent::Resume => {
                    rt.suspended = false;
                    // The compositor may reset the panel mode across sleep:
                    // re-assert the configured AC/Battery refresh rate.
                    rt.display_refresh
                        .force_tick(battery::read_info().ac_online);
                    // Allow USB HID devices a brief moment to re-enumerate.
                    if hid::find_keyboard().is_none() {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    // Firmware re-runs its power handshake across suspend:
                    // re-read the AML blob and re-apply opted-in settings.
                    rt.profiles = profiles::discover();
                    rt.reload_config();
                    // Restart the listeners before the hardware pass: the
                    // lights-off window restores on resume only when the
                    // user is active, and that needs a live idle source.
                    sync_listeners(rt);
                    rt.apply_hardware(true);
                    rt.apply_profile_if_needed(cfg_bool(&rt.cfg, "sync_system_power", false));
                    if rt.backlight.dimmed {
                        let action = backlight::on_active(&mut rt.backlight, &rt.cfg);
                        rt.apply_backlight(action);
                    }
                    rt.idle_sig = None;
                    // The pre-suspend idle reading is stale; re-probe so the
                    // lights-off window restores on an active user.
                    rt.last_idle_probe = f64::NEG_INFINITY;
                    rt.hotkey_specs = None;
                    rt.last_idle_attempt = f64::NEG_INFINITY;
                    rt.last_hotkey_attempt = f64::NEG_INFINITY;
                    rt.last_dgpu_tick = f64::NEG_INFINITY;
                    rt.dgpu.send(dgpu::service::DgpuCommand::resume());
                    rt.cached_capabilities = None;
                    rt.cached_lamparray_diag = None;
                    // Firmware can re-power the dGPU rail across suspend while
                    // the PCI device stays removed; re-verify and re-cut if needed.
                    if gigamate_common::world::gate_gated() {
                        let _ = std::thread::Builder::new()
                            .name("gigamate-resume-dgpu".into())
                            .spawn(|| match dgpu::gate_actions::reverify_gated_rail() {
                                Ok(true) => eprintln!(
                                    "gigamate-core: dgpu rail woke across suspend; re-gated off"
                                ),
                                Ok(false) => {}
                                Err(err) => eprintln!(
                                    "gigamate-core: dgpu post-resume rail verify failed: {err}"
                                ),
                            });
                    }
                }
            },
            Event::Dgpu(effect) => match effect {
                dgpu::service::DgpuEffect::StepDownProfile => {
                    dgpu::step_down_high_power_profile(&rt.cfg, &rt.acpi);
                }
                dgpu::service::DgpuEffect::AfterRestore { mode } => {
                    if mode == "eco" {
                        let _ = config_store::patch_config(&JsonValue::obj(vec![(
                            "dgpu_power_mode",
                            JsonValue::Str("optimus".to_string()),
                        )]));
                    }
                    rt.reload_config();
                }
                dgpu::service::DgpuEffect::WakeMain => {
                    rt.reload_config();
                    rt.last_usbc_poll = 0.0;
                }
            },
        }
    }
    handled
}

/// (Re)start the idle and hotkey listeners when their config changes, and
/// retry when a device was missing at boot (`_init_idle` / `_init_hotkeys`).
fn sync_listeners(rt: &mut Runtime) {
    let sig = idle_signature(&rt.cfg);
    if rt.idle_sig != Some(sig) {
        rt.idle_sig = Some(sig);
        if let Some(mut monitor) = rt.idle_monitor.take() {
            monitor.stop();
        }
        if rt.suspended {
            rt.idle_monitor = None;
            rt.last_idle_attempt = monotonic();
        } else {
            rt.idle_monitor = start_idle(&rt.cfg, rt.idle_tx.clone());
            rt.last_idle_attempt = monotonic();
        }
    }
    let idle_running = rt
        .idle_monitor
        .as_ref()
        .map(|monitor| monitor.running())
        .unwrap_or(false);
    let idle_wanted = cfg_bool(&rt.cfg, "idle_off_enabled", false)
        || backlight::lights_off_idle_gated(&rt.cfg);
    if !rt.suspended && idle_wanted && !idle_running && monotonic() - rt.last_idle_attempt >= 30.0
    {
        rt.last_idle_attempt = monotonic();
        if let Some(mut monitor) = rt.idle_monitor.take() {
            monitor.stop();
        }
        rt.idle_monitor = start_idle(&rt.cfg, rt.idle_tx.clone());
    }

    let hotkeys_running = rt
        .hotkeys
        .as_ref()
        .map(|listener| listener.running())
        .unwrap_or(false);
    let specs = hotkeys::specs_from_cfg(&rt.cfg);
    if rt.hotkey_specs.as_ref() != Some(&specs) {
        rt.hotkey_specs = Some(specs.clone());
        if let Some(mut listener) = rt.hotkeys.take() {
            listener.stop();
        }
        rt.hotkeys = hotkeys::HotkeyListener::start(specs, rt.hotkey_tx.clone());
        rt.last_hotkey_attempt = monotonic();
    } else if !rt.suspended && !hotkeys_running && monotonic() - rt.last_hotkey_attempt >= 30.0 {
        rt.last_hotkey_attempt = monotonic();
        if let Some(mut listener) = rt.hotkeys.take() {
            listener.stop();
        }
        rt.hotkeys = hotkeys::HotkeyListener::start(specs, rt.hotkey_tx.clone());
    }
}

fn idle_signature(cfg: &JsonValue) -> IdleSignature {
    let vid = idle_usb_id(cfg);
    (
        cfg_bool(cfg, "idle_off_enabled", false),
        cfg_i64(cfg, "idle_timeout_sec", 60).clamp(10, 1800) as u32,
        cfg_bool(cfg, "idle_internal_only", false),
        vid.0,
        vid.1,
        backlight::lights_off_idle_gated(cfg),
    )
}

fn idle_usb_id(cfg: &JsonValue) -> (u16, u16) {
    cfg.get("profile_id")
        .and_then(|v| match v {
            JsonValue::Array(items) => match items.as_slice() {
                [JsonValue::Int(v), JsonValue::Int(p)] => Some((*v as u16, *p as u16)),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or((0x0414, 0x8113))
}

fn idle_config_from(cfg: &JsonValue) -> Option<idle::IdleConfig> {
    // The monitor serves the idle-dim feature and the lights-off window;
    // start it when either is active (the window needs real input idle time
    // even where no session D-Bus idle API exists, e.g. KDE Wayland).
    if !cfg_bool(cfg, "idle_off_enabled", false) && !backlight::lights_off_idle_gated(cfg) {
        return None;
    }
    Some(idle::IdleConfig {
        timeout_sec: cfg_i64(cfg, "idle_timeout_sec", 60).clamp(10, 1800) as u32,
        internal_only: cfg_bool(cfg, "idle_internal_only", false),
        internal_usb_ids: vec![idle_usb_id(cfg)],
        disabled: false,
    })
}

fn start_idle(cfg: &JsonValue, tx: Sender<idle::IdleEvent>) -> Option<idle::IdleMonitor> {
    idle::IdleMonitor::start(idle_config_from(cfg)?, tx)
}
