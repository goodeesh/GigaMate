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
mod osd;
mod ppd;
mod sleep;
mod sni;
mod updates;
mod usbc;
mod world;

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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
extern "C" {
    fn signal(sig: i32, handler: usize);
}
extern "C" fn on_signal(_sig: i32) {
    STOP.store(true, Ordering::SeqCst);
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
    latest_version: Option<String>,
    update_checked_at: f64,
    last_usbc_poll: f64,
    last_battery_eval: f64,
    tray: Option<sni::TrayHandle>,
    last_tooltip: String,
}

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
            latest_version: None,
            update_checked_at: -UPDATE_INTERVAL_SEC,
            last_usbc_poll: 0.0,
            last_battery_eval: 0.0,
            tray: None,
            last_tooltip: String::new(),
        };
        rt.reload_config();
        rt
    }

    fn reload_config(&mut self) {
        self.cfg = load_config();
    }

    fn open_center(&self) {
        let _ = Command::new("gigamate")
            .arg("center")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    fn tooltip(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(state) = self.acpi.read_state() {
            if let Some(t) = state.temp_cpu.or(state.temp_socket) {
                parts.push(format!("CPU: {t} C"));
            }
            if let Some(f) = state.fan1_rpm {
                parts.push(format!("Fan: {f} RPM"));
            }
            if let Some(p) = state.profile {
                parts.push(format!("Profile: {p}"));
            }
        }
        let info = battery::read_info();
        if info.present {
            parts.push(format!(
                "Batt: {}% ({})",
                info.capacity,
                if info.ac_online { "AC" } else { "Bat" }
            ));
        }
        if world::gate_gated() {
            parts.push("dGPU: Off (gated)".into());
        }
        if parts.is_empty() {
            "GigaMate".into()
        } else {
            parts.join("  |  ")
        }
    }

    fn publish_state(&self) {
        let ac = if battery::read_info().present {
            Some(battery::read_info().ac_online)
        } else {
            None
        };
        let applied = self.acpi.get_profile().or(Some(self.automation.applied().unwrap_or(0)));
        let obj = Json::Obj(vec![
            ("version".into(), Json::Str(VERSION.to_string())),
            ("wall_ts".into(), Json::Float(wall_now())),
            ("ac_online".into(), match ac { Some(v) => Json::Bool(v), None => Json::Null }),
            ("profile_applied".into(), match applied { Some(v) => Json::Num(v), None => Json::Null }),
            ("pending_ac_profile".into(), Json::Null),
            ("idle_dimmed".into(), Json::Bool(self.backlight.dimmed)),
            ("gated_off".into(), Json::Bool(world::gate_gated())),
            ("transition_running".into(), Json::Bool(world::transition_running())),
            ("usbc_fast_poll".into(), Json::Bool(self.usbc.fast_poll_needed())),
        ]);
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

    fn apply_profile(&mut self, profile_id: i64, sync_system: bool, quiet: bool) {
        if !self.acpi.set_profile(profile_id) {
            return;
        }
        update_config(&[("acpi_profile".into(), JsonValue::Int(profile_id))]);
        if sync_system {
            ppd::set_profile(ppd::name_for_fan_profile(profile_id));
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
            let name = format!("Profile {profile_id}");
            osd::show_profile(&name, "", "preferences-system-power-management");
        }
    }

    fn cycle_profile(&mut self) {
        let enabled: Vec<i64> = [0i64, 1, 2, 3]
            .into_iter()
            .filter(|id| !cfg_bool(&self.cfg, "disabled_profiles_contains_dummy", false) && !disabled_profiles(&self.cfg).contains(id))
            .collect();
        if enabled.is_empty() {
            return;
        }
        let high_ok = !world::gate_gated() && cfg_str(&self.cfg, "dgpu_power_mode", "optimus") != "eco";
        let candidates: Vec<i64> = if high_ok {
            enabled.clone()
        } else {
            enabled.iter().copied().filter(|p| !matches!(p, 2 | 3)).collect()
        };
        if candidates.is_empty() {
            return;
        }
        let current = self.acpi.get_profile().unwrap_or(candidates[0]);
        let next = candidates
            .iter()
            .copied()
            .find(|p| *p > current)
            .unwrap_or(candidates[0]);
        self.apply_profile(next, cfg_bool(&self.cfg, "sync_system_power", false), false);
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
            }
        }

        // Gate transitions own the ACPI/EC: park any AC target meanwhile.
        let transitioning = world::transition_running();
        if transitioning {
            self.automation.hold_pending(monotonic(), 20.0);
        } else {
            let (conflicts, external_ac) = ppd::conflicts();
            let follow = if cfg_str(&self.cfg, "ac_profile_mode", "off") == "follow_system" {
                ppd::follow_system_profile()
            } else {
                None
            };
            let inputs = automation::AutomationInputs {
                cfg: self.cfg.clone(),
                ac_online,
                high_power_allowed: !world::gate_gated()
                    && cfg_str(&self.cfg, "dgpu_power_mode", "optimus") != "eco",
                gate_mode: cfg_str(&self.cfg, "dgpu_power_mode", "optimus").to_string(),
                discovered_ids: vec![0, 1, 2, 3],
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
                    automation::AutomationAction::Apply { profile_id, sync_system } => {
                        self.apply_profile(profile_id, sync_system, true)
                    }
                    automation::AutomationAction::Notify { title, body } => {
                        eprintln!("gigamate-core: {title}: {body}");
                        osd::show_profile(&title, &body, "dialog-warning");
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
        }

        // Tooltip + tray icon.
        let tooltip = self.tooltip();
        if tooltip != self.last_tooltip {
            self.last_tooltip = tooltip.clone();
            if let Some(tray) = &self.tray {
                let icon = if self.latest_version.is_some() {
                    "gigamate-update"
                } else {
                    "gigamate"
                };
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

struct PowerSourceInfo {
    kind: String,
    watts: i64,
    detail: Vec<String>,
}

fn detect_power_source() -> PowerSourceInfo {
    let mut kind = "ac".to_string();
    let mut watts = 0i64;
    let mut detail = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") {
        for entry in entries.flatten() {
            let path = entry.path();
            let ty = world::read_trim(&path.join("type")).unwrap_or_default();
            let online = world::read_trim(&path.join("online")).unwrap_or_default();
            if ty == "USB" && online == "1" {
                kind = "usbc_pd".into();
                let power = world::read_trim(&path.join("power_now"))
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0);
                if power > 0 {
                    watts = power / 1_000_000;
                }
                detail.push(format!("{}={}W", path.file_name().unwrap_or_default().to_string_lossy(), watts));
            }
        }
    }
    PowerSourceInfo { kind, watts, detail }
}

struct CoreUsbcIo {
    source: PowerSourceInfo,
}

impl usbc::UsbcIo for CoreUsbcIo {
    fn power_source(&mut self) -> (String, i64, Vec<String>) {
        (self.source.kind.clone(), self.source.watts, self.source.detail.clone())
    }
    fn gpu_state(&mut self) -> (bool, String) {
        (
            world::gpu_bdf().is_some(),
            world::gpu_runtime_status().unwrap_or_else(|| "unknown".into()),
        )
    }
    fn acpi_profile(&mut self) -> Option<i64> {
        acpi::Acpi::new().get_profile()
    }
    fn set_acpi_profile(&mut self, id: i64) -> bool {
        acpi::Acpi::new().set_profile(id)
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

fn main() {
    unsafe {
        signal(15, on_signal as usize);
        signal(2, on_signal as usize);
    }
    if !ipc::instance_lock_acquired() {
        // Another tray/core instance owns the session: raise Center instead.
        let _ = Command::new("gigamate").arg("center").spawn();
        return;
    }

    let (ipc_tx, ipc_rx): (Sender<ipc::IpcCommand>, Receiver<ipc::IpcCommand>) = channel();
    let (idle_tx, idle_rx): (Sender<idle::IdleEvent>, Receiver<idle::IdleEvent>) = channel();
    let (hotkey_tx, hotkey_rx): (Sender<String>, Receiver<String>) = channel();
    let (sleep_tx, sleep_rx): (Sender<sleep::SleepEvent>, Receiver<sleep::SleepEvent>) = channel();

    let mut rt = Runtime::new();
    let activate: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {
        let _ = Command::new("gigamate").arg("center").spawn();
    });
    rt.tray = sni::start("gigamate", "GigaMate starting…", activate);
    let mut ipc_server = ipc::IpcServer::start(ipc_tx, world::state_path());
    let mut idle_monitor = start_idle(&rt.cfg, idle_tx.clone());
    let mut hotkeys = hotkeys::HotkeyListener::start(hotkeys::specs_from_cfg(&rt.cfg), hotkey_tx.clone());
    let sleep_listener = sleep::SleepListener::start(sleep_tx);

    eprintln!("gigamate-core: started (version {VERSION})");

    let mut last_ac: Option<bool> = None;
    while !STOP.load(Ordering::SeqCst) {
        // IPC commands
        while let Ok(cmd) = ipc_rx.try_recv() {
            match cmd {
                ipc::IpcCommand::Activate => rt.open_center(),
                ipc::IpcCommand::Quit => STOP.store(true, Ordering::SeqCst),
                ipc::IpcCommand::Snapshot => {}
            }
        }
        // Idle events
        while let Ok(event) = idle_rx.try_recv() {
            match event {
                idle::IdleEvent::Idle => {
                    let ac = battery::read_info().ac_online;
                    let action = backlight::on_idle(&mut rt.backlight, &rt.cfg, Some(ac));
                    rt.apply_backlight(action);
                }
                idle::IdleEvent::Active => {
                    let action = backlight::on_active(&mut rt.backlight, &rt.cfg);
                    rt.apply_backlight(action);
                }
            }
        }
        // Hotkeys
        while let Ok(action) = hotkey_rx.try_recv() {
            match action.as_str() {
                hotkeys::ACTION_MODE_SWITCH => rt.cycle_profile(),
                hotkeys::ACTION_OPEN_CENTER => rt.open_center(),
                hotkeys::ACTION_BACKLIGHT_CYCLE => rt.cycle_backlight(),
                _ => {}
            }
        }
        // Sleep
        while let Ok(event) = sleep_rx.try_recv() {
            match event {
                sleep::SleepEvent::Prepare => {
                    if let Some(monitor) = idle_monitor.as_mut() {
                        monitor.stop();
                    }
                    idle_monitor = None;
                }
                sleep::SleepEvent::Resume => {
                    rt.reload_config();
                    if rt.backlight.dimmed {
                        let action = backlight::on_active(&mut rt.backlight, &rt.cfg);
                        rt.apply_backlight(action);
                    }
                    idle_monitor = start_idle(&rt.cfg, idle_tx.clone());
                    hotkeys = hotkeys::HotkeyListener::start(
                        hotkeys::specs_from_cfg(&rt.cfg),
                        hotkey_tx.clone(),
                    );
                    rt.poll();
                }
            }
        }

        rt.poll();

        // AC edge can force an immediate extra poll (cheap) next tick.
        let ac = if battery::read_info().present {
            Some(battery::read_info().ac_online)
        } else {
            None
        };
        last_ac = ac.or(last_ac);

        let fast = rt.usbc.fast_poll_needed();
        let interval = if fast {
            POLL_USBC_SEC
        } else if ac == Some(false) {
            POLL_BATTERY_SEC
        } else {
            POLL_AC_SEC
        };
        let deadline = monotonic() + interval;
        while !STOP.load(Ordering::SeqCst) && monotonic() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    if let Some(mut server) = ipc_server.take() {
        server.stop();
    }
    if let Some(mut monitor) = idle_monitor.take() {
        monitor.stop();
    }
    if let Some(listener) = sleep_listener {
        drop(listener);
    }
    if let Some(hotkeys) = hotkeys.as_mut() {
        hotkeys.stop();
    }
    eprintln!("gigamate-core: stopping");
}

fn start_idle(cfg: &JsonValue, tx: Sender<idle::IdleEvent>) -> Option<idle::IdleMonitor> {
    let enabled = cfg_bool(cfg, "idle_off_enabled", false);
    if !enabled {
        return None;
    }
    let vid = cfg
        .get("profile_id")
        .and_then(|v| match v {
            JsonValue::Array(items) => match items.as_slice() {
                [JsonValue::Int(v), JsonValue::Int(p)] => Some((*v as u16, *p as u16)),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or((0x0414, 0x8113));
    let idle_cfg = idle::IdleConfig {
        timeout_sec: cfg_i64(cfg, "idle_timeout_sec", 60).clamp(10, 1800) as u32,
        internal_only: cfg_bool(cfg, "idle_internal_only", false),
        internal_usb_ids: vec![vid],
        disabled: false,
    };
    idle::IdleMonitor::start(idle_cfg, tx)
}
