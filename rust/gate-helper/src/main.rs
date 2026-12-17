//! GigaMate — privileged discrete GPU power-gate helper (Rust port).
//!
//! Byte-for-byte behavioural port of `data/gigamate-dgpu-gate` (Python). It
//! performs exactly one validated power-gate action or read-only ACPI
//! status/probe query and exits. Output is one JSON object on stdout; exit
//! code 0 on command completion, 2 on usage/validation error.
//!
//! Safety-critical: the gate-off/gate-on paths cut and restore a PCIe power
//! rail. Do not change action ordering or sleeps without re-validating the
//! Python original.

use gigamate_common::{emit, json_escape, write_value, Json};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HELPER_VERSION: i64 = 4;

const PCI_DEVICES: &str = "/sys/bus/pci/devices";
const PCI_BUS_RESCAN: &str = "/sys/bus/pci/rescan";
const PCI_DRIVERS_AUTOPROBE: &str = "/sys/bus/pci/drivers_autoprobe";
const PCI_DRIVERS_PROBE: &str = "/sys/bus/pci/drivers_probe";
const DRM_SYSFS: &str = "/sys/class/drm";
const ACPI_EVAL: &str = "/sys/devices/platform/gigamate_acpi/acpi_eval";
const ACPI_CALL: &str = "/proc/acpi/call";
const STATE_FILE: &str = "/run/gigamate-dgpu-gate.json";
const LOCK_FILE: &str = "/run/gigamate-dgpu-gate.lock";

const NVIDIA_VENDOR: &str = "0x10de";
const AMD_VENDOR: &str = "0x1002";
const UMA_APERTURE_MAX_BYTES: i64 = 1 << 30;

const OFF_METHODS: [&str; 2] = ["_OFF", "_PS3"];
const ON_METHODS: [&str; 2] = ["_ON", "_PS0"];
const STA_METHODS: [&str; 2] = ["_STA", "_PSC"];
const KNOWN_QUIRKS: [&str; 2] = ["remove_before_off", "off_before_remove"];
const MANAGED_POWER_DAEMONS: [&str; 1] = ["nvidia-powerd"];

// Retained for the upcoming powerd-stop path; the current gate flow uses
// `POWERD_STOP_WAIT_SEC` only in documentation.
#[allow(dead_code)]
const POWERD_STOP_WAIT_SEC: f64 = 60.0;
const WAKE_DEADLINE_SEC: f64 = 45.0;
const HOLDERS_DRAIN_SEC: f64 = 3.0;

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const LOCK_UN: i32 = 8;
const EWOULDBLOCK: i32 = 11;

extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

// ---------------------------------------------------------------------------
// Small utilities
// ---------------------------------------------------------------------------

fn sleep_secs(secs: f64) {
    if secs > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(secs));
    }
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Python `repr()` of a string, enough for the error strings in this helper.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `str(OSError)` shape: `[Errno N] message: 'path'`.
fn py_os_error(err: &std::io::Error, path: &str) -> String {
    let mut msg = err.to_string();
    if let Some(idx) = msg.find(" (os error ") {
        msg.truncate(idx);
    }
    match err.raw_os_error() {
        Some(code) => format!("[Errno {}] {}: {}", code, msg, py_repr(path)),
        None => msg,
    }
}

/// Python `Path.read_text(errors="ignore").strip()` with `None` when empty.
fn read_text(path: &str) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn real_path(path: &str) -> String {
    fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

fn is_valid_bdf(bdf: &str) -> bool {
    let b = bdf.as_bytes();
    if b.len() != 12 {
        return false;
    }
    let hex = |c: u8| c.is_ascii_digit() || (c as char).is_ascii_hexdigit();
    b[0..4].iter().all(|c| hex(*c))
        && b[4] == b':'
        && b[5..7].iter().all(|c| hex(*c))
        && b[7] == b':'
        && b[8..10].iter().all(|c| hex(*c))
        && b[10] == b'.'
        && (b'0'..=b'7').contains(&b[11])
}

fn is_valid_acpi_path(path: &str) -> bool {
    let rest = match path.strip_prefix("\\_SB") {
        Some(r) => r,
        None => return false,
    };
    let rest = rest.strip_prefix('_').unwrap_or(rest);
    let rest = match rest.strip_prefix('.') {
        Some(r) => r,
        None => return false,
    };
    let chars: Vec<char> = rest.chars().collect();
    if chars.is_empty() || chars.len() > 100 {
        return false;
    }
    chars
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
}

fn is_nvidia_kind(vendor: &str, class: &str) -> bool {
    vendor.to_lowercase() == NVIDIA_VENDOR
        && (class.starts_with("0x0300") || class.starts_with("0x0302"))
}

// ---------------------------------------------------------------------------
// JSON construction helpers
// ---------------------------------------------------------------------------

fn jstr(value: impl Into<String>) -> Json {
    Json::Str(value.into())
}

fn jbool(value: bool) -> Json {
    Json::Bool(value)
}

fn joptstr(value: Option<String>) -> Json {
    match value {
        Some(s) => Json::Str(s),
        None => Json::Null,
    }
}

fn jobj(pairs: Vec<(&str, Json)>) -> Json {
    Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn jstrs(values: &[String]) -> Json {
    Json::Arr(values.iter().map(|v| Json::Str(v.clone())).collect())
}

fn invalid_acpi_path_msg(path: &str) -> String {
    format!("invalid ACPI path: {}", py_repr(path))
}

fn invalid_off_method_msg(method: &str) -> String {
    format!("invalid off method: {}", py_repr(method))
}

fn invalid_on_method_msg(method: &str) -> String {
    format!("invalid on method: {}", py_repr(method))
}

// ---------------------------------------------------------------------------
// Locking and process helpers
// ---------------------------------------------------------------------------

fn acquire_lock(timeout: f64) -> (Option<File>, bool) {
    let _ = fs::create_dir_all("/run");
    let file = match OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(LOCK_FILE)
    {
        Ok(f) => f,
        Err(_) => return (None, false),
    };
    let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
    loop {
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc == 0 {
            return (Some(file), false);
        }
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno == EWOULDBLOCK {
            if Instant::now() >= deadline {
                return (None, true);
            }
            sleep_secs(0.1);
        } else {
            // Python returns the handle unlocked on any other OSError.
            return (Some(file), false);
        }
    }
}

fn release_lock(file: Option<File>) {
    if let Some(f) = file.as_ref() {
        unsafe {
            flock(f.as_raw_fd(), LOCK_UN);
        }
    }
    drop(file);
}

fn sysctl_run(args: &[&str], timeout_secs: f64) -> Result<i32, ()> {
    let mut cmd = Command::new("systemctl");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run_quiet(cmd, timeout_secs)
}

fn run_quiet(mut cmd: Command, timeout_secs: f64) -> Result<i32, ()> {
    let mut child = cmd.spawn().map_err(|_| ())?;
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(0.0));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code().unwrap_or(-1)),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return Err(()),
        }
    }
}

fn run_capture(argv: &[&str], timeout_secs: f64) -> Option<String> {
    if argv.is_empty() {
        return None;
    }
    let mut child = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(0.0));
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout.read_to_string(&mut out).ok()?;
    }
    Some(out)
}

fn unit_show(name: &str, props: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = vec!["systemctl".into(), "show".into(), name.into()];
    for prop in props {
        argv.push("-p".into());
        argv.push((*prop).into());
    }
    argv.push("--value".into());
    let refs: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    match run_capture(&refs, 3.0) {
        Some(out) => out
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect(),
        None => vec![],
    }
}

fn powerd_state() -> (String, Option<String>) {
    let vals = unit_show("nvidia-powerd.service", &["ActiveState", "Result"]);
    let state = vals.first().cloned().unwrap_or_default();
    let result = vals.get(1).cloned();
    (state, result)
}

fn powerd_stop_timed_out() -> bool {
    let (state, result) = powerd_state();
    state == "failed" && result.as_deref() == Some("timeout")
}

fn stop_service_graceful(name: &str, wait_sec: f64) -> &'static str {
    if sysctl_run(&["stop", "--no-block", name], 3.0).is_err() {
        return "failed";
    }
    let deadline = Instant::now() + Duration::from_secs_f64(wait_sec.max(1.0));
    while Instant::now() < deadline {
        let vals = unit_show(name, &["ActiveState"]);
        let state = vals.first().cloned().unwrap_or_default();
        if state == "active"
            || state == "activating"
            || state == "deactivating"
            || state == "reloading"
        {
            sleep_secs(0.5);
            continue;
        }
        if state.is_empty() || state == "inactive" {
            return "stopped";
        }
        return "failed";
    }
    "timeout"
}

fn start_service(name: &str) -> bool {
    if sysctl_run(&["reset-failed", name], 3.0).is_err() {
        return false;
    }
    match sysctl_run(&["start", name], 5.0) {
        Ok(code) => code == 0,
        Err(_) => false,
    }
}

fn unit_exists(name: &str) -> bool {
    for dir in ["/usr/lib/systemd/system", "/etc/systemd/system"] {
        if Path::new(&format!("{}/{}", dir, name)).is_file() {
            return true;
        }
    }
    false
}

fn service_active(name: &str) -> bool {
    match sysctl_run(&["is-active", "--quiet", name], 2.0) {
        Ok(code) => code == 0,
        Err(_) => false,
    }
}

