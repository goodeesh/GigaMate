//! dGPU holder resolver and process identity helpers.
//!
//! This is the only holder implementation (§3.3). It reads `/proc/<pid>`
//! (fds, maps, stat, exe, comm, cmdline), the dGPU's DRM client table and the
//! NVIDIA `/proc` client list. It never calls NVML, probes the GPU or writes
//! anything.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gigamate_common::world;

use super::power_view::{
    HolderApp, HolderProcess, HolderScan, HolderSource, ScanCompleteness,
};
use super::{GATE_HELPER, NVML_HELPER};

const MANAGED_POWER_DAEMONS: &[&str] = &["nvidia-powerd"];
const PROTECTED_COMM: &[&str] = &[
    "kwin_wayland",
    "kwin_x11",
    "plasmashell",
    "xwayland",
    "xorg",
    "gnome-shell",
    "sway",
    "hyprland",
    "systemd",
    "sddm",
    "gdm",
    "pipewire",
    "wireplumber",
    "pulseaudio",
];

/// Inputs needed to resolve the current dGPU's device nodes and interpret
/// completeness.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderScanContext {
    pub dgpu_bdf: Option<String>,
    pub runtime_status: Option<String>,
}

/// Live process record re-read for close revalidation.
#[derive(Debug, Clone)]
pub(crate) struct LiveProcess {
    pub start_ticks: u64,
    pub uid: u32,
    pub comm: String,
    pub exe: Option<String>,
    pub cmdline: String,
    pub user_unit: Option<String>,
    pub protected: bool,
}

struct DeviceTargets {
    drm_nodes: Vec<String>,
    card_names: Vec<String>,
}

struct OptionalSource {
    pids: Vec<u32>,
    unavailable: bool,
}

struct ScannedProc {
    process: HolderProcess,
    user_unit: Option<String>,
    exe_key: Option<String>,
    nvidia_evidence: bool,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn source_rank(source: HolderSource) -> usize {
    HolderSource::ALL
        .iter()
        .position(|s| *s == source)
        .unwrap_or(usize::MAX)
}

fn add_missing(missing: &mut Vec<HolderSource>, source: HolderSource) {
    if !missing.contains(&source) {
        missing.push(source);
    }
}

fn push_source(sources: &mut Vec<HolderSource>, source: HolderSource) {
    if !sources.contains(&source) {
        sources.push(source);
    }
}

fn add_extra_source(
    map: &mut BTreeMap<u32, Vec<HolderSource>>,
    pid: u32,
    source: HolderSource,
) {
    if pid <= 1 {
        return;
    }
    let entry = map.entry(pid).or_default();
    push_source(entry, source);
}

/// Existing compositor/desktop protection list (comm comparison).
pub(crate) fn is_protected_comm(comm: &str) -> bool {
    PROTECTED_COMM.contains(&comm.to_ascii_lowercase().as_str())
}

/// Maps a process's user unit from its cgroup path (logic kept from the old
/// scanner).
pub(crate) fn detect_user_unit(proc_dir: &Path, uid: u32) -> Option<String> {
    let cgroup = world::read_text(&proc_dir.join("cgroup"))?;
    let marker = format!("user@{uid}.service/");
    for line in cgroup.lines() {
        if let Some(idx) = line.find(&marker) {
            let rest = &line[idx + marker.len()..];
            for seg in rest.split('/').rev() {
                if seg.ends_with(".scope") && seg.starts_with("app-") {
                    return Some(seg.to_string());
                }
                if seg.ends_with(".service")
                    && !seg.starts_with("app-")
                    && !seg.starts_with("plasma-")
                    && !seg.starts_with("session-")
                    && !seg.starts_with("init-")
                {
                    return Some(seg.to_string());
                }
            }
        }
    }
    None
}

fn parse_stat_info(text: &str) -> Option<(u64, char)> {
    let close = text.rfind(')')?;
    let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    // After `)` fields[0] is field 3 (state); field 22 is index 19.
    let start_ticks = fields.get(19)?.parse::<u64>().ok()?;
    Some((start_ticks, state))
}

fn read_stat_info(pid: u32) -> Result<(u64, char), io::Error> {
    let text = fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("stat"))?;
    parse_stat_info(&text).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "unparseable /proc stat")
    })
}

