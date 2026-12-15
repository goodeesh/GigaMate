//! JSON-RPC command dispatch for `gigamate-core`.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gigamate_common::config_store;

use crate::backlight;
use crate::battery;
use crate::discovery;
use crate::hid;
use crate::hotkeys;
use crate::json::JsonValue;
use crate::monotonic;
use crate::powerd_client;
use crate::ppd;
use crate::usbc_sysfs;
use crate::world;
use crate::{cfg_bool, cfg_i64, cfg_str, Runtime, VERSION};

const REPAIR_HELPER: &str = "/usr/lib/gigamate/gigamate-repair";
const TLP_HANDOFF_PATH: &str = "/etc/tlp.d/99-gigamate.conf";
const TLP_CONF_PATH: &str = "/etc/tlp.conf";
const TLP_AUTO_SWITCH_MARKER: &str = "# GigaMate handoff: disable TLP auto-switch";
const POWERDEVIL_AC_SECTIONS: [&str; 5] = [
    "[AC][Performance]",
    "[Battery][Performance]",
    "[LowBattery][Performance]",
    "[AC]",
    "[Battery]",
];

pub(crate) fn ok_response(mut fields: Vec<(&str, JsonValue)>) -> String {
    let mut out = Vec::with_capacity(fields.len() + 1);
    out.push(("ok", JsonValue::Bool(true)));
    out.append(&mut fields);
    JsonValue::obj(out).render()
}

pub(crate) fn ok_object(val: JsonValue) -> String {
    match val {
        JsonValue::Object(mut pairs) => {
            pairs.retain(|(k, _)| k != "ok");
            let mut out = Vec::with_capacity(pairs.len() + 1);
            out.push(("ok".to_string(), JsonValue::Bool(true)));
            out.append(&mut pairs);
            JsonValue::Object(out).render()
        }
        other => ok_response(vec![("data", other)]),
    }
}

pub(crate) fn err_response(msg: impl Into<String>) -> String {
    JsonValue::obj(vec![
        ("ok", JsonValue::Bool(false)),
        ("error", JsonValue::Str(msg.into())),
    ])
    .render()
}

fn opt_i64(v: Option<i64>) -> JsonValue {
    v.map(JsonValue::Int).unwrap_or(JsonValue::Null)
}

fn run_cmd_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<(bool, String, String), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn {program}: {e}"))?;
    let out_reader = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
            buf
        })
    });
    let err_reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
            buf
        })
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = out_reader {
                    let _ = h.join();
                }
                if let Some(h) = err_reader {
                    let _ = h.join();
                }
                return Err(format!("{program} timed out"));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = out_reader {
                    let _ = h.join();
                }
                if let Some(h) = err_reader {
                    let _ = h.join();
                }
                return Err(format!("wait failed for {program}: {e}"));
            }
        }
    };
    let stdout_bytes = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr_bytes = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    Ok((status.success(), stdout, stderr))
}

fn parse_last_json_line(text: &str) -> Option<JsonValue> {
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') {
            if let Some(parsed) = JsonValue::parse(trimmed) {
                return Some(parsed);
            }
        }
    }
    None
}

fn handle_repair_status(helper_path: &Path) -> String {
    if !helper_path.exists() {
        return ok_response(vec![
            ("available", JsonValue::Bool(false)),
            (
                "helper_path",
                JsonValue::Str(helper_path.to_string_lossy().to_string()),
            ),
        ]);
    }
    let prog = helper_path.to_string_lossy().to_string();
    match run_cmd_timeout(&prog, &["status"], Duration::from_secs(5)) {
        Ok((success, stdout, stderr)) => {
            if let Some(JsonValue::Object(mut pairs)) = parse_last_json_line(&stdout) {
                pairs.retain(|(k, _)| k != "available");
                pairs.push(("available".to_string(), JsonValue::Bool(true)));
                ok_object(JsonValue::Object(pairs))
            } else if success {
                ok_response(vec![
                    ("available", JsonValue::Bool(true)),
                    ("output", JsonValue::Str(stdout)),
                ])
            } else {
                let msg = if !stderr.is_empty() {
                    stderr
                } else if !stdout.is_empty() {
                    stdout
                } else {
                    "repair status failed".to_string()
                };
                err_response(msg)
            }
        }
        Err(e) => err_response(e),
    }
}

fn handle_repair_run(helper_path: &Path) -> String {
    if !helper_path.exists() {
        return err_response("repair_helper_not_installed");
    }
    let prog = helper_path.to_string_lossy().to_string();
    let res = if gigamate_common::world::is_root() {
        run_cmd_timeout(&prog, &[], Duration::from_secs(28))
    } else {
        run_cmd_timeout("pkexec", &[&prog], Duration::from_secs(28))
    };
    match res {
        Ok((success, stdout, stderr)) => {
            if let Some(parsed) = parse_last_json_line(&stdout) {
                if parsed.get_bool("ok") == Some(false) {
                    return parsed.render();
                }
                return ok_object(parsed);
            }
            if success {
                ok_response(vec![("output", JsonValue::Str(stdout))])
            } else {
                let msg = if !stderr.is_empty() {
                    stderr
                } else if !stdout.is_empty() {
                    stdout
                } else {
                    "repair failed".to_string()
                };
                err_response(msg)
            }
        }
        Err(e) => err_response(e),
    }
}

fn handle_repair_acpi_pg00_status(helper_path: &Path) -> String {
    if !helper_path.exists() {
        return ok_response(vec![
            ("available", JsonValue::Bool(false)),
            ("affected", JsonValue::Bool(false)),
            ("patched", JsonValue::Bool(false)),
        ]);
    }
    let prog = helper_path.to_string_lossy().to_string();
    match run_cmd_timeout(&prog, &["acpi-pg00-status"], Duration::from_secs(5)) {
        Ok((success, stdout, stderr)) => {
            if let Some(JsonValue::Object(mut pairs)) = parse_last_json_line(&stdout) {
                pairs.retain(|(k, _)| k != "available");
                pairs.push(("available".to_string(), JsonValue::Bool(true)));
                ok_object(JsonValue::Object(pairs))
            } else if success {
                ok_response(vec![
                    ("available", JsonValue::Bool(true)),
                    ("output", JsonValue::Str(stdout)),
                ])
            } else {
                let msg = if !stderr.is_empty() {
                    stderr
                } else if !stdout.is_empty() {
                    stdout
                } else {
                    "acpi-pg00-status failed".to_string()
                };
                err_response(msg)
            }
        }
        Err(e) => err_response(e),
    }
}

fn handle_repair_acpi_pg00_fix(helper_path: &Path) -> String {
    if !helper_path.exists() {
        return err_response("repair_helper_not_installed");
    }
    let prog = helper_path.to_string_lossy().to_string();
    let res = if gigamate_common::world::is_root() {
        run_cmd_timeout(&prog, &["acpi-pg00-fix"], Duration::from_secs(180))
    } else {
        run_cmd_timeout("pkexec", &[&prog, "acpi-pg00-fix"], Duration::from_secs(180))
    };
    match res {
        Ok((success, stdout, stderr)) => {
            if let Some(parsed) = parse_last_json_line(&stdout) {
                if parsed.get_bool("ok") == Some(false) {
                    return parsed.render();
                }
                return ok_object(parsed);
            }
            if success {
                ok_response(vec![("output", JsonValue::Str(stdout))])
            } else {
                let msg = if !stderr.is_empty() {
                    stderr
                } else if !stdout.is_empty() {
                    stdout
                } else {
                    "acpi-pg00-fix failed".to_string()
                };
                err_response(msg)
            }
        }
        Err(e) => err_response(e),
    }
}

