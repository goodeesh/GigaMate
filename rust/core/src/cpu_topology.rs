//! Smart hybrid CPU topology discovery from Linux sysfs.
//!
//! Auto-detects heterogeneous / hybrid CPU cores without any hardcoded CPU
//! model lists:
//! 1. **Intel Hybrid:** `/sys/devices/cpu_atom/cpus` (efficiency) and
//!    `/sys/devices/cpu_core/cpus` (performance).
//! 2. **AMD Hybrid (Zen 4/4c, Zen 5/5c):**
//!    `/sys/devices/system/cpu/cpu*/cpufreq/amd_pstate_prefcore_ranking`.
//!    When distinct ranking tiers exist (max >= min * 1.20), clusters the lower
//!    tier as Efficiency and upper tier as Performance.
//! 3. **Generic Fallback:**
//!    `/sys/devices/system/cpu/cpu*/cpufreq/cpuinfo_max_freq`.
//!    When max > min * 1.10, lower-frequency CPUs are Efficiency.
//! 4. **Homogeneous CPUs:** `hybrid_supported = false`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuTopology {
    pub hybrid_supported: bool,
    pub label: String,
    pub efficiency_cpus: String,
    pub performance_cpus: String,
    pub efficiency_threads: usize,
    pub performance_threads: usize,
}

impl Default for CpuTopology {
    fn default() -> Self {
        Self {
            hybrid_supported: false,
            label: String::new(),
            efficiency_cpus: String::new(),
            performance_cpus: String::new(),
            efficiency_threads: 0,
            performance_threads: 0,
        }
    }
}

/// Discover hybrid CPU topology from the live `/sys` filesystem.
pub fn discover() -> CpuTopology {
    discover_from(Path::new("/sys"))
}

/// Discover hybrid CPU topology rooted at `sys_root` (e.g. `/sys`, or a temp
/// directory in unit tests).
pub fn discover_from(sys_root: &Path) -> CpuTopology {
    if let Some(topo) = detect_intel_hybrid(sys_root) {
        return topo;
    }
    if let Some(topo) = detect_amd_prefcore_hybrid(sys_root) {
        return topo;
    }
    if let Some(topo) = detect_generic_freq_hybrid(sys_root) {
        return topo;
    }
    CpuTopology::default()
}

/// Parse a Linux CPU list string such as `"0-3,8,10-11"` into a sorted set of
/// logical CPU indices.
pub fn parse_cpu_list(raw: &str) -> Vec<u32> {
    let mut set = BTreeSet::new();
    for part in raw.trim().split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = part.split_once('-') {
            if let (Ok(start), Ok(end)) = (start_s.trim().parse::<u32>(), end_s.trim().parse::<u32>()) {
                if start <= end && end - start < 4096 {
                    for id in start..=end {
                        set.insert(id);
                    }
                }
            }
        } else if let Ok(id) = part.parse::<u32>() {
            set.insert(id);
        }
    }
    set.into_iter().collect()
}

/// Format a sorted slice of CPU indices as a compact comma-separated list
/// suitable for `systemd` `AllowedCPUs=` (e.g. `"1,3,5,7"` or `"8-15"`).
pub fn format_cpu_list(cpus: &[u32]) -> String {
    if cpus.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<u32> = cpus.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut parts = Vec::new();
    let mut start = sorted[0];
    let mut prev = sorted[0];
    for &id in &sorted[1..] {
        if id == prev + 1 {
            prev = id;
        } else {
            if start == prev {
                parts.push(start.to_string());
            } else if prev == start + 1 {
                parts.push(start.to_string());
                parts.push(prev.to_string());
            } else {
                parts.push(format!("{start}-{prev}"));
            }
            start = id;
            prev = id;
        }
    }
    if start == prev {
        parts.push(start.to_string());
    } else if prev == start + 1 {
        parts.push(start.to_string());
        parts.push(prev.to_string());
    } else {
        parts.push(format!("{start}-{prev}"));
    }
    parts.join(",")
}