fn read_live_process_result(pid: u32) -> Result<LiveProcess, io::Error> {
    if pid <= 1 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "invalid pid"));
    }
    let pdir = PathBuf::from("/proc").join(pid.to_string());
    let (start_ticks, state) = read_stat_info(pid)?;
    if state == 'Z' || state == 'X' {
        return Err(io::Error::new(io::ErrorKind::NotFound, "process not running"));
    }
    let meta = fs::metadata(&pdir)?;
    let uid = meta.uid();
    let comm = fs::read_to_string(pdir.join("comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| pid.to_string());
    let exe = fs::read_link(pdir.join("exe"))
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .map(|s| s.trim_end_matches(" (deleted)").to_string())
        .filter(|s| !s.is_empty());
    let cmdline = fs::read(pdir.join("cmdline"))
        .ok()
        .map(|raw| {
            raw.split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| comm.clone());
    let user_unit = detect_user_unit(&pdir, uid);
    let protected = uid != world::uid() || is_protected_comm(&comm);
    Ok(LiveProcess {
        start_ticks,
        uid,
        comm,
        exe,
        cmdline,
        user_unit,
        protected,
    })
}

pub(crate) fn read_live_process(pid: u32) -> Option<LiveProcess> {
    read_live_process_result(pid).ok()
}

fn is_drm_node_name(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("card") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = name.strip_prefix("renderD") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn resolve_device_targets(bdf: Option<&str>) -> DeviceTargets {
    let mut drm_nodes: BTreeSet<String> = BTreeSet::new();
    let mut card_names: BTreeSet<String> = BTreeSet::new();
    let Some(bdf) = bdf else {
        return DeviceTargets {
            drm_nodes: Vec::new(),
            card_names: Vec::new(),
        };
    };

    let sysfs_drm = Path::new("/sys/bus/pci/devices").join(bdf).join("drm");
    if let Ok(entries) = fs::read_dir(&sysfs_drm) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !is_drm_node_name(&name) {
                continue;
            }
            drm_nodes.insert(format!("/dev/dri/{name}"));
            if name.starts_with("card") {
                card_names.insert(name);
            }
        }
    }

    let by_path = Path::new("/dev/dri/by-path");
    let prefix = format!("pci-{bdf}-");
    if let Ok(entries) = fs::read_dir(by_path) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with(&prefix)
                || !(name.ends_with("-card") || name.ends_with("-render"))
            {
                continue;
            }
            let path = entry.path();
            let node_name = fs::canonicalize(&path)
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                .or_else(|| {
                    fs::read_link(&path)
                        .ok()
                        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                });
            if let Some(node_name) = node_name {
                if is_drm_node_name(&node_name) {
                    drm_nodes.insert(format!("/dev/dri/{node_name}"));
                    if node_name.starts_with("card") {
                        card_names.insert(node_name);
                    }
                }
            }
        }
    }

    DeviceTargets {
        drm_nodes: drm_nodes.into_iter().collect(),
        card_names: card_names.into_iter().collect(),
    }
}

fn maps_line_path(line: &str) -> Option<&str> {
    let mut rest = line.trim_start();
    for _ in 0..5 {
        let idx = rest.find(char::is_whitespace)?;
        rest = rest[idx..].trim_start();
    }
    if rest.is_empty() {
        None
    } else {
        Some(rest.trim_end())
    }
}

fn matches_nvidia_target(path: &str) -> bool {
    path.trim()
        .strip_suffix(" (deleted)")
        .unwrap_or(path.trim())
        .starts_with("/dev/nvidia")
}

fn matches_drm_target(path: &str, targets: &DeviceTargets) -> bool {
    let path = path.trim();
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    targets.drm_nodes.iter().any(|node| node == path)
}

fn drm_card_minor(card: &str) -> Option<u32> {
    if let Some(dev) = world::read_trim(&Path::new("/sys/class/drm").join(card).join("dev")) {
        if let Some(minor) = dev.rsplit(':').next().and_then(|m| m.parse::<u32>().ok()) {
            return Some(minor);
        }
    }
    card.strip_prefix("card")?.parse::<u32>().ok()
}

