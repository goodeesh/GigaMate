//! Shared, dependency-free helpers for the GigaMate privileged helpers.
//!
//! Zero external crates on purpose: CI and the package builds run offline and
//! the helpers are root-facing, so the smaller the surface the better.

pub mod config_store;
pub mod inotify;
pub mod json;
pub mod wake_pipe;
pub mod world;

/// Escape a string for a JSON value (control chars, quotes, backslashes).
pub fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Build a JSON object from `(key, Json)` pairs; keys are emitted sorted so the
/// output is deterministic and byte-comparable with the Python helpers'
/// `json.dumps(..., sort_keys=True)` where they use it.
pub enum Json {
    Str(String),
    Num(i64),
    Float(f64),
    Bool(bool),
    Null,
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn render(&self) -> String {
        match self {
            Json::Str(s) => format!("\"{}\"", json_escape(s)),
            Json::Num(n) => n.to_string(),
            Json::Float(f) => format!("{}", f),
            Json::Bool(b) => if *b { "true".into() } else { "false".into() },
            Json::Null => "null".into(),
            Json::Arr(items) => {
                let parts: Vec<String> = items.iter().map(|i| i.render()).collect();
                format!("[{}]", parts.join(", "))
            }
            Json::Obj(pairs) => {
                let mut sorted: Vec<&(String, Json)> = pairs.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                let parts: Vec<String> = sorted
                    .iter()
                    .map(|(k, v)| format!("\"{}\": {}", json_escape(k), v.render()))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }
}

/// Print one JSON line to stdout (the helper contract) and return the exit code.
pub fn emit(value: &Json, code: i32) -> i32 {
    println!("{}", value.render());
    code
}

/// `{"ok": false, "error": msg}` on stdout, exit code 2 (usage/validation).
pub fn usage_error(msg: &str) -> i32 {
    emit(
        &Json::Obj(vec![
            ("ok".into(), Json::Bool(false)),
            ("error".into(), Json::Str(msg.into())),
        ]),
        2,
    )
}

/// Read a whole sysfs/proc file as a trimmed string.
pub fn read_trim(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Write `value` (plus newline) to a sysfs/proc path in one call: sysfs
/// `store` handlers reject a separate trailing newline.
pub fn write_value(path: &str, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(path)?;
    f.write_all(format!("{value}\n").as_bytes())?;
    f.flush()
}