fn service_enabled(name: &str) -> bool {
    match sysctl_run(&["is-enabled", "--quiet", name], 2.0) {
        Ok(code) => code == 0,
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// ACPI evaluation
// ---------------------------------------------------------------------------

fn parse_acpi_int(raw: Option<&str>) -> Option<u64> {
    let s = raw?.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

/// Returns true when the ACPI status value proves the power rail is still ON.
/// For `_STA`: 1 = ON, 0 = OFF. For `_PSC`: 0 = D0 (ON), 3 = D3 (OFF).
fn sta_indicates_on(sta_method: &str, raw: Option<&str>) -> bool {
    match parse_acpi_int(raw) {
        Some(v) if sta_method == "_PSC" => v == 0,
        Some(v) => v != 0,
        None => false,
    }
}

/// Returns true when the ACPI status value proves the power rail is OFF.
fn sta_indicates_off(sta_method: &str, raw: Option<&str>) -> bool {
    match parse_acpi_int(raw) {
        Some(v) if sta_method == "_PSC" => v == 3,
        Some(v) => v == 0,
        None => false,
    }
}

fn eval_backend() -> &'static str {
    if Path::new(ACPI_EVAL).exists() {
        "module"
    } else if Path::new(ACPI_CALL).exists() {
        "acpi_call"
    } else {
        "none"
    }
}

fn eval_acpi_method(full_method: &str) -> (bool, Option<String>, &'static str, Option<String>) {
    if !is_valid_acpi_path(full_method) {
        return (
            false,
            None,
            eval_backend(),
            Some(format!(
                "invalid ACPI method path: {}",
                py_repr(full_method)
            )),
        );
    }

    if Path::new(ACPI_EVAL).exists() {
        match write_value(ACPI_EVAL, full_method) {
            Ok(()) => {
                let result = read_text(ACPI_EVAL);
                (
                    true,
                    Some(result.unwrap_or_else(|| "ok".into())),
                    "module",
                    None,
                )
            }
            Err(err) => (
                false,
                None,
                "module",
                Some(format!(
                    "acpi_eval({}) failed: {}",
                    full_method,
                    py_os_error(&err, ACPI_EVAL)
                )),
            ),
        }
    } else if Path::new(ACPI_CALL).exists() {
        match fs::write(ACPI_CALL, full_method.as_bytes()) {
            Ok(()) => match fs::read(ACPI_CALL) {
                Ok(bytes) => {
                    let cut = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
                    let raw = String::from_utf8_lossy(&bytes[..cut]).trim().to_string();
                    if raw.to_lowercase().starts_with("error") {
                        (
                            false,
                            Some(raw.clone()),
                            "acpi_call",
                            Some(format!("acpi_call({}) failed: {}", full_method, raw)),
                        )
                    } else {
                        let value = if raw.is_empty() { "ok".to_string() } else { raw };
                        (true, Some(value), "acpi_call", None)
                    }
                }
                Err(err) => (
                    false,
                    None,
                    "acpi_call",
                    Some(format!(
                        "acpi_call({}) failed: {}",
                        full_method,
                        py_os_error(&err, ACPI_CALL)
                    )),
                ),
            },
            Err(err) => (
                false,
                None,
                "acpi_call",
                Some(format!(
                    "acpi_call({}) failed: {}",
                    full_method,
                    py_os_error(&err, ACPI_CALL)
                )),
            ),
        }
    } else {
        (
            false,
            None,
            "none",
            Some(
                "no ACPI evaluation backend available (load gigamate_acpi or acpi_call)".into(),
            ),
        )
    }
}

// ---------------------------------------------------------------------------
// State file
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum JVal {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

fn read_state() -> Vec<(String, JVal)> {
    match fs::read_to_string(STATE_FILE) {
        Ok(text) => match parse_json(&text) {
            Some(JVal::Obj(pairs)) => pairs,
            _ => vec![],
        },
        Err(_) => vec![],
    }
}

fn state_str(state: &[(String, JVal)], key: &str) -> Option<String> {
    state
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| match v {
            JVal::Str(s) => Some(s.clone()),
            _ => None,
        })
}

fn state_truthy(state: &[(String, JVal)], key: &str) -> bool {
    match state.iter().find(|(k, _)| k == key).map(|(_, v)| v) {
        Some(JVal::Bool(b)) => *b,
        Some(JVal::Num(n)) => *n != 0.0,
        Some(JVal::Str(s)) => !s.is_empty(),
        Some(JVal::Arr(a)) => !a.is_empty(),
        Some(JVal::Obj(o)) => !o.is_empty(),
        _ => false,
    }
}

fn render_indent(value: &Json) -> String {
    render_indent_inner(value, 0)
}

fn render_indent_inner(value: &Json, level: usize) -> String {
    match value {
        Json::Obj(pairs) if !pairs.is_empty() => {
            let mut sorted: Vec<&(String, Json)> = pairs.iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            let inner_indent = "  ".repeat(level + 1);
            let close_indent = "  ".repeat(level);
            let parts: Vec<String> = sorted
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}\"{}\": {}",
                        inner_indent,
                        json_escape(k),
                        render_indent_inner(v, level + 1)
                    )
                })
                .collect();
            format!("{{\n{}\n{}}}", parts.join(",\n"), close_indent)
        }
        Json::Obj(_) => "{}".into(),
        Json::Arr(items) if !items.is_empty() => {
            let inner_indent = "  ".repeat(level + 1);
            let close_indent = "  ".repeat(level);
            let parts: Vec<String> = items
                .iter()
                .map(|v| format!("{}{}", inner_indent, render_indent_inner(v, level + 1)))
                .collect();
            format!("[\n{}\n{}]", parts.join(",\n"), close_indent)
        }
        Json::Arr(_) => "[]".into(),
        other => other.render(),
    }
}

fn write_state(payload: &Json) {
    let _ = fs::create_dir_all("/run");
    let pid = std::process::id();
    let tmp = format!("{}.tmp.{}", STATE_FILE, pid);
    let text = format!("{}\n", render_indent(payload));
    if fs::write(&tmp, text).is_err() {
        return;
    }
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
    let _ = fs::rename(&tmp, STATE_FILE);
}

// ---------------------------------------------------------------------------
// PCI / sysfs discovery helpers
// ---------------------------------------------------------------------------

fn is_integrated_amd(dev: &str) -> bool {
    if Path::new(&format!("{}/uma", dev)).is_dir() {
        return true;
    }
    if let Some(total) = read_text(&format!("{}/mem_info_vram_total", dev)) {
        if let Ok(value) = total.parse::<i64>() {
            if value < UMA_APERTURE_MAX_BYTES {
                return true;
            }
        }
    }
    false
}

fn find_dgpu() -> (Option<String>, Option<String>) {
    if !Path::new(PCI_DEVICES).is_dir() {
        return (None, None);
    }
    let mut names: Vec<String> = match fs::read_dir(PCI_DEVICES) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => return (None, None),
    };
    names.sort();

    let mut amd_candidate: Option<String> = None;
    for name in names {
        let entry = format!("{}/{}", PCI_DEVICES, name);
        if !Path::new(&entry).is_dir() || !is_valid_bdf(&name) {
            continue;
        }
        let vendor = match read_text(&format!("{}/vendor", entry)) {
            Some(v) => v,
            None => continue,
        };
        let class = match read_text(&format!("{}/class", entry)) {
            Some(k) => k,
            None => continue,
        };
        if !class.starts_with("0x03") {
            continue;
        }
        if vendor.to_lowercase() == NVIDIA_VENDOR
            && (class.starts_with("0x0300") || class.starts_with("0x0302"))
        {
            return (Some(name), Some("nvidia".into()));
        }
        if vendor.to_lowercase() == AMD_VENDOR && amd_candidate.is_none() {
            if is_integrated_amd(&entry) {
                continue;
            }
            let boot_vga = read_text(&format!("{}/boot_vga", entry));
            if boot_vga.as_deref() == Some("0")
                || (class.starts_with("0x0302") && boot_vga.as_deref() != Some("1"))
            {
                amd_candidate = Some(name);
            }
        }
    }

    match amd_candidate {
        Some(c) => (Some(c), Some("amd".into())),
        None => (None, None),
    }
}

fn verify_dgpu_bdf(bdf: &str) -> (bool, Option<String>, String) {
    if !is_valid_bdf(bdf) {
        return (false, None, format!("invalid PCI BDF: {}", py_repr(bdf)));
    }
    let dev = format!("{}/{}", PCI_DEVICES, bdf);
    if !Path::new(&dev).is_dir() {
        return (false, None, format!("PCI device not found: {}", bdf));
    }
    let vendor = read_text(&format!("{}/vendor", dev))
        .unwrap_or_default()
        .to_lowercase();
    let class = read_text(&format!("{}/class", dev))
        .unwrap_or_default()
        .to_lowercase();
    if is_nvidia_kind(&vendor, &class) {
        return (true, Some("nvidia".into()), String::new());
    }
    if vendor == AMD_VENDOR && !is_integrated_amd(&dev) {
        let boot_vga = read_text(&format!("{}/boot_vga", dev));
        if boot_vga.as_deref() == Some("0")
            || (class.starts_with("0x0302") && boot_vga.as_deref() != Some("1"))
        {
            return (true, Some("amd".into()), String::new());
        }
    }
    (
        false,
        None,
        format!(
            "{} is not a discrete GPU (vendor={}, class={})",
            bdf, vendor, class
        ),
    )
}

fn verify_audio_sibling(gpu_bdf: &str, audio_bdf: Option<&str>) -> Option<String> {
    let audio = audio_bdf?;
    if !is_valid_bdf(audio) {
        return None;
    }
    if audio[..audio.len() - 1] != gpu_bdf[..gpu_bdf.len() - 1] || audio == gpu_bdf {
        return None;
    }
    let dev = format!("{}/{}", PCI_DEVICES, audio);
    if !Path::new(&dev).is_dir() {
        return None;
    }
    let class = read_text(&format!("{}/class", dev))
        .unwrap_or_default()
        .to_lowercase();
    if class.starts_with("0x0403") {
        Some(audio.to_string())
    } else {
        None
    }
}

fn verify_bridge_bdf(gpu_bdf: &str, bridge_bdf: Option<&str>) -> Option<String> {
    let bridge = bridge_bdf?;
    if !is_valid_bdf(bridge) {
        return None;
    }
    let gpu_real = real_path(&format!("{}/{}", PCI_DEVICES, gpu_bdf));
    let bridge_real = real_path(&format!("{}/{}", PCI_DEVICES, bridge));
    if !Path::new(&bridge_real).is_dir() {
        return None;
    }
    let gpu_parent = Path::new(&gpu_real)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if gpu_parent != bridge_real {
        return None;
    }
    let class = read_text(&format!("{}/class", bridge_real))
        .unwrap_or_default()
        .to_lowercase();
    if class.starts_with("0x0604") {
        Some(bridge.to_string())
    } else {
        None
    }
}

fn connected_dgpu_displays(bdf: &str) -> Vec<String> {
    if !Path::new(DRM_SYSFS).is_dir() {
        return vec![];
    }
    let gpu_real = real_path(&format!("{}/{}", PCI_DEVICES, bdf));
    let mut names: Vec<String> = match fs::read_dir(DRM_SYSFS) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => return vec![],
    };
    names.sort();

    let mut connected = Vec::new();
    for name in names {
        if !name.contains('-') || !name.starts_with("card") {
            continue;
        }
        let entry = format!("{}/{}", DRM_SYSFS, name);
        let card_dev = format!("{}/device", entry);
        if !Path::new(&card_dev).exists() {
            continue;
        }
        let card_dev_real = real_path(&card_dev);
        let pci_dev = format!("{}/device", card_dev);
        let pci_dev_real = if Path::new(&pci_dev).exists() {
            real_path(&pci_dev)
        } else {
            String::new()
        };
        if !(card_dev_real == gpu_real
            || pci_dev_real == gpu_real
            || card_dev_real.starts_with(&format!("{}/", gpu_real)))
        {
            continue;
        }
        let status = read_text(&format!("{}/status", entry))
            .unwrap_or_default()
            .to_lowercase();
        if status == "connected" {
            if let Some((_, rest)) = name.split_once('-') {
                connected.push(rest.to_string());
            }
        }
    }
    connected
}

// ---------------------------------------------------------------------------
// Process holders
// ---------------------------------------------------------------------------

fn proc_pids() -> Vec<String> {
    let mut pids: Vec<String> = match fs::read_dir("/proc") {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()))
            .collect(),
        Err(_) => return vec![],
    };
    pids.sort();
    pids
}

fn card_index(name: &str) -> Option<String> {
    let rest = name.strip_prefix("card")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(rest.to_string())
}

fn target_matches_snd(target: &str, indices: &[String]) -> bool {
    let rest = match target.strip_prefix("/dev/snd/") {
        Some(r) => r,
        None => return false,
    };
    let bytes = rest.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] != b'C' {
            continue;
        }
        for index in indices {
            if rest[i + 1..].starts_with(index) {
                let end = i + 1 + index.len();
                if end >= bytes.len() || !bytes[end].is_ascii_digit() {
                    return true;
                }
            }
        }
    }
    false
}

