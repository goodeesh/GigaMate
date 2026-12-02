//! Daily update check (port of `updates.py`'s fetch path). HTTPS is delegated
//! to `curl` so the core stays free of TLS crates; failures are silent.

use std::process::{Command, Stdio};
use std::time::Duration;

const REPO: &str = "goodeesh/GigaMate";
const FETCH_TIMEOUT_SEC: u64 = 8;

fn curl(url: &str) -> Option<String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", &FETCH_TIMEOUT_SEC.to_string(), url])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// Latest release tag with the leading `v` stripped, e.g. `5.2.0`.
pub fn fetch_latest_version() -> Option<String> {
    let body = curl(&format!(
        "https://api.github.com/repos/{REPO}/releases/latest"
    ))?;
    let tag = body
        .split("\"tag_name\":")
        .nth(1)?
        .trim_start()
        .trim_start_matches('"');
    let tag = tag.split('"').next()?;
    Some(tag.trim_start_matches('v').to_string())
}

/// True when `latest` is strictly newer than `current` (numeric compare).
pub fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.trim_start_matches('v')
            .split(['.', '-', '+'])
            .take(3)
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (a, b) = (parse(latest), parse(current));
    for i in 0..3 {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// Sleep helper for the caller's loop; kept here so the timeout constant and
/// the fetch live together.
// Retained for the upcoming UI/IPC update-check loop.
#[allow(dead_code)]
pub fn fetch_backoff() -> Duration {
    Duration::from_secs(FETCH_TIMEOUT_SEC)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("5.2.0", "5.1.4"));
        assert!(is_newer("v5.10.0", "5.9.9"));
        assert!(!is_newer("5.1.4", "5.1.4"));
        assert!(!is_newer("5.0.9", "5.1.0"));
    }
}
