//! Blocking JSON-RPC client for `gigamate-core`, mirroring
//! `src/gigamate/ui/ipc_client.py` framing exactly:
//! connect `gigamate-core-<uid>.sock`, send `{"cmd": ...}\n`, read one `\n`-
//! terminated reply line, parse with `gigamate_common::json::JsonValue`.
//!
//! Timeouts mirror the Python client: read-only calls use short timeouts,
//! mutating/gate calls pass longer ones per call site.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use gigamate_common::json::JsonValue;
use gigamate_common::world;

/// Unix socket owned by `gigamate-core` (see `rust/core/src/ipc.rs`).
pub fn core_socket_path() -> PathBuf {
    world::runtime_dir().join(format!("gigamate-core-{}.sock", world::uid()))
}

/// Send one RPC request and parse the single-line JSON reply.
///
/// `extra` pairs are merged into the payload alongside `cmd`, matching the
/// Python `rpc(cmd, **kwargs)` convention.
pub fn rpc(cmd: &str, timeout: Duration, extra: &[(&str, JsonValue)]) -> Result<JsonValue, String> {
    let mut pairs: Vec<(&str, JsonValue)> = Vec::with_capacity(extra.len() + 1);
    pairs.push(("cmd", JsonValue::Str(cmd.to_string())));
    for (k, v) in extra {
        pairs.push((k, v.clone()));
    }
    let request = format!("{}\n", JsonValue::obj(pairs).render());

    let mut stream =
        UnixStream::connect(core_socket_path()).map_err(|e| format!("connect failed: {e}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| format!("set write timeout failed: {e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| format!("set read timeout failed: {e}"))?;
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write failed: {e}"))?;

    // Reply is one `\n`-terminated JSON object; read until the first newline.
    let mut buf = Vec::with_capacity(4096);
    let mut reader = BufReader::new(stream.take(4 * 1024 * 1024 + 1));
    reader
        .read_until(b'\n', &mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    if buf.ends_with(b"\n") {
        buf.pop();
    }
    if buf.len() > 4 * 1024 * 1024 {
        return Err("reply too large".to_string());
    }
    let raw = String::from_utf8_lossy(&buf).trim().to_string();
    if raw.is_empty() {
        return Err("empty_response".to_string());
    }
    let first_line = raw.lines().next().unwrap_or("");
    JsonValue::parse(first_line).ok_or_else(|| "invalid_response".to_string())
}

/// `config.patch` with a patch object, cf. `ipc_client.patch_config`
/// (3 s timeout).
pub fn patch_config(patch: &[(&str, JsonValue)]) -> Result<JsonValue, String> {
    let obj = JsonValue::Object(
        patch
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    );
    rpc("config.patch", Duration::from_secs(3), &[("patch", obj)])
}

/// `profile.set`, cf. `ipc_client.set_profile` (5 s timeout, quiet default).
pub fn set_profile(profile_id: i64) -> Result<JsonValue, String> {
    rpc(
        "profile.set",
        Duration::from_secs(5),
        &[
            ("profile_id", JsonValue::Int(profile_id)),
            ("quiet", JsonValue::Bool(true)),
        ],
    )
}

/// `repair.status` (10 s), `repair.run` (30 s, pkexec-backed),
/// `repair.acpi_pg00_status` (10 s), `repair.acpi_pg00_fix` (185 s),
/// cf. `ipc_client` timeouts.
pub fn repair_status() -> Result<JsonValue, String> {
    rpc("repair.status", Duration::from_secs(10), &[])
}

pub fn repair_run() -> Result<JsonValue, String> {
    rpc("repair.run", Duration::from_secs(30), &[])
}

pub fn repair_acpi_pg00_status() -> Result<JsonValue, String> {
    rpc("repair.acpi_pg00_status", Duration::from_secs(10), &[])
}

pub fn repair_acpi_pg00_fix() -> Result<JsonValue, String> {
    rpc("repair.acpi_pg00_fix", Duration::from_secs(185), &[])
}

/// `doctor.run` (15 s), cf. `ipc_client`.
pub fn run_doctor() -> Result<JsonValue, String> {
    rpc("doctor.run", Duration::from_secs(15), &[])
}

/// `hotkeys.capture`, cf. `ipc_client.capture_hotkey`: socket timeout is the
/// capture window plus margin, minimum 30 s.
pub fn capture_hotkey(timeout_ms: u64) -> Result<JsonValue, String> {
    let sock_secs = std::cmp::max(30, timeout_ms / 1000 + 5);
    rpc(
        "hotkeys.capture",
        Duration::from_secs(sock_secs),
        &[("timeout_ms", JsonValue::Int(timeout_ms as i64))],
    )
}

/// `battery.limit.set` (5 s), `battery.topup.start` / `battery.topup.cancel`
/// (5 s), cf. `ipc_client`.
pub fn set_battery_limit(limit: i64, enabled: bool) -> Result<JsonValue, String> {
    rpc(
        "battery.limit.set",
        Duration::from_secs(5),
        &[
            ("limit", JsonValue::Int(limit)),
            ("enabled", JsonValue::Bool(enabled)),
        ],
    )
}

pub fn topup_start() -> Result<JsonValue, String> {
    rpc("battery.topup.start", Duration::from_secs(5), &[])
}

pub fn topup_cancel() -> Result<JsonValue, String> {
    rpc("battery.topup.cancel", Duration::from_secs(5), &[])
}

/// `system_power.status` (5 s) and `system_power.handoff` (30 s, pkexec),
/// cf. `ipc_client`.
pub fn system_power_status() -> Result<JsonValue, String> {
    rpc("system_power.status", Duration::from_secs(5), &[])
}

pub fn system_power_handoff(action: &str) -> Result<JsonValue, String> {
    rpc(
        "system_power.handoff",
        Duration::from_secs(30),
        &[("action", JsonValue::Str(action.to_string()))],
    )
}

/// `cpu_power.set_ecores` (5 s), cf. `ipc_client.set_cpu_ecores`.
/// Only the provided flags are sent, mirroring the Python `**extra`.
pub fn set_cpu_ecores(manual: Option<bool>, on_battery: Option<bool>) -> Result<JsonValue, String> {
    let mut extra = Vec::new();
    if let Some(m) = manual {
        extra.push(("manual", JsonValue::Bool(m)));
    }
    if let Some(b) = on_battery {
        extra.push(("on_battery", JsonValue::Bool(b)));
    }
    rpc("cpu_power.set_ecores", Duration::from_secs(5), &extra)
}

/// Fast, read-only dGPU power-session view (1 s).
pub fn power_view() -> Result<JsonValue, String> {
    rpc("gpu.power.view", Duration::from_secs(1), &[])
}

fn power_cmd(cmd: &str, extra: &[(&str, JsonValue)]) -> Result<JsonValue, String> {
    rpc(cmd, Duration::from_secs(1), extra)
}

fn session_cmd(
    cmd: &str,
    session_id: &str,
    revision: u64,
    mut extra: Vec<(&str, JsonValue)>,
) -> Result<JsonValue, String> {
    extra.push(("session_id", JsonValue::Str(session_id.to_string())));
    extra.push(("revision", JsonValue::Int(revision as i64)));
    power_cmd(cmd, &extra)
}

pub fn power_confirm(session_id: &str, revision: u64) -> Result<JsonValue, String> {
    session_cmd("gpu.power.confirm", session_id, revision, Vec::new())
}

pub fn power_close_app(
    session_id: &str,
    revision: u64,
    app_key: &str,
) -> Result<JsonValue, String> {
    session_cmd(
        "gpu.power.close_app",
        session_id,
        revision,
        vec![("app_key", JsonValue::Str(app_key.to_string()))],
    )
}

pub fn power_keep_on(session_id: &str, revision: u64) -> Result<JsonValue, String> {
    session_cmd("gpu.power.keep_on", session_id, revision, Vec::new())
}

pub fn power_retry(session_id: &str, revision: u64) -> Result<JsonValue, String> {
    session_cmd("gpu.power.retry", session_id, revision, Vec::new())
}

pub fn power_dismiss(session_id: &str, revision: u64) -> Result<JsonValue, String> {
    session_cmd("gpu.power.dismiss", session_id, revision, Vec::new())
}

pub fn power_request_off() -> Result<JsonValue, String> {
    power_cmd("gpu.power.request_off", &[])
}

pub fn power_request_on() -> Result<JsonValue, String> {
    power_cmd("gpu.power.request_on", &[])
}

pub fn power_show_window() -> Result<JsonValue, String> {
    power_cmd("gpu.power.show_window", &[])
}

/// `gpu.gate.on` (legacy; removed in task 6).
pub fn gpu_gate_on() -> Result<JsonValue, String> {
    rpc("gpu.gate.on", Duration::from_secs(30), &[])
}

/// `gpu.gate.kill_holder` (30 s): terminate one non-protected dGPU holder PID.
pub fn gpu_gate_kill_holder(pid: u32) -> Result<JsonValue, String> {
    rpc(
        "gpu.gate.kill_holder",
        Duration::from_secs(30),
        &[("pid", JsonValue::Int(pid as i64))],
    )
}

/// `gpu.gate.cancel` (5 s), cf. `ipc_client.gpu_gate_cancel`.
pub fn gpu_gate_cancel() -> Result<JsonValue, String> {
    rpc("gpu.gate.cancel", Duration::from_secs(5), &[])
}

/// `snapshot` (5 s), live daemon telemetry snapshot.
pub fn snapshot() -> Result<JsonValue, String> {
    rpc("snapshot", Duration::from_secs(5), &[])
}

/// `gpu.gate.confirm` (30 s), cf. `ipc_client.gpu_gate_confirm`.
pub fn gpu_gate_confirm(action: &str, close_apps: bool) -> Result<JsonValue, String> {
    rpc(
        "gpu.gate.confirm",
        Duration::from_secs(30),
        &[
            ("action", JsonValue::Str(action.to_string())),
            ("close_apps", JsonValue::Bool(close_apps)),
        ],
    )
}

/// `gpu.tune.apply` / `gpu.tune.reset` (20 s), cf. `ipc_client`.
pub fn gpu_tune_apply() -> Result<JsonValue, String> {
    rpc("gpu.tune.apply", Duration::from_secs(20), &[])
}

pub fn gpu_tune_reset() -> Result<JsonValue, String> {
    rpc("gpu.tune.reset", Duration::from_secs(20), &[])
}

/// `usbc.apply` (5 s), cf. `ipc_client.usbc_apply`.
pub fn usbc_apply() -> Result<JsonValue, String> {
    rpc("usbc.apply", Duration::from_secs(5), &[])
}

/// `cpu_power.set_profile` (5 s), cf. `ipc_client.set_cpu_power_profile`.
pub fn set_cpu_power_profile(profile_id: i64, settings: JsonValue) -> Result<JsonValue, String> {
    rpc(
        "cpu_power.set_profile",
        Duration::from_secs(5),
        &[
            ("profile_id", JsonValue::Int(profile_id)),
            ("settings", settings),
        ],
    )
}

/// `rgb.set` / `rgb.off` (3 s), cf. `ipc_client`.
pub fn rgb_set(hex: &str, pct: i64) -> Result<JsonValue, String> {
    rpc(
        "rgb.set",
        Duration::from_secs(3),
        &[
            ("hex", JsonValue::Str(hex.to_string())),
            ("pct", JsonValue::Int(pct)),
        ],
    )
}

pub fn rgb_off() -> Result<JsonValue, String> {
    rpc("rgb.off", Duration::from_secs(3), &[])
}

/// One-line daemon reachability summary for the spike shell.
pub fn core_status_line() -> String {
    match rpc("snapshot", Duration::from_secs(2), &[]) {
        Ok(v) if v.get_bool("ok") == Some(true) => {
            let version = v.get_str("version").unwrap_or("?");
            format!("core: reachable (v{version})")
        }
        Ok(v) => format!(
            "core: error {}",
            v.get_str("error").unwrap_or("unknown_error")
        ),
        Err(e) => format!("core: unreachable ({e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_matches_core_convention() {
        let path = core_socket_path();
        let expected = format!("gigamate-core-{}.sock", world::uid());
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(expected.as_str())
        );
    }

    /// Snapshot shape asserted by `rust/core/src/rpc.rs` tests: the fields the
    /// Qt Center (and this client) rely on must parse through `JsonValue`.
    #[test]
    fn snapshot_shape_parses() {
        let raw = r##"{"ok": true, "version": "6.0.3", "acpi_profile": 1,
            "ac_online": true, "transition_running": false,
            "fans": {"temp_cpu": 52, "fan1_rpm": 2400},
            "battery": {"present": true, "limit": 80},
            "rgb": {"hex": "#112233", "pct": 75, "on": true},
            "dgpu": {"present": false},
            "config": {}}"##;
        let v = JsonValue::parse(raw).expect("valid json");
        assert_eq!(v.get_bool("ok"), Some(true));
        assert_eq!(v.get_str("version"), Some("6.0.3"));
        assert_eq!(v.get_i64("acpi_profile"), Some(1));
        assert!(v.get("fans").is_some());
        assert_eq!(
            v.get("battery").and_then(|b| b.get_i64("limit")),
            Some(80)
        );
        assert_eq!(
            v.get("rgb").and_then(|r| r.get_str("hex")),
            Some("#112233")
        );
        assert!(v.get("config").is_some());
    }

    #[test]
    fn error_shape_parses() {
        let v = JsonValue::parse(r#"{"ok": false, "error": "high_power_blocked"}"#).unwrap();
        assert_eq!(v.get_bool("ok"), Some(false));
        assert_eq!(v.get_str("error"), Some("high_power_blocked"));
    }

    /// Mutating payload shapes must match what `rust/core/src/rpc.rs`
    /// `handle_rpc` destructures: `config.patch` needs a `patch` object,
    /// `profile.set` needs an integer `profile_id`.
    #[test]
    fn mutating_payload_shapes_match_rpc_expectations() {
        let patch = JsonValue::Object(vec![("ui_theme".to_string(), JsonValue::Str("dark".into()))]);
        let req = JsonValue::obj(vec![
            ("cmd", JsonValue::Str("config.patch".into())),
            ("patch", patch),
        ]);
        let back = JsonValue::parse(&req.render()).expect("round-trips");
        assert!(matches!(back.get("patch"), Some(JsonValue::Object(_))));

        let req = JsonValue::obj(vec![
            ("cmd", JsonValue::Str("profile.set".into())),
            ("profile_id", JsonValue::Int(1)),
            ("quiet", JsonValue::Bool(true)),
        ]);
        let back = JsonValue::parse(&req.render()).expect("round-trips");
        assert_eq!(back.get_i64("profile_id"), Some(1));
    }
}