fn audio_card_holders(audio_bdf: Option<&str>) -> Vec<String> {
    let audio = match audio_bdf {
        Some(a) if is_valid_bdf(a) => a,
        _ => return vec![],
    };
    let sound_dir = format!("{}/{}/sound", PCI_DEVICES, audio);
    if !Path::new(&sound_dir).is_dir() {
        return vec![];
    }
    let mut indices = Vec::new();
    match fs::read_dir(&sound_dir) {
        Ok(rd) => {
            for entry in rd.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(index) = card_index(&name) {
                    indices.push(index);
                }
            }
        }
        Err(_) => return vec![],
    }
    if indices.is_empty() {
        return vec![];
    }

    let mut holders: HashSet<String> = HashSet::new();
    for pid in proc_pids() {
        let fd_dir = format!("/proc/{}/fd", pid);
        let fds = match fs::read_dir(&fd_dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for fd in fds.filter_map(|e| e.ok()) {
            let target = match fs::read_link(fd.path()) {
                Ok(t) => t.to_string_lossy().into_owned(),
                Err(_) => continue,
            };
            if target_matches_snd(&target, &indices) {
                let comm = read_text(&format!("/proc/{}/comm", pid));
                holders.insert(comm.unwrap_or_else(|| pid.clone()));
                break;
            }
        }
    }
    let mut out: Vec<String> = holders.into_iter().collect();
    out.sort();
    out
}

fn wake_holders(ignore_managed_daemons: bool) -> Vec<String> {
    let mut holders: HashSet<String> = HashSet::new();
    for pid in proc_pids() {
        let fd_dir = format!("/proc/{}/fd", pid);
        let fds = match fs::read_dir(&fd_dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for fd in fds.filter_map(|e| e.ok()) {
            let target = match fs::read_link(fd.path()) {
                Ok(t) => t.to_string_lossy().into_owned(),
                Err(_) => continue,
            };
            if target.starts_with("/dev/nvidia") {
                let comm = read_text(&format!("/proc/{}/comm", pid));
                let name = comm.unwrap_or_else(|| pid.clone());
                if ignore_managed_daemons
                    && MANAGED_POWER_DAEMONS.iter().any(|d| *d == name)
                {
                    break;
                }
                holders.insert(name);
                break;
            }
        }
    }
    let mut out: Vec<String> = holders.into_iter().collect();
    out.sort();
    out
}

fn all_managed(holders: &[String]) -> bool {
    holders
        .iter()
        .all(|h| MANAGED_POWER_DAEMONS.iter().any(|d| *d == h))
}

// ---------------------------------------------------------------------------
// Restore / powerd hand-off
// ---------------------------------------------------------------------------

fn restore_gpu_control_auto(bdf: Option<&str>) {
    let bdf = match bdf {
        Some(b) if is_valid_bdf(b) => b,
        _ => return,
    };
    let ctrl = format!("{}/{}/power/control", PCI_DEVICES, bdf);
    if Path::new(&ctrl).exists() {
        let _ = write_value(&ctrl, "auto");
    }
}

/// Restore `power/control=auto` on the HDMI-audio sibling function (`.1`) of
/// the GPU so it can re-suspend together with the dGPU after hand-off.
fn restore_audio_sibling_control_auto(gpu_bdf: &str) {
    if gpu_bdf.len() < 2 {
        return;
    }
    let mut candidate = gpu_bdf.to_string();
    candidate.replace_range(candidate.len() - 1.., "1");
    if let Some(audio) = verify_audio_sibling(gpu_bdf, Some(&candidate)) {
        restore_gpu_control_auto(Some(&audio));
    }
}

fn restore_after_abort(bdf: Option<&str>, stopped_powerd: bool) {
    restore_gpu_control_auto(bdf);
    if stopped_powerd {
        start_service("nvidia-powerd.service");
    }
}

fn wake_and_stop_powerd(bdf: &str) -> (bool, bool, Option<Json>) {
    if !service_active("nvidia-powerd.service") {
        return (true, false, None);
    }

    let (state_pd, _result_pd) = powerd_state();
    if state_pd == "activating" || state_pd == "deactivating" {
        return (
            false,
            false,
            Some(jobj(vec![
                ("ok", jbool(false)),
                ("reason", jstr("powerd_transition")),
                (
                    "error",
                    jstr(
                        "nvidia-powerd is mid-transition (starting/stopping); \
                         not touching the GPU. Retry in a few seconds.",
                    ),
                ),
            ])),
        );
    }

    let runtime_status_path = format!("{}/{}/power/runtime_status", PCI_DEVICES, bdf);
    let gpu_ctrl = format!("{}/{}/power/control", PCI_DEVICES, bdf);
    if read_text(&runtime_status_path).as_deref() == Some("suspended") {
        let mut waker = Command::new("sh")
            .arg("-c")
            .arg(format!("echo on > '{}'", gpu_ctrl))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
        let wake_deadline = Instant::now() + Duration::from_secs_f64(WAKE_DEADLINE_SEC);
        while Instant::now() < wake_deadline {
            if read_text(&runtime_status_path).as_deref() == Some("active") {
                break;
            }
            sleep_secs(0.25);
        }
        if let Some(child) = waker.as_mut() {
            let wait_deadline = Instant::now() + Duration::from_secs_f64(1.0);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if Instant::now() >= wait_deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        }
        let rs_wake = read_text(&runtime_status_path);
        if rs_wake.as_deref() != Some("active") {
            restore_gpu_control_auto(Some(bdf));
            return (
                false,
                false,
                Some(jobj(vec![
                    ("ok", jbool(false)),
                    ("reason", jstr("wedged")),
                    ("reboot_recommended", jbool(true)),
                    ("runtime_status", joptstr(rs_wake)),
                    (
                        "error",
                        jstr(
                            "dGPU did not wake for the pre-stop hand-off (driver wedged, \
                             reset required). No power changes were made; reboot the laptop.",
                        ),
                    ),
                ])),
            );
        }
    }

    let stop_res = stop_service_graceful("nvidia-powerd.service", 15.0);
    if stop_res != "stopped" {
        let _ = sysctl_run(
            &["kill", "--signal=SIGKILL", "nvidia-powerd.service"],
            3.0,
        );
        let _ = sysctl_run(
            &["stop", "--no-block", "nvidia-powerd.service"],
            3.0,
        );
        let exit_deadline = Instant::now() + Duration::from_secs_f64(10.0);
        while Instant::now() < exit_deadline && service_active("nvidia-powerd.service") {
            sleep_secs(0.25);
        }
        if service_active("nvidia-powerd.service") {
            restore_gpu_control_auto(Some(bdf));
            return (
                false,
                false,
                Some(jobj(vec![
                    ("ok", jbool(false)),
                    ("reason", jstr("powerd_stop_timeout")),
                    ("reboot_recommended", jbool(true)),
                    (
                        "error",
                        jstr(
                            "nvidia-powerd did not exit (stuck in a driver call). Aborted \
                             before any power change so the GPU cannot be left wedged. \
                             Reboot the laptop before trying again.",
                        ),
                    ),
                ])),
            );
        }
    }

    let drain_deadline = Instant::now() + Duration::from_secs_f64(HOLDERS_DRAIN_SEC);
    let mut rem = wake_holders(false);
    while !rem.is_empty() && Instant::now() < drain_deadline {
        if !all_managed(&rem) {
            break;
        }
        sleep_secs(0.1);
        rem = wake_holders(false);
    }
    if !rem.is_empty() {
        restore_after_abort(Some(bdf), true);
        let rs_now = read_text(&runtime_status_path);
        let holder_str = format!(" (held by: {})", rem.join(", "));
        let rs_display = rs_now.clone().unwrap_or_else(|| "active".into());
        return (
            false,
            false,
            Some(jobj(vec![
                ("ok", jbool(false)),
                ("reason", jstr("gpu_active")),
                ("runtime_status", joptstr(rs_now)),
                ("holders", jstrs(&rem)),
                (
                    "error",
                    jstr(format!(
                        "dGPU is currently {}{}; cannot cut power while in use.",
                        rs_display, holder_str
                    )),
                ),
            ])),
        );
    }

    (true, true, None)
}

// ---------------------------------------------------------------------------
// Preconditions
// ---------------------------------------------------------------------------

struct OffError {
    reason: &'static str,
    payload: Json,
}

fn check_off_preconditions(
    bdf: &str,
    allow_active: bool,
    ignore_managed_daemons: bool,
) -> Result<String, OffError> {
    let (ok_dev, vendor, err_dev) = verify_dgpu_bdf(bdf);
    if !ok_dev {
        return Err(OffError {
            reason: "not_present",
            payload: jobj(vec![
                ("ok", jbool(false)),
                ("reason", jstr("not_present")),
                ("error", jstr(err_dev)),
            ]),
        });
    }
    let vendor = vendor.unwrap_or_else(|| "nvidia".into());

    let displays = connected_dgpu_displays(bdf);
    if !displays.is_empty() {
        let joined = displays.join(", ");
        return Err(OffError {
            reason: "display_connected",
            payload: jobj(vec![
                ("ok", jbool(false)),
                ("reason", jstr("display_connected")),
                ("displays", jstrs(&displays)),
                (
                    "error",
                    jstr(format!(
                        "Cannot power off dGPU while external display is attached ({}). \
                         Unplug it first.",
                        joined
                    )),
                ),
            ]),
        });
    }

    let rstatus = read_text(&format!("{}/{}/power/runtime_status", PCI_DEVICES, bdf));
    let holders = if vendor == "nvidia" {
        wake_holders(ignore_managed_daemons)
    } else {
        vec![]
    };
    if vendor == "nvidia"
        && holders.is_empty()
        && rstatus.as_deref() == Some("active")
        && powerd_stop_timed_out()
    {
        return Err(OffError {
            reason: "wedged",
            payload: jobj(vec![
                ("ok", jbool(false)),
                ("reason", jstr("wedged")),
                ("reboot_recommended", jbool(true)),
                ("runtime_status", joptstr(rstatus)),
                ("holders", jstrs(&holders)),
                (
                    "error",
                    jstr(
                        "GPU is wedged (driver reset required) after a hung nvidia-powerd stop. \
                         Reboot the laptop to recover it; refusing further power changes.",
                    ),
                ),
            ]),
        });
    }

    let status_bad = if allow_active {
        !(rstatus.as_deref() == Some("suspended") || rstatus.as_deref() == Some("active"))
    } else {
        rstatus.as_deref() != Some("suspended")
    };
    if !holders.is_empty() || status_bad {
        let holder_str = if !holders.is_empty() {
            format!(" (held by: {})", holders.join(", "))
        } else {
            String::new()
        };
        let rs_display = rstatus.clone().unwrap_or_else(|| "active".into());
        return Err(OffError {
            reason: "gpu_active",
            payload: jobj(vec![
                ("ok", jbool(false)),
                ("reason", jstr("gpu_active")),
                ("runtime_status", joptstr(rstatus)),
                ("holders", jstrs(&holders)),
                (
                    "error",
                    jstr(format!(
                        "dGPU is currently {}{}; cannot cut power until it suspends.",
                        rs_display, holder_str
                    )),
                ),
            ]),
        });
    }

    Ok(vendor)
}

// ---------------------------------------------------------------------------
// PCI removal / link helpers
// ---------------------------------------------------------------------------

fn pci_remove(bdf: Option<&str>) -> (bool, Option<String>) {
    let bdf = match bdf {
        Some(b) if is_valid_bdf(b) => b,
        _ => return (true, None),
    };
    let rem = format!("{}/{}/remove", PCI_DEVICES, bdf);
    if !Path::new(&rem).exists() {
        return (true, None);
    }
    match write_value(&rem, "1") {
        Ok(()) => (true, None),
        Err(err) => (
            false,
            Some(format!("failed to remove {}: {}", bdf, py_os_error(&err, &rem))),
        ),
    }
}

fn read_int_sysfs(path: &str) -> Option<i64> {
    let raw = read_text(path)?;
    raw.trim().parse::<i64>().ok()
}

fn wake_bridge_to_d0(bridge_bdf: Option<&str>, wait_sec: f64) -> bool {
    let bridge = match bridge_bdf {
        Some(b) if is_valid_bdf(b) => b,
        _ => return false,
    };
    let bdir = format!("{}/{}", PCI_DEVICES, bridge);
    if !Path::new(&bdir).exists() {
        return false;
    }
    let ctrl = format!("{}/power/control", bdir);
    if Path::new(&ctrl).exists() {
        let _ = write_value(&ctrl, "on");
    }
    let deadline = Instant::now() + Duration::from_secs_f64(wait_sec.max(0.2));
    while Instant::now() < deadline {
        let pstate = read_text(&format!("{}/power_state", bdir));
        let rstatus = read_text(&format!("{}/power/runtime_status", bdir));
        let rstatus_ok = matches!(rstatus.as_deref(), Some("active") | None);
        if pstate.as_deref() == Some("D0") && rstatus_ok {
            return true;
        }
        sleep_secs(0.05);
    }
    read_text(&format!("{}/power_state", bdir)).as_deref() == Some("D0")
}

fn pcie_retrain_link(bridge_bdf: &str, wait_sec: f64) -> Option<i64> {
    let bdir = format!("{}/{}", PCI_DEVICES, bridge_bdf);
    let cfg_path = format!("{}/config", bdir);
    if !Path::new(&cfg_path).exists() {
        return None;
    }
    let mut fh = OpenOptions::new().read(true).write(true).open(&cfg_path).ok()?;

    let res: Result<(), ()> = (|| {
        fh.seek(SeekFrom::Start(0x34)).map_err(|_| ())?;
        let mut b = [0u8; 1];
        fh.read_exact(&mut b).map_err(|_| ())?;
        let mut cap_ptr = b[0] & 0xFC;
        let mut visited: HashSet<u8> = HashSet::new();
        let mut pcie_cap: Option<u8> = None;
        while cap_ptr != 0 && !visited.contains(&cap_ptr) && visited.len() < 48 {
            visited.insert(cap_ptr);
            fh.seek(SeekFrom::Start(cap_ptr as u64)).map_err(|_| ())?;
            let mut hdr = [0u8; 2];
            if fh.read_exact(&mut hdr).is_err() {
                break;
            }
            if hdr[0] == 0x10 {
                pcie_cap = Some(cap_ptr);
                break;
            }
            cap_ptr = hdr[1] & 0xFC;
        }
        let pcie_cap = pcie_cap.ok_or(())?;
        let lnkctl_off = pcie_cap as u64 + 0x10;
        fh.seek(SeekFrom::Start(lnkctl_off)).map_err(|_| ())?;
        let mut raw_ctl = [0u8; 2];
        fh.read_exact(&mut raw_ctl).map_err(|_| ())?;
        let ctl = u16::from_le_bytes(raw_ctl) | 0x0020;
        fh.seek(SeekFrom::Start(lnkctl_off)).map_err(|_| ())?;
        fh.write_all(&ctl.to_le_bytes()).map_err(|_| ())?;
        Ok(())
    })();
    if res.is_err() {
        return None;
    }

    let max_w = read_int_sysfs(&format!("{}/max_link_width", bdir));
    let deadline = Instant::now() + Duration::from_secs_f64(wait_sec.max(0.2));
    while Instant::now() < deadline {
        let cur_w = read_int_sysfs(&format!("{}/current_link_width", bdir));
        if let (Some(cur), Some(max)) = (cur_w, max_w) {
            if cur >= max {
                return Some(cur);
            }
        }
        sleep_secs(0.1);
    }
    read_int_sysfs(&format!("{}/current_link_width", bdir))
}

fn probe_pci_devices(bdfs: &[String]) {
    if !Path::new(PCI_DRIVERS_PROBE).exists() {
        return;
    }
    for bdf in bdfs {
        if !is_valid_bdf(bdf) {
            continue;
        }
        let dev_dir = format!("{}/{}", PCI_DEVICES, bdf);
        if !Path::new(&dev_dir).exists() || Path::new(&format!("{}/driver", dev_dir)).exists() {
            continue;
        }
        let _ = write_value(PCI_DRIVERS_PROBE, bdf);
    }
}

fn bridge_exclusively_hosts_unbound_dgpu(bridge_bdf: &str, gpu_bdf: &str) -> bool {
    if !is_valid_bdf(bridge_bdf) || !is_valid_bdf(gpu_bdf) {
        return false;
    }
    if Path::new(&format!("{}/{}/driver", PCI_DEVICES, gpu_bdf)).exists() {
        return false;
    }

    let bridge_path = format!("{}/{}", PCI_DEVICES, bridge_bdf);
    let bklass = read_text(&format!("{}/class", bridge_path))
        .unwrap_or_default()
        .to_lowercase();
    if !bklass.is_empty() && !bklass.starts_with("0x0604") {
        return false;
    }

    let bdir_real = real_path(&bridge_path);
    let children: Vec<String> = match fs::read_dir(&bdir_real) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => return false,
    };

    let gpu_slot_prefix = &gpu_bdf[..gpu_bdf.len() - 1];
    for child in children {
        let child_path = format!("{}/{}", bdir_real, child);
        if !Path::new(&child_path).is_dir() || !is_valid_bdf(&child) {
            continue;
        }
        if Path::new(&format!("{}/driver", child_path)).exists() {
            return false;
        }
        if &child[..child.len() - 1] != gpu_slot_prefix {
            return false;
        }
        let cklass = read_text(&format!("{}/class", child_path))
            .unwrap_or_default()
            .to_lowercase();
        if !cklass.is_empty()
            && !(cklass.starts_with("0x03") || cklass.starts_with("0x0403"))
        {
            return false;
        }
    }
    true
}

