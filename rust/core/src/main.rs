//! GigaMate core daemon (Rust) — replaces the PyQt6 tray daemon.

mod acpi;
mod automation;
mod backlight;
mod battery;
mod hid;
mod hotkeys;
mod idle;
mod ipc;
mod json;
mod nvrm;
mod osd;
mod ppd;
mod profiles;
mod sleep;
mod sni;
mod updates;
mod usbc;
mod world;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gigamate_common::Json;
use json::JsonValue;

const VERSION: &str = match option_env!("GIGAMATE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

const POLL_AC_SEC: f64 = 5.0;
const POLL_BATTERY_SEC: f64 = 15.0;
const POLL_USBC_SEC: f64 = 2.0;
const UPDATE_INTERVAL_SEC: f64 = 24.0 * 3600.0;
const BACKLIGHT_STEPS: [i64; 4] = [0, 15, 50, 100];

fn wall_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
fn monotonic() -> f64 {
    use std::sync::OnceLock;
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    BASE.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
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
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn pipe(fds: *mut i32) -> i32;
    fn close(fd: i32) -> i32;
}

fn create_pipe() -> Option<(i32, i32)> {
    let mut fds = [0i32; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } == 0 {
        Some((fds[0], fds[1]))
    } else {
        None
    }
}

fn notify(fd: i32) {
    if fd < 0 {
        return;
    }
    let byte = [1u8];
    unsafe {
        write(fd, byte.as_ptr() as *const _, 1);
    }
}

extern "C" fn on_signal(_sig: i32) {
    STOP.store(true, Ordering::SeqCst);
    notify(WAKE_FD.load(Ordering::Relaxed));
}

/// Unified event stream: listener channels are bridged into this one so the
/// main loop can block on a single queue instead of polling every 100 ms.
enum Event {
    Ipc(ipc::IpcCommand),
    Idle(idle::IdleEvent),
    Hotkey(String),
    Sleep(sleep::SleepEvent),
}

fn bridge<T: Send + 'static>(
    rx: Receiver<T>,
    tx: Sender<Event>,
    wake_fd: i32,
    wrap: fn(T) -> Event,
) {
    let _ = std::thread::Builder::new()
        .name("gigamate-events".into())
        .spawn(move || {
            while let Ok(value) = rx.recv() {
                if tx.send(wrap(value)).is_err() {
                    break;
                }
                notify(wake_fd);
            }
        });
}

// ──────────────────────────────────────────── config helpers ──

fn load_config() -> JsonValue {
    world::read_text(&world::config_path())
        .and_then(|t| JsonValue::parse(&t))
        .unwrap_or_else(|| JsonValue::obj(vec![]))
}

/// Merge a patch into config.json under the same flock the Python side uses.
fn update_config(patch: &[(String, JsonValue)]) {
    use std::io::Write;
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    let dir = world::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let Ok(mut lock) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("config.lock"))
    else {
        return;
    };
    unsafe { flock(lock.as_raw_fd(), 2) };
    let mut cfg = match load_config() {
        JsonValue::Object(pairs) => pairs,
        _ => Vec::new(),
    };
    for (key, value) in patch {
        if let Some(slot) = cfg.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value.clone();
        } else {
            cfg.push((key.clone(), value.clone()));
        }
    }
    let text = JsonValue::Object(cfg).render();
    let _ = world::write_atomic(&world::config_path(), &format!("{text}\n"));
    unsafe { flock(lock.as_raw_fd(), 8) };
    let _ = lock.flush();
}

fn cfg_bool(cfg: &JsonValue, key: &str, default: bool) -> bool {
    cfg.get_bool(key).unwrap_or(default)
}
fn cfg_i64(cfg: &JsonValue, key: &str, default: i64) -> i64 {
    cfg.get_i64(key).unwrap_or(default)
}
fn cfg_str<'a>(cfg: &'a JsonValue, key: &str, default: &'a str) -> &'a str {
    cfg.get_str(key).unwrap_or(default)
}

// ──────────────────────────────────────────── runtime state ──