fn detect_intel_hybrid(sys_root: &Path) -> Option<CpuTopology> {
    let atom_raw = fs::read_to_string(sys_root.join("devices/cpu_atom/cpus")).ok()?;
    let core_raw = fs::read_to_string(sys_root.join("devices/cpu_core/cpus")).ok()?;
    let e_cpus = parse_cpu_list(&atom_raw);
    let p_cpus = parse_cpu_list(&core_raw);
    if e_cpus.is_empty() || p_cpus.is_empty() {
        return None;
    }
    let e_threads = e_cpus.len();
    let p_threads = p_cpus.len();
    Some(CpuTopology {
        hybrid_supported: true,
        label: format!("Intel E-Cores ({e_threads} threads)"),
        efficiency_cpus: format_cpu_list(&e_cpus),
        performance_cpus: format_cpu_list(&p_cpus),
        efficiency_threads: e_threads,
        performance_threads: p_threads,
    })
}

fn collect_per_cpu_u64(sys_root: &Path, rel_leaf: &str) -> Vec<(u32, u64)> {
    let cpu_dir = sys_root.join("devices/system/cpu");
    let Ok(entries) = fs::read_dir(&cpu_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(num_str) = name_str.strip_prefix("cpu") else {
            continue;
        };
        let Ok(cpu_id) = num_str.parse::<u32>() else {
            continue;
        };
        let leaf = entry.path().join(rel_leaf);
        if let Ok(raw) = fs::read_to_string(&leaf) {
            if let Ok(val) = raw.trim().parse::<u64>() {
                if val > 0 {
                    out.push((cpu_id, val));
                }
            }
        }
    }
    out.sort_unstable_by_key(|&(id, _)| id);
    out
}

fn detect_amd_prefcore_hybrid(sys_root: &Path) -> Option<CpuTopology> {
    let rankings = collect_per_cpu_u64(sys_root, "cpufreq/amd_pstate_prefcore_ranking");
    if rankings.len() < 2 {
        return None;
    }
    let min_r = rankings.iter().map(|&(_, v)| v).min()?;
    let max_r = rankings.iter().map(|&(_, v)| v).max()?;
    // Require max >= min by at least 20% (i.e. max * 100 >= min * 120)
    if min_r == 0 || max_r.saturating_mul(100) < min_r.saturating_mul(120) {
        return None;
    }
    let midpoint = min_r + (max_r - min_r) / 2;
    let mut e_cpus = Vec::new();
    let mut p_cpus = Vec::new();
    for (id, val) in rankings {
        if val <= midpoint {
            e_cpus.push(id);
        } else {
            p_cpus.push(id);
        }
    }
    if e_cpus.is_empty() || p_cpus.is_empty() {
        return None;
    }
    let e_threads = e_cpus.len();
    let p_threads = p_cpus.len();
    Some(CpuTopology {
        hybrid_supported: true,
        label: format!("AMD Zen Efficiency ({e_threads} threads)"),
        efficiency_cpus: format_cpu_list(&e_cpus),
        performance_cpus: format_cpu_list(&p_cpus),
        efficiency_threads: e_threads,
        performance_threads: p_threads,
    })
}