fn ensure_full_pcie_link_width(
    bridge_bdf: Option<&str>,
    gpu_bdf: &str,
    allow_sbr: bool,
) -> (Option<i64>, Option<i64>) {
    let target_bdf = match bridge_bdf {
        Some(b) if is_valid_bdf(b) => b,
        _ => gpu_bdf,
    };
    let tdir = format!("{}/{}", PCI_DEVICES, target_bdf);
    let mut cur_w = read_int_sysfs(&format!("{}/current_link_width", tdir));
    let max_w = read_int_sysfs(&format!("{}/max_link_width", tdir));

    if let (Some(bridge), Some(cur), Some(max)) = (bridge_bdf, cur_w, max_w) {
        if is_valid_bdf(bridge) && cur > 0 && cur < max {
            let sbr_safe = bridge_exclusively_hosts_unbound_dgpu(bridge, gpu_bdf);
            let sbr_path = format!("{}/{}/reset_subordinate", PCI_DEVICES, bridge);
            if allow_sbr
                && sbr_safe
                && Path::new(&sbr_path).exists()
                && write_value(&sbr_path, "1").is_ok()
            {
                let deadline = Instant::now() + Duration::from_secs_f64(2.0);
                while Instant::now() < deadline {
                    if let Some(new_w) = read_int_sysfs(&format!("{}/current_link_width", tdir)) {
                        cur_w = Some(new_w);
                        if new_w >= max {
                            break;
                        }
                    }
                    sleep_secs(0.1);
                }
            }
            if cur_w.unwrap_or(0) < max {
                if let Some(retr) = pcie_retrain_link(bridge, 1.5) {
                    cur_w = Some(retr);
                }
            }
        }
    }
    (cur_w, max_w)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn cmd_version() -> i32 {
    emit(
        &jobj(vec![
            ("ok", jbool(true)),
            ("helper_version", Json::Num(HELPER_VERSION)),
            ("backend", jstr(eval_backend())),
        ]),
        0,
    )
}

fn cmd_status(acpi_path: &str, sta_method: &str) -> i32 {
    if !is_valid_acpi_path(acpi_path) || !STA_METHODS.contains(&sta_method) {
        return gigamate_common::usage_error("invalid ACPI path or status method");
    }
    let full = format!("{}.{}", acpi_path, sta_method);
    let (ok, raw, backend, error) = eval_acpi_method(&full);
    emit(
        &jobj(vec![
            ("ok", jbool(ok)),
            ("method", jstr(full)),
            ("result", joptstr(raw)),
            ("backend", jstr(backend)),
            ("error", joptstr(error)),
        ]),
        0,
    )
}

fn cmd_probe(paths: &[String]) -> i32 {
    let mut results = Vec::new();
    let mut backend = eval_backend();
    for path in paths {
        if !is_valid_acpi_path(path) {
            results.push(jobj(vec![
                ("path", jstr(path.clone())),
                ("ok", jbool(false)),
                ("error", jstr("invalid path")),
            ]));
            continue;
        }
        let mut pairs: Vec<(&str, Json)> = vec![("path", jstr(path.clone()))];
        for method in STA_METHODS {
            let (ok, raw, b, error) = eval_acpi_method(&format!("{}.{}", path, method));
            if b != "none" {
                backend = b;
            }
            pairs.push((
                method,
                jobj(vec![
                    ("ok", jbool(ok)),
                    ("result", joptstr(raw)),
                    ("error", joptstr(error)),
                ]),
            ));
        }
        results.push(jobj(pairs));
    }
    emit(
        &jobj(vec![
            ("ok", jbool(backend != "none")),
            ("backend", jstr(backend)),
            ("candidates", Json::Arr(results)),
        ]),
        0,
    )
}

fn cmd_prepare_off(bdf: &str, allow_active: bool) -> i32 {
    let vendor = match check_off_preconditions(bdf, allow_active, true) {
        Ok(v) => v,
        Err(err) => return emit(&err.payload, 0),
    };

    let mut stopped_pd = false;
    if vendor == "nvidia" {
        let (ok_pd, stopped, pd_err) = wake_and_stop_powerd(bdf);
        if !ok_pd {
            return emit(
                &pd_err.unwrap_or_else(|| {
                    jobj(vec![
                        ("ok", jbool(false)),
                        ("error", jstr("failed to prepare nvidia-powerd")),
                    ])
                }),
                0,
            );
        }
        stopped_pd = stopped;
        // nvidia-powerd is stopped and holders drained: hand runtime PM
        // control back immediately so the GPU re-enters D3cold now instead
        // of staying pinned in D0 until gate-off runs.
        restore_gpu_control_auto(Some(bdf));
        restore_audio_sibling_control_auto(bdf);
    }

    emit(
        &jobj(vec![
            ("ok", jbool(true)),
            ("prepared", jbool(true)),
            ("bdf", jstr(bdf)),
            ("vendor", jstr(vendor)),
            ("stopped_nvidia_powerd", jbool(stopped_pd)),
        ]),
        0,
    )
}

// The argument list mirrors the gate-off CLI/flags one-to-one.
#[allow(clippy::too_many_arguments)]
fn cmd_gate_off(
    bdf: &str,
    path: &str,
    method: &str,
    audio_arg: Option<&str>,
    bridge_arg: Option<&str>,
    sta_arg: Option<&str>,
    on_arg: Option<&str>,
    quirk_args: &[String],
    allow_active: bool,
    stopped_nvidia_powerd: bool,
) -> i32 {
    if !is_valid_acpi_path(path) {
        return gigamate_common::usage_error(&invalid_acpi_path_msg(path));
    }
    if !OFF_METHODS.contains(&method) {
        return gigamate_common::usage_error(&invalid_off_method_msg(method));
    }
    let sta_method = sta_arg
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if method == "_PS3" {
                "_PSC".to_string()
            } else {
                "_STA".to_string()
            }
        });
    let on_method = on_arg
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if method == "_PS3" {
                "_PS0".to_string()
            } else {
                "_ON".to_string()
            }
        });
    if !STA_METHODS.contains(&sta_method.as_str()) || !ON_METHODS.contains(&on_method.as_str()) {
        return gigamate_common::usage_error("invalid sta/on method");
    }
    let quirks: Vec<String> = quirk_args
        .iter()
        .filter(|q| KNOWN_QUIRKS.contains(&q.as_str()))
        .cloned()
        .collect();

    let mut stopped_powerd = stopped_nvidia_powerd;
    let vendor = match check_off_preconditions(bdf, allow_active, !stopped_powerd) {
        Ok(v) => v,
        Err(err) => {
            if err.reason != "wedged" && err.reason != "not_present" {
                restore_after_abort(Some(bdf), stopped_powerd);
            }
            return emit(&err.payload, 0);
        }
    };

    let audio_bdf = verify_audio_sibling(bdf, audio_arg);
    let bridge_bdf = verify_bridge_bdf(bdf, bridge_arg);

    let mut audio_holders = audio_card_holders(audio_bdf.as_deref());
    // Takes the holders by value at call time so the list can be re-scanned
    // after the wake/hand-off without a borrow conflict.
    let audio_holder_error = |holders: &[String]| {
        jobj(vec![
            ("ok", jbool(false)),
            ("reason", jstr("audio_card_busy")),
            ("audio_holders", jstrs(holders)),
            (
                "error",
                jstr(format!(
                    "audio_card_busy: dGPU HDMI audio ({}) is held by {}; release it before \
                     removing PCI device to avoid kernel hang.",
                    audio_bdf.clone().unwrap_or_default(),
                    holders.join(", ")
                )),
            ),
        ])
    };
    if !audio_holders.is_empty() {
        restore_after_abort(Some(bdf), stopped_powerd);
        return emit(&audio_holder_error(&audio_holders), 0);
    }

    if vendor == "nvidia" && service_active("nvidia-powerd.service") {
        let (ok_pd, did_stop, pd_err) = wake_and_stop_powerd(bdf);
        if !ok_pd {
            return emit(
                &pd_err.unwrap_or_else(|| {
                    jobj(vec![
                        ("ok", jbool(false)),
                        ("error", jstr("failed to stop nvidia-powerd")),
                    ])
                }),
                0,
            );
        }
        stopped_powerd = stopped_powerd || did_stop;
    }

    let off_before_remove = quirks.iter().any(|q| q == "off_before_remove");
    let runtime_status_path = format!("{}/{}/power/runtime_status", PCI_DEVICES, bdf);

    if vendor == "nvidia" {
        // Wait for runtime PM to suspend the dGPU before either ACPI _OFF or
        // PCI remove. Removing an active (D0) Blackwell/open-kernel GPU can
        // wedge nvidia-modeset in an uninterruptible teardown loop.
        restore_gpu_control_auto(Some(bdf));
        let deadline_pd = Instant::now() + Duration::from_secs_f64(30.0);
        while Instant::now() < deadline_pd {
            let rem = wake_holders(false);
            let rs_now = read_text(&runtime_status_path);
            if rem.is_empty() && rs_now.as_deref() == Some("suspended") {
                break;
            }
            if !all_managed(&rem) {
                break;
            }
            sleep_secs(0.2);
        }

        let rem_holders = wake_holders(false);
        let rstatus_now = read_text(&runtime_status_path);
        if !rem_holders.is_empty() || rstatus_now.as_deref() != Some("suspended") {
            if stopped_powerd && rem_holders.is_empty() && rstatus_now.as_deref() == Some("active")
            {
                return emit(
                    &jobj(vec![
                        ("ok", jbool(false)),
                        ("reason", jstr("wedged")),
                        ("reboot_recommended", jbool(true)),
                        ("runtime_status", joptstr(rstatus_now)),
                        ("holders", jstrs(&rem_holders)),
                        (
                            "error",
                            jstr(
                                "GPU did not go back to sleep after nvidia-powerd exited \
                                 (driver wedged, reset required). No power changes were made. \
                                 Reboot the laptop to recover the dGPU.",
                            ),
                        ),
                    ]),
                    0,
                );
            }
            restore_after_abort(Some(bdf), stopped_powerd);
            let holder_str = if rem_holders.is_empty() {
                String::new()
            } else {
                format!(" (held by: {})", rem_holders.join(", "))
            };
            let rs_display = rstatus_now.clone().unwrap_or_else(|| "active".into());
            return emit(
                &jobj(vec![
                    ("ok", jbool(false)),
                    ("reason", jstr("gpu_active")),
                    ("runtime_status", joptstr(rstatus_now)),
                    ("holders", jstrs(&rem_holders)),
                    (
                        "error",
                        jstr(format!(
                            "dGPU is currently {}{}; cannot cut power until it suspends.",
                            rs_display, holder_str
                        )),
                    ),
                ]),
                0,
            );
        }
    }

    // Re-verify no process opened /dev/snd/controlC<N> during wake/hand-off.
    audio_holders = audio_card_holders(audio_bdf.as_deref());
    if !audio_holders.is_empty() {
        restore_after_abort(Some(bdf), stopped_powerd);
        return emit(&audio_holder_error(&audio_holders), 0);
    }

    let full_off = format!("{}.{}", path, method);
    let full_sta = format!("{}.{}", path, sta_method);
    let mut backend = eval_backend();

    if off_before_remove {
        let (ok_eval, _raw, b, eval_err) = eval_acpi_method(&full_off);
        backend = b;
        if !ok_eval {
            restore_after_abort(Some(bdf), stopped_powerd);
            return emit(
                &jobj(vec![
                    ("ok", jbool(false)),
                    ("backend", jstr(backend)),
                    ("error", joptstr(eval_err)),
                ]),
                0,
            );
        }
        let (mut ok_rem, mut rem_err) = pci_remove(audio_bdf.as_deref());
        if ok_rem {
            let (o, e) = pci_remove(Some(bdf));
            ok_rem = o;
            rem_err = e;
        }
        if !ok_rem {
            let _ = write_value(PCI_BUS_RESCAN, "1");
            restore_after_abort(Some(bdf), stopped_powerd);
            return emit(
                &jobj(vec![
                    ("ok", jbool(false)),
                    ("backend", jstr(backend)),
                    ("error", joptstr(rem_err)),
                ]),
                0,
            );
        }
        let (_ok_sta, sta_after, _b, _err) = eval_acpi_method(&full_sta);
        if sta_after.as_deref() == Some("0x1") || sta_after.as_deref() == Some("1") {
            eval_acpi_method(&full_off);
        }
    } else {
        let (mut ok_rem, mut rem_err) = pci_remove(audio_bdf.as_deref());
        if ok_rem {
            let (o, e) = pci_remove(Some(bdf));
            ok_rem = o;
            rem_err = e;
        }
        if !ok_rem {
            let _ = write_value(PCI_BUS_RESCAN, "1");
            restore_after_abort(Some(bdf), stopped_powerd);
            return emit(
                &jobj(vec![
                    ("ok", jbool(false)),
                    ("backend", jstr(backend)),
                    ("error", joptstr(rem_err)),
                ]),
                0,
            );
        }

        let deadline = Instant::now() + Duration::from_secs_f64(3.0);
        while Path::new(&format!("{}/{}", PCI_DEVICES, bdf)).exists()
            && Instant::now() < deadline
        {
            sleep_secs(0.05);
        }

        // Lock the empty PCIe root port to power/control=on before cutting the
        // rail. Leaving it on "auto" lets Linux PCI runtime PM bounce the bridge
        // between D3cold and D0 (whenever lspci/udev/apps scan PCI), calling
        // PG00._ON behind our back and silently re-powering the unbound dGPU.
        if let Some(bridge) = bridge_bdf.as_deref() {
            let bridge_ctrl = format!("{}/{}/power/control", PCI_DEVICES, bridge);
            if Path::new(&bridge_ctrl).exists() {
                let _ = write_value(&bridge_ctrl, "on");
            }
        }

        let (ok_eval, _raw, b, eval_err) = eval_acpi_method(&full_off);
        backend = b;
        if !ok_eval {
            let _ = write_value(PCI_BUS_RESCAN, "1");
            restore_after_abort(Some(bdf), stopped_powerd);
            return emit(
                &jobj(vec![
                    ("ok", jbool(false)),
                    ("backend", jstr(backend)),
                    ("error", joptstr(eval_err)),
                ]),
                0,
            );
        }
    }

    let (mut _ok, mut sta_after, _b, _err) = eval_acpi_method(&full_sta);
    if sta_indicates_on(&sta_method, sta_after.as_deref()) {
        // Retry _OFF once after a brief settle in case the EC/AML needed a moment
        // after PCI device removal before cutting the rail.
        sleep_secs(0.2);
        let _ = eval_acpi_method(&full_off);
        sleep_secs(0.2);
        let (ok2, sta2, _b2, _err2) = eval_acpi_method(&full_sta);
        _ok = ok2;
        sta_after = sta2;
    }
    if sta_indicates_on(&sta_method, sta_after.as_deref()) {
        let _ = write_value(PCI_BUS_RESCAN, "1");
        restore_after_abort(Some(bdf), stopped_powerd);
        return emit(
            &jobj(vec![
                ("ok", jbool(false)),
                ("gated", jbool(false)),
                ("reason", jstr("rail_still_on")),
                ("bdf", jstr(bdf)),
                ("vendor", jstr(vendor)),
                ("sta_after", joptstr(sta_after.clone())),
                ("backend", jstr(backend)),
                (
                    "error",
                    jstr(format!(
                        "ACPI {} did not cut the dGPU power rail ({} remained {}). \
                         Rescanned PCI so the dGPU is not left uninitialized and drawing power.",
                        full_off,
                        sta_method,
                        sta_after.unwrap_or_else(|| "on".into())
                    )),
                ),
            ]),
            0,
        );
    }

    let state = jobj(vec![
        ("gated", jbool(true)),
        ("bdf", jstr(bdf)),
        ("audio_bdf", joptstr(audio_bdf.clone())),
        ("bridge_bdf", joptstr(bridge_bdf.clone())),
        ("vendor", jstr(vendor.clone())),
        ("acpi_path", jstr(path)),
        ("method", jstr(method)),
        ("on_method", jstr(on_method)),
        ("sta_method", jstr(sta_method)),
        ("quirks", jstrs(&quirks)),
        ("stopped_nvidia_powerd", jbool(stopped_powerd)),
        ("sta_after", joptstr(sta_after.clone())),
        ("backend", jstr(backend)),
        ("ts", Json::Float(now_ts())),
    ]);
    write_state(&state);
    emit(
        &jobj(vec![
            ("ok", jbool(true)),
            ("gated", jbool(true)),
            ("bdf", jstr(bdf)),
            ("vendor", jstr(vendor)),
            ("sta_after", joptstr(sta_after)),
            ("backend", jstr(backend)),
        ]),
        0,
    )
}