fn parse_drm_clients(text: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    let mut pid_column: Option<usize> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if let Some(idx) = tokens
            .iter()
            .position(|t| t.eq_ignore_ascii_case("pid"))
        {
            pid_column = Some(idx);
            continue;
        }
        if trimmed.to_ascii_lowercase().starts_with("command") {
            continue;
        }
        let candidate = if let Some(idx) = pid_column {
            tokens.get(idx).and_then(|t| t.parse::<u32>().ok())
        } else {
            let first = tokens.first().and_then(|t| t.parse::<u32>().ok());
            let second = tokens.get(1).and_then(|t| t.parse::<u32>().ok());
            match (first, second) {
                (Some(a), Some(b)) if b <= 1 && a > 1 => Some(a),
                (_, Some(b)) => Some(b),
                (Some(a), None) => Some(a),
                _ => None,
            }
        };
        if let Some(pid) = candidate {
            if pid > 1 {
                pids.push(pid);
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn read_drm_clients(targets: &DeviceTargets) -> OptionalSource {
    if targets.card_names.is_empty() {
        return OptionalSource {
            pids: Vec::new(),
            unavailable: true,
        };
    }
    let mut pids = Vec::new();
    let mut unavailable = false;
    for card in &targets.card_names {
        let mut candidates = Vec::new();
        if let Some(minor) = drm_card_minor(card) {
            candidates.push(PathBuf::from(format!(
                "/sys/kernel/debug/dri/{minor}/clients"
            )));
        }
        candidates.push(PathBuf::from(format!(
            "/sys/kernel/debug/dri/{card}/clients"
        )));
        let mut read_any = false;
        for path in candidates {
            match fs::read_to_string(&path) {
                Ok(text) => {
                    read_any = true;
                    pids.extend(parse_drm_clients(&text));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => unavailable = true,
            }
        }
        if !read_any {
            unavailable = true;
        }
    }
    pids.sort_unstable();
    pids.dedup();
    OptionalSource { pids, unavailable }
}

fn parse_nvidia_clients(text: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(pos) = lower.find("pid") else {
            continue;
        };
        if pos > 0 {
            let prev = line[..pos].chars().next_back().unwrap_or(' ');
            if prev.is_ascii_alphanumeric() || prev == '_' {
                continue;
            }
        }
        let mut rest = line[pos + 3..].trim_start();
        if let Some(stripped) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('=')) {
            rest = stripped.trim_start();
        }
        let Some(start) = rest.find(|c: char| c.is_ascii_digit()) else {
            continue;
        };
        let digits: String = rest[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(pid) = digits.parse::<u32>() {
            if pid > 1 {
                pids.push(pid);
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn read_nvidia_clients() -> OptionalSource {
    let path = Path::new("/proc/driver/nvidia/clients");
    match fs::read_to_string(path) {
        Ok(text) => OptionalSource {
            pids: parse_nvidia_clients(&text),
            unavailable: false,
        },
        Err(_) => OptionalSource {
            pids: Vec::new(),
            unavailable: true,
        },
    }
}

fn is_excluded_process(pid: u32, uid: u32, comm: &str, exe: Option<&str>) -> bool {
    if pid == std::process::id() {
        return true;
    }
    if let Some(raw) = exe {
        let exe = raw.trim_end_matches(" (deleted)");
        if exe == GATE_HELPER || exe == NVML_HELPER {
            return true;
        }
        if exe == "/usr/bin/gigamate-core" || exe == "/usr/lib/gigamate/gigamate-core" {
            return true;
        }
        if let Ok(current) = std::env::current_exe() {
            if current == Path::new(exe) {
                return true;
            }
            if let Ok(canon) = fs::canonicalize(&current) {
                if canon == Path::new(exe) {
                    return true;
                }
            }
        }
        if let Some(base) = Path::new(exe).file_name().and_then(|n| n.to_str()) {
            if MANAGED_POWER_DAEMONS.contains(&base) {
                return true;
            }
        }
    } else if uid == 0 && MANAGED_POWER_DAEMONS.contains(&comm) {
        return true;
    }
    false
}

fn app_display_name(unit: Option<&str>, processes: &[ScannedProc]) -> String {
    if let Some(first) = processes.first() {
        if !first.process.name.is_empty() {
            return first.process.name.clone();
        }
    }
    if let Some(unit) = unit {
        let trimmed = unit.strip_suffix(".service").unwrap_or(unit);
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "unknown".to_string()
}

/// Scan the current dGPU holders (§3.3). Never calls NVML or writes anything.
pub fn scan_holders(ctx: &HolderScanContext) -> HolderScan {
    let captured_at_ms = now_ms();
    let my_uid = world::uid();
    let my_pid = std::process::id();
    let mut missing: Vec<HolderSource> = Vec::new();
    let mut primary_partial = false;
    let mut primary_unavailable = false;

    let targets = resolve_device_targets(ctx.dgpu_bdf.as_deref());

    let mut extra_sources: BTreeMap<u32, Vec<HolderSource>> = BTreeMap::new();
    let drm_clients = read_drm_clients(&targets);
    let drm_pids: BTreeSet<u32> = drm_clients.pids.iter().copied().collect();
    if drm_clients.unavailable {
        add_missing(&mut missing, HolderSource::DrmClients);
    }
    let nvidia_clients = read_nvidia_clients();
    if nvidia_clients.unavailable {
        add_missing(&mut missing, HolderSource::NvidiaClients);
    }
    for pid in nvidia_clients.pids {
        add_extra_source(&mut extra_sources, pid, HolderSource::NvidiaClients);
    }

    let mut pids: BTreeSet<u32> = BTreeSet::new();
    let mut proc_pid_count = 0usize;
    match fs::read_dir("/proc") {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Ok(pid) = name.parse::<u32>() {
                    if pid > 0 {
                        pids.insert(pid);
                        proc_pid_count += 1;
                    }
                }
            }
        }
        Err(_) => {
            primary_unavailable = true;
            add_missing(&mut missing, HolderSource::ProcFd);
            add_missing(&mut missing, HolderSource::ProcMaps);
        }
    }
    if proc_pid_count == 0 {
        primary_unavailable = true;
        add_missing(&mut missing, HolderSource::ProcFd);
        add_missing(&mut missing, HolderSource::ProcMaps);
    }
    for &pid in extra_sources.keys() {
        pids.insert(pid);
    }

    let mut scanned: Vec<ScannedProc> = Vec::new();
    for pid in pids {
        if pid <= 1 || pid == my_pid {
            continue;
        }
        let pdir = PathBuf::from("/proc").join(pid.to_string());
        let mut sources: Vec<HolderSource> = Vec::new();
        let mut nvidia_evidence = false;
        let mut drm_evidence = false;
        // Unreadable fds/maps of unrelated processes (root daemons, sandboxed
        // apps with non-dumpable /proc) are normal for a non-root daemon. A
        // process named by a GPU client table is different: failing to inspect
        // that PID makes the scan incomplete. Other-UID holders are protected
        // and still reported through the client tables when readable.
        let relevant_denied = |pid: u32| extra_sources.contains_key(&pid);

        match fs::read_dir(pdir.join("fd")) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    match fs::read_link(entry.path()) {
                        Ok(target) => {
                            let target = target.to_string_lossy();
                            if matches_nvidia_target(&target) {
                                nvidia_evidence = true;
                                push_source(&mut sources, HolderSource::ProcFd);
                            } else if matches_drm_target(&target, &targets) {
                                drm_evidence = true;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(_) if !extra_sources.contains_key(&pid) => {}
                        Err(_) => {
                            primary_partial = true;
                            add_missing(&mut missing, HolderSource::ProcFd);
                        }
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) if !relevant_denied(pid) => {}
            Err(_) => {
                primary_partial = true;
                add_missing(&mut missing, HolderSource::ProcFd);
            }
        }

        match fs::read_to_string(pdir.join("maps")) {
            Ok(text) => {
                for line in text.lines() {
                    if let Some(path) = maps_line_path(line) {
                        if matches_nvidia_target(path) {
                            nvidia_evidence = true;
                            push_source(&mut sources, HolderSource::ProcMaps);
                            break;
                        }
                        if !drm_evidence && matches_drm_target(path, &targets) {
                            drm_evidence = true;
                        }
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) if !relevant_denied(pid) => {}
            Err(_) => {
                primary_partial = true;
                add_missing(&mut missing, HolderSource::ProcMaps);
            }
        }

        if let Some(extra) = extra_sources.get(&pid) {
            if !extra.is_empty() {
                nvidia_evidence = true;
            }
            for &source in extra {
                push_source(&mut sources, source);
            }
        }
        if drm_pids.contains(&pid) {
            drm_evidence = true;
        }
        if !nvidia_evidence && !drm_evidence {
            continue;
        }
        if drm_evidence {
            push_source(&mut sources, HolderSource::DrmClients);
        }

        match read_live_process_result(pid) {
            Ok(live) => {
                if is_excluded_process(pid, live.uid, &live.comm, live.exe.as_deref()) {
                    continue;
                }
                sources.sort_by_key(|s| source_rank(*s));
                let protected = live.uid != my_uid || is_protected_comm(&live.comm);
                let exe_key = live.exe.as_deref().map(|exe| {
                    fs::canonicalize(exe)
                        .ok()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|| exe.to_string())
                });
                scanned.push(ScannedProc {
                    process: HolderProcess {
                        pid,
                        start_ticks: live.start_ticks,
                        uid: live.uid,
                        name: live.comm,
                        exe: live.exe,
                        cmdline: live.cmdline,
                        protected,
                        sources,
                    },
                    user_unit: live.user_unit,
                    exe_key,
                    nvidia_evidence,
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {
                primary_partial = true;
                add_missing(&mut missing, HolderSource::ProcFd);
                add_missing(&mut missing, HolderSource::ProcMaps);
            }
        }
    }

    // DRM-only opens (KWin/systemd-logind/Xwayland after a gate-on hotplug)
    // only matter as wake references while the GPU is actually active and no
    // process has a real NVIDIA device-node holder. When an app is using the
    // dGPU, or when the GPU is already suspended, ignore DRM-only clients so
    // compositor node opens never become false blockers.
    let runtime_active = ctx.runtime_status.as_deref() == Some("active");
    let has_primary_holder = scanned.iter().any(|p| p.nvidia_evidence);
    if !runtime_active || has_primary_holder {
        scanned.retain(|p| p.nvidia_evidence);
    }

    let mut groups: BTreeMap<String, (Option<String>, Vec<ScannedProc>)> = BTreeMap::new();
    for proc in scanned {
        let uid = proc.process.uid;
        let (key, unit) = if let Some(unit) = proc.user_unit.clone() {
            (format!("unit:{unit}"), Some(unit))
        } else if let Some(exe) = proc.exe_key.as_deref().filter(|s| !s.is_empty()) {
            (format!("exe:{uid}:{exe}"), None)
        } else {
            (
                format!("comm:{uid}:{}", proc.process.name),
                None,
            )
        };
        groups
            .entry(key)
            .or_insert_with(|| (unit, Vec::new()))
            .1
            .push(proc);
    }

    let mut apps: Vec<HolderApp> = Vec::new();
    for (key, (unit, mut procs)) in groups {
        procs.sort_by(|a, b| {
            a.process
                .pid
                .cmp(&b.process.pid)
                .then_with(|| a.process.start_ticks.cmp(&b.process.start_ticks))
        });
        let name = app_display_name(unit.as_deref(), &procs);
        let protected = procs.iter().all(|p| p.process.protected);
        let closable = procs.iter().any(|p| !p.process.protected);
        let processes = procs.into_iter().map(|p| p.process).collect();
        apps.push(HolderApp {
            key,
            name,
            unit,
            protected,
            closable,
            processes,
        });
    }
    apps.sort_by(|a, b| a.key.cmp(&b.key));

    missing.sort_by_key(|s| source_rank(*s));
    missing.dedup();
    let completeness = if primary_unavailable {
        ScanCompleteness::Unavailable
    } else if primary_partial {
        ScanCompleteness::Partial
    } else {
        ScanCompleteness::Complete
    };
    let unattributed = apps.is_empty()
        && ctx.runtime_status.as_deref() == Some("active")
        && completeness == ScanCompleteness::Complete;

    HolderScan {
        captured_at_ms,
        age_ms: 0,
        completeness,
        missing_sources: missing,
        unattributed,
        apps,
    }
}
