//! Lightweight installed-app scanner for the Automation Hub app picker.
//!
//! Scans XDG/Flatpak `.desktop` entries and Steam `appmanifest_*.acf` files
//! without spawning external processes.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// A discovered application or game that can be added to `automation.game_names`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEntry {
    pub name: String,
    pub process: String,
    pub source: &'static str,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Extract the executable basename from a `.desktop` `Exec=` value.
fn exec_basename(exec: &str) -> Option<String> {
    let mut tokens = exec.split_whitespace().peekable();
    while let Some(tok) = tokens.next() {
        let t = tok.trim_matches('"').trim_matches('\'');
        if t.is_empty() || t.starts_with('%') {
            continue;
        }
        // Skip `env` and `VAR=val` prefixes.
        if t == "env" || (t.contains('=') && !t.starts_with('/')) {
            continue;
        }
        // Skip `flatpak run ...` wrapper and look for the app id or `--command=`.
        if t == "flatpak" || t.ends_with("/flatpak") {
            for next in tokens.by_ref() {
                if let Some(cmd) = next.strip_prefix("--command=") {
                    let base = Path::new(cmd.trim_matches('"'))
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(cmd);
                    if !base.is_empty() {
                        return Some(base.to_string());
                    }
                } else if !next.starts_with('-') && next != "run" {
                    // Reverse-DNS Flatpak app id: take the last segment as a reasonable process hint.
                    let seg = next.rsplit('.').next().unwrap_or(next);
                    if !seg.is_empty() {
                        return Some(seg.to_ascii_lowercase());
                    }
                }
            }
            return None;
        }
        let base = Path::new(t)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(t);
        if !base.is_empty() {
            return Some(base.to_string());
        }
    }
    None
}

fn parse_desktop_file(path: &Path, source: &'static str) -> Option<AppEntry> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut name: Option<String> = None;
    let mut exec: Option<String> = None;
    let mut no_display = false;
    let mut hidden = false;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if in_entry {
                break;
            }
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(v) = line.strip_prefix("Name=") {
            if name.is_none() && !v.trim().is_empty() {
                name = Some(v.trim().to_string());
            }
        } else if let Some(v) = line.strip_prefix("Exec=") {
            if exec.is_none() && !v.trim().is_empty() {
                exec = Some(v.trim().to_string());
            }
        } else if let Some(v) = line.strip_prefix("NoDisplay=") {
            no_display = v.trim().eq_ignore_ascii_case("true");
        } else if let Some(v) = line.strip_prefix("Hidden=") {
            hidden = v.trim().eq_ignore_ascii_case("true");
        }
    }

    if no_display || hidden {
        return None;
    }
    let name = name?;
    let process = exec_basename(&exec?)?;
    Some(AppEntry {
        name,
        process,
        source,
    })
}

fn scan_desktop_dir(dir: &Path, source: &'static str, out: &mut Vec<AppEntry>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("desktop") {
            if let Some(app) = parse_desktop_file(&path, source) {
                out.push(app);
            }
        }
    }
}

/// Extract `"key" "value"` pairs from Valve's VDF / ACF text format.
fn vdf_kv(line: &str) -> Option<(&str, &str)> {
    let mut parts = Vec::with_capacity(2);
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i + 1;
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i < bytes.len() {
                parts.push(&line[start..i]);
                if parts.len() == 2 {
                    return Some((parts[0], parts[1]));
                }
            }
        }
        i += 1;
    }
    None
}

fn steam_library_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let default_steam = home.join(".local/share/Steam");
    let vdf = default_steam.join("steamapps/libraryfolders.vdf");
    if let Ok(text) = fs::read_to_string(&vdf) {
        for line in text.lines() {
            if let Some((k, v)) = vdf_kv(line) {
                if k.eq_ignore_ascii_case("path") && !v.is_empty() {
                    let p = PathBuf::from(v.replace("\\\\", "/")).join("steamapps");
                    if p.is_dir() && !roots.contains(&p) {
                        roots.push(p);
                    }
                }
            }
        }
    }
    let fallback = default_steam.join("steamapps");
    if fallback.is_dir() && !roots.contains(&fallback) {
        roots.push(fallback);
    }
    roots
}

fn parse_appmanifest(path: &Path) -> Option<AppEntry> {
    let text = fs::read_to_string(path).ok()?;
    let mut name: Option<String> = None;
    let mut installdir: Option<String> = None;
    for line in text.lines() {
        if let Some((k, v)) = vdf_kv(line) {
            if k.eq_ignore_ascii_case("name") && !v.is_empty() {
                name = Some(v.to_string());
            } else if k.eq_ignore_ascii_case("installdir") && !v.is_empty() {
                installdir = Some(v.to_string());
            }
        }
    }
    let name = name?;
    // Skip Steam runtime / Proton helper entries.
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("proton ")
        || lower.starts_with("steam linux runtime")
        || lower == "steamworks common redistributables"
    {
        return None;
    }
    let process = installdir.unwrap_or_else(|| name.clone());
    Some(AppEntry {
        name,
        process,
        source: "Steam",
    })
}

fn scan_steam_apps(home: &Path, out: &mut Vec<AppEntry>) {
    for root in steam_library_roots(home) {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let fname = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if fname.starts_with("appmanifest_") && fname.ends_with(".acf") {
                if let Some(app) = parse_appmanifest(&path) {
                    out.push(app);
                }
            }
        }
    }
}

/// Scan installed desktop, Flatpak, and Steam apps. Deduplicated by
/// lowercased `(name, process)` and sorted alphabetically by `name`.
pub fn scan_installed_apps() -> Vec<AppEntry> {
    let mut raw = Vec::new();
    if let Some(home) = home_dir() {
        scan_desktop_dir(&home.join(".local/share/applications"), "Desktop", &mut raw);
        scan_desktop_dir(
            &home.join(".local/share/flatpak/exports/share/applications"),
            "Flatpak",
            &mut raw,
        );
        scan_steam_apps(&home, &mut raw);
    }
    scan_desktop_dir(Path::new("/usr/share/applications"), "Desktop", &mut raw);
    scan_desktop_dir(
        Path::new("/var/lib/flatpak/exports/share/applications"),
        "Flatpak",
        &mut raw,
    );

    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(raw.len());
    for app in raw {
        let key = (
            app.name.to_ascii_lowercase(),
            app.process.to_ascii_lowercase(),
        );
        if seen.insert(key) {
            deduped.push(app);
        }
    }
    deduped.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.process.cmp(&b.process))
    });
    deduped
}