fn cmd_reapply_off(path: &str, method: &str, sta_arg: Option<&str>) -> i32 {
    if !is_valid_acpi_path(path) {
        return gigamate_common::usage_error(&invalid_acpi_path_msg(path));
    }
    if !OFF_METHODS.contains(&method) {
        return gigamate_common::usage_error(&invalid_off_method_msg(method));
    }
    let sta_method = sta_arg
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if method == "_PS3" {
                "_PSC".to_string()
            } else {
                "_STA".to_string()
            }
        });
    if !STA_METHODS.contains(&sta_method.as_str()) {
        return gigamate_common::usage_error("invalid sta method");
    }

    let prev_state = read_state();
    if !state_truthy(&prev_state, "gated") {
        return emit(
            &jobj(vec![
                ("ok", jbool(true)),
                ("reapplied", jbool(false)),
                ("reason", jstr("not_gated")),
            ]),
            0,
        );
    }
    if let Some(bdf) = state_str(&prev_state, "bdf") {
        if Path::new(&format!("{}/{}", PCI_DEVICES, bdf)).exists() {
            return emit(
                &jobj(vec![
                    ("ok", jbool(false)),
                    ("reapplied", jbool(false)),
                    ("reason", jstr("pci_present")),
                    (
                        "error",
                        jstr(format!(
                            "dGPU {} is present on the PCI bus; refusing blind reapply-off.",
                            bdf
                        )),
                    ),
                ]),
                0,
            );
        }
    }

    // Keep the empty PCIe root port locked to power/control=on while gated so
    // Linux PCI runtime PM cannot bounce it D3cold -> D0 and call PG00._ON.
    if let Some(bridge) = state_str(&prev_state, "bridge_bdf") {
        if is_valid_bdf(&bridge) {
            let bridge_ctrl = format!("{}/{}/power/control", PCI_DEVICES, bridge);
            if Path::new(&bridge_ctrl).exists() {
                let _ = write_value(&bridge_ctrl, "on");
            }
        }
    }

    let full_sta = format!("{}.{}", path, sta_method);
    let full_off = format!("{}.{}", path, method);
    let (_ok_before, sta_before, backend, _err_before) = eval_acpi_method(&full_sta);
    if sta_indicates_off(&sta_method, sta_before.as_deref()) {
        return emit(
            &jobj(vec![
                ("ok", jbool(true)),
                ("reapplied", jbool(false)),
                ("sta_before", joptstr(sta_before.clone())),
                ("sta_after", joptstr(sta_before)),
                ("backend", jstr(backend)),
            ]),
            0,
        );
    }

    let (ok_eval, _raw, b2, eval_err) = eval_acpi_method(&full_off);
    if !ok_eval {
        return emit(
            &jobj(vec![
                ("ok", jbool(false)),
                ("reapplied", jbool(false)),
                ("sta_before", joptstr(sta_before)),
                ("backend", jstr(b2)),
                ("error", joptstr(eval_err)),
            ]),
            0,
        );
    }
    sleep_secs(0.2);
    let (_ok_after, sta_after, b3, _err_after) = eval_acpi_method(&full_sta);
    let still_on = sta_indicates_on(&sta_method, sta_after.as_deref());
    emit(
        &jobj(vec![
            ("ok", jbool(!still_on)),
            ("reapplied", jbool(true)),
            ("sta_before", joptstr(sta_before)),
            ("sta_after", joptstr(sta_after)),
            ("backend", jstr(b3)),
        ]),
        0,
    )
}