struct Runtime {
    cfg: JsonValue,
    automation: automation::AutomationState,
    backlight: backlight::BacklightState,
    acpi: acpi::Acpi,
    usbc: usbc::Usbc,
    profiles: Vec<profiles::ProfileInfo>,
    latest_version: Option<String>,
    update_checked_at: f64,
    last_usbc_poll: f64,
    last_battery_eval: f64,
    tray: Option<sni::TrayHandle>,
    last_tooltip: String,
    last_icon: String,
    last_state_sig: String,
    last_charge_target: Option<i64>,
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
}

/// The config values that decide whether the idle monitor must be restarted.
type IdleSignature = (bool, u32, bool, u16, u16);

impl Runtime {
    fn new() -> Self {
        let cfg = load_config();
        let acpi = acpi::Acpi::new();
        let applied = acpi.get_profile().or_else(|| cfg.get_i64("acpi_profile"));
        let mut rt = Runtime {
            cfg,
            automation: automation::AutomationState::new(applied),
            backlight: backlight::BacklightState::default(),
            acpi,
            usbc: usbc::Usbc::new(),
            profiles: profiles::discover(),
            latest_version: None,
            update_checked_at: -UPDATE_INTERVAL_SEC,
            last_usbc_poll: 0.0,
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
        };
        rt.reload_config();
        // Startup apply: the EC may have reset to firmware defaults while the
        // daemon was down (Python's `_apply_on_startup`).
        rt.bootstrap();
        rt
    }

    fn bootstrap(&mut self) {
        self.apply_hardware(false);
        let sync = cfg_bool(&self.cfg, "sync_system_power", false);
        // `daemon._current_acpi_profile` is seeded from config, and
        // `_apply_on_startup` passes it to `apply_hardware_settings`: the
        // persisted profile is re-applied even if the EC came up elsewhere.
        self.apply_profile_if_needed(sync);
    }

    fn reload_config(&mut self) {
        self.cfg = load_config();
    }

    fn profile_name(&self, id: i64) -> String {
        profiles::name_for(&self.profiles, id)
    }

    fn open_center(&self) {
        if ipc::activate_center() {
            return;
        }
        spawn_center();
    }

