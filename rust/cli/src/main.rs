//! GigaMate CLI (`gigamate`) — zero-dependency Rust frontend.
//!
//! Talks to `gigamate-core` over `gigamate-core-<uid>.sock` (JSON-RPC) and
//! launches the PyQt6 GigaMate Center (`python3 -m gigamate.ui.main_window`)
//! for `gigamate center`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use gigamate_common::json::JsonValue;
use gigamate_common::world::{runtime_dir, uid};

const VERSION: &str = match option_env!("GIGAMATE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);
const SLOW_TIMEOUT: Duration = Duration::from_secs(30);
const REPAIR_HELPER: &str = "/usr/lib/gigamate/gigamate-repair";

fn core_socket_path() -> PathBuf {
    runtime_dir().join(format!("gigamate-core-{}.sock", uid()))
}

fn center_socket_path() -> PathBuf {
    runtime_dir().join(format!("gigamate-center-{}.sock", uid()))
}

fn build_rpc_request(cmd: &str, extra_fields: Vec<(&str, JsonValue)>) -> String {
    let mut pairs = Vec::with_capacity(extra_fields.len() + 1);
    pairs.push(("cmd".to_string(), JsonValue::Str(cmd.to_string())));
    for (k, v) in extra_fields {
        pairs.push((k.to_string(), v));
    }
    JsonValue::Object(pairs).render()
}

fn rpc_call_timeout(
    cmd: &str,
    extra_fields: Vec<(&str, JsonValue)>,
    read_timeout: Duration,
) -> Result<String, String> {
    let req = build_rpc_request(cmd, extra_fields);
    let mut stream = UnixStream::connect(core_socket_path())
        .map_err(|e| format!("cannot connect to gigamate-core: {e}"))?;
    let _ = stream.set_read_timeout(Some(read_timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    writeln!(stream, "{req}").map_err(|e| format!("ipc write failed: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("ipc read failed: {e}"))?;
    let trimmed = line.trim().to_string();
    if trimmed.is_empty() {
        return Err("empty response from gigamate-core".to_string());
    }
    Ok(trimmed)
}

fn rpc_call(cmd: &str, extra_fields: Vec<(&str, JsonValue)>) -> Result<String, String> {
    rpc_call_timeout(cmd, extra_fields, DEFAULT_TIMEOUT)
}

fn rpc_exit_code(resp: &str) -> i32 {
    match JsonValue::parse(resp).and_then(|v| v.get_bool("ok")) {
        Some(false) => 1,
        _ => 0,
    }
}

fn print_rpc_result(res: Result<String, String>) -> i32 {
    match res {
        Ok(resp) => {
            println!("{resp}");
            rpc_exit_code(&resp)
        }
        Err(e) => {
            eprintln!("gigamate: {e}");
            1
        }
    }
}

fn extract_json_field(resp: &str, field: &str) -> String {
    if let Some(parsed) = JsonValue::parse(resp) {
        if let Some(sub) = parsed.get(field) {
            return sub.render();
        }
    }
    resp.to_string()
}

fn parse_profile_id(arg: &str) -> Option<i64> {
    if let Ok(id) = arg.parse::<i64>() {
        return (0..=3).contains(&id).then_some(id);
    }
    match arg.to_ascii_lowercase().as_str() {
        "quiet" | "silent" => Some(0),
        "balanced" | "normal" => Some(1),
        "performance" | "perf" => Some(2),
        "gaming" | "turbo" => Some(3),
        _ => None,
    }
}

fn cmd_center() -> i32 {
    use std::os::unix::process::CommandExt;
    if let Ok(mut stream) = UnixStream::connect(center_socket_path()) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
        if stream.write_all(b"ACTIVATE\n").is_ok() {
            return 0;
        }
    }
    let mut cmd = if Path::new("/usr/bin/gigamate-center").is_file() {
        Command::new("/usr/bin/gigamate-center")
    } else {
        Command::new("gigamate-center")
    };
    cmd.stdin(Stdio::null());
    let err = cmd.exec();
    eprintln!("gigamate: failed to launch Center: {err}");
    1
}

fn cmd_tray() -> i32 {
    let mut cmd = Command::new("gigamate-core");
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(0),
        Err(e) => {
            eprintln!("gigamate: failed to start gigamate-core: {e}");
            1
        }
    }
}

fn cmd_status_or_state(rpc_cmd: &str) -> i32 {
    match rpc_call(rpc_cmd, vec![]) {
        Ok(resp) => {
            println!("{resp}");
            rpc_exit_code(&resp)
        }
        Err(_) => {
            let p = runtime_dir().join(format!("gigamate-state-{}.json", uid()));
            match std::fs::read_to_string(p) {
                Ok(s) => {
                    println!("{}", s.trim());
                    0
                }
                Err(e) => {
                    eprintln!("gigamate: {e}");
                    1
                }
            }
        }
    }
}

fn cmd_repair_direct(args: &[String]) -> i32 {
    let mut cmd = if uid() == 0 {
        Command::new(REPAIR_HELPER)
    } else {
        let mut c = Command::new("pkexec");
        c.arg(REPAIR_HELPER);
        c
    };
    cmd.args(args);
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("gigamate: repair failed: {e}");
            1
        }
    }
}

fn cmd_repair(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("status") if args.len() == 1 => {
            match rpc_call_timeout("repair.status", vec![], SLOW_TIMEOUT) {
                Ok(resp) => {
                    println!("{resp}");
                    rpc_exit_code(&resp)
                }
                Err(_) => cmd_repair_direct(args),
            }
        }
        None | Some("run") if args.len() <= 1 => {
            match rpc_call_timeout("repair.run", vec![], SLOW_TIMEOUT) {
                Ok(resp) => {
                    println!("{resp}");
                    rpc_exit_code(&resp)
                }
                Err(_) => cmd_repair_direct(&[]),
            }
        }
        _ => cmd_repair_direct(args),
    }
}