/// Full dGPU rail + driver restore for system reboot/shutdown.
///
/// Delegates to `cmd_gate_on` (without restarting `nvidia-powerd`) when
/// `/run/gigamate-dgpu-gate.json` has `gated: true`, so `PG00._ON`, PCI rescan,
/// and `nvidia` driver initialization complete before `reboot.target` proceeds.
fn cmd_restore_shutdown() -> i32 {
    let prev_state = read_state();
    if !state_truthy(&prev_state, "gated") {
        return emit(
            &jobj(vec![
                ("ok", jbool(true)),
                ("restored", jbool(false)),
                ("reason", jstr("not_gated")),
            ]),
            0,
        );
    }

    let path = match state_str(&prev_state, "acpi_path") {
        Some(p) if is_valid_acpi_path(&p) => p,
        _ => {
            return emit(
                &jobj(vec![
                    ("ok", jbool(false)),
                    ("restored", jbool(false)),
                    ("reason", jstr("missing_acpi_path")),
                ]),
                0,
            );
        }
    };
    let on_method = state_str(&prev_state, "on_method")
        .filter(|m| ON_METHODS.contains(&m.as_str()))
        .unwrap_or_else(|| {
            if state_str(&prev_state, "method").as_deref() == Some("_PS3") {
                "_PS0".to_string()
            } else {
                "_ON".to_string()
            }
        });
    let sta_method = state_str(&prev_state, "sta_method")
        .filter(|m| STA_METHODS.contains(&m.as_str()));
    let bridge_bdf = state_str(&prev_state, "bridge_bdf");

    cmd_gate_on(
        &path,
        &on_method,
        bridge_bdf.as_deref(),
        sta_method.as_deref(),
        false,
    )
}

fn cmd_gate_on(
    path: &str,
    method: &str,
    bridge_arg: Option<&str>,
    sta_arg: Option<&str>,
    restart_nvidia_powerd: bool,
) -> i32 {
    if !is_valid_acpi_path(path) {
        return gigamate_common::usage_error(&invalid_acpi_path_msg(path));
    }
    if !ON_METHODS.contains(&method) {
        return gigamate_common::usage_error(&invalid_on_method_msg(method));
    }
    let sta_method = sta_arg
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if method == "_PS0" {
                "_PSC".to_string()
            } else {
                "_STA".to_string()
            }
        });
    if !STA_METHODS.contains(&sta_method.as_str()) {
        return gigamate_common::usage_error("invalid sta method");
    }

    let prev_state = read_state();
    let bridge_bdf: Option<String> = bridge_arg
        .filter(|b| !b.is_empty())
        .map(|b| b.to_string())
        .or_else(|| state_str(&prev_state, "bridge_bdf"));
    let full_on = format!("{}.{}", path, method);

    let mut found_bdf: Option<String> = None;
    let mut found_vendor: Option<String> = None;
    let mut driver_name: Option<String> = None;
    let mut rescan_err: Option<String> = None;
    let mut link_width: Option<i64> = None;
    let mut max_link_width: Option<i64> = None;

    // Pause PCI driver autoprobe for the whole bring-up; always restored below.
    let mut autoprobe_prev: Option<String> = None;
    if Path::new(PCI_DRIVERS_AUTOPROBE).exists() {
        autoprobe_prev = read_text(PCI_DRIVERS_AUTOPROBE);
        if autoprobe_prev.as_deref() == Some("1") {
            let _ = write_value(PCI_DRIVERS_AUTOPROBE, "0");
        }
    }

    wake_bridge_to_d0(bridge_bdf.as_deref(), 2.0);

    let (ok_eval, _raw, backend, eval_err) = eval_acpi_method(&full_on);
    if ok_eval {
        sleep_secs(0.2);
    }

    if let Some(bridge) = bridge_bdf.as_deref() {
        if is_valid_bdf(bridge) {
            let bridge_rescan = format!("{}/{}/rescan", PCI_DEVICES, bridge);
            if Path::new(&bridge_rescan).exists() {
                let _ = write_value(&bridge_rescan, "1");
            }
        }
    }

    if let Err(err) = write_value(PCI_BUS_RESCAN, "1") {
        rescan_err = Some(py_os_error(&err, PCI_BUS_RESCAN));
    }

    // Wait for PCI enumeration (device present on bus, driver still unbound).
    let enum_deadline = Instant::now() + Duration::from_secs_f64(10.0);
    while Instant::now() < enum_deadline {
        let (bdf, vendor) = find_dgpu();
        if bdf.is_some() {
            found_bdf = bdf;
            found_vendor = vendor;
            break;
        }
        sleep_secs(0.2);
    }

    if let Some(bdf) = found_bdf.as_deref() {
        let (width, max_width) = ensure_full_pcie_link_width(bridge_bdf.as_deref(), bdf, true);
        link_width = width;
        max_link_width = max_width;
    }

    if autoprobe_prev.as_deref() == Some("1") && Path::new(PCI_DRIVERS_AUTOPROBE).exists() {
        let _ = write_value(PCI_DRIVERS_AUTOPROBE, "1");
    }

    let found_bdf = match found_bdf {
        Some(b) => b,
        None => {
            let msg = match eval_err.clone() {
                Some(e) => e,
                None => match rescan_err.clone() {
                    Some(r) => format!("PCI rescan failed ({})", r),
                    None => "dGPU did not re-enumerate after ACPI power-on and PCI rescan".into(),
                },
            };
            return emit(
                &jobj(vec![
                    ("ok", jbool(false)),
                    ("gated", jbool(true)),
                    ("reboot_recommended", jbool(true)),
                    ("backend", jstr(backend)),
                    (
                        "error",
                        jstr(format!(
                            "{}. Reboot your laptop to recover the discrete GPU cleanly.",
                            msg
                        )),
                    ),
                ]),
                0,
            );
        }
    };

    let audio_bdf = format!("{}1", &found_bdf[..found_bdf.len() - 1]);
    probe_pci_devices(&[found_bdf.clone(), audio_bdf.clone()]);

    let bind_deadline = Instant::now() + Duration::from_secs_f64(10.0);
    while Instant::now() < bind_deadline {
        let drv_link = format!("{}/{}/driver", PCI_DEVICES, found_bdf);
        if Path::new(&drv_link).exists() {
            driver_name = fs::canonicalize(&drv_link)
                .ok()
                .and_then(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                })
                .or_else(|| Some("bound".to_string()));
            break;
        }
        sleep_secs(0.25);
    }

    let tdir_bdf = match bridge_bdf.as_deref() {
        Some(b) if is_valid_bdf(b) => b,
        _ => found_bdf.as_str(),
    };
    let tdir = format!("{}/{}", PCI_DEVICES, tdir_bdf);
    if let Some(final_w) = read_int_sysfs(&format!("{}/current_link_width", tdir)) {
        link_width = Some(final_w);
    }

    let mut pm_targets = vec![found_bdf.clone(), audio_bdf.clone()];
    if let Some(b) = bridge_bdf.as_deref() {
        if is_valid_bdf(b) {
            pm_targets.push(b.to_string());
        }
    }
    for target_bdf in pm_targets {
        let ctrl = format!("{}/{}/power/control", PCI_DEVICES, target_bdf);
        if Path::new(&ctrl).exists() {
            let _ = write_value(&ctrl, "auto");
        }
    }

    let want_powerd =
        restart_nvidia_powerd || state_truthy(&prev_state, "stopped_nvidia_powerd");
    let mut powerd_active: Option<bool> = None;
    if found_vendor.as_deref() == Some("nvidia")
        && unit_exists("nvidia-powerd.service")
        && (want_powerd || service_enabled("nvidia-powerd.service"))
    {
        let dev_deadline = Instant::now() + Duration::from_secs_f64(3.0);
        while Instant::now() < dev_deadline {
            if Path::new("/dev/nvidia0").exists() || Path::new("/dev/nvidiactl").exists() {
                break;
            }
            sleep_secs(0.1);
        }
        start_service("nvidia-powerd.service");
        sleep_secs(0.4);
        powerd_active = Some(service_active("nvidia-powerd.service"));
        if powerd_active == Some(false) {
            sleep_secs(1.0);
            start_service("nvidia-powerd.service");
            sleep_secs(0.4);
            powerd_active = Some(service_active("nvidia-powerd.service"));
        }
    }

    if let Some(bridge) = bridge_bdf.as_deref() {
        let bridge_ctrl = format!("{}/{}/power/control", PCI_DEVICES, bridge);
        if Path::new(&bridge_ctrl).exists() {
            let _ = write_value(&bridge_ctrl, "auto");
        }
    }

    let rstatus = read_text(&format!("{}/{}/power/runtime_status", PCI_DEVICES, found_bdf));
    let pstate = read_text(&format!("{}/{}/power_state", PCI_DEVICES, found_bdf));
    let (_ok_sta, sta_after, _b, _err) = eval_acpi_method(&format!("{}.{}", path, sta_method));

    write_state(&jobj(vec![
        ("gated", jbool(false)),
        ("bdf", jstr(found_bdf.clone())),
        ("bridge_bdf", joptstr(bridge_bdf.clone())),
        ("vendor", joptstr(found_vendor.clone())),
        ("acpi_path", jstr(path)),
        ("sta_after", joptstr(sta_after.clone())),
        ("backend", jstr(backend)),
        ("ts", Json::Float(now_ts())),
    ]));

    let mut out = vec![
        ("ok", jbool(true)),
        ("gated", jbool(false)),
        ("bdf", jstr(found_bdf)),
        ("vendor", joptstr(found_vendor)),
        ("driver", joptstr(driver_name)),
        ("runtime_status", joptstr(rstatus)),
        ("power_state", joptstr(pstate)),
        ("sta_after", joptstr(sta_after)),
        (
            "nvidia_powerd_active",
            match powerd_active {
                Some(b) => jbool(b),
                None => Json::Null,
            },
        ),
        (
            "link_width",
            match link_width {
                Some(w) => Json::Num(w),
                None => Json::Null,
            },
        ),
        (
            "max_link_width",
            match max_link_width {
                Some(w) => Json::Num(w),
                None => Json::Null,
            },
        ),
        ("backend", jstr(backend)),
    ];
    if !ok_eval {
        if let Some(err) = eval_err {
            out.push(("acpi_warning", jstr(err)));
        }
    }
    emit(&jobj(out), 0)
}