fn reload_powerdevil_best_effort() {
    for bin in ["qdbus6", "qdbus"] {
        if Command::new(bin)
            .args([
                "org.kde.Solid.PowerManagement",
                "/org/kde/Solid/PowerManagement",
                "org.kde.Solid.PowerManagement.refreshStatus",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
        {
            return;
        }
    }
}

fn powerdevil_rc_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    Path::new(&home).join(".config/powerdevilrc")
}

fn handoff_backup_path() -> std::path::PathBuf {
    world::config_dir().join("power_handoff_backup.json")
}

fn run_privileged_shell(script: &str) -> Result<(), String> {
    let res = if gigamate_common::world::is_root() {
        run_cmd_timeout("/bin/sh", &["-c", script], Duration::from_secs(25))
    } else {
        run_cmd_timeout("pkexec", &["/bin/sh", "-c", script], Duration::from_secs(25))
    };
    match res {
        Ok((true, _, _)) => Ok(()),
        Ok((false, stdout, stderr)) => {
            let msg = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                "privileged command failed".to_string()
            };
            Err(msg)
        }
        Err(e) => Err(e),
    }
}

fn deactivate_ac_conflicts() -> Result<String, String> {
    let status = discovery::system_power_status();
    let conflict_ids: Vec<String> = status
        .get_array("conflicts")
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get_str("id").map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    if conflict_ids.is_empty() {
        return Ok("No conflicting external AC switchers detected.".to_string());
    }

    let backup_path = handoff_backup_path();
    let mut backup_pairs: Vec<(String, JsonValue)> = match world::read_json(&backup_path) {
        Some(JsonValue::Object(pairs)) => pairs,
        _ => Vec::new(),
    };
    let mut actions_done: Vec<String> = Vec::new();

    if conflict_ids.iter().any(|c| c == "powerdevil") {
        let rc_path = powerdevil_rc_path();
        if rc_path.is_file() {
            let content = std::fs::read_to_string(&rc_path)
                .map_err(|e| format!("failed to read powerdevilrc: {e}"))?;
            let mut new_lines = String::with_capacity(content.len());
            let mut section = String::new();
            let mut pd_backup: Vec<(String, JsonValue)> = Vec::new();
            for raw_line in content.split_inclusive('\n') {
                let stripped = raw_line.trim();
                if stripped.starts_with('[') && stripped.ends_with(']') {
                    section = stripped.to_string();
                    new_lines.push_str(raw_line);
                } else if let Some(val) = stripped.strip_prefix("PowerProfile=") {
                    if POWERDEVIL_AC_SECTIONS.contains(&section.as_str()) {
                        pd_backup.push((section.clone(), JsonValue::Str(val.trim().to_string())));
                    } else {
                        new_lines.push_str(raw_line);
                    }
                } else {
                    new_lines.push_str(raw_line);
                }
            }
            std::fs::write(&rc_path, new_lines)
                .map_err(|e| format!("failed to write powerdevilrc: {e}"))?;
            if !pd_backup.is_empty() {
                backup_pairs.retain(|(k, _)| k != "powerdevil");
                backup_pairs.push(("powerdevil".to_string(), JsonValue::Object(pd_backup)));
            }
            reload_powerdevil_best_effort();
            actions_done.push("KDE PowerDevil".to_string());
        }
    }

    let mut sys_cmds: Vec<String> = Vec::new();
    if conflict_ids.iter().any(|c| c == "tlp") {
        sys_cmds.push(format!(
            "mkdir -p /etc/tlp.d && \
             printf '# Managed by GigaMate — GigaMate drives AC/Battery switching via tlp-pd\\nTLP_AUTO_SWITCH=0\\n' > {TLP_HANDOFF_PATH} && \
             test -f {TLP_CONF_PATH} && \
             sed -i '/^{TLP_AUTO_SWITCH_MARKER}$/,+1d' {TLP_CONF_PATH} && \
             printf '\\n{TLP_AUTO_SWITCH_MARKER}\\nTLP_AUTO_SWITCH=0\\n' >> {TLP_CONF_PATH} && \
             (systemctl is-active --quiet tlp-pd.service && systemctl restart tlp-pd.service || systemctl reload tlp.service || true)"
        ));
        actions_done.push("TLP".to_string());
    }
    if conflict_ids.iter().any(|c| c == "auto_cpufreq") {
        sys_cmds.push("systemctl disable --now auto-cpufreq.service".to_string());
        backup_pairs.retain(|(k, _)| k != "auto_cpufreq_disabled");
        backup_pairs.push(("auto_cpufreq_disabled".to_string(), JsonValue::Bool(true)));
        actions_done.push("auto-cpufreq".to_string());
    }

    if !sys_cmds.is_empty() {
        run_privileged_shell(&sys_cmds.join(" && "))?;
    }

    if !backup_pairs.is_empty() {
        if let Some(parent) = backup_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let rendered = JsonValue::Object(backup_pairs).render();
        let _ = world::write_atomic(&backup_path, &rendered);
    }

    Ok(format!(
        "Deactivated AC switching for: {}",
        actions_done.join(", ")
    ))
}

fn restore_ac_conflicts() -> Result<String, String> {
    let backup_path = handoff_backup_path();
    let backup = world::read_json(&backup_path).unwrap_or(JsonValue::Object(vec![]));
    let mut restored: Vec<String> = Vec::new();

    if let Some(JsonValue::Object(pd_pairs)) = backup.get("powerdevil") {
        if !pd_pairs.is_empty() {
            let rc_path = powerdevil_rc_path();
            let content = std::fs::read_to_string(&rc_path).unwrap_or_default();
            let mut remaining: Vec<(String, String)> = pd_pairs
                .iter()
                .filter_map(|(k, v)| match v {
                    JsonValue::Str(s) => Some((k.clone(), s.clone())),
                    _ => None,
                })
                .collect();
            let mut new_lines = String::with_capacity(content.len() + 64);
            let mut section = String::new();
            for raw_line in content.split_inclusive('\n') {
                let stripped = raw_line.trim();
                if stripped.starts_with('[') && stripped.ends_with(']') {
                    if let Some(pos) = remaining.iter().position(|(s, _)| s == &section) {
                        let (_, val) = remaining.remove(pos);
                        new_lines.push_str(&format!("PowerProfile={val}\n"));
                    }
                    section = stripped.to_string();
                }
                new_lines.push_str(raw_line);
            }
            if let Some(pos) = remaining.iter().position(|(s, _)| s == &section) {
                let (_, val) = remaining.remove(pos);
                if !new_lines.is_empty() && !new_lines.ends_with('\n') {
                    new_lines.push('\n');
                }
                new_lines.push_str(&format!("PowerProfile={val}\n"));
            }
            for (sec, val) in remaining {
                if !new_lines.is_empty() && !new_lines.ends_with('\n') {
                    new_lines.push('\n');
                }
                new_lines.push_str(&format!("{sec}\nPowerProfile={val}\n"));
            }
            if let Some(parent) = rc_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&rc_path, new_lines)
                .map_err(|e| format!("failed to restore powerdevilrc: {e}"))?;
            reload_powerdevil_best_effort();
            restored.push("KDE PowerDevil".to_string());
        }
    }

    let mut sys_cmds: Vec<String> = Vec::new();
    let tlp_conf_has_override = std::fs::read_to_string(TLP_CONF_PATH)
        .map(|s| s.contains(TLP_AUTO_SWITCH_MARKER))
        .unwrap_or(false);
    if Path::new(TLP_HANDOFF_PATH).exists() || tlp_conf_has_override {
        sys_cmds.push(format!(
            "rm -f {TLP_HANDOFF_PATH} && \
             sed -i '/^{TLP_AUTO_SWITCH_MARKER}$/,+1d' {TLP_CONF_PATH} && \
             (systemctl is-active --quiet tlp-pd.service && systemctl restart tlp-pd.service || systemctl reload tlp.service || true)"
        ));
        restored.push("TLP".to_string());
    }
    if backup.get_bool("auto_cpufreq_disabled") == Some(true) {
        sys_cmds.push("systemctl enable --now auto-cpufreq.service".to_string());
        restored.push("auto-cpufreq".to_string());
    }
    if !sys_cmds.is_empty() {
        run_privileged_shell(&sys_cmds.join(" && "))?;
    }

    if backup_path.exists() {
        let _ = std::fs::remove_file(&backup_path);
    }

    if restored.is_empty() {
        Ok("Nothing to restore.".to_string())
    } else {
        Ok(format!("Restored: {}", restored.join(", ")))
    }
}

