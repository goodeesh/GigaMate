//! Settings page port (`src/gigamate/ui/pages/settings_page.py`).
//!
//! Load order mirrors Qt `SettingsPage.__init__` + `reload_from_config`:
//! `config.get` → `power_limits.get` (profile list) → `capabilities.get`
//! (diag chips) → daemon check (`config.get` ok, cf. `is_daemon_running`).
//! Timeouts mirror `ipc_client.py` (3s / 5s / 5s).
//!
//! Mutations mirror the Qt handlers synchronously where Qt is synchronous
//! (theme pref, profile visibility, telemetry toggle), and run on a GPUI
//! background executor where Qt used QThreads (service restart check,
//! repair run, ACPI fix, updates check, doctor report, hotkey capture) so
//! the UI thread never blocks on 5–185 s calls.

use std::time::Duration;

use gpui::{div, prelude::*, px, rgb, ClickEvent, ClipboardItem, Context, FontWeight, Window};
use gpui_component::checkbox::Checkbox;
use gpui_component::switch::Switch;
use gpui_component::Disableable;
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::jobs::run_background;
use crate::theme::Tone;
use crate::ui::{self, ButtonVariant};
use crate::CenterApp;

/// Canonical profile names, cf. `PROFILE_NAMES` in `constants.py`.
const PROFILE_NAMES: [(i64, &str); 4] = [
    (0, "Quiet"),
    (1, "Balanced"),
    (2, "Performance"),
    (3, "Gaming"),
];

/// Theme preference keys, cf. `_on_theme_selected`.
const THEME_PREFS: [(&str, &str); 3] = [
    ("system", "System"),
    ("dark", "Dark"),
    ("light", "Light"),
];

/// Hardware actions for the shortcuts card, cf. `_SHORTCUT_ACTIONS`.
const SHORTCUT_ACTIONS: [(&str, &str, &str); 3] = [
    ("open_center", "Open GigaMate Center", "Meta+G"),
    ("mode_switch", "Cycle Power Profile", "Meta+Shift+M"),
    ("backlight_cycle", "Cycle Keyboard Brightness", "Meta+Shift+B"),
];

pub struct SettingsState {
    pub config: JsonValue,
    pub caps: JsonValue,
    pub daemon_ok: bool,
    pub profiles: Vec<(i64, String)>,
    pub disabled: Vec<i64>,
    pub load_error: Option<String>,
    pub action_error: Option<String>,
    pub service_line: String,
    pub service_ok: bool,
    pub acpi_pg00_line: String,
    pub acpi_pg00_tone: String,
    pub repair_line: Option<String>,
    pub repair_broken: bool,
    pub update_line: String,
    pub shortcut_status: String,
    pub busy: Option<String>,
}

impl SettingsState {
    pub fn load() -> Self {
        let config = match ipc::rpc("config.get", Duration::from_secs(3), &[]) {
            Ok(v) if v.get_bool("ok") == Some(true) => v
                .get("config")
                .cloned()
                .unwrap_or(JsonValue::Object(vec![])),
            Ok(v) => {
                return Self::failed(format!(
                    "config.get: {}",
                    v.get_str("error").unwrap_or("unknown_error")
                ));
            }
            Err(e) => return Self::failed(format!("config.get: {e}")),
        };
        let daemon_ok = true; // config.get above succeeded (cf. `is_daemon_running`).

        // Profile list source, cf. `_all_discovered_profiles` (power_limits.get,
        // falling back to PROFILE_NAMES).
        let mut profiles: Vec<(i64, String)> = Vec::new();
        if let Ok(v) = ipc::rpc("power_limits.get", Duration::from_secs(5), &[]) {
            if v.get_bool("ok") == Some(true) {
                if let Some(items) = v.get_array("profiles") {
                    for entry in items {
                        if let Some(pid) = entry.get_i64("id") {
                            let name = entry
                                .get_str("name")
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("Profile {pid}"));
                            profiles.push((pid, name));
                        }
                    }
                    profiles.sort_by_key(|(pid, _)| *pid);
                }
            }
        }
        if profiles.is_empty() {
            profiles = PROFILE_NAMES
                .iter()
                .map(|(pid, name)| (*pid, name.to_string()))
                .collect();
        }

        let disabled = disabled_from(&config);

        let caps = match ipc::rpc(
            "capabilities.get",
            Duration::from_secs(5),
            &[("refresh", JsonValue::Bool(false))],
        ) {
            Ok(v) if v.get_bool("ok") == Some(true) => v,
            Ok(v) => {
                return Self {
                    config,
                    caps: JsonValue::Object(vec![]),
                    daemon_ok,
                    profiles,
                    disabled,
                    load_error: Some(format!(
                        "capabilities.get: {}",
                        v.get_str("error").unwrap_or("unknown_error")
                    )),
                    action_error: None,
                    service_line: "Daemon Active · gigamate.service".to_string(),
                    service_ok: true,
                    acpi_pg00_line: "ACPI status unavailable.".to_string(),
                    acpi_pg00_tone: String::new(),
                    repair_line: None,
                    repair_broken: false,
                    update_line: String::new(),
                    shortcut_status: String::new(),
                    busy: None,
                };
            }
            Err(e) => {
                return Self {
                    config,
                    caps: JsonValue::Object(vec![]),
                    daemon_ok,
                    profiles,
                    disabled,
                    load_error: Some(format!("capabilities.get: {e}")),
                    action_error: None,
                    service_line: "Daemon Inactive · service stopped".to_string(),
                    service_ok: false,
                    acpi_pg00_line: "ACPI status unavailable (daemon offline).".to_string(),
                    acpi_pg00_tone: String::new(),
                    repair_line: None,
                    repair_broken: false,
                    update_line: String::new(),
                    shortcut_status: String::new(),
                    busy: None,
                };
            }
        };