// ---------------------------------------------------------------------------
// argv parsing (mirrors the Python argparse surface)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Cmd {
    Version,
    Status {
        path: String,
        sta_method: String,
    },
    Probe {
        paths: Vec<String>,
    },
    PrepareOff {
        bdf: String,
        allow_active: bool,
    },
    GateOff {
        bdf: String,
        path: String,
        method: String,
        audio_bdf: Option<String>,
        bridge_bdf: Option<String>,
        sta_method: Option<String>,
        on_method: Option<String>,
        quirks: Vec<String>,
        allow_active: bool,
        stopped_nvidia_powerd: bool,
    },
    GateOn {
        path: String,
        method: String,
        bridge_bdf: Option<String>,
        sta_method: Option<String>,
        restart_nvidia_powerd: bool,
    },
    ReapplyOff {
        path: String,
        method: String,
        sta_method: Option<String>,
    },
    RestoreShutdown,
}

struct ParsedArgs {
    values: Vec<(String, String)>,
    flags: HashSet<String>,
}

impl ParsedArgs {
    fn value(&self, name: &str) -> Option<String> {
        self.values
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.values
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .collect()
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    fn required(&self, name: &str) -> Result<String, String> {
        self.value(name).ok_or_else(|| {
            format!("the following arguments are required: --{}", name)
        })
    }
}

fn parse_options(
    args: &[String],
    value_opts: &[&str],
    flag_opts: &[&str],
) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs {
        values: Vec::new(),
        flags: HashSet::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some((name, value)) = arg.split_once('=') {
            if value_opts.contains(&name) {
                parsed
                    .values
                    .push((name.trim_start_matches("--").to_string(), value.to_string()));
                i += 1;
                continue;
            }
            if name.starts_with("--") {
                return Err(format!("unrecognized arguments: {}", arg));
            }
        }
        if value_opts.contains(&arg) {
            if i + 1 >= args.len() {
                return Err(format!("argument {}: expected one argument", arg));
            }
            parsed.values.push((
                arg.trim_start_matches("--").to_string(),
                args[i + 1].clone(),
            ));
            i += 2;
            continue;
        }
        if flag_opts.contains(&arg) {
            parsed
                .flags
                .insert(arg.trim_start_matches("--").to_string());
            i += 1;
            continue;
        }
        return Err(format!("unrecognized arguments: {}", arg));
    }
    Ok(parsed)
}

fn parse_cli(argv: &[String]) -> Result<Cmd, String> {
    if argv.is_empty() {
        return Err("missing command".to_string());
    }
    let cmd = argv[0].as_str();
    let rest = &argv[1..];
    match cmd {
        "version" => {
            if !rest.is_empty() {
                return Err(format!("unrecognized arguments: {}", rest.join(" ")));
            }
            Ok(Cmd::Version)
        }
        "status" => {
            let parsed = parse_options(rest, &["--path", "--sta-method"], &[])?;
            let path = parsed.required("path")?;
            let sta_method = parsed.value("sta-method").unwrap_or_else(|| "_STA".into());
            Ok(Cmd::Status { path, sta_method })
        }
        "probe" => {
            let parsed = parse_options(rest, &["--path"], &[])?;
            let paths = parsed.all("path");
            if paths.is_empty() {
                return Err("the following arguments are required: --path".to_string());
            }
            Ok(Cmd::Probe { paths })
        }
        "prepare-off" => {
            let parsed = parse_options(rest, &["--bdf"], &["--allow-active"])?;
            let bdf = parsed.required("bdf")?;
            Ok(Cmd::PrepareOff {
                bdf,
                allow_active: parsed.flag("allow-active"),
            })
        }
        "gate-off" => {
            let parsed = parse_options(
                rest,
                &[
                    "--bdf",
                    "--path",
                    "--method",
                    "--audio-bdf",
                    "--bridge-bdf",
                    "--sta-method",
                    "--on-method",
                    "--quirk",
                ],
                &["--allow-active", "--stopped-nvidia-powerd"],
            )?;
            let bdf = parsed.required("bdf")?;
            let path = parsed.required("path")?;
            let method = parsed.required("method")?;
            Ok(Cmd::GateOff {
                bdf,
                path,
                method,
                audio_bdf: parsed.value("audio-bdf"),
                bridge_bdf: parsed.value("bridge-bdf"),
                sta_method: parsed.value("sta-method"),
                on_method: parsed.value("on-method"),
                quirks: parsed.all("quirk"),
                allow_active: parsed.flag("allow-active"),
                stopped_nvidia_powerd: parsed.flag("stopped-nvidia-powerd"),
            })
        }
        "gate-on" => {
            let parsed = parse_options(
                rest,
                &["--path", "--method", "--bridge-bdf", "--sta-method"],
                &["--restart-nvidia-powerd"],
            )?;
            let path = parsed.required("path")?;
            let method = parsed.required("method")?;
            Ok(Cmd::GateOn {
                path,
                method,
                bridge_bdf: parsed.value("bridge-bdf"),
                sta_method: parsed.value("sta-method"),
                restart_nvidia_powerd: parsed.flag("restart-nvidia-powerd"),
            })
        }
        "reapply-off" => {
            let parsed = parse_options(rest, &["--path", "--method", "--sta-method"], &[])?;
            let path = parsed.required("path")?;
            let method = parsed.required("method")?;
            Ok(Cmd::ReapplyOff {
                path,
                method,
                sta_method: parsed.value("sta-method"),
            })
        }
        "restore-shutdown" => {
            if !rest.is_empty() {
                return Err(format!("unexpected argument: {}", rest[0]));
            }
            Ok(Cmd::RestoreShutdown)
        }
        other => Err(format!("unknown command: {}", other)),
    }
}

// ---------------------------------------------------------------------------
// JSON parsing (state file only)
// ---------------------------------------------------------------------------

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

fn parse_json(text: &str) -> Option<JVal> {
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let value = parser.value()?;
    parser.ws();
    if parser.pos == parser.bytes.len() {
        Some(value)
    } else {
        None
    }
}

impl<'a> JsonParser<'a> {
    fn ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        self.ws();
        if self.peek()? == byte {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    fn value(&mut self) -> Option<JVal> {
        self.ws();
        match self.peek()? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string().map(JVal::Str),
            b't' => {
                self.literal(b"true")?;
                Some(JVal::Bool(true))
            }
            b'f' => {
                self.literal(b"false")?;
                Some(JVal::Bool(false))
            }
            b'n' => {
                self.literal(b"null")?;
                Some(JVal::Null)
            }
            _ => self.number(),
        }
    }

    fn literal(&mut self, word: &[u8]) -> Option<()> {
        if self.bytes[self.pos..].starts_with(word) {
            self.pos += word.len();
            Some(())
        } else {
            None
        }
    }

