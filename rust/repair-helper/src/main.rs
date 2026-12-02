//! GigaMate privileged ACPI kernel-module repair helper.
//!
//! Rust port of `data/gigamate-repair`. Installed root-owned and invoked via
//! pkexec. Commands: `status` reports JSON, no argument repairs.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gigamate_common::read_trim;

const MODULE: &str = "gigamate_acpi";
const SRC_PREFIX: &str = "gigamate_acpi-";
const DKMS_TREE: &str = "/var/lib/dkms/gigamate_acpi";
const CMD_TIMEOUT: Duration = Duration::from_secs(600);

/// Minimal ordered JSON tree. `gigamate_common::Json::Obj` sorts keys, while
/// the Python helper emits `json.dumps(obj)` in insertion order; byte
/// compatibility therefore needs a renderer that preserves key order.
enum J {
    Str(String),
    Bool(bool),
    Null,
    Arr(Vec<J>),
    Obj(Vec<(&'static str, J)>),
}

impl J {
    fn render(&self) -> String {
        match self {
            J::Str(s) => format!("\"{}\"", py_escape(s)),
            J::Bool(b) => if *b { "true" } else { "false" }.into(),
            J::Null => "null".into(),
            J::Arr(items) => {
                let parts: Vec<String> = items.iter().map(J::render).collect();
                format!("[{}]", parts.join(", "))
            }
            J::Obj(pairs) => {
                let parts: Vec<String> = pairs
                    .iter()
                    .map(|(k, v)| format!("\"{}\": {}", k, v.render()))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }
}

/// `json.dumps` default (`ensure_ascii=True`) string escaping.
fn py_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c => {
                let n = c as u32;
                if !(0x20..=0x7e).contains(&n) {
                    if n <= 0xffff {
                        out.push_str(&format!("\\u{:04x}", n));
                    } else {
                        let v = n - 0x10000;
                        out.push_str(&format!(
                            "\\u{:04x}\\u{:04x}",
                            0xd800 + (v >> 10),
                            0xdc00 + (v & 0x3ff)
                        ));
                    }
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

fn opt_str(value: &Option<String>) -> J {
    match value {
        Some(s) => J::Str(s.clone()),
        None => J::Null,
    }
}

fn json_steps(steps: &[String]) -> J {
    J::Arr(steps.iter().map(|s| J::Str(s.clone())).collect())
}

fn json_status(
    src: &Option<String>,
    version: &Option<String>,
    kernel: &str,
    dkms_registered: bool,
    module_loaded: bool,
) -> J {
    J::Obj(vec![
        ("ok", J::Bool(true)),
        ("version", opt_str(version)),
        ("kernel", J::Str(kernel.into())),
        ("source", opt_str(src)),
        ("dkms_registered", J::Bool(dkms_registered)),
        ("module_loaded", J::Bool(module_loaded)),
    ])
}

fn json_failure(
    version: &Option<String>,
    kernel: &str,
    loaded: bool,
    steps: &[String],
    error: &str,
) -> J {
    J::Obj(vec![
        ("ok", J::Bool(false)),
        ("version", opt_str(version)),
        ("kernel", J::Str(kernel.into())),
        ("module_loaded", J::Bool(loaded)),
        ("steps", json_steps(steps)),
        ("error", J::Str(error.into())),
    ])
}

fn json_success(version: &Option<String>, kernel: &str, loaded: bool, steps: &[String]) -> J {
    J::Obj(vec![
        ("ok", J::Bool(true)),
        ("version", opt_str(version)),
        ("kernel", J::Str(kernel.into())),
        ("module_loaded", J::Bool(loaded)),
        ("steps", json_steps(steps)),
        ("error", J::Null),
    ])
}

fn emit_json(value: &J, code: i32) -> i32 {
    println!("{}", value.render());
    code
}

/// Run argv capturing output; return (returncode, stdout, stderr). Never panics.
fn run_cmd(argv: &[&str]) -> (i32, String, String) {
    run_cmd_env(argv, None)
}

fn run_cmd_env(argv: &[&str], extra: Option<&[(&str, &str)]>) -> (i32, String, String) {
    if argv.is_empty() {
        return (-1, String::new(), "empty command".into());
    }
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(vars) = extra {
        for (k, v) in vars {
            cmd.env(k, v);
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (-1, String::new(), e.to_string()),
    };
    let mut out = child.stdout.take().expect("stdout piped");
    let mut err = child.stderr.take().expect("stderr piped");
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err.read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= CMD_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out_bytes = out_thread.join().unwrap_or_default();
    let err_bytes = err_thread.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&out_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&err_bytes).into_owned();
    match status {
        Some(st) => {
            let code = st.code().unwrap_or_else(|| -st.signal().unwrap_or(0));
            (code, stdout, stderr)
        }
        None => (
            -1,
            String::new(),
            format!("Command {:?} timed out after 600 seconds", argv),
        ),
    }
}

/// `(err or out).strip()`.
fn err_or_out(err: &str, out: &str) -> String {
    let chosen = if err.is_empty() { out } else { err };
    chosen.trim().to_string()
}

fn detail_or(fallback: String, detail: String) -> String {
    if detail.is_empty() {
        fallback
    } else {
        detail
    }
}

fn is_dir(path: &str) -> bool {
    Path::new(path).is_dir()
}

fn module_loaded() -> bool {
    is_dir("/sys/devices/platform/gigamate_acpi")
}

fn kernel_release() -> String {
    if let Some(release) = read_trim("/proc/sys/kernel/osrelease") {
        if !release.is_empty() {
            return release;
        }
    }
    let (code, out, _) = run_cmd(&["uname", "-r"]);
    if code == 0 {
        out.trim().to_string()
    } else {
        String::new()
    }
}

/// Parsed `^(\d+)\.(\d+)\.(\d+)(?:[-.].*)?$`, `(0, 0, 0)` when unmatched.
fn version_key(version: &str) -> (u64, u64, u64) {
    let mut rest = version;
    let mut parts = [0u64; 3];
    for (i, part) in parts.iter_mut().enumerate() {
        let digit_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digit_end == 0 {
            return (0, 0, 0);
        }
        *part = rest[..digit_end].parse().unwrap_or(0);
        rest = &rest[digit_end..];
        if i < 2 {
            if !rest.starts_with('.') {
                return (0, 0, 0);
            }
            rest = &rest[1..];
        }
    }
    if rest.is_empty() || rest.starts_with('-') || rest.starts_with('.') {
        (parts[0], parts[1], parts[2])
    } else {
        (0, 0, 0)
    }
}

fn find_source(usr_src: &str) -> (Option<String>, Option<String>) {
    let mut entries: Vec<OsString> = match std::fs::read_dir(usr_src) {
        Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect(),
        Err(_) => Vec::new(),
    };
    entries.sort();

    let mut best: Option<(String, (u64, u64, u64))> = None;
    for entry in entries {
        let name = entry.to_string_lossy().into_owned();
        if !name.starts_with(SRC_PREFIX) {
            continue;
        }
        let cand = Path::new(usr_src).join(&name);
        if !cand.is_dir() || !cand.join("Makefile").exists() {
            continue;
        }
        let key = version_key(&name[SRC_PREFIX.len()..]);
        if best.as_ref().is_none_or(|(_, best_key)| key > *best_key) {
            best = Some((name, key));
        }
    }
    let (name, _) = match best {
        Some(found) => found,
        None => return (None, None),
    };
    let src = Path::new(usr_src).join(&name);
    let mut version = name[SRC_PREFIX.len()..].to_string();

    // Prefer the version declared in dkms.conf over the dir name (they can drift).
    if let Ok(bytes) = std::fs::read(src.join("dkms.conf")) {
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("PACKAGE_VERSION=") {
                let v = v.trim().trim_matches('"');
                if !v.is_empty() {
                    version = v.to_string();
                }
                break;
            }
        }
    }
    (Some(src.to_string_lossy().into_owned()), Some(version))
}

fn dkms_status_lines() -> Vec<String> {
    let (code, out, _) = run_cmd(&["dkms", "status"]);
    if code != 0 {
        return Vec::new();
    }
    out.lines()
        .map(str::trim)
        .filter(|ln| !ln.is_empty())
        .map(str::to_string)
        .collect()
}

fn dkms_registered(version: &str) -> bool {
    let token = format!("{}/{}", MODULE, version);
    dkms_status_lines().iter().any(|ln| ln.starts_with(&token))
}

fn dkms_available() -> bool {
    run_cmd(&["dkms", "--version"]).0 == 0
}

fn dkms_install(version: &str, kernel: &str) -> (bool, String) {
    let base = [
        "dkms",
        "install",
        "-m",
        MODULE,
        "-v",
        version,
        "-k",
        kernel,
        "--force",
    ];
    let (code, _, _) = run_cmd(&base);
    if code == 0 {
        return (true, String::new());
    }
    // CachyOS/zen kernels are often clang-built; retry with CC=clang LLVM=1.
    let (code, out, err) = run_cmd_env(&base, Some(&[("CC", "clang"), ("LLVM", "1")]));
    if code == 0 {
        return (true, String::new());
    }
    (
        false,
        detail_or(
            format!("dkms install failed (exit {})", code),
            err_or_out(&err, &out),
        ),
    )
}

fn dkms_add(version: &str) -> (bool, String) {
    let (code, out, err) = run_cmd(&["dkms", "add", "-m", MODULE, "-v", version]);
    (
        code == 0,
        detail_or(
            format!("dkms add failed (exit {})", code),
            err_or_out(&err, &out),
        ),
    )
}

fn dkms_prune_stale(keep_version: &str) -> Vec<String> {
    let mut steps = Vec::new();
    let mut names: Vec<OsString> = match std::fs::read_dir(DKMS_TREE) {
        Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect(),
        Err(_) => return steps,
    };
    names.sort();

    let mut protected: HashSet<String> = HashSet::new();
    protected.insert(keep_version.to_string());
    for name_os in &names {
        let name = name_os.to_string_lossy();
        if !name.starts_with("kernel-") {
            continue;
        }
        let link = Path::new(DKMS_TREE).join(&*name);
        if !std::fs::symlink_metadata(&link)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            continue;
        }
        let base = &name["kernel-".len()..];
        let kver = base.rsplit_once('-').map(|(head, _)| head).unwrap_or(base);
        if !is_dir(&format!("/lib/modules/{}", kver)) {
            continue; // dead kernel trees no longer pin their version
        }
        let target = match std::fs::read_link(&link) {
            Ok(t) => t.to_string_lossy().into_owned(),
            Err(_) => continue,
        };
        let tree_prefix = format!("{}/", DKMS_TREE);
        let target = target.strip_prefix(&tree_prefix).unwrap_or(&target);
        let owner = target.split('/').next().unwrap_or("");
        if !owner.is_empty() {
            protected.insert(owner.to_string());
        }
    }

    for name_os in &names {
        let name = name_os.to_string_lossy().into_owned();
        if name.starts_with("kernel-") || protected.contains(&name) {
            continue;
        }
        let registration = format!("{}/{}", MODULE, name);
        let (code, out, err) = run_cmd(&["dkms", "remove", &registration, "--all"]);
        if code == 0 {
            let _ = run_cmd(&["rm", "-rf", &format!("/usr/src/{}{}", SRC_PREFIX, name)]);
            steps.push(format!("pruned stale registration {}", registration));
        } else {
            let detail = detail_or(format!("exit {}", code), err_or_out(&err, &out));
            steps.push(format!("prune {} FAILED ({})", registration, detail));
        }
    }
    steps
}

fn manual_install(src: &str, kernel: &str) -> (bool, String) {
    let kdir = format!("/lib/modules/{}/build", kernel);
    if !is_dir(&kdir) {
        return (false, format!("kernel headers not found at {}", kdir));
    }
    let kdir_arg = format!("KDIR={}", kdir);
    let make = ["make", "-C", src, &kdir_arg];
    let (mut code, mut out, mut err) = run_cmd(&make);
    if code != 0 {
        let retry = run_cmd_env(&make, Some(&[("CC", "clang"), ("LLVM", "1")]));
        code = retry.0;
        out = retry.1;
        err = retry.2;
    }
    if code != 0 {
        return (
            false,
            detail_or(
                format!("make failed (exit {})", code),
                err_or_out(&err, &out),
            ),
        );
    }
    let install = ["make", "-C", src, &kdir_arg, "install"];
    let (code, out, err) = run_cmd(&install);
    if code != 0 {
        return (
            false,
            detail_or(
                format!("make install failed (exit {})", code),
                err_or_out(&err, &out),
            ),
        );
    }
    (true, String::new())
}

fn reload_module() -> (bool, String) {
    let _ = run_cmd(&["modprobe", "-r", MODULE]);
    let (code, _, err) = run_cmd(&["modprobe", MODULE]);
    if code != 0 {
        let error = if err.is_empty() {
            "modprobe gigamate_acpi failed".to_string()
        } else {
            err.trim().to_string()
        };
        return (false, error);
    }
    (true, String::new())
}

fn cmd_status() -> i32 {
    let (src, version) = find_source("/usr/src");
    let kernel = kernel_release();
    let registered = match version.as_deref() {
        Some(v) if !v.is_empty() => dkms_registered(v),
        _ => false,
    };
    emit_json(
        &json_status(&src, &version, &kernel, registered, module_loaded()),
        0,
    )
}

fn cmd_repair() -> i32 {
    let kernel = kernel_release();
    let mut steps: Vec<String> = Vec::new();

    let (src, version) = find_source("/usr/src");
    let src = match src {
        Some(src) => src,
        None => {
            return emit_json(
                &json_failure(
                    &None,
                    &kernel,
                    module_loaded(),
                    &steps,
                    "gigamate_acpi module source not found under /usr/src. \
                     Reinstall the gigamate-dkms package (or rebuild from the source tarball), then repair again.",
                ),
                2,
            )
        }
    };
    let ver = version.clone().unwrap_or_default();

    steps.push(format!("source: {} (version {})", src, ver));

    if dkms_available() {
        let mut installed = false;
        if !dkms_registered(&ver) {
            let (ok, err) = dkms_add(&ver);
            steps.push(format!(
                "dkms add {}",
                if ok {
                    "OK".to_string()
                } else {
                    format!("FAILED ({})", err)
                }
            ));
            if !ok {
                // Registration failed (e.g. a stale tree); fall back to a manual build.
                let (ok, err) = manual_install(&src, &kernel);
                steps.push(format!(
                    "manual build+install {}",
                    if ok {
                        "OK".to_string()
                    } else {
                        format!("FAILED ({})", err)
                    }
                ));
                if !ok {
                    return emit_json(
                        &json_failure(
                            &version,
                            &kernel,
                            module_loaded(),
                            &steps,
                            &err,
                        ),
                        2,
                    );
                }
                installed = true;
            }
        }
        if !installed {
            let (ok, err) = dkms_install(&ver, &kernel);
            steps.push(format!(
                "dkms install {}",
                if ok {
                    "OK".to_string()
                } else {
                    format!("FAILED ({})", err)
                }
            ));
            if !ok {
                return emit_json(
                    &json_failure(&version, &kernel, module_loaded(), &steps, &err),
                    2,
                );
            }
            // DKMS owns the running kernel again — drop stale registrations so
            // kernel updates stop retrying (and failing) old releases.
            steps.extend(dkms_prune_stale(&ver));
        }
    } else {
        let (ok, err) = manual_install(&src, &kernel);
        steps.push(format!(
            "manual build+install {}",
            if ok {
                "OK".to_string()
            } else {
                format!("FAILED ({})", err)
            }
        ));
        if !ok {
            return emit_json(
                &json_failure(&version, &kernel, module_loaded(), &steps, &err),
                2,
            );
        }
    }

    let (loaded, err) = reload_module();
    steps.push(format!(
        "modprobe gigamate_acpi {}",
        if loaded {
            "OK".to_string()
        } else {
            format!("FAILED ({})", err)
        }
    ));
    if !loaded {
        return emit_json(&json_failure(&version, &kernel, false, &steps, &err), 2);
    }

    emit_json(
        &json_success(&version, &kernel, module_loaded(), &steps),
        0,
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Status,
    Repair,
}

fn action_from_argv(argv: &[OsString]) -> Action {
    if argv.len() > 1 && argv[1] == *"status" {
        Action::Status
    } else {
        Action::Repair
    }
}

fn main() {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let code = match action_from_argv(&argv) {
        Action::Status => cmd_status(),
        Action::Repair => cmd_repair(),
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(args: &[&str]) -> Action {
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        action_from_argv(&argv)
    }

    #[test]
    fn status_is_the_only_subcommand() {
        assert_eq!(action(&[]), Action::Repair);
        assert_eq!(action(&["gigamate-repair"]), Action::Repair);
        assert_eq!(action(&["gigamate-repair", "status"]), Action::Status);
        assert_eq!(action(&["gigamate-repair", "status", "extra"]), Action::Status);
        assert_eq!(action(&["gigamate-repair", "repair"]), Action::Repair);
        assert_eq!(action(&["gigamate-repair", "STATUS"]), Action::Repair);
        assert_eq!(action(&["gigamate-repair", "--help"]), Action::Repair);
    }

    #[test]
    fn status_json_has_python_key_order_and_nulls() {
        let json = json_status(&None, &None, "6.8.0", false, false);
        assert_eq!(
            json.render(),
            r#"{"ok": true, "version": null, "kernel": "6.8.0", "source": null, "dkms_registered": false, "module_loaded": false}"#
        );
    }

    #[test]
    fn status_json_with_source_and_version() {
        let src = Some("/usr/src/gigamate_acpi-1.2.3".to_string());
        let ver = Some("1.2.3".to_string());
        let json = json_status(&src, &ver, "6.8.0", true, true);
        assert_eq!(
            json.render(),
            r#"{"ok": true, "version": "1.2.3", "kernel": "6.8.0", "source": "/usr/src/gigamate_acpi-1.2.3", "dkms_registered": true, "module_loaded": true}"#
        );
    }

    #[test]
    fn failure_json_matches_python_shape() {
        let steps = vec!["dkms add OK".to_string(), "dkms install FAILED (boom)".to_string()];
        let json = json_failure(&Some("1.2.3".to_string()), "6.8.0", false, &steps, "boom");
        assert_eq!(
            json.render(),
            r#"{"ok": false, "version": "1.2.3", "kernel": "6.8.0", "module_loaded": false, "steps": ["dkms add OK", "dkms install FAILED (boom)"], "error": "boom"}"#
        );
    }

    #[test]
    fn no_source_failure_json() {
        let json = json_failure(&None, "6.8.0", false, &[], "not found");
        assert_eq!(
            json.render(),
            r#"{"ok": false, "version": null, "kernel": "6.8.0", "module_loaded": false, "steps": [], "error": "not found"}"#
        );
    }

    #[test]
    fn success_json_ends_with_null_error() {
        let json = json_success(&Some("1.2.3".to_string()), "6.8.0", false, &[]);
        assert_eq!(
            json.render(),
            r#"{"ok": true, "version": "1.2.3", "kernel": "6.8.0", "module_loaded": false, "steps": [], "error": null}"#
        );
    }

    #[test]
    fn json_strings_use_python_ensure_ascii_escaping() {
        assert_eq!(
            py_escape("a\"b\\c\n\u{1}\u{7f}é"),
            "a\\\"b\\\\c\\n\\u0001\\u007f\\u00e9"
        );
    }
}