    fn tooltip(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(state) = self.acpi.read_state() {
            if let Some(t) = state.temp_cpu {
                parts.push(format!("CPU: {t} C"));
            } else if let Some(t) = state.temp_socket {
                parts.push(format!("Socket: {t} C"));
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
        let gpu = world::gpu_info();
        if gpu.present {
            parts.push(format!("dGPU: {}", gpu.short_status()));
        }
        let info = battery::read_info();
        if info.present {
            let ac = if info.ac_online { "AC" } else { "Bat" };
            if cfg_bool(&self.cfg, "charge_topup_active", false) {
                parts.push(format!("Batt: {}% ({ac} - 100% Top-Up)", info.capacity));
            } else {
                parts.push(format!("Batt: {}% ({ac})", info.capacity));
            }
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
        let info = battery::read_info();
        let ac = if info.present { Some(info.ac_online) } else { None };
        let applied = self.acpi.get_profile().or(Some(self.automation.applied().unwrap_or(0)));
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
        match action {
            backlight::BacklightAction::Off => {
                let _ = keyboard.set_rgb(0, 0, 0, 0);
            }
            backlight::BacklightAction::Set { hex, pct } => {
                if let Some((r, g, b)) = backlight::color_for(&hex) {
                    let _ = keyboard.set_rgb(r, g, b, pct);
                }
            }
        }
    }

    /// `hardware.apply_hardware_settings`: profile, charge cap and keyboard,
    /// with independent error domains (each block is best-effort).
    fn apply_hardware(&mut self, force_keyboard: bool) {
        self.reload_config();
        // Startup/resume always re-assert the cap: the EC may have forgotten it
        // across a power loss or suspend, and the in-process cache would skip it.
        self.reconcile_charge_limit(true);

        if cfg_bool(&self.cfg, "startup_apply", false) || force_keyboard {
            let Some(keyboard) = hid::find_keyboard() else { return };
            if !backlight::is_enabled(&self.cfg) {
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
    fn apply_profile_if_needed(&mut self, sync_system: bool) {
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
    }

    /// Keep the EC's charge ceiling aligned with config (`hardware.py` §2).
    /// `force` re-asserts the cap even when the cached target matches (startup
    /// and resume), because the EC may have reset it while we were away.
    fn reconcile_charge_limit(&mut self, force: bool) {
        if !battery::charge_limit_supported() {
            return;
        }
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
        if !force && self.last_charge_target == Some(target) {
            return;
        }
        if battery::apply_charge_limit(target) {
            self.last_charge_target = Some(target);
        }
    }

    fn apply_profile(&mut self, profile_id: i64, sync_system: bool, quiet: bool) {
        if !self.acpi.set_profile(profile_id) {
            return;
        }
        update_config(&[("acpi_profile".into(), JsonValue::Int(profile_id))]);
        if sync_system {
            ppd::set_profile(ppd::name_for_fan_profile(profile_id));
            self.automation.mark_synced(profile_id, monotonic());
        }
        if cfg_bool(&self.cfg, "profile_rgb_enabled", false) {
            let hex = backlight::profile_hex(&self.cfg, profile_id);
            if let Some(keyboard) = hid::find_keyboard() {
                if let Some((r, g, b)) = backlight::color_for(&hex) {
                    let pct = backlight::effective_pct(&self.cfg).max(1);
                    let _ = keyboard.set_rgb(r, g, b, pct);
                }
            }
            // Keep the idle dim dark after the repaint.
            self.apply_backlight(backlight::on_profile_applied(
                &self.backlight,
                &self.cfg,
                profile_id,
            ));
        }
        if !quiet {
            let name = self.profile_name(profile_id);
            let desc = profiles::description_for(&self.profiles, profile_id);
            osd::show_profile(&name, &desc, "preferences-system-power-management");
        }
    }

    fn cycle_profile(&mut self) {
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

    fn cycle_backlight(&mut self) {
        let current = backlight::effective_pct(&self.cfg);
        let next = BACKLIGHT_STEPS
            .iter()
            .copied()
            .find(|p| *p > current)
            .unwrap_or(0);
        let patch = vec![
            (
                "rgb_enabled".to_string(),
                JsonValue::Bool(next > 0),
            ),
            ("brightness_pct".to_string(), JsonValue::Int(next)),
            (
                "brightness".to_string(),
                JsonValue::Int(match next { 0 => 0, 1..=40 => 1, _ => 2 }),
            ),
        ];
        update_config(&patch);
        self.reload_config();
        let _ = backlight::on_user_brightness(&mut self.backlight, next);
        self.apply_backlight(Some(backlight::BacklightAction::Set {
            hex: backlight::effective_hex(&self.cfg),
            pct: if next == 0 { 0 } else { next },
        }));
        osd::show_backlight(next, "input-keyboard-brightness");
    }

    fn poll(&mut self) {
        let info = battery::read_info();
        let now = wall_now();
        let ac_online = if info.present { Some(info.ac_online) } else { None };

        // Config reload is cheap and keeps Center edits live.
        self.reload_config();

        // Self-heal: the kernel module may load after the session starts.
        if !self.acpi.available() && now - self.last_acpi_attempt >= 30.0 {
            self.last_acpi_attempt = now;
            self.acpi = acpi::Acpi::new();
            if self.acpi.available() && self.profiles.is_empty() {
                self.profiles = profiles::discover();
            }
        }

        // AC return restores an idle-dimmed panel immediately (`_reconcile`).
        if backlight::ac_return_needs_restore(
            &self.backlight,
            &self.cfg,
            self.last_ac_online,
            ac_online,
        ) {
            let action = backlight::on_active(&mut self.backlight, &self.cfg);
            self.apply_backlight(action);
        }
        if ac_online.is_some() {
            self.last_ac_online = ac_online;
        }

        // Charge ceiling follows config even when Center/CLI wrote it.
        self.reconcile_charge_limit(false);

        // Calibration once a minute.
        if now - self.last_battery_eval >= 60.0 {
            self.last_battery_eval = now;
            let (patch, event) = battery::evaluate(&self.cfg, &info, now);
            if let Some(patch) = patch {
                if let JsonValue::Object(pairs) = patch {
                    let updates: Vec<(String, JsonValue)> = pairs;
                    update_config(&updates);
                    self.reload_config();
                }
                if !matches!(event, battery::CalibrationEvent::None) {
                    eprintln!("gigamate-core: calibration event {event:?}");
                }
                // Top-up start writes 100 %, finish/timeout restores the cap.
                self.reconcile_charge_limit(false);
            }
        }

        // Gate transitions own the ACPI/EC: park any AC target meanwhile.
        let transitioning = world::transition_running();
        if transitioning {
            self.automation.hold_pending(monotonic(), 20.0);
        } else {
            let mode = cfg_str(&self.cfg, "ac_profile_mode", "off");
            // Python detects external managers only in switch mode and caches
            // the result until the power config changes. `systemctl is-active`
            // is a fork/exec, so never run it every poll.
            let (conflicts, external_ac) = if mode == "switch" {
                if now - self.last_conflict_check >= 30.0 {
                    self.last_conflict_check = now;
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
            let inputs = automation::AutomationInputs {
                cfg: self.cfg.clone(),
                ac_online,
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

        // USB-C budget tick.
        let source = detect_power_source();
        let mut io = CoreUsbcIo { source };
        if now - self.last_usbc_poll >= 0.0 {
            self.last_usbc_poll = now;
            self.usbc.tick(&mut io);
            // `usbc_power.write_state_file`: `gigamate gpu usbc-budget` reads
            // this snapshot for its caps and live state.
            let state = self.usbc.state().render();
            if state != self.usbc_state_sig {
                self.usbc_state_sig = state.clone();
                let path = world::runtime_dir()
                    .join(format!("gigamate-usbc-power-{}.json", world::uid()));
                let _ = world::write_atomic(&path, &state);
            }
        }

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
        if now - self.update_checked_at >= UPDATE_INTERVAL_SEC {
            self.update_checked_at = now;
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

// ──────────────────────────────────────────── USB-C source ──

/// `usbc_power.detect_power_source` snapshot, flattened into the `key=value`
/// lines the budget controller parses.
struct PowerSourceInfo {
    kind: String,
    watts: i64,
    detail: Vec<String>,
}

fn read_int(path: &Path) -> Option<i64> {
    world::read_trim(path).and_then(|v| v.parse::<i64>().ok())
}

/// `_extract_usbc_contract`: (is_pd, watts, wattage_source, current_a).
fn extract_usbc_contract(entry: &Path) -> (bool, Option<i64>, &'static str, Option<f64>) {
    let usb_type = world::read_trim(&entry.join("usb_type")).unwrap_or_default();
    let is_pd = usb_type.contains("[PD]") || usb_type.contains("[PD_PPS]");

    let v_max = read_int(&entry.join("voltage_max"));
    let i_max = read_int(&entry.join("current_max"));
    let v_now = read_int(&entry.join("voltage_now"));
    let i_now = read_int(&entry.join("current_now"));

    if let (Some(v), Some(i)) = (v_max, i_max) {
        if v > 0 && i > 0 {
            let watts = ((v as f64 * i as f64) / 1e12).round() as i64;
            return (is_pd, Some(watts), "exact", Some(i as f64 / 1e6));
        }
    }
    if let (Some(v), Some(i)) = (v_now, i_now) {
        if v > 0 && i > 0 {
            let watts = ((v as f64 * i as f64) / 1e12).round() as i64;
            return (is_pd, Some(watts), "exact", Some(i as f64 / 1e6));
        }
    }
    let curr = i_now.unwrap_or(0).max(i_max.unwrap_or(0));
    let curr_a = if curr > 0 {
        Some((curr as f64 / 1e6 * 100.0).round() / 100.0)
    } else {
        None
    };
    if is_pd {
        let watts = if curr >= 4_500_000 {
            100
        } else if curr >= 2_800_000 {
            60
        } else if curr > 0 {
            (20.0 * (curr as f64 / 1e6)).round().max(5.0) as i64
        } else {
            return (true, None, "unknown", None);
        };
        return (true, Some(watts), "pd_current_inferred", curr_a);
    }
    (false, None, "unknown", curr_a)
}

fn detect_power_source() -> PowerSourceInfo {
    let dir = Path::new("/sys/class/power_supply");
    let mut ac_online = false;
    let mut usbc_candidates: Vec<(i64, PathBuf)> = Vec::new();
    let mut battery: Option<PathBuf> = None;

    if let Ok(mut entries) = std::fs::read_dir(dir).map(|it| it.flatten().collect::<Vec<_>>()) {
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let ty = world::read_trim(&path.join("type")).unwrap_or_default();
            match ty.as_str() {
                "Mains" => {
                    if read_int(&path.join("online")) == Some(1) {
                        ac_online = true;
                    }
                }
                "USB" => {
                    if read_int(&path.join("online")) == Some(1) {
                        let curr = read_int(&path.join("current_now"))
                            .unwrap_or(0)
                            .max(read_int(&path.join("current_max")).unwrap_or(0));
                        usbc_candidates.push((curr, path.clone()));
                    }
                }
                "Battery" if battery.is_none() => {
                    let scope = world::read_trim(&path.join("scope")).unwrap_or_default();
                    if !scope.eq_ignore_ascii_case("device") {
                        battery = Some(path.clone());
                    }
                }
                _ => {}
            }
        }
    }

    let usbc_online = !usbc_candidates.is_empty();
    let mut is_pd = false;
    let mut detected_w: Option<i64> = None;
    let mut wattage_source = "unknown".to_string();
    let mut negotiated_current_a: Option<f64> = None;
    if usbc_online {
        usbc_candidates.sort_by_key(|(curr, _)| std::cmp::Reverse(*curr));
        let (pd, watts, src, current) = extract_usbc_contract(&usbc_candidates[0].1);
        is_pd = pd;
        detected_w = watts;
        wattage_source = src.to_string();
        negotiated_current_a = current;
    }

    let fw_usbc = read_int(&Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("usbc_adapter"))
        .filter(|v| *v == 0 || *v == 1)
        .map(|v| v == 1);
    let kind = if usbc_online && (is_pd || fw_usbc == Some(true)) {
        "usbc_pd"
    } else if ac_online && fw_usbc == Some(true) {
        "usbc_pd"
    } else if ac_online {
        "barrel_ac"
    } else {
        "battery"
    }
    .to_string();

    let mut detail = vec![
        format!("ac_online={}", if ac_online { 1 } else { 0 }),
        format!("usbc_online={}", if usbc_online { 1 } else { 0 }),
        format!("wattage_source={wattage_source}"),
    ];
    if let Some(current) = negotiated_current_a {
        detail.push(format!("negotiated_current_a={current}"));
    }
    if let Some(bat) = battery {
        let status = world::read_trim(&bat.join("status")).unwrap_or_else(|| "Unknown".into());
        let capacity = read_int(&bat.join("capacity"));
        let power_w = read_int(&bat.join("power_now"))
            .map(|p| (p as f64 / 1_000_000.0).abs())
            .or_else(|| match (read_int(&bat.join("voltage_now")), read_int(&bat.join("current_now"))) {
                (Some(v), Some(i)) => Some((v as f64 * i as f64) / 1e12),
                _ => None,
            })
            .map(|p| {
                let p = (p * 100.0).round() / 100.0;
                if status.eq_ignore_ascii_case("discharging") { -p } else { p }
            });
        detail.push("bat_present=1".to_string());
        detail.push(format!("bat_status={status}"));
        if let Some(capacity) = capacity {
            detail.push(format!("bat_capacity={capacity}"));
        }
        if let Some(power_w) = power_w {
            detail.push(format!("bat_power_w={power_w}"));
        }
    } else {
        detail.push("bat_present=0".to_string());
    }

    PowerSourceInfo {
        kind,
        watts: detected_w.unwrap_or(0),
        detail: {
            let mut detail = detail;
            detail.extend(gpu_caps_lines());
            detail.extend(acpi_control_lines());
            detail
        },
    }
}

/// `acpi.ModuleBackend.has_*_control`: sysfs presence determines which trim
/// setters the budget may use. With cTGP available the budget must not touch
/// the fan profile (Python only falls back to QUIET when it is absent).
fn acpi_control_lines() -> Vec<String> {
    let base = Path::new(acpi::GIGAMATE_ACPI_SYSFS);
    if !base.is_dir() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if ["cpu_stapm_w", "cpu_slow_ppt_w", "cpu_fast_ppt_w"]
        .iter()
        .all(|name| base.join(name).exists())
    {
        lines.push("has_cpu_ppt_ctrl=1".to_string());
    }
    if base.join("gpu_ctgp_offset_w").exists() {
        lines.push("has_ctgp_ctrl=1".to_string());
    }
    if base.join("gpu_dynamic_boost").exists() {
        lines.push("has_dyn_boost_ctrl=1".to_string());
    }
    lines
}

/// `power_limits.read_cached_gpu_caps_only`: the NVML helper's cached TGP and
/// VBIOS constraint, validated like the Python reader.
fn gpu_caps_lines() -> Vec<String> {
    let path = world::config_dir().join("gpu_power_caps.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Some(cfg) = JsonValue::parse(&text) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if let Some(v) = cfg.get_i64("default_tgp_w").filter(|v| (25..=175).contains(v)) {
        lines.push(format!("default_tgp_w={v}"));
    }
    if let Some(v) = cfg
        .get_i64("max_constraint_w")
        .filter(|v| (30..=220).contains(v))
    {
        lines.push(format!("max_constraint_w={v}"));
    }
    lines
}

struct CoreUsbcIo {
    source: PowerSourceInfo,
}

impl usbc::UsbcIo for CoreUsbcIo {
    fn power_source(&mut self) -> (String, i64, Vec<String>) {
        (self.source.kind.clone(), self.source.watts, self.source.detail.clone())
    }
    fn gpu_state(&mut self) -> (bool, String) {
        let gpu = world::gpu_info();
        let status = if gpu.status.is_empty() {
            "unknown".to_string()
        } else {
            gpu.status
        };
        (gpu.present, status)
    }
    fn acpi_profile(&mut self) -> Option<i64> {
        acpi::Acpi::new().get_profile()
    }
    fn set_acpi_profile(&mut self, id: i64) -> bool {
        acpi::Acpi::new().set_profile(id)
    }
    fn set_cpu_ppt(&mut self, watts: i64) -> bool {
        let base = Path::new(acpi::GIGAMATE_ACPI_SYSFS);
        let watts = watts.clamp(10, 120).to_string();
        ["cpu_stapm_w", "cpu_slow_ppt_w", "cpu_fast_ppt_w"]
            .iter()
            .all(|name| world::write_value(&base.join(name), &watts).is_ok())
    }
    fn set_ctgp_offset(&mut self, offset_w: i64) -> bool {
        let path = Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("gpu_ctgp_offset_w");
        world::write_value(&path, &offset_w.clamp(0, 10).to_string()).is_ok()
    }
    fn set_dynamic_boost(&mut self, enabled: bool) -> bool {
        let path = Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("gpu_dynamic_boost");
        world::write_value(&path, if enabled { "1" } else { "0" }).is_ok()
    }
    fn npcf_ctgp_offset(&mut self) -> Option<i64> {
        let value = read_int(&Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("npcf_acbt"))?;
        Some(value / 8)
    }
    fn npcf_dynamic_boost(&mut self) -> Option<bool> {
        let value = read_int(&Path::new(acpi::GIGAMATE_ACPI_SYSFS).join("npcf_dbac"))?;
        if value == 0 || value == 1 {
            Some(value == 0)
        } else {
            None
        }
    }
    fn set_aux(&mut self, state: i64) -> Result<(), String> {
        nvrm::set_aux_power_state(state)
    }
    fn cfg(&mut self) -> JsonValue {
        load_config()
    }
    fn now(&mut self) -> f64 {
        monotonic()
    }
    fn log(&mut self, msg: &str) {
        eprintln!("gigamate-core: {msg}");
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

    let (ipc_tx, ipc_rx): (Sender<ipc::IpcCommand>, Receiver<ipc::IpcCommand>) = channel();
    let (idle_tx, idle_rx): (Sender<idle::IdleEvent>, Receiver<idle::IdleEvent>) = channel();
    let (hotkey_tx, hotkey_rx): (Sender<String>, Receiver<String>) = channel();
    let (sleep_tx, sleep_rx): (Sender<sleep::SleepEvent>, Receiver<sleep::SleepEvent>) = channel();
    let (event_tx, event_rx): (Sender<Event>, Receiver<Event>) = channel();

    // One wake pipe: listeners bridge into `event_rx` and poke the pipe, so the
    // main loop sleeps in poll(2) with zero idle wakeups and still reacts to
    // hotkeys/logind immediately. The signal handler pokes the same pipe.
    let wake = create_pipe();
    let wake_read = wake.map(|(read, _)| read).unwrap_or(-1);
    let wake_write = wake.map(|(_, write)| write).unwrap_or(-1);
    WAKE_FD.store(wake_write, Ordering::SeqCst);
    bridge(ipc_rx, event_tx.clone(), wake_write, Event::Ipc);
    bridge(idle_rx, event_tx.clone(), wake_write, Event::Idle);
    bridge(hotkey_rx, event_tx.clone(), wake_write, Event::Hotkey);
    bridge(sleep_rx, event_tx, wake_write, Event::Sleep);

    let mut rt = Runtime::new();
    let activate: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {
        if !ipc::activate_center() {
            spawn_center();
        }
    });
    rt.tray = sni::start("gigamate", "GigaMate starting…", activate);
    let mut ipc_server = ipc::IpcServer::start(ipc_tx, world::state_path());
    let mut idle_monitor: Option<idle::IdleMonitor> = None;
    let mut hotkeys: Option<hotkeys::HotkeyListener> = None;
    sync_listeners(&mut rt, &mut idle_monitor, &mut hotkeys, &idle_tx, &hotkey_tx);
    let sleep_listener = sleep::SleepListener::start(sleep_tx);

    eprintln!("gigamate-core: started (version {VERSION})");

    while !STOP.load(Ordering::SeqCst) {
        drain_events(&mut rt, &event_rx, &mut idle_monitor);

        rt.poll();
        sync_listeners(&mut rt, &mut idle_monitor, &mut hotkeys, &idle_tx, &hotkey_tx);
        let idle_running = idle_monitor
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
        let fast = rt.usbc.fast_poll_needed();
        let interval = if fast {
            POLL_USBC_SEC
        } else if ac == Some(false) {
            POLL_BATTERY_SEC
        } else {
            POLL_AC_SEC
        };
        let deadline = monotonic() + interval;
        if wake_read < 0 {
            // No pipe: degrade to a plain sleep (events are handled next tick).
            while !STOP.load(Ordering::SeqCst) && monotonic() < deadline {
                std::thread::sleep(Duration::from_millis(200));
            }
            continue;
        }
        while !STOP.load(Ordering::SeqCst) {
            let remaining = deadline - monotonic();
            if remaining <= 0.0 {
                break;
            }
            let mut pfd = PollFd {
                fd: wake_read,
                events: POLLIN,
                revents: 0,
            };
            let timeout_ms = (remaining * 1000.0).ceil().min(i32::MAX as f64) as i32;
            let ready = unsafe { poll(&mut pfd, 1, timeout_ms) };
            if ready > 0 {
                // Drain the wake bytes, then handle events at the loop top.
                let mut buf = [0u8; 64];
                unsafe { read(wake_read, buf.as_mut_ptr() as *mut _, buf.len()) };
                break;
            }
            if ready == 0 {
                break;
            }
            // EINTR: recompute the remaining time and retry.
        }
    }

    // Shutdown hygiene: leave the panel lit and restore the stock ACPI profile.
    if rt.backlight.dimmed {
        let action = backlight::on_active(&mut rt.backlight, &rt.cfg);
        rt.apply_backlight(action);
    }
    let source = detect_power_source();
    let mut io = CoreUsbcIo { source };
    rt.usbc.shutdown(&mut io, &rt.cfg);

    if let Some(mut server) = ipc_server.take() {
        server.stop();
    }
    if let Some(mut monitor) = idle_monitor.take() {
        monitor.stop();
    }
    if let Some(listener) = sleep_listener {
        drop(listener);
    }
    if let Some(mut listener) = hotkeys.take() {
        listener.stop();
    }
    eprintln!("gigamate-core: stopping");
}

/// Drain queued events. Returns true when at least one event was handled, so
/// the caller can poll immediately instead of waiting out the poll interval.
fn drain_events(
    rt: &mut Runtime,
    event_rx: &Receiver<Event>,
    idle_monitor: &mut Option<idle::IdleMonitor>,
) -> bool {
    let mut handled = false;
    while let Ok(event) = event_rx.try_recv() {
        handled = true;
        match event {
            Event::Ipc(cmd) => match cmd {
                ipc::IpcCommand::Activate => rt.open_center(),
                ipc::IpcCommand::Quit => STOP.store(true, Ordering::SeqCst),
                ipc::IpcCommand::Snapshot => {}
            },
            Event::Idle(event) => match event {
                idle::IdleEvent::Idle => {
                    let ac = battery::read_info().ac_online;
                    let action = backlight::on_idle(&mut rt.backlight, &rt.cfg, Some(ac));
                    rt.apply_backlight(action);
                }
                idle::IdleEvent::Active => {
                    let action = backlight::on_active(&mut rt.backlight, &rt.cfg);
                    rt.apply_backlight(action);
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
                    if let Some(monitor) = idle_monitor.as_mut() {
                        monitor.stop();
                    }
                    *idle_monitor = None;
                    rt.idle_sig = None;
                    rt.reload_config();
                    // `sleep_handler._do_suspend`: managed backlight goes dark.
                    if cfg_bool(&rt.cfg, "startup_apply", false) {
                        rt.apply_backlight(Some(backlight::BacklightAction::Off));
                    }
                    let source = detect_power_source();
                    let mut io = CoreUsbcIo { source };
                    rt.usbc.shutdown(&mut io, &rt.cfg);
                }
                sleep::SleepEvent::Resume => {
                    rt.suspended = false;
                    // Firmware re-runs its power handshake across suspend:
                    // re-read the AML blob and re-apply opted-in settings.
                    rt.profiles = profiles::discover();
                    rt.reload_config();
                    rt.apply_hardware(true);
                    rt.apply_profile_if_needed(cfg_bool(&rt.cfg, "sync_system_power", false));
                    if rt.backlight.dimmed {
                        let action = backlight::on_active(&mut rt.backlight, &rt.cfg);
                        rt.apply_backlight(action);
                    }
                    rt.idle_sig = None;
                    rt.hotkey_specs = None;
                    rt.last_idle_attempt = f64::NEG_INFINITY;
                    rt.last_hotkey_attempt = f64::NEG_INFINITY;
                }
            },
        }
    }
    handled
}

/// (Re)start the idle and hotkey listeners when their config changes, and
/// retry when a device was missing at boot (`_init_idle` / `_init_hotkeys`).
fn sync_listeners(
    rt: &mut Runtime,
    idle_monitor: &mut Option<idle::IdleMonitor>,
    hotkeys: &mut Option<hotkeys::HotkeyListener>,
    idle_tx: &Sender<idle::IdleEvent>,
    hotkey_tx: &Sender<String>,
) {
    let sig = idle_signature(&rt.cfg);
    if rt.idle_sig != Some(sig) {
        rt.idle_sig = Some(sig);
        if let Some(mut monitor) = idle_monitor.take() {
            monitor.stop();
        }
        if rt.suspended {
            *idle_monitor = None;
            rt.last_idle_attempt = monotonic();
        } else {
            *idle_monitor = start_idle(&rt.cfg, idle_tx.clone());
            rt.last_idle_attempt = monotonic();
        }
    }
    let idle_running = idle_monitor
        .as_ref()
        .map(|monitor| monitor.running())
        .unwrap_or(false);
    let idle_enabled = cfg_bool(&rt.cfg, "idle_off_enabled", false);
    if !rt.suspended && idle_enabled && !idle_running && monotonic() - rt.last_idle_attempt >= 30.0
    {
        rt.last_idle_attempt = monotonic();
        if let Some(mut monitor) = idle_monitor.take() {
            monitor.stop();
        }
        *idle_monitor = start_idle(&rt.cfg, idle_tx.clone());
    }

    let specs = hotkeys::specs_from_cfg(&rt.cfg);
    if rt.hotkey_specs.as_ref() != Some(&specs) {
        rt.hotkey_specs = Some(specs.clone());
        if let Some(mut listener) = hotkeys.take() {
            listener.stop();
        }
        *hotkeys = hotkeys::HotkeyListener::start(specs, hotkey_tx.clone());
        rt.last_hotkey_attempt = monotonic();
    } else if hotkeys.is_none() && monotonic() - rt.last_hotkey_attempt >= 30.0 {
        rt.last_hotkey_attempt = monotonic();
        *hotkeys = hotkeys::HotkeyListener::start(specs, hotkey_tx.clone());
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
    if !cfg_bool(cfg, "idle_off_enabled", false) {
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