    fn object(&mut self) -> Option<JVal> {
        self.eat(b'{')?;
        let mut pairs = Vec::new();
        self.ws();
        if self.peek()? == b'}' {
            self.pos += 1;
            return Some(JVal::Obj(pairs));
        }
        loop {
            self.ws();
            let key = self.string()?;
            self.eat(b':')?;
            let value = self.value()?;
            pairs.push((key, value));
            self.ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b'}' => {
                    self.pos += 1;
                    return Some(JVal::Obj(pairs));
                }
                _ => return None,
            }
        }
    }

    fn array(&mut self) -> Option<JVal> {
        self.eat(b'[')?;
        let mut items = Vec::new();
        self.ws();
        if self.peek()? == b']' {
            self.pos += 1;
            return Some(JVal::Arr(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b']' => {
                    self.pos += 1;
                    return Some(JVal::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn string(&mut self) -> Option<String> {
        self.eat(b'"')?;
        let mut out = String::new();
        loop {
            let byte = self.peek()?;
            self.pos += 1;
            match byte {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = self.peek()?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.hex4()?;
                            if (0xD800..0xDC00).contains(&code) {
                                if self.peek()? == b'\\' {
                                    self.pos += 1;
                                    if self.peek()? == b'u' {
                                        self.pos += 1;
                                        let low = self.hex4()?;
                                        if (0xDC00..0xE000).contains(&low) {
                                            let combined =
                                                0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                            if let Some(c) = char::from_u32(combined) {
                                                out.push(c);
                                            }
                                        }
                                    }
                                }
                            } else if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                        _ => return None,
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    let len = utf8_len(byte);
                    let end = start + len;
                    if end > self.bytes.len() {
                        return None;
                    }
                    out.push_str(&String::from_utf8_lossy(&self.bytes[start..end]));
                    self.pos = end;
                }
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        if self.pos + 4 > self.bytes.len() {
            return None;
        }
        let text = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).ok()?;
        let value = u32::from_str_radix(text, 16).ok()?;
        self.pos += 4;
        Some(value)
    }

    fn number(&mut self) -> Option<JVal> {
        self.ws();
        let start = self.pos;
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.pos += 1;
        }
        if start == self.pos {
            return None;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        text.parse::<f64>().ok().map(JVal::Num)
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else if first >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn run(argv: Vec<String>) -> i32 {
    let cmd = match parse_cli(&argv) {
        Ok(c) => c,
        Err(msg) => return gigamate_common::usage_error(&msg),
    };

    if matches!(cmd, Cmd::Version) {
        return cmd_version();
    }

    let is_readonly = matches!(cmd, Cmd::Status { .. } | Cmd::Probe { .. });
    let (lock, busy) = acquire_lock(if is_readonly { 2.0 } else { 30.0 });
    if busy {
        return emit(
            &jobj(vec![
                ("ok", jbool(false)),
                ("busy", jbool(true)),
                (
                    "error",
                    jstr("Another dGPU power transition is in progress."),
                ),
            ]),
            0,
        );
    }

    let code = match cmd {
        Cmd::Version => cmd_version(),
        Cmd::Status { path, sta_method } => cmd_status(&path, &sta_method),
        Cmd::Probe { paths } => cmd_probe(&paths),
        Cmd::PrepareOff { bdf, allow_active } => cmd_prepare_off(&bdf, allow_active),
        Cmd::GateOff {
            bdf,
            path,
            method,
            audio_bdf,
            bridge_bdf,
            sta_method,
            on_method,
            quirks,
            allow_active,
            stopped_nvidia_powerd,
        } => cmd_gate_off(
            &bdf,
            &path,
            &method,
            audio_bdf.as_deref(),
            bridge_bdf.as_deref(),
            sta_method.as_deref(),
            on_method.as_deref(),
            &quirks,
            allow_active,
            stopped_nvidia_powerd,
        ),
        Cmd::GateOn {
            path,
            method,
            bridge_bdf,
            sta_method,
            restart_nvidia_powerd,
        } => cmd_gate_on(
            &path,
            &method,
            bridge_bdf.as_deref(),
            sta_method.as_deref(),
            restart_nvidia_powerd,
        ),
        Cmd::ReapplyOff {
            path,
            method,
            sta_method,
        } => cmd_reapply_off(&path, &method, sta_method.as_deref()),
        Cmd::RestoreShutdown => cmd_restore_shutdown(),
    };

    release_lock(lock);
    code
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(argv));
}

// ---------------------------------------------------------------------------
// Tests: argument validation / usage JSON only (no root, no sysfs writes).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn bdf_validation() {
        assert!(is_valid_bdf("0000:01:00.0"));
        assert!(is_valid_bdf("ABCD:EF:12.7"));
        assert!(!is_valid_bdf("0000:01:00.8"));
        assert!(!is_valid_bdf("0000:1:00.0"));
        assert!(!is_valid_bdf("0000:01:00.0\n"));
        assert!(!is_valid_bdf(""));
        assert!(!is_valid_bdf("0000:0g:00.0"));
    }

    #[test]
    fn acpi_path_validation() {
        assert!(is_valid_acpi_path("\\_SB.PCI0.PG00"));
        assert!(is_valid_acpi_path("\\_SB_.PCI0.PG00"));
        assert!(is_valid_acpi_path("\\_SB.A"));
        assert!(!is_valid_acpi_path("_SB.PCI0"));
        assert!(!is_valid_acpi_path("\\_SB"));
        assert!(!is_valid_acpi_path("\\_SB."));
        assert!(!is_valid_acpi_path("\\_SB.PCI0-OFF"));
        assert!(!is_valid_acpi_path("\\_SB.PCI0\n"));
        assert!(!is_valid_acpi_path(&format!("\\_SB.{}", "A".repeat(101))));
    }

    #[test]
    fn py_repr_quotes() {
        assert_eq!(py_repr("abc"), "'abc'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a\\b"), "'a\\\\b'");
        assert_eq!(py_repr("a\nb"), "'a\\nb'");
    }

    #[test]
    fn parse_missing_command() {
        assert_eq!(parse_cli(&[]).unwrap_err(), "missing command");
    }

    #[test]
    fn parse_status_requires_path() {
        let err = parse_cli(&argv(&["status"])).err().unwrap();
        assert_eq!(err, "the following arguments are required: --path");
    }

    #[test]
    fn parse_status_defaults_and_equals_form() {
        match parse_cli(&argv(&["status", "--path=\\_SB.PCI0"])).unwrap() {
            Cmd::Status { path, sta_method } => {
                assert_eq!(path, "\\_SB.PCI0");
                assert_eq!(sta_method, "_STA");
            }
            _ => panic!("expected status"),
        }
        match parse_cli(&argv(&[
            "status",
            "--path",
            "\\_SB.PCI0",
            "--sta-method",
            "_PSC",
        ]))
        .unwrap()
        {
            Cmd::Status { sta_method, .. } => assert_eq!(sta_method, "_PSC"),
            _ => panic!("expected status"),
        }
    }

    #[test]
    fn parse_probe_repeatable() {
        match parse_cli(&argv(&["probe", "--path", "\\_SB.A", "--path", "\\_SB.B"])).unwrap() {
            Cmd::Probe { paths } => assert_eq!(paths, vec!["\\_SB.A", "\\_SB.B"]),
            _ => panic!("expected probe"),
        }
        assert_eq!(
            parse_cli(&argv(&["probe"])).unwrap_err(),
            "the following arguments are required: --path"
        );
    }

    #[test]
    fn parse_prepare_off() {
        match parse_cli(&argv(&[
            "prepare-off",
            "--bdf",
            "0000:01:00.0",
            "--allow-active",
        ]))
        .unwrap()
        {
            Cmd::PrepareOff { bdf, allow_active } => {
                assert_eq!(bdf, "0000:01:00.0");
                assert!(allow_active);
            }
            _ => panic!("expected prepare-off"),
        }
    }

    #[test]
    fn parse_gate_off_all_flags() {
        match parse_cli(&argv(&[
            "gate-off",
            "--bdf",
            "0000:01:00.0",
            "--path",
            "\\_SB.PCI0.PG00",
            "--method",
            "_OFF",
            "--audio-bdf",
            "0000:01:00.1",
            "--bridge-bdf",
            "0000:00:01.1",
            "--sta-method",
            "_PSC",
            "--on-method",
            "_PS0",
            "--quirk",
            "remove_before_off",
            "--quirk",
            "bogus",
            "--allow-active",
            "--stopped-nvidia-powerd",
        ]))
        .unwrap()
        {
            Cmd::GateOff {
                bdf,
                method,
                audio_bdf,
                bridge_bdf,
                sta_method,
                on_method,
                quirks,
                allow_active,
                stopped_nvidia_powerd,
                ..
            } => {
                assert_eq!(bdf, "0000:01:00.0");
                assert_eq!(method, "_OFF");
                assert_eq!(audio_bdf.as_deref(), Some("0000:01:00.1"));
                assert_eq!(bridge_bdf.as_deref(), Some("0000:00:01.1"));
                assert_eq!(sta_method.as_deref(), Some("_PSC"));
                assert_eq!(on_method.as_deref(), Some("_PS0"));
                assert_eq!(quirks, vec!["remove_before_off", "bogus"]);
                assert!(allow_active);
                assert!(stopped_nvidia_powerd);
            }
            _ => panic!("expected gate-off"),
        }
    }

    #[test]
    fn parse_gate_on_flags() {
        match parse_cli(&argv(&[
            "gate-on",
            "--path",
            "\\_SB.PCI0.PG00",
            "--method",
            "_ON",
            "--bridge-bdf",
            "0000:00:01.1",
            "--sta-method",
            "_STA",
            "--restart-nvidia-powerd",
        ]))
        .unwrap()
        {
            Cmd::GateOn {
                method,
                bridge_bdf,
                restart_nvidia_powerd,
                ..
            } => {
                assert_eq!(method, "_ON");
                assert_eq!(bridge_bdf.as_deref(), Some("0000:00:01.1"));
                assert!(restart_nvidia_powerd);
            }
            _ => panic!("expected gate-on"),
        }
    }

    #[test]
    fn parse_rejects_unknown_option_and_command() {
        assert_eq!(
            parse_cli(&argv(&["version", "--verbose"])).unwrap_err(),
            "unrecognized arguments: --verbose"
        );
        assert_eq!(
            parse_cli(&argv(&["bogus"])).unwrap_err(),
            "unknown command: bogus"
        );
        assert_eq!(
            parse_cli(&argv(&["prepare-off", "--bdf"])).unwrap_err(),
            "argument --bdf: expected one argument"
        );
    }

    #[test]
    fn usage_payload_is_sorted() {
        let payload = jobj(vec![
            ("ok", jbool(false)),
            ("error", jstr("missing command")),
        ]);
        assert_eq!(
            payload.render(),
            r#"{"error": "missing command", "ok": false}"#
        );
    }

    #[test]
    fn validation_error_messages() {
        assert_eq!(
            invalid_acpi_path_msg("_SB.X"),
            "invalid ACPI path: '_SB.X'"
        );
        assert_eq!(invalid_off_method_msg("_ON"), "invalid off method: '_ON'");
        assert_eq!(invalid_on_method_msg("_OFF"), "invalid on method: '_OFF'");
    }

    #[test]
    fn state_renderer_matches_json_dumps_indent() {
        let value = jobj(vec![
            ("bdf", jstr("0000:01:00.0")),
            ("quirks", jstrs(&["remove_before_off".to_string()])),
            ("audio_bdf", Json::Null),
        ]);
        assert_eq!(
            render_indent(&value),
            "{\n  \"audio_bdf\": null,\n  \"bdf\": \"0000:01:00.0\",\n  \"quirks\": [\n    \"remove_before_off\"\n  ]\n}"
        );
    }

    #[test]
    fn state_json_roundtrip() {
        let parsed = parse_json("{\"bridge_bdf\": \"0000:00:01.1\", \"stopped_nvidia_powerd\": true}")
            .unwrap();
        match parsed {
            JVal::Obj(pairs) => {
                assert_eq!(
                    state_str(&pairs, "bridge_bdf").as_deref(),
                    Some("0000:00:01.1")
                );
                assert!(state_truthy(&pairs, "stopped_nvidia_powerd"));
            }
            _ => panic!("expected object"),
        }
    }

    #[test]
    fn sta_helpers_handle_sta_and_psc() {
        assert!(sta_indicates_off("_STA", Some("0x0")));
        assert!(sta_indicates_off("_STA", Some("0")));
        assert!(!sta_indicates_on("_STA", Some("0x0")));
        assert!(sta_indicates_on("_STA", Some("0x1")));
        assert!(sta_indicates_on("_STA", Some("1")));
        assert!(!sta_indicates_off("_STA", Some("0x1")));

        assert!(sta_indicates_off("_PSC", Some("0x3")));
        assert!(sta_indicates_off("_PSC", Some("3")));
        assert!(sta_indicates_on("_PSC", Some("0x0")));
        assert!(!sta_indicates_on("_PSC", Some("0x3")));

        assert!(!sta_indicates_on("_STA", None));
        assert!(!sta_indicates_off("_STA", None));
    }

    #[test]
    fn parse_reapply_off_cli() {
        let argv: Vec<String> = vec![
            "reapply-off",
            "--path",
            "\\_SB_.PCI0.GPP9.PG00",
            "--method",
            "_OFF",
            "--sta-method",
            "_STA",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        match parse_cli(&argv).unwrap() {
            Cmd::ReapplyOff {
                path,
                method,
                sta_method,
            } => {
                assert_eq!(path, "\\_SB_.PCI0.GPP9.PG00");
                assert_eq!(method, "_OFF");
                assert_eq!(sta_method.as_deref(), Some("_STA"));
            }
            _ => panic!("expected ReapplyOff"),
        }
    }
}