fn cmd_profile(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("set") => {
            let Some(id) = args.get(1).and_then(|s| parse_profile_id(s)) else {
                eprintln!("usage: gigamate profile set <0..3|quiet|balanced|performance|gaming>");
                return 2;
            };
            print_rpc_result(rpc_call("profile.set", vec![("profile_id", JsonValue::Int(id))]))
        }
        Some("next") => print_rpc_result(rpc_call("profile.next", vec![])),
        Some("report") => print_rpc_result(rpc_call("power_limits.get", vec![])),
        None => print_rpc_result(rpc_call("state.dump", vec![])),
        Some(other) => {
            if let Some(id) = parse_profile_id(other) {
                print_rpc_result(rpc_call("profile.set", vec![("profile_id", JsonValue::Int(id))]))
            } else {
                eprintln!(
                    "usage: gigamate profile {{set <0..3|quiet|balanced|performance|gaming>|next|report}}"
                );
                2
            }
        }
    }
}

fn cmd_rgb(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("set") | Some("static") => {
            let Some(hex) = args.get(1) else {
                eprintln!("usage: gigamate rgb set <hex> [pct]");
                return 2;
            };
            let pct = match args.get(2) {
                Some(raw) => match raw.parse::<i64>() {
                    Ok(v) if (0..=100).contains(&v) => v,
                    _ => {
                        eprintln!("invalid brightness percentage (expected 0..100): {raw}");
                        return 2;
                    }
                },
                None => 100,
            };
            print_rpc_result(rpc_call(
                "rgb.set",
                vec![
                    ("hex", JsonValue::Str(hex.clone())),
                    ("pct", JsonValue::Int(pct)),
                ],
            ))
        }
        Some("off") => print_rpc_result(rpc_call("rgb.off", vec![])),
        Some("brightness-cycle") => print_rpc_result(rpc_call("rgb.cycle", vec![])),
        Some("diagnose") => print_rpc_result(rpc_call("lamparray.diagnose", vec![])),
        _ => {
            eprintln!(
                "usage: gigamate rgb {{set <hex> [pct]|static <hex> [pct]|off|brightness-cycle|diagnose}}"
            );
            2
        }
    }
}

fn yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        None => "?",
    }
}

fn opt_num(value: &JsonValue, key: &str) -> String {
    value
        .get_i64(key)
        .map(|n| n.to_string())
        .or_else(|| value.get_f64(key).map(|f| format!("{f:.0}")))
        .unwrap_or_else(|| "-".into())
}