        let mut s = Self {
            config,
            caps,
            daemon_ok,
            profiles,
            disabled,
            load_error: None,
            action_error: None,
            service_line: String::new(),
            service_ok: false,
            acpi_pg00_line: String::new(),
            acpi_pg00_tone: String::new(),
            repair_line: None,
            repair_broken: false,
            update_line: String::new(),
            shortcut_status: String::new(),
            busy: None,
        };
        s.repair_broken = s.caps.get_bool("is_gigabyte_laptop").unwrap_or(false)
            && !s.caps.get_bool("acpi_driver_loaded").unwrap_or(false);
        s.refresh_service();
        s.refresh_acpi_pg00();
        s
    }

    pub(crate) fn blank() -> Self {
        let mut s = Self::failed(String::new());
        s.load_error = None;
        s
    }

    /// Apply an updated config snapshot without blocking RPCs.
    pub fn apply_config(&mut self, cfg: &JsonValue) {
        self.config = cfg.clone();
        self.disabled = disabled_from(&self.config);
    }

    fn failed(err: String) -> Self {
        Self {
            config: JsonValue::Object(vec![]),
            caps: JsonValue::Object(vec![]),
            daemon_ok: false,
            profiles: PROFILE_NAMES
                .iter()
                .map(|(pid, name)| (*pid, name.to_string()))
                .collect(),
            disabled: Vec::new(),
            load_error: Some(err),
            action_error: None,
            service_line: "Daemon Inactive · service stopped".to_string(),
            service_ok: false,
            acpi_pg00_line: "ACPI status unavailable (daemon offline).".to_string(),
            acpi_pg00_tone: String::new(),
            repair_line: None,
            repair_broken: false,
            update_line: String::new(),
            shortcut_status: String::new(),
            busy: None,
        }
    }

    fn cfg_str(&self, key: &str, fallback: &str) -> String {
        self.config
            .get_str(key)
            .map(|s| s.to_string())
            .unwrap_or_else(|| fallback.to_string())
    }

    fn cfg_bool(&self, key: &str, fallback: bool) -> bool {
        self.config.get_bool(key).unwrap_or(fallback)
    }

    pub(crate) fn theme_pref(&self) -> String {
        let pref = self.cfg_str("ui_theme", "system").to_lowercase();
        if THEME_PREFS.iter().any(|(k, _)| *k == pref) {
            pref
        } else {
            "system".to_string()
        }
    }

    /// Effective dark mode, cf. `resolve_color_scheme` (Qt checks the desktop
    /// scheme for "system"; the experiment defaults system to dark and notes
    /// the limitation — explicit dark/light match Qt exactly).
    pub fn effective_dark(&self) -> bool {
        match self.theme_pref().as_str() {
            "light" => false,
            "dark" => true,
            _ => true,
        }
    }

    fn check_ok(v: JsonValue) -> Result<(), String> {
        if v.get_bool("ok") == Some(true) {
            Ok(())
        } else {
            Err(v
                .get_str("error")
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown_error".to_string()))
        }
    }

    /// Cf. `_on_theme_selected`: validate, `patch_config({"ui_theme"})`, reload.
    pub fn set_theme(&mut self, pref: &str) -> Result<(), String> {
        let pref = if THEME_PREFS.iter().any(|(k, _)| *k == pref) {
            pref
        } else {
            "system"
        };
        let res = ipc::patch_config(&[("ui_theme", JsonValue::Str(pref.to_string()))]);
        match res {
            Ok(v) => {
                Self::check_ok(v)?;
                *self = Self::load();
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Pure guard shared by `toggle_profile`: true when unchecking `pid`
    /// would leave zero enabled profiles (Qt keeps the last checkbox
    /// checked and shows a tooltip instead).
    fn removal_leaves_none(&self, pid: i64) -> bool {
        if self.disabled.contains(&pid) {
            return false; // re-enabling is always allowed
        }
        let all: Vec<i64> = self.profiles.iter().map(|(p, _)| *p).collect();
        all.iter().filter(|p| !self.disabled.contains(p)).count() <= 1
    }

    /// Cf. `_on_profile_enable_toggled`: last-enabled guard, patch
    /// `disabled_profiles`, active-profile fallback via `profile.set`.
    pub fn toggle_profile(&mut self, pid: i64) -> Result<(), String> {
        let mut disabled: Vec<i64> = self.disabled.clone();
        if disabled.contains(&pid) {
            disabled.retain(|p| *p != pid);
        } else {
            if self.removal_leaves_none(pid) {
                return Err("at least one profile must remain enabled".to_string());
            }
            disabled.push(pid);
            disabled.sort_unstable();
        }
        let arr = JsonValue::Array(disabled.iter().map(|p| JsonValue::Int(*p)).collect());
        Self::check_ok(ipc::patch_config(&[("disabled_profiles", arr)])?)?;

        let active = self.config.get_i64("acpi_profile").unwrap_or(1);
        if disabled.contains(&active) {
            let enabled: Vec<i64> = self
                .profiles
                .iter()
                .map(|(p, _)| *p)
                .filter(|p| !disabled.contains(p))
                .collect();
            let fallback = if enabled.contains(&1) {
                1
            } else {
                enabled.first().copied().unwrap_or(1)
            };
            // Best-effort like Qt (which swallows errors here).
            let _ = ipc::set_profile(fallback);
        }
        *self = Self::load();
        Ok(())
    }

    /// Cf. `_on_overview_dgpu_telemetry_toggled`.
    pub fn toggle_telemetry(&mut self) -> Result<(), String> {
        let next = !self.cfg_bool("overview_dgpu_telemetry_enabled", false);
        Self::check_ok(ipc::patch_config(&[(
            "overview_dgpu_telemetry_enabled",
            JsonValue::Bool(next),
        )])?)?;
        *self = Self::load();
        Ok(())
    }

    // ── Deferred controls (Qt QThreads → GPUI background executor) ──

    /// Probe live `systemctl --user is-active gigamate.service`.
    fn probe_service_active() -> bool {
        run_cmd_timeout(
            "systemctl",
            &["--user", "is-active", "gigamate.service"],
            Duration::from_secs(2),
        )
        .map(|out| out.trim() == "active")
        .unwrap_or(false)
    }

    /// Cf. `_refresh_service_status`: always probe live systemd state.
    fn refresh_service(&mut self) {
        let active = Self::probe_service_active();
        self.apply_service_active(active);
    }

    fn apply_service_active(&mut self, active: bool) {
        self.service_ok = active;
        self.daemon_ok = active;
        self.service_line = if active {
            "Daemon Active · gigamate.service".to_string()
        } else {
            "Daemon Inactive · service stopped".to_string()
        };
    }

    /// Parse `repair.acpi_pg00_status` result into `(line, tone)`.
    fn parse_acpi_pg00_status(res: Result<JsonValue, String>) -> (String, String) {
        match res {
            Ok(v) if v.get_bool("ok") == Some(false) => {
                let err = v.get_str("error").unwrap_or("unknown_error");
                (format!("ACPI status unavailable ({err})."), String::new())
            }
            Ok(v) => {
                let detail = v
                    .get_str("detail")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        "No PG00._ON ACPI timeout detected on this boot.".to_string()
                    });
                let affected = v.get_bool("affected").unwrap_or(false);
                let patched = v.get_bool("patched").unwrap_or(false);
                let tone = if affected && !patched {
                    "warning".to_string()
                } else if patched {
                    "success".to_string()
                } else {
                    String::new()
                };
                (detail, tone)
            }
            Err(e) => (format!("ACPI status unavailable ({e})."), String::new()),
        }
    }

    /// Cf. `_refresh_acpi_pg00_status` (10 s call, runs during load).
    fn refresh_acpi_pg00(&mut self) {
        let (line, tone) = Self::parse_acpi_pg00_status(ipc::repair_acpi_pg00_status());
        self.acpi_pg00_line = line;
        self.acpi_pg00_tone = tone;
    }

    /// Cf. `_on_restart_service_clicked` + `_finish_restart_service`:
    /// fire-and-forget restart, re-check after 1.5 s like Qt's QTimer.
    fn restart_service_job(cx: &mut Context<CenterApp>) {
        run_background(
            cx,
            || {
                let _ = run_cmd_timeout(
                    "systemctl",
                    &["--user", "restart", "--no-block", "gigamate.service"],
                    Duration::from_secs(5),
                );
                std::thread::sleep(Duration::from_millis(1500));
                let active = Self::probe_service_active();
                let core_status = ipc::core_status_line();
                format!("{}|{core_status}", if active { "1" } else { "0" })
            },
            |this, _cx, out| {
                let busy = this.settings.busy.take();
                if busy.as_deref() == Some("restart") {
                    let (flag, core_status) = out.split_once('|').unwrap_or(("0", ""));
                    this.settings.apply_service_active(flag == "1");
                    if !core_status.is_empty() {
                        this.core_status = core_status.to_string().into();
                    }
                }
            },
        );
    }

    /// Cf. `_on_repair_driver_clicked` + `_on_repair_finished`.
    /// Runs `repair.run` off the UI thread without blocking reloads on the UI thread.
    fn repair_driver(cx: &mut Context<CenterApp>) {
        run_background(
            cx,
            || match ipc::repair_run() {
                Ok(res) if res.get_bool("ok") == Some(true) => {
                    let _ = run_cmd_timeout(
                        "systemctl",
                        &["--user", "restart", "--no-block", "gigamate.service"],
                        Duration::from_secs(5),
                    );
                    "ok".to_string()
                }
                Ok(res) => res
                    .get_str("error")
                    .or_else(|| res.get_str("output"))
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "Driver repair failed.".to_string()),
                Err(e) => format!("repair.run: {e}"),
            },
            |this, _cx, out| {
                this.settings.busy = None;
                if out == "ok" {
                    this.settings.repair_broken = false;
                    this.settings.repair_line =
                        Some("The ACPI kernel driver was rebuilt and reloaded.".to_string());
                } else if out == "repair_helper_not_installed" {
                    this.settings.repair_line = Some(
                        "Repair helper not installed. In a terminal: sudo dkms install \
                         gigamate_acpi/<version> -k $(uname -r) --force && sudo modprobe gigamate_acpi"
                            .to_string(),
                    );
                } else {
                    this.settings.repair_line = Some(out);
                }
            },
        );
    }

    /// Cf. `_on_check_updates_clicked` + `_on_update_check_finished`.
    fn check_updates_job(cx: &mut Context<CenterApp>) {
        run_background(
            cx,
            || match ipc::updates_status() {
                Ok(v) => updates_line(&v),
                Err(e) => format!("Update check failed: {e}"),
            },
            |this, _cx, out| {
                this.settings.busy = None;
                this.settings.update_line = out;
            },
        );
    }

    /// Cf. `_on_copy_doctor_clicked`: 15 s `doctor.run` in background,
    /// then copy the formatted report to the clipboard.
    fn copy_doctor_job(cx: &mut Context<CenterApp>) {
        run_background(
            cx,
            || match ipc::run_doctor() {
                Ok(v) => format!("OK:{}", format_doctor_report(&v)),
                Err(e) => format!("ERR:{e}"),
            },
            |this, cx, out| {
                this.settings.busy = None;
                if let Some(report) = out.strip_prefix("OK:") {
                    cx.write_to_clipboard(ClipboardItem::new_string(report.to_string()));
                    this.settings.update_line =
                        "Doctor report copied to clipboard.".to_string();
                } else if let Some(err) = out.strip_prefix("ERR:") {
                    this.settings.update_line = format!("Doctor report failed: {err}");
                } else {
                    this.settings.update_line = format!("Doctor report failed: {out}");
                }
            },
        );
    }

    /// Cf. `_start_hotkey_capture` + `_on_hotkey_captured`: 5 s capture
    /// window off the UI thread, then persist `custom_hotkeys` asynchronously.
    fn capture_hotkey_job(cx: &mut Context<CenterApp>, action: String) {
        run_background(
            cx,
            move || {
                let res = match ipc::capture_hotkey(5000) {
                    Ok(v) => v,
                    Err(e) => return format!("ERR:{e}"),
                };
                if res.get_bool("ok") == Some(true) && res.get_bool("captured") == Some(true) {
                    if let Some(s) = res.get("spec") {
                        return format!("CAPTURED {action} {}", s.render());
                    }
                }
                format!("TIMEOUT {action}")
            },
            |this, cx, out| {
                this.settings.busy = None;
                if let Some(err) = out.strip_prefix("ERR:") {
                    this.settings.action_error = Some(format!("Hotkey capture failed: {err}"));
                    return;
                }
                if let Some(spec_json) = out.strip_prefix("CAPTURED ") {
                    if let Some(space) = spec_json.find(' ') {
                        let action = &spec_json[..space];
                        let spec_raw = &spec_json[space + 1..];
                        if let Some(spec) = JsonValue::parse(spec_raw) {
                            let mut hotkeys = match this.settings.config.get("custom_hotkeys") {
                                Some(JsonValue::Object(pairs)) => pairs.clone(),
                                _ => Vec::new(),
                            };
                            hotkeys.retain(|(k, _)| k != action);
                            hotkeys.push((action.to_string(), spec));
                            let obj = JsonValue::Object(hotkeys);
                            set_cfg_key(&mut this.settings.config, "custom_hotkeys", obj.clone());
                            CenterApp::settings_patch_bg(
                                cx,
                                vec![("custom_hotkeys".to_string(), obj)],
                            );
                            return;
                        }
                    }
                    this.settings.action_error = Some("Hotkey capture failed.".to_string());
                }
                // Timeout / no-device: Qt silently re-enables the button.
            },
        );
    }

    /// Cf. `_reset_hotkey`: synchronous patch like Qt.
    pub fn reset_hotkey(&mut self, action: &str) -> Result<(), String> {
        let mut hotkeys = match self.config.get("custom_hotkeys") {
            Some(JsonValue::Object(pairs)) => pairs.clone(),
            _ => Vec::new(),
        };
        hotkeys.retain(|(k, _)| k != action);
        Self::check_ok(ipc::patch_config(&[("custom_hotkeys", JsonValue::Object(hotkeys))])?)?;
        *self = Self::load();
        Ok(())
    }

    fn binding_label(&self, action: &str, default_key: &str) -> String {
        if let Some(JsonValue::Object(pairs)) = self.config.get("custom_hotkeys") {
            for (k, v) in pairs {
                if k == action {
                    if let Some(name) = v.get_str("key_name") {
                        return format!("Custom: {name}");
                    }
                }
            }
        }
        format!("Default: {default_key}")
    }

    /// Cf. `register_desktop_shortcut` in `constants.py`: KDE kwriteconfig
    /// or GNOME gsettings, best-effort with a human message.
    fn register_shortcut(action: &str, shortcut: &str) -> (bool, String) {
        let (cmd, title) = match action {
            "open_center" => ("gigamate center", "Open GigaMate Center"),
            "mode_switch" => ("gigamate profile next", "Cycle Power Profile"),
            "backlight_cycle" => ("gigamate rgb brightness-cycle", "Cycle Keyboard Brightness"),
            _ => return (false, "Unknown hotkey action.".to_string()),
        };
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let desktop_up = desktop.to_uppercase();
        let kwrite = ["kwriteconfig6", "kwriteconfig5"]
            .iter()
            .find_map(|b| which_bin(b));
        if desktop_up.contains("KDE") {
            if let Some(kw) = kwrite {
                if let Ok(home) = std::env::var("HOME") {
                    let apps_dir = std::path::PathBuf::from(home)
                        .join(".local")
                        .join("share")
                        .join("applications");
                    if let Err(e) = std::fs::create_dir_all(&apps_dir) {
                        return (false, format!("Failed to create applications dir: {e}"));
                    }
                    let desktop_path = apps_dir.join(format!("gigamate-{action}.desktop"));
                    let desktop_body = format!(
                        "[Desktop Entry]\nType=Application\nName=GigaMate: {title}\nExec={cmd}\nNoDisplay=true\n"
                    );
                    if let Err(e) = std::fs::write(&desktop_path, desktop_body) {
                        return (false, format!("Failed to write .desktop file: {e}"));
                    }
                }
                let service_name = format!("gigamate-{action}.desktop");
                let launch_val = format!("{shortcut},none,GigaMate: {title}");
                let r = run_cmd_timeout(
                    &kw,
                    &[
                        "--file",
                        "kglobalshortcutsrc",
                        "--group",
                        "services",
                        "--group",
                        &service_name,
                        "--key",
                        "_launch",
                        &launch_val,
                        "--notify",
                    ],
                    Duration::from_secs(15),
                );
                if r.is_some() {
                    if let Some(kb) = ["kbuildsycoca6", "kbuildsycoca5"]
                        .iter()
                        .find_map(|b| which_bin(b))
                    {
                        let _ = run_cmd_timeout(&kb, &[], Duration::from_secs(10));
                    }
                    return (
                        true,
                        format!("Registered KDE shortcut {shortcut} for {cmd}"),
                    );
                }
                return (false, "kwriteconfig failed.".to_string());
            }
        }
        if desktop_up.contains("GNOME") && which_bin("gsettings").is_some() {
            let base = "org.gnome.settings-daemon.plugins.media-keys";
            let path = format!(
                "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/gigamate-{action}/"
            );
            let schema = format!("{base}.custom-keybinding:{path}");
            let entry_name = format!("GigaMate: {title}");
            let gnome_binding = kde_to_gnome_shortcut(shortcut);
            let steps = [
                vec!["set", schema.as_str(), "name", entry_name.as_str()],
                vec!["set", schema.as_str(), "command", cmd],
                vec!["set", schema.as_str(), "binding", gnome_binding.as_str()],
            ];
            for args in steps {
                if run_cmd_timeout("gsettings", &args, Duration::from_secs(15)).is_none() {
                    return (false, "gsettings failed.".to_string());
                }
            }
            let existing = run_cmd_timeout(
                "gsettings",
                &["get", base, "custom-keybindings"],
                Duration::from_secs(15),
            )
            .unwrap_or_default();
            let updated_list = append_gsettings_keybinding(&existing, &path);
            if run_cmd_timeout(
                "gsettings",
                &["set", base, "custom-keybindings", &updated_list],
                Duration::from_secs(15),
            )
            .is_none()
            {
                return (false, "gsettings custom-keybindings update failed.".to_string());
            }
            return (
                true,
                format!("Registered GNOME shortcut {gnome_binding} for {cmd}"),
            );
        }
        (
            false,
            "Copy the command above and bind it in your desktop environment's Shortcuts settings."
                .to_string(),
        )
    }

    /// The 5 diagnostic chips, cf. `_populate_diag_chips`.
    fn diag_chips(&self) -> Vec<(String, String, String)> {
        let caps = &self.caps;
        let b = |k: &str| caps.get_bool(k).unwrap_or(false);

        let is_gigabyte = b("is_gigabyte_laptop");
        let product = caps
            .get_str("product_name")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Standard PC".to_string());
        let model_sub = if is_gigabyte { "(Supported)" } else { "(Generic)" }.to_string();

        let (kbd_val, kbd_sub) = match caps.get("keyboard_vid_pid") {
            Some(JsonValue::Array(items))
                if b("keyboard_detected") && items.len() == 2 =>
            {
                let nums: Vec<i64> = items
                    .iter()
                    .filter_map(|v| match v {
                        JsonValue::Int(n) => Some(*n),
                        _ => None,
                    })
                    .collect();
                if nums.len() == 2 {
                    let sub = if b("has_lamparray") {
                        "(HID LampArray)"
                    } else {
                        "(Unsupported)"
                    };
                    (format!("0x{:04X}:0x{:04X}", nums[0], nums[1]), sub.to_string())
                } else {
                    ("Not Detected".to_string(), "(No RGB Controller)".to_string())
                }
            }
            _ => ("Not Detected".to_string(), "(No RGB Controller)".to_string()),
        };

        let (acpi_val, acpi_sub) = if b("acpi_driver_loaded") {
            ("gigamate_acpi", "(Active / Loaded)")
        } else if is_gigabyte {
            ("Not Loaded", "(DKMS Required)")
        } else {
            ("Standard ACPI", "(Generic Linux)")
        };

        let (dgpu_val, dgpu_sub) = if b("dgpu_gate_supported") {
            let mode = self.cfg_str("dgpu_power_mode", "optimus");
            let mut val = mode.clone();
            if let Some(first) = val.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            (val, "(Gate Supported)".to_string())
        } else {
            ("Standard".to_string(), "(No ACPI Gate)".to_string())
        };

        let (bat_val, bat_sub) = if b("has_battery_limit") {
            ("Supported", "(EC / sysfs)")
        } else if b("battery_present") {
            ("Unsupported", "(Firmware Limited)")
        } else {
            ("No Battery", "(Continuous AC)")
        };

        vec![
            ("Device Model".into(), product, model_sub),
            ("Keyboard HID".into(), kbd_val, kbd_sub),
            ("ACPI Driver".into(), acpi_val.into(), acpi_sub.into()),
            ("Discrete GPU".into(), dgpu_val, dgpu_sub),
            ("Charge Limiter".into(), bat_val.into(), bat_sub.into()),
        ]
    }
}