fn detect_generic_freq_hybrid(sys_root: &Path) -> Option<CpuTopology> {
    let freqs = collect_per_cpu_u64(sys_root, "cpufreq/cpuinfo_max_freq");
    if freqs.len() < 2 {
        return None;
    }
    let min_f = freqs.iter().map(|&(_, v)| v).min()?;
    let max_f = freqs.iter().map(|&(_, v)| v).max()?;
    // Require max > min by > 10% (i.e. max * 100 > min * 110)
    if min_f == 0 || max_f.saturating_mul(100) <= min_f.saturating_mul(110) {
        return None;
    }
    let midpoint = min_f + (max_f - min_f) / 2;
    let mut e_cpus = Vec::new();
    let mut p_cpus = Vec::new();
    for (id, val) in freqs {
        if val <= midpoint {
            e_cpus.push(id);
        } else {
            p_cpus.push(id);
        }
    }
    if e_cpus.is_empty() || p_cpus.is_empty() {
        return None;
    }
    let e_threads = e_cpus.len();
    let p_threads = p_cpus.len();
    Some(CpuTopology {
        hybrid_supported: true,
        label: format!("Efficiency Cores ({e_threads} threads)"),
        efficiency_cpus: format_cpu_list(&e_cpus),
        performance_cpus: format_cpu_list(&p_cpus),
        efficiency_threads: e_threads,
        performance_threads: p_threads,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_sys(tag: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gigamate-cpu-topo-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn parses_and_formats_cpu_lists() {
        assert_eq!(parse_cpu_list("8-11,14,16-17\n"), vec![8, 9, 10, 11, 14, 16, 17]);
        assert_eq!(format_cpu_list(&[8, 9, 10, 11, 12, 13, 14, 15]), "8-15");
        assert_eq!(format_cpu_list(&[1, 3, 5, 7]), "1,3,5,7");
    }

    #[test]
    fn detects_intel_hybrid_from_cpu_atom_and_cpu_core() {
        let root = temp_sys("intel");
        write_file(&root.join("devices/cpu_core/cpus"), "0-7\n");
        write_file(&root.join("devices/cpu_atom/cpus"), "8-15\n");

        let topo = discover_from(&root);
        assert!(topo.hybrid_supported);
        assert_eq!(topo.efficiency_cpus, "8-15");
        assert_eq!(topo.performance_cpus, "0-7");
        assert_eq!(topo.efficiency_threads, 8);
        assert_eq!(topo.performance_threads, 8);
        assert!(topo.label.contains("Intel E-Cores"));
        assert!(topo.label.contains("8 threads"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_amd_prefcore_hybrid_zen5_5c() {
        let root = temp_sys("amd");
        // Interleaved P (even) and E (odd) threads like Ryzen AI 7 350
        for cpu in 0..16u32 {
            let ranking = if cpu % 2 == 0 { 196 + (cpu as u64 % 4) * 4 } else { 135 };
            write_file(
                &root.join(format!(
                    "devices/system/cpu/cpu{cpu}/cpufreq/amd_pstate_prefcore_ranking"
                )),
                &format!("{ranking}\n"),
            );
        }

        let topo = discover_from(&root);
        assert!(topo.hybrid_supported);
        assert_eq!(topo.efficiency_cpus, "1,3,5,7,9,11,13,15");
        assert_eq!(topo.performance_cpus, "0,2,4,6,8,10,12,14");
        assert_eq!(topo.efficiency_threads, 8);
        assert_eq!(topo.performance_threads, 8);
        assert!(topo.label.contains("AMD Zen Efficiency"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_generic_max_freq_fallback() {
        let root = temp_sys("generic");
        for cpu in 0..4u32 {
            write_file(
                &root.join(format!("devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq")),
                "5100000\n",
            );
        }
        for cpu in 4..8u32 {
            write_file(
                &root.join(format!("devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq")),
                "3500000\n",
            );
        }

        let topo = discover_from(&root);
        assert!(topo.hybrid_supported);
        assert_eq!(topo.efficiency_cpus, "4-7");
        assert_eq!(topo.performance_cpus, "0-3");
        assert_eq!(topo.efficiency_threads, 4);
        assert!(topo.label.contains("Efficiency Cores"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn homogeneous_cpu_reports_not_hybrid() {
        let root = temp_sys("homo");
        for cpu in 0..8u32 {
            write_file(
                &root.join(format!(
                    "devices/system/cpu/cpu{cpu}/cpufreq/amd_pstate_prefcore_ranking"
                )),
                &format!("{}\n", 200 + (cpu % 2) * 5),
            );
            write_file(
                &root.join(format!("devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq")),
                "5000000\n",
            );
        }

        let topo = discover_from(&root);
        assert!(!topo.hybrid_supported);
        assert!(topo.efficiency_cpus.is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