/// `system_power.status`: the existing manager/conflict view plus the native
/// engine status, display refresh controller, the persisted per-profile
/// `system_power` config (so the UI always renders saved intent), the
/// per-profile CPU power config, and daemon reachability.
fn system_power_merged(rt: &mut Runtime) -> JsonValue {
    rt.display_refresh.probe();
    let mut base = discovery::system_power_status();
    let reachable = powerd_client::daemon_reachable();
    let engine = if reachable {
        powerd_client::get_status().ok()
    } else {
        None
    };
    let display = rt.display_refresh.status_json();
    let config = rt
        .cfg
        .get("system_power")
        .cloned()
        .unwrap_or(JsonValue::Object(Vec::new()));
    let cpu_power_profiles = rt
        .cfg
        .get("cpu_power_profiles")
        .cloned()
        .unwrap_or(JsonValue::Object(Vec::new()));
    let ecores_active = rt.ecores.is_active();
    if let Some(pairs) = base.as_object_mut() {
        pairs.push((
            "daemon_reachable".to_string(),
            JsonValue::Bool(reachable),
        ));
        pairs.push((
            "native_engine".to_string(),
            engine.unwrap_or(JsonValue::Null),
        ));
        pairs.push(("display_refresh".to_string(), display));
        pairs.push(("config".to_string(), config));
        pairs.push(("cpu_power_profiles".to_string(), cpu_power_profiles));
        pairs.push((
            "efficiency_cores_active".to_string(),
            JsonValue::Bool(ecores_active),
        ));
    }
    base
}

fn handle_system_power_handoff(rt: &mut Runtime, action: &str) -> String {    match action {
        "follow_system" | "switch" | "off" => {
            let _ = config_store::patch_config(&JsonValue::obj(vec![(
                "ac_profile_mode",
                JsonValue::Str(action.to_string()),
            )]));
            rt.reload_config();
            ok_response(vec![
                ("action", JsonValue::Str(action.to_string())),
                ("ac_profile_mode", JsonValue::Str(action.to_string())),
                (
                    "message",
                    JsonValue::Str(format!("AC profile mode set to {action}")),
                ),
            ])
        }
        "deactivate" | "handoff" => match deactivate_ac_conflicts() {
            Ok(msg) => ok_response(vec![
                ("action", JsonValue::Str("deactivate".to_string())),
                ("message", JsonValue::Str(msg)),
            ]),
            Err(err) => err_response(err),
        },
        "restore" => match restore_ac_conflicts() {
            Ok(msg) => ok_response(vec![
                ("action", JsonValue::Str("restore".to_string())),
                ("message", JsonValue::Str(msg)),
            ]),
            Err(err) => err_response(err),
        },
        _ => err_response(
            "invalid action (expected 'deactivate', 'restore', 'follow_system', 'switch', or 'off')",
        ),
    }
}

fn build_snapshot(rt: &Runtime) -> String {
    let transitioning = rt.dgpu.is_transitioning();
    // During an active dGPU gate transition, the kernel holds ACPI/EC and PCI
    // locks while removing/rescanning the card. Skip live ACPI/EC/USB-C/PPD
    // probes so `snapshot` replies in <1 ms and Center's loading overlay
    // appears immediately instead of blocking.
    let state = if transitioning {
        Default::default()
    } else {
        rt.acpi.read_state().unwrap_or_default()
    };
    let bat = if transitioning {
        rt.last_battery_info.clone()
    } else {
        battery::read_info()
    };
    let bat_power_w = if transitioning {
        None
    } else {
        discovery::read_battery_power_w()
    };
    let power_src = if transitioning {
        usbc_sysfs::PowerSourceInfo {
            kind: if bat.ac_online {
                "ac".to_string()
            } else {
                "battery".to_string()
            },
            watts: 0,
            ..Default::default()
        }
    } else {
        usbc_sysfs::detect_power_source()
    };
    let high_ok =
        !world::gate_gated() && cfg_str(&rt.cfg, "dgpu_power_mode", "optimus") != "eco";
    let profs: Vec<JsonValue> = rt
        .profiles
        .iter()
        .map(|p| {
            JsonValue::obj(vec![
                ("id", JsonValue::Int(p.id)),
                ("name", JsonValue::Str(p.name.clone())),
                ("description", JsonValue::Str(p.description.clone())),
            ])
        })
        .collect();

    let fans = JsonValue::obj(vec![
        ("temp_cpu", opt_i64(state.temp_cpu)),
        ("temp_socket", opt_i64(state.temp_socket)),
        ("fan1_rpm", opt_i64(state.fan1_rpm)),
        ("fan2_rpm", opt_i64(state.fan2_rpm)),
        ("duty_cpu", opt_i64(state.duty_cpu)),
    ]);

    let power_source = JsonValue::obj(vec![
        ("kind", JsonValue::Str(power_src.kind)),
        ("watts", JsonValue::Int(power_src.watts)),
    ]);

    let battery_obj = JsonValue::obj(vec![
        ("present", JsonValue::Bool(bat.present)),
        ("name", JsonValue::Str(bat.name)),
        ("capacity", JsonValue::Int(bat.capacity)),
        ("status", JsonValue::Str(bat.status)),
        ("ac_online", JsonValue::Bool(bat.ac_online)),
        ("cycle_count", opt_i64(bat.cycle_count)),
        (
            "health_percent",
            bat.health_percent
                .filter(|v| v.is_finite())
                .map(JsonValue::Float)
                .unwrap_or(JsonValue::Null),
        ),
        ("charge_full", opt_i64(bat.charge_full)),
        ("charge_full_design", opt_i64(bat.charge_full_design)),
        (
            "limit_supported",
            JsonValue::Bool(if transitioning {
                true
            } else {
                battery::charge_limit_supported_in(rt.acpi.base_path(), &rt.power_supply_dir)
            }),
        ),
        (
            "limit",
            JsonValue::Int(cfg_i64(&rt.cfg, "charge_limit", 80).clamp(40, 100)),
        ),
        (
            "limit_enabled",
            JsonValue::Bool(cfg_bool(&rt.cfg, "charge_limit_enabled", false)),
        ),
        (
            "topup_active",
            JsonValue::Bool(cfg_bool(&rt.cfg, "charge_topup_active", false)),
        ),
        (
            "power_w",
            bat_power_w
                .filter(|w| w.is_finite())
                .map(JsonValue::Float)
                .unwrap_or(JsonValue::Null),
        ),
        (
            "power_uw",
            bat_power_w
                .filter(|w| w.is_finite())
                .map(|w| JsonValue::Int((w * 1_000_000.0).round() as i64))
                .unwrap_or(JsonValue::Null),
        ),
        ("estimate", rt.battery_estimator.snapshot()),
    ]);

    let rgb = JsonValue::obj(vec![
        ("hex", JsonValue::Str(backlight::effective_hex(&rt.cfg))),
        ("pct", JsonValue::Int(backlight::effective_pct(&rt.cfg))),
        ("on", JsonValue::Bool(backlight::is_enabled(&rt.cfg))),
        ("idle_dimmed", JsonValue::Bool(rt.backlight.dimmed)),
    ]);

    let automation = JsonValue::obj(vec![
        (
            "mode",
            JsonValue::Str(cfg_str(&rt.cfg, "ac_profile_mode", "off").to_string()),
        ),
        (
            "ac_profile",
            JsonValue::Int(cfg_i64(&rt.cfg, "ac_profile", 2)),
        ),
        (
            "battery_profile",
            JsonValue::Int(cfg_i64(&rt.cfg, "battery_profile", 0)),
        ),
        (
            "sync_system_power",
            JsonValue::Bool(cfg_bool(&rt.cfg, "sync_system_power", false)),
        ),
        ("applied_profile", opt_i64(rt.automation.applied())),
        (
            "ppd_profile",
            if transitioning {
                JsonValue::Null
            } else {
                ppd::active_profile()
                    .map(JsonValue::Str)
                    .unwrap_or(JsonValue::Null)
            },
        ),
    ]);

    ok_response(vec![
        ("version", JsonValue::Str(VERSION.to_string())),
        ("acpi_available", JsonValue::Bool(rt.acpi.available())),
        (
            "acpi_profile",
            opt_i64(if transitioning {
                rt.automation.applied()
            } else {
                rt.acpi.get_profile().or(rt.automation.applied())
            }),
        ),
        ("high_power_allowed", JsonValue::Bool(high_ok)),
        ("profiles", JsonValue::Array(profs)),
        ("fans", fans),
        (
            "ac_online",
            if bat.present {
                JsonValue::Bool(bat.ac_online)
            } else {
                JsonValue::Null
            },
        ),
        ("power_source", power_source),
        ("usbc", rt.usbc.state()),
        (
            "cpu_power",
            JsonValue::obj(vec![
                ("ecores_active", JsonValue::Bool(rt.ecores.is_active())),
                (
                    "hybrid_supported",
                    JsonValue::Bool(rt.ecores.topology().hybrid_supported),
                ),
                (
                    "hybrid_label",
                    JsonValue::Str(rt.ecores.topology().label.clone()),
                ),
                (
                    "efficiency_cpus",
                    JsonValue::Str(rt.ecores.topology().efficiency_cpus.clone()),
                ),
                (
                    "prefer_ecores_manual",
                    JsonValue::Bool(cfg_bool(&rt.cfg, "prefer_ecores_manual", false)),
                ),
                (
                    "prefer_ecores_on_battery",
                    JsonValue::Bool(cfg_bool(&rt.cfg, "prefer_ecores_on_battery", false)),
                ),
                (
                    "usbc_clamped_w",
                    opt_i64(rt.usbc.active_cpu_budget_w().map(i64::from)),
                ),
            ]),
        ),
        ("battery", battery_obj),
        ("rgb", rgb),
        ("dgpu", rt.dgpu.snapshot_json()),
        ("perf", rt.meter.snapshot(monotonic())),
        ("automation", automation),
        ("transition_running", JsonValue::Bool(transitioning)),
        ("config", rt.cfg.clone()),
    ])
}