fn disabled_from(config: &JsonValue) -> Vec<i64> {
    match config.get("disabled_profiles") {
        Some(JsonValue::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                JsonValue::Int(n) => Some(*n),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Run a subprocess with a timeout, cf. `run_cmd_timeout` in
/// `rust/core/src/rpc.rs`. Returns trimmed stdout on success.
fn run_cmd_timeout(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::sync::mpsc;
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = out.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        let status = child.wait().ok();
        let _ = tx.send((status, buf));
    });
    let (status, buf) = rx.recv_timeout(timeout).ok()?;
    if status.map(|s| s.success()).unwrap_or(false) {
        Some(String::from_utf8_lossy(&buf).trim().to_string())
    } else {
        None
    }
}

fn which_bin(name: &str) -> Option<String> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join(name);
            if p.is_file() {
                Some(p.to_string_lossy().to_string())
            } else {
                None
            }
        })
    })
}

/// Convert KDE shortcut syntax (`Meta+Shift+M`) to GNOME/GTK syntax (`<Super><Shift>m`).
fn kde_to_gnome_shortcut(shortcut: &str) -> String {
    let parts: Vec<&str> = shortcut.split('+').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return shortcut.to_string();
    }
    let mut out = String::new();
    for &part in &parts[..parts.len() - 1] {
        match part.to_ascii_lowercase().as_str() {
            "meta" | "super" => out.push_str("<Super>"),
            "shift" => out.push_str("<Shift>"),
            "ctrl" | "control" => out.push_str("<Control>"),
            "alt" => out.push_str("<Alt>"),
            _ => {
                out.push('<');
                out.push_str(part);
                out.push('>');
            }
        }
    }
    let key = parts[parts.len() - 1];
    out.push_str(&key.to_ascii_lowercase());
    out
}