fn print_power_status(resp: &str) {
    let Some(v) = JsonValue::parse(resp) else {
        println!("{resp}");
        return;
    };
    if v.get_bool("ok") == Some(false) {
        println!("{resp}");
        return;
    }
    let reachable = v.get_bool("daemon_reachable") == Some(true);
    println!(
        "System power  (native engine: {})",
        if reachable { "reachable" } else { "unreachable" }
    );
    if let Some(engine) = v.get("native_engine") {
        if !matches!(engine, JsonValue::Null) {
            println!(
                "  PPD owned by GigaMate: {}   active profile: {} (id {})",
                yes_no(engine.get_bool("ppd_owned")),
                engine.get_str("active_profile").unwrap_or("?"),
                engine.get_i64("active_profile_id").unwrap_or(-1)
            );
            if let Some(id) = engine.get_i64("active_profile_id") {
                let split = v
                    .get("config")
                    .and_then(|c| c.get("profiles"))
                    .and_then(|p| p.get(&id.to_string()))
                    .and_then(|e| e.get_bool("split_ac_dc"));
                println!(
                    "  Active profile AC/DC split: {}",
                    match split {
                        Some(true) => "separate AC/battery tuning",
                        _ => "common tuning",
                    }
                );
            }
            if let Some(knobs) = engine.get_array("knobs") {
                println!(
                    "  {:<34} {:<16} {:<16} {:<10} Suspected actor",
                    "Knob", "Desired", "Observed", "State"
                );
                for knob in knobs {
                    println!(
                        "  {:<34} {:<16} {:<16} {:<10} {}",
                        knob.get_str("label").unwrap_or("?"),
                        knob.get_str("desired").unwrap_or("-"),
                        knob.get_str("observed").unwrap_or("-"),
                        knob.get_str("state").unwrap_or("-"),
                        knob.get_str("suspected_actor").unwrap_or("")
                    );
                }
            }
            match engine.get_array("static_conflicts") {
                Some([]) | None => println!("  Static conflicts: none"),
                Some(items) => {
                    println!("  Static conflicts:");
                    for item in items {
                        println!(
                            "    - {}: {}",
                            item.get_str("name").unwrap_or("?"),
                            item.get_str("detail").unwrap_or("")
                        );
                    }
                }
            }
        }
    }
    if let Some(display) = v.get("display_refresh") {
        let available: Vec<String> = display
            .get_array("available_hz")
            .map(|items| {
                items
                    .iter()
                    .filter_map(|hz| match hz {
                        JsonValue::Int(n) => Some(n.to_string()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        println!(
            "  Display refresh: {} enabled={} AC={} Hz battery={} Hz observed={} Hz connector={} available=[{}]{}",
            display.get_str("backend").unwrap_or("?"),
            yes_no(display.get_bool("enabled")),
            opt_num(display, "ac_hz"),
            opt_num(display, "battery_hz"),
            opt_num(display, "observed_hz"),
            display.get_str("connector").unwrap_or("-"),
            available.join(", "),
            display
                .get_str("last_error")
                .map(|e| format!(" error: {e}"))
                .unwrap_or_default()
        );
    }
    let idle_obj = v
        .get("native_engine")
        .and_then(|p| p.get("idle_diag"))
        .or_else(|| v.get("idle_diag"));
    if let Some(idle) = idle_obj {
        println!(
            "  Deep idle: S0ix={} s2idle={} deepest={} ({}) stuck_devices={}",
            yes_no(idle.get_bool("s0ix_supported")),
            yes_no(idle.get_bool("s2idle_available")),
            idle.get_str("deepest_cstate").unwrap_or("?"),
            idle.get_str("cstate_verdict").unwrap_or("-"),
            idle.get_i64("stuck_count").unwrap_or(0)
        );
    }
}

fn cmd_power(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("status") => match rpc_call("system_power.status", vec![]) {
            Ok(resp) => {
                print_power_status(&resp);
                rpc_exit_code(&resp)
            }
            Err(e) => {
                eprintln!("gigamate: {e}");
                1
            }
        },
        Some("reapply") => print_rpc_result(rpc_call_timeout(
            "system_power.reapply",
            vec![],
            SLOW_TIMEOUT,
        )),
        Some(other) => {
            eprintln!("unknown power subcommand: {other}");
            eprintln!("usage: gigamate power {{status|reapply}}");
            2
        }
    }
}

fn cmd_battery(args: &[String]) -> i32 {    match args.first().map(String::as_str) {
        Some("limit") => {
            let Some(lim) = args
                .get(1)
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|v| (40..=100).contains(v))
            else {
                eprintln!("usage: gigamate battery limit <40..100>");
                return 2;
            };
            print_rpc_result(rpc_call(
                "battery.limit.set",
                vec![
                    ("enabled", JsonValue::Bool(true)),
                    ("limit", JsonValue::Int(lim)),
                ],
            ))
        }
        Some("off") => print_rpc_result(rpc_call(
            "battery.limit.set",
            vec![
                ("enabled", JsonValue::Bool(false)),
                ("limit", JsonValue::Int(100)),
            ],
        )),
        Some("topup") => match args.get(1).map(String::as_str) {
            Some("start") => print_rpc_result(rpc_call("battery.topup.start", vec![])),
            Some("cancel") => print_rpc_result(rpc_call("battery.topup.cancel", vec![])),
            _ => {
                eprintln!("usage: gigamate battery topup {{start|cancel}}");
                2
            }
        },
        None => print_rpc_result(rpc_call("state.dump", vec![])),
        _ => {
            eprintln!("usage: gigamate battery {{limit <40..100>|off|topup start|topup cancel}}");
            2
        }
    }
}

fn cmd_gpu(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("status") => match rpc_call("snapshot", vec![]) {
            Ok(resp) => {
                println!("{}", extract_json_field(&resp, "dgpu"));
                rpc_exit_code(&resp)
            }
            Err(_) => {
                let p = runtime_dir().join("gigamate-dgpu.json");
                match std::fs::read_to_string(p) {
                    Ok(s) => {
                        println!("{}", s.trim());
                        0
                    }
                    Err(e) => {
                        eprintln!("gigamate: {e}");
                        1
                    }
                }
            }
        },
        Some("usbc-budget") => match rpc_call("snapshot", vec![]) {
            Ok(resp) => {
                println!("{}", extract_json_field(&resp, "usbc"));
                rpc_exit_code(&resp)
            }
            Err(_) => {
                let p = runtime_dir().join(format!("gigamate-usbc-power-{}.json", uid()));
                match std::fs::read_to_string(p) {
                    Ok(s) => {
                        println!("{}", s.trim());
                        0
                    }
                    Err(e) => {
                        eprintln!("gigamate: {e}");
                        1
                    }
                }
            }
        },
        Some("mode") => {
            let Some(mode) = args.get(1).map(String::as_str) else {
                eprintln!("usage: gigamate gpu mode <optimus|eco|auto>");
                return 2;
            };
            if !matches!(mode, "optimus" | "eco" | "auto") {
                eprintln!("invalid mode: {mode}");
                return 2;
            }
            let patch = JsonValue::obj(vec![("dgpu_power_mode", JsonValue::Str(mode.to_string()))]);
            print_rpc_result(rpc_call("config.patch", vec![("patch", patch)]))
        }
        Some("gate") => match args.get(1).map(String::as_str) {
            Some("off") => {
                let force = args[2..].iter().any(|a| a == "--force");
                print_rpc_result(rpc_call_timeout(
                    "gpu.gate.off",
                    vec![("force", JsonValue::Bool(force))],
                    SLOW_TIMEOUT,
                ))
            }
            Some("on") => print_rpc_result(rpc_call_timeout("gpu.gate.on", vec![], SLOW_TIMEOUT)),
            Some("cancel") => {
                print_rpc_result(rpc_call_timeout("gpu.gate.cancel", vec![], SLOW_TIMEOUT))
            }
            _ => {
                eprintln!("usage: gigamate gpu gate {{off [--force]|on|cancel}}");
                2
            }
        },
        Some("tune") => match args.get(1).map(String::as_str) {
            Some("apply") => print_rpc_result(rpc_call("gpu.tune.apply", vec![])),
            Some("reset") => print_rpc_result(rpc_call("gpu.tune.reset", vec![])),
            _ => {
                eprintln!("usage: gigamate gpu tune {{apply|reset}}");
                2
            }
        },
        _ => {
            eprintln!(
                "usage: gigamate gpu {{status|mode <optimus|eco|auto>|usbc-budget|gate off [--force]|gate on|gate cancel|tune apply|tune reset}}"
            );
            2
        }
    }
}

fn print_usage() {
    println!(
        "GigaMate {VERSION}\n\n\
         Usage:\n  \
           gigamate center                                Open or focus GigaMate Center\n  \
           gigamate tray | daemon                         Run gigamate-core daemon\n  \
           gigamate status                                Show live hardware snapshot JSON\n  \
           gigamate state [dump]                          Dump live daemon state JSON\n  \
           gigamate doctor                                Run hardware & driver diagnostics\n  \
           gigamate profile set <0..3|quiet|balanced|performance|gaming>\n  \
           gigamate profile next                          Cycle ACPI power profile\n  \
           gigamate profile report                        Show discovered power limits JSON\n  \
           gigamate rgb set|static <hex> [pct]            Set keyboard RGB colour & brightness\n  \
           gigamate rgb off                               Turn off keyboard RGB\n  \
           gigamate rgb brightness-cycle                  Cycle keyboard brightness\n  \
           gigamate rgb diagnose                          Diagnose HID LampArray devices\n  \
           gigamate battery limit <40..100>               Set battery charge limit\n  \
           gigamate battery off                           Disable battery charge limit\n  \
           gigamate battery topup start|cancel            Start or cancel temporary 100% top-up\n  \
           gigamate power status                          Show native power engine, display refresh & deep-idle state\n  \
           gigamate power reapply                         Re-apply all managed power knobs\n  \
           gigamate gpu status                            Show dGPU state JSON\n  \
           gigamate gpu mode <optimus|eco|auto>           Set dGPU power mode\n  \
           gigamate gpu usbc-budget                       Show USB-C PD budget JSON\n  \
           gigamate gpu gate off [--force]|on|cancel      Control dGPU PCI power gate\n  \
           gigamate gpu tune apply|reset                  Apply or reset dGPU NVML tuning\n  \
           gigamate repair [status]                       Repair or inspect gigamate_acpi DKMS\n  \
           gigamate version                               Print version\n  \
           gigamate help                                  Show this help message"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        std::process::exit(cmd_center());
    }
    let code = match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print_usage();
            0
        }
        "-V" | "--version" | "version" => {
            println!("gigamate {VERSION}");
            0
        }
        "center" => cmd_center(),
        "tray" | "daemon" => cmd_tray(),
        "status" => cmd_status_or_state("snapshot"),
        "state" => cmd_status_or_state("state.dump"),
        "doctor" => print_rpc_result(rpc_call_timeout("doctor.run", vec![], SLOW_TIMEOUT)),
        "profile" => cmd_profile(&args[1..]),
        "rgb" => cmd_rgb(&args[1..]),
        "battery" => cmd_battery(&args[1..]),
        "power" => cmd_power(&args[1..]),
        "gpu" => cmd_gpu(&args[1..]),
        "repair" => cmd_repair(&args[1..]),
        other => {
            eprintln!("unknown command: {other}");
            print_usage();
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_profile_id_accepts_numbers_and_names() {
        assert_eq!(parse_profile_id("0"), Some(0));
        assert_eq!(parse_profile_id("1"), Some(1));
        assert_eq!(parse_profile_id("2"), Some(2));
        assert_eq!(parse_profile_id("3"), Some(3));
        assert_eq!(parse_profile_id("quiet"), Some(0));
        assert_eq!(parse_profile_id("Balanced"), Some(1));
        assert_eq!(parse_profile_id("PERFORMANCE"), Some(2));
        assert_eq!(parse_profile_id("gaming"), Some(3));
        assert_eq!(parse_profile_id("-1"), None);
        assert_eq!(parse_profile_id("4"), None);
        assert_eq!(parse_profile_id("unknown"), None);
    }

    #[test]
    fn build_rpc_request_handles_nested_patch_and_unescaped_hex() {
        let patch = JsonValue::obj(vec![(
            "dgpu_power_mode",
            JsonValue::Str("eco".to_string()),
        )]);
        let req = build_rpc_request("config.patch", vec![("patch", patch)]);
        let parsed = JsonValue::parse(&req).expect("valid json");
        assert_eq!(parsed.get_str("cmd"), Some("config.patch"));
        assert_eq!(
            parsed.get("patch").and_then(|p| p.get_str("dgpu_power_mode")),
            Some("eco")
        );

        let rgb_req = build_rpc_request(
            "rgb.set",
            vec![
                ("hex", JsonValue::Str("#ff00aa".to_string())),
                ("pct", JsonValue::Int(80)),
            ],
        );
        let parsed_rgb = JsonValue::parse(&rgb_req).expect("valid json");
        assert_eq!(parsed_rgb.get_str("hex"), Some("#ff00aa"));
        assert_eq!(parsed_rgb.get_i64("pct"), Some(80));
    }

    #[test]
    fn extract_json_field_returns_subobject_or_raw() {
        let snap = r#"{"ok": true, "dgpu": {"present": true, "gated": false}}"#;
        let sub = extract_json_field(snap, "dgpu");
        let parsed = JsonValue::parse(&sub).expect("valid subobject");
        assert_eq!(parsed.get_bool("present"), Some(true));
        assert_eq!(parsed.get_bool("gated"), Some(false));

        assert_eq!(extract_json_field(snap, "missing"), snap);
    }

    #[test]
    fn rpc_exit_code_reflects_ok_flag() {
        assert_eq!(rpc_exit_code(r#"{"ok": true}"#), 0);
        assert_eq!(rpc_exit_code(r#"{"ok": false, "error": "no_dgpu"}"#), 1);
        assert_eq!(rpc_exit_code(r#"{"present": false}"#), 0);
    }
}