pub(crate) fn handle_rpc(rt: &mut Runtime, cmd: &str, payload: &JsonValue) -> String {
    match cmd {
        "activate" => {
            rt.open_center();
            ok_response(vec![])
        }
        "quit" => {
            rt.request_quit();
            ok_response(vec![])
        }
        "snapshot" => {
            // `overview` carries the dashboard's foreground state (only
            // `Some(true)` refreshes the meter's lease).
            rt.sync_power_meter(payload.get_bool("overview"));
            build_snapshot(rt)
        }
        "capabilities.get" => {
            let refresh = payload.get_bool("refresh").unwrap_or(false);
            if refresh || rt.cached_capabilities.is_none() {
                rt.cached_capabilities = Some(discovery::capabilities(&rt.acpi));
            }
            ok_object(rt.cached_capabilities.clone().unwrap())
        }
        "power_limits.get" => ok_object(discovery::power_limits(&rt.acpi)),
        "system_power.status" => ok_object(system_power_merged(rt)),
        "lamparray.diagnose" => {
            let refresh = payload.get_bool("refresh").unwrap_or(false);
            if refresh || rt.cached_lamparray_diag.is_none() {
                rt.cached_lamparray_diag = Some(discovery::lamparray_diagnose());
            }
            ok_object(rt.cached_lamparray_diag.clone().unwrap())
        }
        "doctor.run" => ok_object(discovery::doctor_run(&rt.acpi, &rt.cfg)),
        "updates.status" => ok_object(discovery::updates_status(
            VERSION,
            rt.latest_version.as_deref(),
        )),
        "state.dump" => {
            let transitioning = rt.dgpu.is_transitioning();
            let state = if transitioning {
                Default::default()
            } else {
                rt.acpi.read_state().unwrap_or_default()
            };
            let bat = if transitioning {
                rt.last_battery_info.clone()
            } else {
                battery::read_info()
            };
            let gpu = world::gpu_info();
            let high_ok =
                !world::gate_gated() && cfg_str(&rt.cfg, "dgpu_power_mode", "optimus") != "eco";
            let profs: Vec<JsonValue> = rt
                .profiles
                .iter()
                .map(|p| {
                    JsonValue::obj(vec![
                        ("id", JsonValue::Int(p.id)),
                        ("name", JsonValue::Str(p.name.clone())),
                        ("description", JsonValue::Str(p.description.clone())),
                    ])
                })
                .collect();
            ok_response(vec![
                ("version", JsonValue::Str(VERSION.to_string())),
                ("acpi_available", JsonValue::Bool(rt.acpi.available())),
                (
                    "profile_applied",
                    opt_i64(rt.acpi.get_profile().or(rt.automation.applied())),
                ),
                ("high_power_allowed", JsonValue::Bool(high_ok)),
                ("profiles", JsonValue::Array(profs)),
                ("temp_cpu", opt_i64(state.temp_cpu)),
                ("temp_socket", opt_i64(state.temp_socket)),
                ("fan1_rpm", opt_i64(state.fan1_rpm)),
                ("duty_cpu", opt_i64(state.duty_cpu)),
                (
                    "ac_online",
                    if bat.present {
                        JsonValue::Bool(bat.ac_online)
                    } else {
                        JsonValue::Null
                    },
                ),
                ("bat_present", JsonValue::Bool(bat.present)),
                ("bat_capacity", JsonValue::Int(bat.capacity)),
                ("bat_status", JsonValue::Str(bat.status)),
                ("gpu_present", JsonValue::Bool(gpu.present)),
                ("gpu_vendor", JsonValue::Str(gpu.vendor)),
                ("gpu_status", JsonValue::Str(gpu.status)),
                ("gated_off", JsonValue::Bool(world::gate_gated())),
                (
                    "transition_running",
                    JsonValue::Bool(world::transition_running()),
                ),
                ("usbc", rt.usbc.state()),
                ("config", rt.cfg.clone()),
            ])
        }
        "profile.set" => {
            let Some(id) = payload.get_i64("profile_id") else {
                return err_response("missing profile_id");
            };
            if !(0..=3).contains(&id) {
                return err_response("invalid profile_id");
            }
            let high_ok =
                !world::gate_gated() && cfg_str(&rt.cfg, "dgpu_power_mode", "optimus") != "eco";
            if matches!(id, 2 | 3) && !high_ok {
                return err_response("high_power_blocked");
            }
            let sync_sys = cfg_bool(&rt.cfg, "sync_system_power", false)
                || cfg_str(&rt.cfg, "ac_profile_mode", "off") == "switch";
            rt.apply_profile(id, sync_sys, payload.get_bool("quiet").unwrap_or(true));
            ok_response(vec![("profile_id", JsonValue::Int(id))])
        }
        "profile.next" => {
            rt.cycle_profile();
            let cur = rt
                .acpi
                .get_profile()
                .or(rt.automation.applied())
                .unwrap_or(1);
            ok_response(vec![("profile_id", JsonValue::Int(cur))])
        }
        "rgb.set" => {
            let hex = payload.get_str("hex").unwrap_or("#ffffff");
            let pct = payload.get_i64("pct").unwrap_or(100).clamp(0, 100);
            // Manual command wins over the lights-off window for the rest of
            // the window; must be set before reconcile so the schedule does
            // not stomp the colour back off.
            rt.backlight.lights_off_manual = pct > 0;
            let mut patch = vec![("rgb_enabled".to_string(), JsonValue::Bool(pct > 0))];
            if pct > 0 {
                patch.push(("rgb_hex".to_string(), JsonValue::Str(hex.to_string())));
                patch.push(("brightness_pct".to_string(), JsonValue::Int(pct)));
            }
            let _ = config_store::patch_config(&JsonValue::Object(patch));
            rt.reload_config();
            rt.reconcile_lights_off();
            let _ = backlight::on_user_brightness(&mut rt.backlight, pct);
            if pct > 0 {
                rt.backlight.dimmed = false;
                rt.idle_reset_pending = true;
            }
            let output_pct = if rt.backlight.lights_off { 0 } else { pct };
            let ok = if let Some(kbd) = hid::find_keyboard() {
                if output_pct == 0 {
                    kbd.set_rgb(0, 0, 0, 0)
                } else if let Some((r, g, b)) = backlight::color_for(hex) {
                    kbd.set_rgb(r, g, b, output_pct)
                } else {
                    false
                }
            } else {
                false
            };
            JsonValue::obj(vec![("ok", JsonValue::Bool(ok))]).render()
        }
        "rgb.off" => {
            // A manual off re-arms the lights-off window schedule.
            rt.backlight.lights_off_manual = false;
            let _ = config_store::patch_config(&JsonValue::obj(vec![(
                "rgb_enabled",
                JsonValue::Bool(false),
            )]));
            rt.reload_config();
            let _ = backlight::on_user_brightness(&mut rt.backlight, 0);
            let ok = hid::find_keyboard()
                .map(|k| k.set_rgb(0, 0, 0, 0))
                .unwrap_or(false);
            JsonValue::obj(vec![("ok", JsonValue::Bool(ok))]).render()
        }
        "rgb.cycle" => {
            rt.cycle_backlight();
            let pct = if backlight::is_enabled(&rt.cfg) {
                backlight::effective_pct(&rt.cfg)
            } else {
                0
            };
            ok_response(vec![("pct", JsonValue::Int(pct))])
        }
        "battery.limit.set" => {
            let enabled = payload.get_bool("enabled").unwrap_or(true);
            let limit = payload.get_i64("limit").unwrap_or(80).clamp(40, 100);
            let _ = config_store::patch_config(&JsonValue::obj(vec![
                ("charge_limit_enabled", JsonValue::Bool(enabled)),
                ("charge_limit", JsonValue::Int(limit)),
            ]));
            rt.reload_config();
            if enabled {
                rt.reconcile_charge_limit(true);
            } else {
                let _ =
                    battery::disable_charge_limit_in(rt.acpi.base_path(), &rt.power_supply_dir);
                rt.last_charge_target = None;
            }
            ok_response(vec![])
        }
        "battery.topup.start" => {
            let now = crate::wall_now() as i64;
            let _ = config_store::patch_config(&JsonValue::obj(vec![
                ("charge_topup_active", JsonValue::Bool(true)),
                ("charge_topup_started_ts", JsonValue::Int(now)),
            ]));
            rt.reload_config();
            rt.reconcile_charge_limit(true);
            ok_response(vec![
                ("topup_active", JsonValue::Bool(true)),
                ("started_ts", JsonValue::Int(now)),
                (
                    "limit_supported",
                    JsonValue::Bool(battery::charge_limit_supported_in(
                        rt.acpi.base_path(),
                        &rt.power_supply_dir,
                    )),
                ),
            ])
        }
        "battery.topup.cancel" => {
            let _ = config_store::patch_config(&JsonValue::obj(vec![
                ("charge_topup_active", JsonValue::Bool(false)),
                ("charge_topup_started_ts", JsonValue::Int(0)),
            ]));
            rt.reload_config();
            if cfg_bool(&rt.cfg, "charge_limit_enabled", false) {
                rt.reconcile_charge_limit(true);
            } else {
                let _ =
                    battery::disable_charge_limit_in(rt.acpi.base_path(), &rt.power_supply_dir);
                rt.last_charge_target = None;
            }
            ok_response(vec![("topup_active", JsonValue::Bool(false))])
        }
        cmd if cmd.starts_with("gpu.power.") => {
            match crate::dgpu::service::handle_fast_ipc(cmd, &payload, &rt.dgpu) {
                Some(resp) => resp,
                None => err_response("unknown_command"),
            }
        }
        "gpu.gate.off" => {
            if !rt.dgpu.has_dgpu() {
                err_response("no_dgpu")
            } else {
                rt.dgpu.send(crate::dgpu::service::DgpuCommand::request_off());
                ok_response(vec![("accepted", JsonValue::Bool(true))])
            }
        }
        "gpu.gate.confirm" => match payload.get_str("action") {
            Some("off") => {
                if !rt.dgpu.has_dgpu() {
                    err_response("no_dgpu")
                } else {
                    rt.dgpu.send(crate::dgpu::service::DgpuCommand::request_off());
                    ok_response(vec![("accepted", JsonValue::Bool(true))])
                }
            }
            Some("on") => {
                if !rt.dgpu.has_dgpu() {
                    err_response("no_dgpu")
                } else {
                    rt.dgpu.send(crate::dgpu::service::DgpuCommand::request_on());
                    ok_response(vec![("accepted", JsonValue::Bool(true))])
                }
            }
            _ => err_response("invalid action (expected 'off' or 'on')"),
        },
        "gpu.gate.on" => {
            if !rt.dgpu.has_dgpu() {
                err_response("no_dgpu")
            } else {
                rt.dgpu.send(crate::dgpu::service::DgpuCommand::request_on());
                ok_response(vec![("accepted", JsonValue::Bool(true))])
            }
        }
        "gpu.gate.cancel" => ok_response(vec![("cancelled", JsonValue::Bool(true))]),
        "gpu.gate.kill_holder" => {
            err_response("obsolete gate command; use gpu.power.* session commands")
        }
        "gpu.tune.apply" => {
            if !rt.dgpu.has_dgpu() {
                err_response("no_dgpu")
            } else {
                rt.dgpu.send(crate::dgpu::service::DgpuCommand::apply_tuning());
                ok_response(vec![("accepted", JsonValue::Bool(true))])
            }
        }
        "gpu.tune.reset" => {
            if !rt.dgpu.has_dgpu() {
                err_response("no_dgpu")
            } else {
                rt.dgpu.send(crate::dgpu::service::DgpuCommand::reset_tuning());
                ok_response(vec![("accepted", JsonValue::Bool(true))])
            }
        }
        "usbc.apply" => {
            if world::transition_running() {
                return err_response("transition_running");
            }
            if rt.dgpu.gpu_quiesce_for(
                world::ac_online(),
                cfg_str(&rt.cfg, "dgpu_power_mode", "optimus"),
            ) {
                return err_response("dgpu_auto_off_pending");
            }
            let state = rt.apply_usbc_now();
            ok_response(vec![("usbc", state)])
        }
        "system_power.handoff" => {
            let Some(action) = payload.get_str("action") else {
                return err_response("missing action");
            };
            handle_system_power_handoff(rt, action)
        }
        "system_power.set" => {
            // Accept "settings" (canonical) and "patch" (legacy alias), then
            // deep-merge into config.json["system_power"] so partial profile
            // updates never wipe sibling knobs, exclusions or display keys.
            let Some(settings @ JsonValue::Object(_)) =
                payload.get("settings").or_else(|| payload.get("patch"))
            else {
                return err_response("missing settings object");
            };
            let mut merged = rt
                .cfg
                .get("system_power")
                .cloned()
                .unwrap_or(JsonValue::Object(Vec::new()));
            merged.deep_merge(settings.clone());
            let _ = config_store::patch_config(&JsonValue::obj(vec![(
                "system_power",
                merged,
            )]));
            rt.reload_config();
            rt.push_powerd_config();
            rt.display_refresh
                .force_tick(gigamate_common::world::ac_online());
            ok_object(system_power_merged(rt))
        }
        "system_power.reapply" => {
            rt.display_refresh
                .force_tick(gigamate_common::world::ac_online());
            if !powerd_client::daemon_reachable() {
                return err_response("gigamate-powerd unreachable");
            }
            let _ = powerd_client::reapply_all();
            ok_object(system_power_merged(rt))
        }
        "system_power.takeover" => {
            // Explicit user action from Center: stop competing managers and
            // hand the PPD name to gigamate-powerd. Never done automatically.
            let script = "systemctl disable --now tlp.service tlp-pd.service \
                          power-profiles-daemon.service tuned.service tuned-ppd.service \
                          >/dev/null 2>&1 || true; \
                          systemctl enable gigamate-powerd.service; \
                          systemctl restart gigamate-powerd.service";
            match run_privileged_shell(script) {
                Ok(()) => {
                    std::thread::sleep(Duration::from_millis(400));
                    rt.refresh_powerd_state();
                    ok_object(system_power_merged(rt))
                }
                Err(err) => err_response(err),
            }
        }
        "hotkeys.capture" => {
            let timeout_ms = payload.get_i64("timeout_ms").unwrap_or(5000);
            if timeout_ms <= 0 {
                return err_response("invalid timeout_ms");
            }
            match hotkeys::capture_hotkey(timeout_ms) {
                hotkeys::CaptureResult::Captured(spec) => ok_response(vec![
                    ("captured", JsonValue::Bool(true)),
                    ("timeout", JsonValue::Bool(false)),
                    ("spec", spec),
                ]),
                hotkeys::CaptureResult::Timeout => ok_response(vec![
                    ("captured", JsonValue::Bool(false)),
                    ("timeout", JsonValue::Bool(true)),
                    ("spec", JsonValue::Null),
                ]),
                hotkeys::CaptureResult::NoDevice(reason) => ok_response(vec![
                    ("captured", JsonValue::Bool(false)),
                    ("timeout", JsonValue::Bool(false)),
                    ("reason", JsonValue::Str(reason)),
                    ("spec", JsonValue::Null),
                ]),
            }
        }
        "hardware.apply_all" => {
            rt.apply_hardware(true);
            let sync = cfg_bool(&rt.cfg, "sync_system_power", false);
            rt.apply_profile_if_needed(sync);
            if !world::transition_running()
                && !rt.dgpu.gpu_quiesce_for(
                    world::ac_online(),
                    cfg_str(&rt.cfg, "dgpu_power_mode", "optimus"),
                )
            {
                let _ = rt.apply_usbc_now();
            }
            if !world::transition_running() && !world::gate_gated() {
                rt.dgpu.send(crate::dgpu::service::DgpuCommand::apply_tuning());
            }
            ok_response(vec![("applied", JsonValue::Bool(true))])
        }
        "repair.status" => handle_repair_status(Path::new(REPAIR_HELPER)),
        "repair.run" => handle_repair_run(Path::new(REPAIR_HELPER)),
        "repair.acpi_pg00_status" => handle_repair_acpi_pg00_status(Path::new(REPAIR_HELPER)),
        "repair.acpi_pg00_fix" => handle_repair_acpi_pg00_fix(Path::new(REPAIR_HELPER)),
        "config.get" => ok_response(vec![("config", rt.cfg.clone())]),
        "config.patch" => {
            if let Some(patch @ JsonValue::Object(_)) = payload.get("patch") {
                let _ = config_store::patch_config(patch);
                rt.reload_config();
                rt.reconcile_lights_off();
                rt.reconcile_idle_dim();
                rt.reconcile_charge_limit(false);
                rt.sync_ecores();
                ok_response(vec![])
            } else {
                err_response("missing patch object")
            }
        }
        "cpu_power.set_profile" => {
            let Some(profile_id) = payload.get_i64("profile_id") else {
                return err_response("missing profile_id");
            };
            if !(0..=3).contains(&profile_id) {
                return err_response("invalid profile_id");
            }
            let Some(settings @ JsonValue::Object(_)) = payload.get("settings") else {
                return err_response("missing settings object");
            };
            let mut profiles_map = match rt.cfg.get("cpu_power_profiles") {
                Some(JsonValue::Object(pairs)) => pairs.clone(),
                _ => Vec::new(),
            };
            let key = profile_id.to_string();
            profiles_map.retain(|(k, _)| k != &key);
            profiles_map.push((key, settings.clone()));
            let patch = JsonValue::obj(vec![(
                "cpu_power_profiles",
                JsonValue::Object(profiles_map),
            )]);
            let _ = config_store::patch_config(&patch);
            rt.reload_config();
            let active = rt.acpi.get_profile().or(rt.automation.applied());
            let mut applied = false;
            if active == Some(profile_id) {
                rt.apply_cpu_power_for_profile(profile_id);
                rt.sync_ecores();
                applied = true;
            }
            ok_response(vec![("applied", JsonValue::Bool(applied))])
        }
        "cpu_power.set_ecores" => {
            let mut pairs = Vec::new();
            if let Some(m) = payload.get_bool("manual") {
                pairs.push(("prefer_ecores_manual", JsonValue::Bool(m)));
            }
            if let Some(b) = payload.get_bool("on_battery") {
                pairs.push(("prefer_ecores_on_battery", JsonValue::Bool(b)));
            }
            if !pairs.is_empty() {
                let _ = config_store::patch_config(&JsonValue::obj(pairs));
                rt.reload_config();
            }
            rt.sync_ecores();
            ok_response(vec![(
                "ecores_active",
                JsonValue::Bool(rt.ecores.is_active()),
            )])
        }
        _ => err_response(format!("unknown cmd: {cmd}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn make_test_runtime(tag: &str) -> (Runtime, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "gigamate-rpc-test-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("temp1_input"), "52\n").unwrap();
        fs::write(dir.join("temp2_input"), "48\n").unwrap();
        fs::write(dir.join("fan1_input"), "2400\n").unwrap();
        fs::write(dir.join("fan2_input"), "2100\n").unwrap();
        fs::write(dir.join("pwm1"), "40\n").unwrap();
        fs::write(dir.join("profile"), "1\n").unwrap();
        fs::write(dir.join("charge_limit"), "80\n").unwrap();

        let acpi = crate::acpi::Acpi::from_test_paths(dir.clone(), dir.join("no-proc"));
        let cfg = JsonValue::obj(vec![
            ("acpi_profile", JsonValue::Int(1)),
            ("ac_profile_mode", JsonValue::Str("switch".into())),
            ("ac_profile", JsonValue::Int(2)),
            ("battery_profile", JsonValue::Int(0)),
            ("charge_limit", JsonValue::Int(80)),
            ("charge_limit_enabled", JsonValue::Bool(true)),
            ("charge_topup_active", JsonValue::Bool(false)),
            ("rgb_enabled", JsonValue::Bool(true)),
            ("rgb_hex", JsonValue::Str("#112233".into())),
            ("brightness_pct", JsonValue::Int(75)),
            ("dgpu_power_mode", JsonValue::Str("optimus".into())),
        ]);
        (Runtime::new_for_test(acpi, cfg), dir)
    }

    #[test]
    fn ok_response_includes_ok_true_and_fields() {
        let rendered = ok_response(vec![("profile_id", JsonValue::Int(2))]);
        let parsed = JsonValue::parse(&rendered).expect("valid json");
        assert_eq!(parsed.get_bool("ok"), Some(true));
        assert_eq!(parsed.get_i64("profile_id"), Some(2));
    }

    #[test]
    fn ok_object_merges_ok_true() {
        let rendered = ok_object(JsonValue::obj(vec![("a", JsonValue::Int(1))]));
        let parsed = JsonValue::parse(&rendered).expect("valid json");
        assert_eq!(parsed.get_bool("ok"), Some(true));
        assert_eq!(parsed.get_i64("a"), Some(1));
    }

    #[test]
    fn err_response_includes_ok_false_and_error() {
        let rendered = err_response("invalid profile_id");
        let parsed = JsonValue::parse(&rendered).expect("valid json");
        assert_eq!(parsed.get_bool("ok"), Some(false));
        assert_eq!(parsed.get_str("error"), Some("invalid profile_id"));
    }

    #[test]
    fn snapshot_returns_rich_ui_state_shape() {
        let (mut rt, dir) = make_test_runtime("snapshot");
        let raw = handle_rpc(&mut rt, "snapshot", &JsonValue::Object(vec![]));
        let res = JsonValue::parse(&raw).expect("valid json");

        assert_eq!(res.get_bool("ok"), Some(true));
        assert_eq!(res.get_str("version"), Some(VERSION));
        assert_eq!(res.get_i64("acpi_profile"), Some(1));
        assert!(res.get("ac_online").is_some());
        assert!(res.get("transition_running").is_some());
        assert!(res.get("config").is_some());
        assert!(res.get("usbc").is_some());

        let fans = res.get("fans").expect("fans object");
        assert_eq!(fans.get_i64("temp_cpu"), Some(52));
        assert_eq!(fans.get_i64("temp_socket"), Some(48));
        assert_eq!(fans.get_i64("fan1_rpm"), Some(2400));
        assert_eq!(fans.get_i64("fan2_rpm"), Some(2100));
        assert_eq!(fans.get_i64("duty_cpu"), Some(40));

        let ps = res.get("power_source").expect("power_source object");
        assert!(ps.get_str("kind").is_some());
        assert!(ps.get_i64("watts").is_some());

        let bat = res.get("battery").expect("battery object");
        assert!(bat.get_bool("present").is_some());
        assert_eq!(bat.get_i64("limit"), Some(80));
        assert_eq!(bat.get_bool("limit_enabled"), Some(true));
        assert_eq!(bat.get_bool("topup_active"), Some(false));
        assert!(bat.get("power_uw").is_some());

        let rgb = res.get("rgb").expect("rgb object");
        assert_eq!(rgb.get_str("hex"), Some("#112233"));
        assert_eq!(rgb.get_i64("pct"), Some(75));
        assert_eq!(rgb.get_bool("on"), Some(true));
        assert_eq!(rgb.get_bool("idle_dimmed"), Some(false));

        let dgpu = res.get("dgpu").expect("dgpu object");
        assert_eq!(dgpu.get_bool("present"), Some(false));
        assert!(dgpu.get("gated").is_some());
        assert!(dgpu.get("tuning").is_some());

        let auto = res.get("automation").expect("automation object");
        assert_eq!(auto.get_str("mode"), Some("switch"));
        assert_eq!(auto.get_i64("ac_profile"), Some(2));
        assert_eq!(auto.get_i64("battery_profile"), Some(0));
        assert!(auto.get("ppd_profile").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_dump_stays_backwards_compatible() {
        let (mut rt, dir) = make_test_runtime("state-dump");
        let raw = handle_rpc(&mut rt, "state.dump", &JsonValue::Object(vec![]));
        let res = JsonValue::parse(&raw).expect("valid json");
        assert_eq!(res.get_bool("ok"), Some(true));
        assert_eq!(res.get_i64("profile_applied"), Some(1));
        assert_eq!(res.get_i64("temp_cpu"), Some(52));
        assert_eq!(res.get_i64("fan1_rpm"), Some(2400));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovery_rpc_endpoints_return_expected_shapes() {
        let (mut rt, dir) = make_test_runtime("discovery-endpoints");
        let empty = JsonValue::Object(vec![]);

        let caps = JsonValue::parse(&handle_rpc(&mut rt, "capabilities.get", &empty)).unwrap();
        assert_eq!(caps.get_bool("ok"), Some(true));
        assert_eq!(caps.get_bool("has_acpi"), Some(true));
        assert!(caps.get_array("acpi_profiles").is_some());
        assert!(caps.get_bool("has_rgb").is_some());
        assert!(caps.get_bool("has_lamparray").is_some());
        assert!(caps.get_bool("has_battery_limit").is_some());
        assert!(caps.get_bool("has_dgpu").is_some());
        assert!(caps.get_bool("has_usbc_pd").is_some());
        assert!(caps.get_bool("has_ctgp_ctrl").is_some());
        assert!(caps.get_bool("has_nvml").is_some());

        let lims = JsonValue::parse(&handle_rpc(&mut rt, "power_limits.get", &empty)).unwrap();
        assert_eq!(lims.get_bool("ok"), Some(true));
        assert_eq!(lims.get_i64("active_profile"), Some(1));
        assert!(lims.get_array("profiles").is_some());
        assert!(lims.get("cpu_ppt").is_some());
        assert!(lims.get("gpu_ctgp").is_some());

        let sp = JsonValue::parse(&handle_rpc(&mut rt, "system_power.status", &empty)).unwrap();
        assert_eq!(sp.get_bool("ok"), Some(true));
        assert!(sp.get_bool("ppd_active").is_some());
        assert!(sp.get_array("conflicts").is_some());

        let lamp = JsonValue::parse(&handle_rpc(&mut rt, "lamparray.diagnose", &empty)).unwrap();
        assert_eq!(lamp.get_bool("ok"), Some(true));
        assert!(lamp.get_str("status").is_some());
        assert!(lamp.get_array("devices").is_some());

        let doc = JsonValue::parse(&handle_rpc(&mut rt, "doctor.run", &empty)).unwrap();
        assert_eq!(doc.get_bool("ok"), Some(true));
        assert!(doc.get_array("checks").is_some());
        assert!(doc.get_i64("ok_count").is_some());

        let upd = JsonValue::parse(&handle_rpc(&mut rt, "updates.status", &empty)).unwrap();
        assert_eq!(upd.get_bool("ok"), Some(true));
        assert_eq!(upd.get_str("current_version"), Some(VERSION));
        assert_eq!(upd.get_str("latest_version"), Some("9.9.9"));
        assert_eq!(upd.get_bool("update_available"), Some(true));
        assert!(upd.get_str("release_url").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ok_object_deduplicates_ok_key() {
        let rendered = ok_object(JsonValue::obj(vec![
            ("ok", JsonValue::Bool(true)),
            ("a", JsonValue::Int(42)),
        ]));
        assert_eq!(rendered.matches("\"ok\"").count(), 1);
        let parsed = JsonValue::parse(&rendered).expect("valid json");
        assert_eq!(parsed.get_bool("ok"), Some(true));
        assert_eq!(parsed.get_i64("a"), Some(42));
    }

    #[test]
    fn part2_gpu_and_validation_routing() {
        let (mut rt, dir) = make_test_runtime("part2-gpu");
        let empty = JsonValue::Object(vec![]);

        // Test runtime has has_dgpu = false -> gate off/on & tune apply/reset report no_dgpu.
        let off = JsonValue::parse(&handle_rpc(
            &mut rt,
            "gpu.gate.off",
            &JsonValue::obj(vec![("force", JsonValue::Bool(true))]),
        ))
        .unwrap();
        assert_eq!(off.get_bool("ok"), Some(false));
        assert_eq!(off.get_str("error"), Some("no_dgpu"));

        let on = JsonValue::parse(&handle_rpc(&mut rt, "gpu.gate.on", &empty)).unwrap();
        assert_eq!(on.get_bool("ok"), Some(false));
        assert_eq!(on.get_str("error"), Some("no_dgpu"));

        let confirm_bad = JsonValue::parse(&handle_rpc(
            &mut rt,
            "gpu.gate.confirm",
            &JsonValue::obj(vec![("action", JsonValue::Str("bogus".into()))]),
        ))
        .unwrap();
        assert_eq!(confirm_bad.get_bool("ok"), Some(false));
        assert!(confirm_bad.get_str("error").unwrap().contains("invalid action"));

        let confirm_missing =
            JsonValue::parse(&handle_rpc(&mut rt, "gpu.gate.confirm", &empty)).unwrap();
        assert_eq!(confirm_missing.get_bool("ok"), Some(false));

        let confirm_off = JsonValue::parse(&handle_rpc(
            &mut rt,
            "gpu.gate.confirm",
            &JsonValue::obj(vec![("action", JsonValue::Str("off".into()))]),
        ))
        .unwrap();
        assert_eq!(confirm_off.get_bool("ok"), Some(false));
        assert_eq!(confirm_off.get_str("error"), Some("no_dgpu"));

        let confirm_on = JsonValue::parse(&handle_rpc(
            &mut rt,
            "gpu.gate.confirm",
            &JsonValue::obj(vec![("action", JsonValue::Str("on".into()))]),
        ))
        .unwrap();
        assert_eq!(confirm_on.get_bool("ok"), Some(false));
        assert_eq!(confirm_on.get_str("error"), Some("no_dgpu"));

        let tune_apply = JsonValue::parse(&handle_rpc(&mut rt, "gpu.tune.apply", &empty)).unwrap();
        assert_eq!(tune_apply.get_bool("ok"), Some(false));
        assert_eq!(tune_apply.get_str("error"), Some("no_dgpu"));

        let tune_reset = JsonValue::parse(&handle_rpc(&mut rt, "gpu.tune.reset", &empty)).unwrap();
        assert_eq!(tune_reset.get_bool("ok"), Some(false));
        assert_eq!(tune_reset.get_str("error"), Some("no_dgpu"));

        // system_power.handoff validation
        let sp_missing =
            JsonValue::parse(&handle_rpc(&mut rt, "system_power.handoff", &empty)).unwrap();
        assert_eq!(sp_missing.get_bool("ok"), Some(false));
        assert_eq!(sp_missing.get_str("error"), Some("missing action"));

        let sp_bad = JsonValue::parse(&handle_rpc(
            &mut rt,
            "system_power.handoff",
            &JsonValue::obj(vec![("action", JsonValue::Str("invalid".into()))]),
        ))
        .unwrap();
        assert_eq!(sp_bad.get_bool("ok"), Some(false));
        assert!(sp_bad.get_str("error").unwrap().contains("invalid action"));

        // hotkeys.capture validation & bounded non-hanging behavior
        let hk_bad = JsonValue::parse(&handle_rpc(
            &mut rt,
            "hotkeys.capture",
            &JsonValue::obj(vec![("timeout_ms", JsonValue::Int(0))]),
        ))
        .unwrap();
        assert_eq!(hk_bad.get_bool("ok"), Some(false));
        assert_eq!(hk_bad.get_str("error"), Some("invalid timeout_ms"));

        let hk_short = JsonValue::parse(&handle_rpc(
            &mut rt,
            "hotkeys.capture",
            &JsonValue::obj(vec![("timeout_ms", JsonValue::Int(60))]),
        ))
        .unwrap();
        assert_eq!(hk_short.get_bool("ok"), Some(true));
        assert!(hk_short.get_bool("captured").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn part2_topup_usbc_handoff_and_apply_all() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();

        let (mut rt, dir) = make_test_runtime("part2-stateful");
        let cfg_home = dir.join("config-home");
        let rt_dir = dir.join("runtime-dir");
        fs::create_dir_all(&cfg_home).unwrap();
        fs::create_dir_all(&rt_dir).unwrap();

        let prev_cfg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_rt = std::env::var_os("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_CONFIG_HOME", &cfg_home);
        std::env::set_var("XDG_RUNTIME_DIR", &rt_dir);

        let empty = JsonValue::Object(vec![]);

        let start = JsonValue::parse(&handle_rpc(&mut rt, "battery.topup.start", &empty)).unwrap();
        assert_eq!(start.get_bool("ok"), Some(true));
        assert_eq!(start.get_bool("topup_active"), Some(true));
        assert_eq!(rt.cfg.get_bool("charge_topup_active"), Some(true));

        let cancel =
            JsonValue::parse(&handle_rpc(&mut rt, "battery.topup.cancel", &empty)).unwrap();
        assert_eq!(cancel.get_bool("ok"), Some(true));
        assert_eq!(cancel.get_bool("topup_active"), Some(false));
        assert_eq!(rt.cfg.get_bool("charge_topup_active"), Some(false));

        let gate_cancel =
            JsonValue::parse(&handle_rpc(&mut rt, "gpu.gate.cancel", &empty)).unwrap();
        assert_eq!(gate_cancel.get_bool("ok"), Some(true));
        assert_eq!(gate_cancel.get_bool("cancelled"), Some(true));

        let usbc = JsonValue::parse(&handle_rpc(&mut rt, "usbc.apply", &empty)).unwrap();
        assert_eq!(usbc.get_bool("ok"), Some(true));
        assert!(usbc.get("usbc").is_some());

        let handoff = JsonValue::parse(&handle_rpc(
            &mut rt,
            "system_power.handoff",
            &JsonValue::obj(vec![("action", JsonValue::Str("follow_system".into()))]),
        ))
        .unwrap();
        assert_eq!(handoff.get_bool("ok"), Some(true));
        assert_eq!(handoff.get_str("ac_profile_mode"), Some("follow_system"));
        assert_eq!(rt.cfg.get_str("ac_profile_mode"), Some("follow_system"));

        let apply_all =
            JsonValue::parse(&handle_rpc(&mut rt, "hardware.apply_all", &empty)).unwrap();
        assert_eq!(apply_all.get_bool("ok"), Some(true));
        assert_eq!(apply_all.get_bool("applied"), Some(true));

        match prev_cfg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_rt {
            Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_helpers_handle_missing_and_json_output() {
        let dir = std::env::temp_dir().join(format!(
            "gigamate-rpc-repair-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("does-not-exist");
        let st_missing = JsonValue::parse(&handle_repair_status(&missing)).unwrap();
        assert_eq!(st_missing.get_bool("ok"), Some(true));
        assert_eq!(st_missing.get_bool("available"), Some(false));

        let run_missing = JsonValue::parse(&handle_repair_run(&missing)).unwrap();
        assert_eq!(run_missing.get_bool("ok"), Some(false));
        assert_eq!(
            run_missing.get_str("error"),
            Some("repair_helper_not_installed")
        );

        let fake_helper = dir.join("fake-repair");
        fs::write(
            &fake_helper,
            "#!/bin/sh\necho '{\"ok\": true, \"version\": \"5.2.2\", \"module_loaded\": true}'\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_helper, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let st_ok = JsonValue::parse(&handle_repair_status(&fake_helper)).unwrap();
        assert_eq!(st_ok.get_bool("ok"), Some(true));
        assert_eq!(st_ok.get_bool("available"), Some(true));
        assert_eq!(st_ok.get_str("version"), Some("5.2.2"));
        assert_eq!(st_ok.get_bool("module_loaded"), Some(true));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_charge_limit_heals_external_sysfs_drift() {
        let (mut rt, dir) = make_test_runtime("charge-drift");
        let limit_file = dir.join("charge_limit");

        rt.reconcile_charge_limit(true);
        assert_eq!(rt.last_charge_target, Some(80));
        assert_eq!(fs::read_to_string(&limit_file).unwrap().trim(), "80");

        // External write resets sysfs to 100 while cached last_charge_target is still 80.
        fs::write(&limit_file, "100\n").unwrap();
        rt.reconcile_charge_limit(false);
        assert_eq!(fs::read_to_string(&limit_file).unwrap().trim(), "80");
        assert_eq!(rt.last_charge_target, Some(80));

        let _ = fs::remove_dir_all(&dir);
    }
}