/// Append `path` to a GVariant string-array (`@as []` or `['/a/', '/b/']`) if not already present.
fn append_gsettings_keybinding(existing: &str, path: &str) -> String {
    let mut items: Vec<String> = Vec::new();
    let trimmed = existing.trim();
    if let (Some(start), Some(end)) = (trimmed.find('['), trimmed.rfind(']')) {
        if end > start {
            for raw in trimmed[start + 1..end].split(',') {
                let s = raw.trim().trim_matches('\'').trim_matches('"');
                if !s.is_empty() {
                    items.push(s.to_string());
                }
            }
        }
    }
    if !items.iter().any(|s| s == path) {
        items.push(path.to_string());
    }
    let inner: Vec<String> = items.iter().map(|s| format!("'{s}'")).collect();
    format!("[{}]", inner.join(", "))
}

/// Cf. `_on_update_check_finished` label logic.
fn updates_line(v: &JsonValue) -> String {
    if v.get_bool("ok") == Some(false) {
        return format!(
            "Update check failed: {}",
            v.get_str("error").unwrap_or("daemon offline")
        );
    }
    if v.get_bool("reachable") == Some(false) {
        return "Offline — could not check for updates.".to_string();
    }
    if let Some(err) = v.get_str("error") {
        return format!("Update check failed: {err}");
    }
    if v.get_bool("update_available") == Some(true) {
        let latest = v
            .get_str("latest_version")
            .or_else(|| v.get_str("latest"))
            .unwrap_or("new version");
        return format!("Update available: {latest}");
    }
    format!("Up to date (v{})", env!("CARGO_PKG_VERSION"))
}

