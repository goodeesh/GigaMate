//! Process and Steam detection for game-triggered profile automation.

use std::path::Path;

fn steam_app_id(name: &str) -> Option<&str> {
    let app_id = name.strip_prefix("steam:")?;
    (!app_id.is_empty() && app_id.bytes().all(|byte| byte.is_ascii_digit())).then_some(app_id)
}

fn name_matches(names: &[String], candidate: &str) -> bool {
    let candidate = candidate.trim();
    !candidate.is_empty()
        && names
            .iter()
            .any(|name| steam_app_id(name).is_none() && name.eq_ignore_ascii_case(candidate))
}

fn environ_matches(raw: &[u8], app_ids: &[&str]) -> bool {
    raw.split(|byte| *byte == 0).any(|variable| {
        variable
            .strip_prefix(b"SteamAppId=")
            .or_else(|| variable.strip_prefix(b"STEAM_COMPAT_APP_ID="))
            .is_some_and(|value| app_ids.iter().any(|app_id| value == app_id.as_bytes()))
    })
}

fn cmdline_basename(raw: &[u8]) -> Option<String> {
    let arg0 = raw.split(|byte| *byte == 0).next()?;
    let arg0 = String::from_utf8_lossy(arg0);
    let basename = arg0
        .trim()
        .rsplit(['/', '\\'])
        .next()?
        .trim();
    (!basename.is_empty()).then(|| basename.to_string())
}

/// Return whether any configured game is running. Both Linux `comm` and the
/// basename of argv[0] are checked for process names. Steam entries instead
/// match `SteamAppId` or `STEAM_COMPAT_APP_ID` in a process's environment.
pub fn any_running(names: &[String]) -> bool {
    if names.is_empty() {
        return false;
    }
    let steam_app_ids: Vec<&str> = names.iter().filter_map(|name| steam_app_id(name)).collect();
    let has_process_names = names.iter().any(|name| steam_app_id(name).is_none());
    let Ok(processes) = std::fs::read_dir(Path::new("/proc")) else {
        return false;
    };
    for entry in processes.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .chars()
            .all(|ch| ch.is_ascii_digit())
        {
            continue;
        }
        let proc_dir = entry.path();
        if has_process_names
            && std::fs::read_to_string(proc_dir.join("comm"))
                .ok()
                .map(|comm| name_matches(names, comm.trim()))
                .unwrap_or(false)
        {
            return true;
        }
        if has_process_names
            && std::fs::read(proc_dir.join("cmdline"))
                .ok()
                .and_then(|raw| cmdline_basename(&raw))
                .map(|name| name_matches(names, &name))
                .unwrap_or(false)
        {
            return true;
        }
        if !steam_app_ids.is_empty()
            && std::fs::read(proc_dir.join("environ"))
                .map(|raw| environ_matches(&raw, &steam_app_ids))
                .unwrap_or(false)
        {
            return true;
        }
    }
    false
}