/// Cf. `_format_doctor_report`: render structured `doctor.run` JSON.
fn format_doctor_report(res: &JsonValue) -> String {
    if res.get_bool("ok") != Some(true) {
        let err = res.get_str("error").unwrap_or("daemon offline");
        return format!("gigamate doctor error: {err}");
    }
    let mut lines = vec![format!("GigaMate Doctor Report (v{})", env!("CARGO_PKG_VERSION"))];
    if let Some(checks) = res.get_array("checks") {
        for chk in checks {
            let status = chk.get_str("status").unwrap_or("unknown").to_uppercase();
            let name = chk
                .get_str("name")
                .or_else(|| chk.get_str("id"))
                .unwrap_or("check");
            let detail = chk.get_str("detail").unwrap_or("");
            lines.push(format!("[{status}] {name}: {detail}"));
            if let Some(hint) = chk.get_str("fix_hint") {
                lines.push(format!("  Fix: {hint}"));
            }
        }
    }
    let ok_c = res.get_i64("ok_count").unwrap_or(0);
    let warn_c = res.get_i64("warn_count").unwrap_or(0);
    let fail_c = res.get_i64("fail_count").unwrap_or(0);
    lines.push(format!("Summary: {ok_c} ok, {warn_c} warn, {fail_c} fail"));
    lines.join("\n")
}

fn set_cfg_key(obj: &mut JsonValue, key: &str, val: JsonValue) {
    if let JsonValue::Object(entries) = obj {
        if let Some((_, v)) = entries.iter_mut().find(|(k, _)| k == key) {
            *v = val;
        } else {
            entries.push((key.to_string(), val));
        }
    }
}

impl CenterApp {
    /// Confirmed dGPU ACPI PG00._ON timeout patch job.
    pub fn confirm_settings_acpi_pg00_fix(&mut self, cx: &mut Context<Self>) {
        if self.settings.busy.is_some() {
            return;
        }
        self.settings.busy = Some("acpi_fix".to_string());
        cx.notify();
        run_background(
            cx,
            || {
                let (ok, detail) = match ipc::repair_acpi_pg00_fix() {
                    Ok(res) => {
                        let ok = res.get_bool("ok") == Some(true);
                        let detail = res
                            .get_str("detail")
                            .or_else(|| res.get_str("error"))
                            .or_else(|| res.get_str("output"))
                            .map(|d| d.to_string())
                            .unwrap_or_default();
                        (ok, detail)
                    }
                    Err(e) => (false, format!("repair.acpi_pg00_fix: {e}")),
                };
                let (acpi_line, acpi_tone) =
                    SettingsState::parse_acpi_pg00_status(ipc::repair_acpi_pg00_status());
                JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(ok)),
                    ("detail", JsonValue::Str(detail)),
                    ("acpi_line", JsonValue::Str(acpi_line)),
                    ("acpi_tone", JsonValue::Str(acpi_tone)),
                ])
                .render()
            },
            |this, _cx, out| {
                this.settings.busy = None;
                let parsed = JsonValue::parse(&out).unwrap_or(JsonValue::Object(vec![]));
                let ok = parsed.get_bool("ok").unwrap_or(false);
                let detail = parsed.get_str("detail").unwrap_or("").to_string();
                this.settings.acpi_pg00_line = parsed
                    .get_str("acpi_line")
                    .unwrap_or("ACPI status unavailable.")
                    .to_string();
                this.settings.acpi_pg00_tone =
                    parsed.get_str("acpi_tone").unwrap_or("").to_string();
                this.settings.repair_line = Some(if ok {
                    if detail.is_empty() {
                        "Patched SSDT override installed. Perform a full power-off and boot to apply."
                            .to_string()
                    } else {
                        detail
                    }
                } else if detail.is_empty() {
                    "Could not patch SSDT. See docs/TROUBLESHOOTING.md for manual steps."
                        .to_string()
                } else {
                    detail
                });
            },
        );
    }

    /// Patch settings config off the UI thread via `jobs::run_background`.
    fn settings_patch_bg(cx: &mut Context<Self>, entries: Vec<(String, JsonValue)>) {
        run_background(
            cx,
            move || {
                let refs: Vec<(&str, JsonValue)> = entries
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.clone()))
                    .collect();
                match ipc::patch_config(&refs) {
                    Ok(_) => String::new(),
                    Err(e) => e,
                }
            },
            |this, _cx, err| {
                if !err.is_empty() {
                    this.settings.action_error = Some(err);
                }
            },
        );
    }

    pub fn render_settings(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.tokens();
        let p = self.pal();
        let s = &self.settings;
        let current_pref = s.theme_pref();
        let telemetry_on = s.cfg_bool("overview_dgpu_telemetry_enabled", false);
        let chips = s.diag_chips();
        let profiles = s.profiles.clone();
        let disabled = s.disabled.clone();
        let err = s.load_error.clone().or_else(|| s.action_error.clone());

        let section_header = |title: &str| ui::section_title(title.to_string(), &t);

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .gap_4()
            .p_6()
            .id("settings-scroll")
            .overflow_y_scroll()
            .child(ui::page_header(
                "Settings",
                "Appearance, visible profiles, shortcuts, background daemon, diagnostics & updates",
                &t,
            ));

        if let Some(e) = err {
            col = col.child(ui::banner("Core data incomplete", e, Tone::Error, &t));
        }

        // ── 1. Appearance Card ──
        col = col.child(
            ui::card(&t)
                .child(section_header("APPEARANCE"))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(t.text_primary))
                                        .child("Color scheme"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(t.text_secondary))
                                        .child("Follow desktop appearance or force Dark / Light mode."),
                                ),
                        )
                        .child({
                            let entity = cx.entity().clone();
                            ui::segmented_bar(
                                "theme-pref",
                                &THEME_PREFS,
                                current_pref.as_str(),
                                &t,
                                move |key, _window, cx| {
                                    let pref = key.to_string();
                                    let _ = entity.update(cx, |this, cx| {
                                        this.settings.action_error = None;
                                        set_cfg_key(
                                            &mut this.settings.config,
                                            "ui_theme",
                                            JsonValue::Str(pref.clone()),
                                        );
                                        this.sync_theme(cx);
                                        cx.notify();
                                        Self::settings_patch_bg(
                                            cx,
                                            vec![("ui_theme".to_string(), JsonValue::Str(pref))],
                                        );
                                    });
                                },
                            )
                        }),
                ),
        );

        // ── 2. Visible Power Profiles Card ──
        let enabled_count = profiles.iter().filter(|(p, _)| !disabled.contains(p)).count();
        col = col.child(
            ui::card(&t)
                .child(section_header("VISIBLE POWER PROFILES"))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.text_secondary))
                        .child("Disable profiles you don't use. At least one profile must remain enabled."),
                )
                .child(ui::highlight_row(
                    "hl-visible-profiles",
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_4()
                        .children(profiles.iter().map(|(pid, name)| {
                            let pid = *pid;
                            let shown = !disabled.contains(&pid);
                            Checkbox::new(("prof-cb", pid as u64))
                                .label(name.clone())
                                .checked(shown)
                                .disabled(enabled_count <= 1 && shown)
                                .on_click(cx.listener(
                                    move |this, _checked: &bool, _window, cx| {
                                        this.settings.action_error = None;
                                        if this.settings.removal_leaves_none(pid) {
                                            this.settings.action_error = Some(
                                                "At least one power profile must remain enabled."
                                                    .to_string(),
                                            );
                                            cx.notify();
                                            return;
                                        }
                                        if let Some(pos) =
                                            this.settings.disabled.iter().position(|&x| x == pid)
                                        {
                                            this.settings.disabled.remove(pos);
                                        } else {
                                            this.settings.disabled.push(pid);
                                            this.settings.disabled.sort_unstable();
                                        }
                                        let arr = JsonValue::Array(
                                            this.settings
                                                .disabled
                                                .iter()
                                                .map(|&n| JsonValue::Int(n))
                                                .collect(),
                                        );
                                        set_cfg_key(
                                            &mut this.settings.config,
                                            "disabled_profiles",
                                            arr.clone(),
                                        );
                                        let active = this
                                            .settings
                                            .config
                                            .get_i64("acpi_profile")
                                            .unwrap_or(1);
                                        let fallback_profile = if this
                                            .settings
                                            .disabled
                                            .contains(&active)
                                        {
                                            let enabled: Vec<i64> = this
                                                .settings
                                                .profiles
                                                .iter()
                                                .map(|(p, _)| *p)
                                                .filter(|p| !this.settings.disabled.contains(p))
                                                .collect();
                                            let fb = if enabled.contains(&1) {
                                                1
                                            } else {
                                                enabled.first().copied().unwrap_or(1)
                                            };
                                            set_cfg_key(
                                                &mut this.settings.config,
                                                "acpi_profile",
                                                JsonValue::Int(fb),
                                            );
                                            Some(fb)
                                        } else {
                                            None
                                        };
                                        cx.notify();
                                        Self::settings_patch_bg(
                                            cx,
                                            vec![("disabled_profiles".to_string(), arr)],
                                        );
                                        if let Some(fb) = fallback_profile {
                                            run_background(
                                                cx,
                                                move || {
                                                    let _ = ipc::set_profile(fb);
                                                    String::new()
                                                },
                                                |_, _, _| {},
                                            );
                                        }
                                    },
                                ))
                        })),
                    self.is_section_highlighted("visible_profiles"),
                    &t,
                )),
        );

        // ── 3. Overview Telemetry Card ──
        col = col.child(
            ui::card(&t)
                .child(section_header("OVERVIEW TELEMETRY"))
                .child(
                    div().flex().flex_col().gap_1().child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .py_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(p.text))
                                            .child("dGPU temperature & power"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(rgb(p.sub))
                                            .child("Only while the Overview is open, on AC, and when the dGPU is already awake."),
                                    ),
                            )
                            .child(
                                Switch::new("telemetry-toggle")
                                    .checked(telemetry_on)
                                    .on_click(cx.listener(
                                        move |this, on: &bool, _window, cx| {
                                            let next = *on;
                                            this.settings.action_error = None;
                                            let cur = this.settings.cfg_bool(
                                                "overview_dgpu_telemetry_enabled",
                                                false,
                                            );
                                            if cur != next {
                                                set_cfg_key(
                                                    &mut this.settings.config,
                                                    "overview_dgpu_telemetry_enabled",
                                                    JsonValue::Bool(next),
                                                );
                                                cx.notify();
                                                Self::settings_patch_bg(
                                                    cx,
                                                    vec![(
                                                        "overview_dgpu_telemetry_enabled"
                                                            .to_string(),
                                                        JsonValue::Bool(next),
                                                    )],
                                                );
                                            }
                                        },
                                    )),
                            ),
                    ),
                ),
        );

        // ── 4. Input & Desktop Shortcuts Card ──
        {
            let busy = s.busy.clone();
            let mut body = ui::card(&t).child(section_header("INPUT & DESKTOP SHORTCUTS"));
            for (i, (action, title, default_key)) in SHORTCUT_ACTIONS.iter().enumerate() {
                let action = action.to_string();
                let capturing = busy.as_deref() == Some(format!("capture:{action}").as_str());
                let binding = s.binding_label(&action, default_key);
                let act_rec = action.clone();
                let act_rst = action.clone();
                let cmd = match action.as_str() {
                    "open_center" => "gigamate center",
                    "mode_switch" => "gigamate profile next",
                    "backlight_cycle" => "gigamate rgb brightness-cycle",
                    _ => "",
                }
                .to_string();
                let act_reg = action.clone();
                let dk = default_key.to_string();

                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p(px(12.0))
                        .rounded(px(10.0))
                        .bg(rgb(t.surface_container_high))
                        .border_1()
                        .border_color(rgb(t.outline_variant))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(t.text_primary))
                                                .child(*title),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(rgb(t.text_secondary))
                                                .child(binding),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap_2()
                                        .child(ui::action_button(
                                            ("rec", i),
                                            if capturing {
                                                "Press key…"
                                            } else {
                                                "Record Hardware Key"
                                            },
                                            ButtonVariant::Secondary,
                                            busy.is_some(),
                                            &t,
                                            cx.listener(
                                                move |this, _e: &ClickEvent, _window, cx| {
                                                    if this.settings.busy.is_some() {
                                                        return;
                                                    }
                                                    this.settings.busy =
                                                        Some(format!("capture:{act_rec}"));
                                                    this.settings.action_error = None;
                                                    cx.notify();
                                                    SettingsState::capture_hotkey_job(
                                                        cx,
                                                        act_rec.clone(),
                                                    );
                                                },
                                            ),
                                        ))
                                        .child(ui::action_button(
                                            ("rst", i),
                                            "Reset",
                                            ButtonVariant::Secondary,
                                            false,
                                            &t,
                                            cx.listener(
                                                move |this, _e: &ClickEvent, _window, cx| {
                                                    this.settings.action_error = None;
                                                    let mut hotkeys = match this
                                                        .settings
                                                        .config
                                                        .get("custom_hotkeys")
                                                    {
                                                        Some(JsonValue::Object(pairs)) => {
                                                            pairs.clone()
                                                        }
                                                        _ => Vec::new(),
                                                    };
                                                    hotkeys.retain(|(k, _)| k != &act_rst);
                                                    let updated = JsonValue::Object(hotkeys);
                                                    set_cfg_key(
                                                        &mut this.settings.config,
                                                        "custom_hotkeys",
                                                        updated.clone(),
                                                    );
                                                    cx.notify();
                                                    Self::settings_patch_bg(
                                                        cx,
                                                        vec![(
                                                            "custom_hotkeys".to_string(),
                                                            updated,
                                                        )],
                                                    );
                                                },
                                            ),
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .pt_2()
                                .border_t_1()
                                .border_color(rgb(t.outline_variant))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(rgb(t.text_muted))
                                                .child("Desktop command:"),
                                        )
                                        .child(
                                            ui::mono()
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(t.text_primary))
                                                .child(cmd.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap_2()
                                        .child(ui::action_button(
                                            ("copy", i),
                                            "Copy",
                                            ButtonVariant::Secondary,
                                            false,
                                            &t,
                                            cx.listener(
                                                move |this, _e: &ClickEvent, _window, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(cmd.clone()),
                                                    );
                                                    this.settings.shortcut_status =
                                                        format!("Copied: {cmd}");
                                                    cx.notify();
                                                },
                                            ),
                                        ))
                                        .child(ui::action_button(
                                            ("reg", i),
                                            format!("Register ({dk})"),
                                            ButtonVariant::Secondary,
                                            false,
                                            &t,
                                            cx.listener(
                                                move |_this, _e: &ClickEvent, _window, cx| {
                                                    let act = act_reg.clone();
                                                    let key_str = dk.clone();
                                                    run_background(
                                                        cx,
                                                        move || {
                                                            let (_, msg) =
                                                                SettingsState::register_shortcut(
                                                                    &act, &key_str,
                                                                );
                                                            msg
                                                        },
                                                        |this, _cx, msg| {
                                                            this.settings.shortcut_status = msg;
                                                        },
                                                    );
                                                },
                                            ),
                                        )),
                                ),
                        ),
                );
            }
            if !s.shortcut_status.is_empty() {
                body = body.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.text_secondary))
                        .child(s.shortcut_status.clone()),
                );
            }
            col = col.child(body);
        }

        // ── 5. Background Daemon & Driver Card ──
        {
            let busy = s.busy.clone();
            let restart_running = busy.as_deref() == Some("restart");
            let repair_running = busy.as_deref() == Some("repair");
            let acpi_running = busy.as_deref() == Some("acpi_fix");
            let acpi_fix_label = if acpi_running {
                "Working…"
            } else {
                "Fix dGPU ACPI"
            };
            let acpi_tone = match s.acpi_pg00_tone.as_str() {
                "warning" => Tone::Warning,
                "success" => Tone::Success,
                _ => Tone::Neutral,
            };

            let mut body = ui::card(&t)
                .child(ui::section_title_row(
                    "BACKGROUND DAEMON & DRIVER",
                    ui::status_pill(
                        if s.service_ok {
                            "gigamate.service · Active"
                        } else {
                            "gigamate.service · Inactive"
                        },
                        if s.service_ok {
                            Tone::Success
                        } else {
                            Tone::Error
                        },
                        &t,
                    ),
                    &t,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_6()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(t.text_muted))
                                                .child("DAEMON"),
                                        )
                                        .child(
                                            ui::mono()
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(t.text_primary))
                                                .child(s.service_line.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(t.text_muted))
                                                .child("CORE"),
                                        )
                                        .child(
                                            ui::mono()
                                                .text_size(px(13.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(t.text_primary))
                                                .child(self.core_status.clone().to_string()),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap_2()
                                .child(ui::action_button(
                                    "btn-restart",
                                    if restart_running {
                                        "Restarting…"
                                    } else {
                                        "Restart Daemon"
                                    },
                                    ButtonVariant::Secondary,
                                    busy.is_some(),
                                    &t,
                                    cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        if this.settings.busy.is_some() {
                                            return;
                                        }
                                        this.settings.busy = Some("restart".to_string());
                                        this.settings.action_error = None;
                                        cx.notify();
                                        SettingsState::restart_service_job(cx);
                                    }),
                                ))
                                .child(ui::action_button(
                                    "btn-repair",
                                    if repair_running {
                                        "Repairing…"
                                    } else {
                                        "Repair Driver"
                                    },
                                    ButtonVariant::Secondary,
                                    busy.is_some(),
                                    &t,
                                    cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                        if this.settings.busy.is_some() {
                                            return;
                                        }
                                        this.settings.busy = Some("repair".to_string());
                                        this.settings.repair_line = None;
                                        cx.notify();
                                        run_background(
                                            cx,
                                            || match ipc::repair_status() {
                                                Ok(v) if v.get_bool("ok") == Some(false) => {
                                                    format!(
                                                        "ERR:{}",
                                                        v.get_str("error").unwrap_or("unknown_error")
                                                    )
                                                }
                                                Ok(v) if v.get_bool("available") == Some(false) => {
                                                    "UNAVAIL".to_string()
                                                }
                                                Err(e) => format!("ERR:{e}"),
                                                _ => "OK".to_string(),
                                            },
                                            |this, cx, out| {
                                                if out == "UNAVAIL" {
                                                    this.settings.busy = None;
                                                    this.settings.repair_line = Some(
                                                        "Repair helper not installed. In a terminal: sudo dkms install gigamate_acpi/<version> -k $(uname -r) --force && sudo modprobe gigamate_acpi".to_string(),
                                                    );
                                                } else if let Some(e) = out.strip_prefix("ERR:") {
                                                    this.settings.busy = None;
                                                    this.settings.repair_line =
                                                        Some(format!("repair.status: {e}"));
                                                } else {
                                                    SettingsState::repair_driver(cx);
                                                }
                                            },
                                        );
                                    }),
                                )),
                        ),
                );

            if s.repair_broken {
                body = body.child(ui::banner(
                    "ACPI kernel driver not loaded",
                    "The ACPI kernel driver (gigamate_acpi) is not loaded — rebuild and reload it for the running kernel.",
                    Tone::Error,
                    &t,
                ));
            }
            if let Some(line) = s.repair_line.clone() {
                body = body.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.text_secondary))
                        .child(line),
                );
            }
            body = body.child(ui::highlight_row(
                "hl-daemon-driver",
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(t.outline_variant))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(t.text_primary))
                                            .child("dGPU ACPI Timeout Fix (PG00._ON)"),
                                    )
                                    .child(ui::status_pill(
                                        if s.acpi_pg00_tone == "success" {
                                            "Patched"
                                        } else if s.acpi_pg00_tone == "warning" {
                                            "Needs Fix"
                                        } else {
                                            "Unknown"
                                        },
                                        acpi_tone,
                                        &t,
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(t.text_secondary))
                                    .child(s.acpi_pg00_line.clone()),
                            ),
                    )
                    .child(ui::action_button(
                        "btn-acpi-fix",
                        acpi_fix_label,
                        ButtonVariant::Secondary,
                        busy.is_some(),
                        &t,
                        cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                            if this.settings.busy.is_some() {
                                return;
                            }
                            this.open_confirm_dialog(
                                crate::overlays::ACPI_PG00_FIX_TITLE,
                                "ACPI Patch",
                                Tone::Warning,
                                crate::overlays::ACPI_PG00_FIX_TEXT,
                                "Patch & Rebuild",
                                crate::overlays::ConfirmAction::SettingsAcpiPg00Fix,
                                cx,
                            );
                        }),
                    )),
                self.is_section_highlighted("daemon_driver"),
                &t,
            ));
            col = col.child(body);
        }

        // ── 6. Hardware Diagnostics & Updates Card ──
        col = col.child(
            ui::card(&t)
                .child(ui::section_title_row(
                    "HARDWARE DIAGNOSTICS & UPDATES",
                    ui::action_button(
                        "btn-doctor",
                        if s.busy.as_deref() == Some("doctor") {
                            "Running…"
                        } else {
                            "Copy Doctor Report"
                        },
                        ButtonVariant::Secondary,
                        s.busy.is_some(),
                        &t,
                        cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                            if this.settings.busy.is_some() {
                                return;
                            }
                            this.settings.busy = Some("doctor".to_string());
                            this.settings.update_line = "Running diagnostics…".to_string();
                            cx.notify();
                            SettingsState::copy_doctor_job(cx);
                        }),
                    ),
                    &t,
                ))
                .child(
                    div().flex().flex_row().flex_wrap().gap_2().children(
                        chips.iter().map(|(title, val, sub)| {
                            let clean_sub = sub
                                .trim()
                                .trim_start_matches('(')
                                .trim_end_matches(')')
                                .to_string();
                            ui::metric_tile(&t)
                                .min_w(px(160.0))
                                .flex_1()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_muted))
                                        .child(title.to_uppercase()),
                                )
                                .child(
                                    ui::mono()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(val.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(rgb(t.text_secondary))
                                        .child(clean_sub),
                                )
                        }),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .pt_3()
                        .border_t_1()
                        .border_color(rgb(t.outline_variant))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(t.text_primary))
                                        .child(format!("GigaMate v{}", env!("CARGO_PKG_VERSION"))),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(t.text_secondary))
                                        .child(if s.update_line.is_empty() {
                                            "Not checked yet".to_string()
                                        } else {
                                            s.update_line.clone()
                                        }),
                                ),
                        )
                        .child(ui::action_button(
                            "btn-updates",
                            if s.busy.as_deref() == Some("updates") {
                                "Checking…"
                            } else {
                                "Check for Updates"
                            },
                            ButtonVariant::Primary,
                            s.busy.is_some(),
                            &t,
                            cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                if this.settings.busy.is_some() {
                                    return;
                                }
                                this.settings.busy = Some("updates".to_string());
                                this.settings.update_line = "Checking for updates…".to_string();
                                cx.notify();
                                SettingsState::check_updates_job(cx);
                            }),
                        )),
                ),
        );

        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare_state() -> SettingsState {
        SettingsState {
            config: JsonValue::obj(vec![("acpi_profile", JsonValue::Int(1))]),
            caps: JsonValue::Object(vec![]),
            daemon_ok: true,
            profiles: PROFILE_NAMES
                .iter()
                .map(|(pid, name)| (*pid, name.to_string()))
                .collect(),
            disabled: Vec::new(),
            load_error: None,
            action_error: None,
            service_line: String::new(),
            service_ok: true,
            acpi_pg00_line: String::new(),
            acpi_pg00_tone: String::new(),
            repair_line: None,
            repair_broken: false,
            update_line: String::new(),
            shortcut_status: String::new(),
            busy: None,
        }
    }

    /// Qt `_on_profile_enable_toggled` refuses to disable the last remaining
    /// profile. The guard is pure (runs before any RPC), so it is tested
    /// with no daemon and no side effects.
    #[test]
    fn last_enabled_profile_cannot_be_disabled() {
        let mut s = bare_state();
        s.disabled = vec![0, 2, 3];
        assert!(s.removal_leaves_none(1));
        assert!(!s.removal_leaves_none(0)); // re-enabling is always allowed
        assert!(!s.removal_leaves_none(2));

        let s = bare_state();
        assert!(!s.removal_leaves_none(1)); // plenty enabled
    }

    /// Cf. `_format_doctor_report`: pure rendering, no daemon needed.
    #[test]
    fn doctor_report_shape() {
        let res = JsonValue::parse(
            r#"{"ok": true, "checks": [
                {"status": "ok", "name": "acpi", "detail": "loaded"},
                {"status": "warn", "id": "rgb", "detail": "no lamp", "fix_hint": "plug kbd"}
            ], "ok_count": 1, "warn_count": 1, "fail_count": 0}"#,
        )
        .unwrap();
        let out = format_doctor_report(&res);
        assert!(out.contains("[OK] acpi: loaded"));
        assert!(out.contains("[WARN] rgb: no lamp"));
        assert!(out.contains("Fix: plug kbd"));
        assert!(out.contains("Summary: 1 ok, 1 warn, 0 fail"));

        let err = JsonValue::parse(r#"{"ok": false, "error": "daemon offline"}"#).unwrap();
        assert!(format_doctor_report(&err).contains("daemon offline"));
    }

    #[test]
    fn updates_line_shapes() {
        let v = JsonValue::parse(r#"{"ok": true, "update_available": true, "latest_version": "6.0.4"}"#).unwrap();
        assert_eq!(updates_line(&v), "Update available: 6.0.4");
        let v = JsonValue::parse(r#"{"ok": true, "reachable": false}"#).unwrap();
        assert!(updates_line(&v).contains("Offline"));
        let v = JsonValue::parse(r#"{"ok": false, "error": "timeout"}"#).unwrap();
        assert!(updates_line(&v).contains("timeout"));
    }

    #[test]
    fn binding_label_shapes() {
        let s = bare_state();
        assert_eq!(s.binding_label("open_center", "Meta+G"), "Default: Meta+G");
    }
}
