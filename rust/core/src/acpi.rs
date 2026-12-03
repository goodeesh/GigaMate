//! ACPI/EC controller: sensor snapshot, power profile and capabilities.
//!
//! Port of `gigamate.acpi`'s controller surface (`AcpiController`,
//! `ModuleBackend`, `AcpiCallBackend`).  Backend order matches Python:
//! our `gigamate_acpi` kernel module via sysfs first, then the acpi_call
//! module through `/proc/acpi/call`, then none.  The mock backend is a
//! Python test aid and is deliberately not ported.
//!
//! `discover_acpi_profiles` is not ported: the daemon receives the discovered
//! profile ids from its caller, so profile support here only reflects whether
//! the EC exposes a `profile` attribute.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::world::{read_trim, write_value};

pub const GIGAMATE_ACPI_SYSFS: &str = "/sys/devices/platform/gigamate_acpi";
const PROC_ACPI_CALL: &str = "/proc/acpi/call";

// FanProfile ids are 0..=3 (QUIET, BALANCED, PERFORMANCE, GAMING).
const PROFILE_MIN: i64 = 0;
const PROFILE_MAX: i64 = 3;

/// Snapshot of the ACPI/EC fields the core consumes.
///
/// Units match sysfs/Python: temperatures in °C, fan speed in RPM, duty in
/// percent.  Every field is optional because EC support can be partial.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct FanState {
    pub temp_cpu: Option<i64>,
    pub temp_socket: Option<i64>,
    pub fan1_rpm: Option<i64>,
    pub fan2_rpm: Option<i64>,
    pub duty_cpu: Option<i64>,
    pub profile: Option<i64>,
}

/// What ACPI features actually answered on this system.
#[derive(Clone, Debug, PartialEq)]
pub struct Capabilities {
    pub has_temperature: bool,
    pub has_fan_rpm: bool,
    pub has_fan_duty: bool,
    pub has_power_profiles: bool,
    pub fan_count: i64,
    pub profile_ids: Vec<i64>,
    /// "module", "acpi_call" or "none".
    pub backend: &'static str,
}

impl Default for Capabilities {
    fn default() -> Self {
        Capabilities {
            has_temperature: false,
            has_fan_rpm: false,
            has_fan_duty: false,
            has_power_profiles: false,
            fan_count: 0,
            profile_ids: vec![0, 1, 2, 3],
            backend: "none",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    None,
    Module,
    AcpiCall,
}

/// Process-wide lock around the write-then-read `/proc/acpi/call` pair.
///
/// The file has no per-call isolation, so concurrent readers could observe
/// each other's replies without this (same reasoning as the Python lock).
static CALL_LOCK: Mutex<()> = Mutex::new(());

/// ACPI/EC access through the kernel module sysfs tree or acpi_call.
pub struct Acpi {
    base: PathBuf,
    proc_call: PathBuf,
    backend: Backend,
    capabilities: Capabilities,
    available: bool,
}

impl Acpi {
    /// Auto-detect the backend, preferring the gigamate_acpi kernel module.
    pub fn new() -> Self {
        Self::with_paths(
            PathBuf::from(GIGAMATE_ACPI_SYSFS),
            PathBuf::from(PROC_ACPI_CALL),
        )
    }

    /// Private test/injection constructor using the default acpi_call path.
    fn with_base(path: PathBuf) -> Self {
        Self::with_paths(path, PathBuf::from(PROC_ACPI_CALL))
    }

    fn with_paths(base: PathBuf, proc_call: PathBuf) -> Self {
        let mut acpi = Acpi {
            base,
            proc_call,
            backend: Backend::None,
            capabilities: Capabilities::default(),
            available: false,
        };
        acpi.detect();
        acpi
    }

    /// Whether a usable ACPI backend was detected.
    pub fn available(&self) -> bool {
        self.available
    }

    /// Sysfs base path for the `gigamate_acpi` platform device.
    pub fn base_path(&self) -> &Path {
        &self.base
    }

    /// Test helper for constructing an `Acpi` instance against fake sysfs paths.
    #[cfg(test)]
    pub(crate) fn from_test_paths(base: PathBuf, proc_call: PathBuf) -> Self {
        Self::with_paths(base, proc_call)
    }

    /// Detected capabilities (profile ids are owned by the caller).
    pub fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    /// Read all sensors; `None` when no backend is available.
    pub fn read_state(&self) -> Option<FanState> {
        match self.backend {
            Backend::None => None,
            Backend::Module => Some(self.read_state_module()),
            Backend::AcpiCall => Some(self.read_state_acpi_call()),
        }
    }

    /// Current profile index (0..=3), or `None` if unknown/out of range.
    pub fn get_profile(&self) -> Option<i64> {
        match self.backend {
            Backend::Module => self
                .read_sysfs_int("profile")
                .filter(|id| (PROFILE_MIN..=PROFILE_MAX).contains(id)),
            // No known WMBC command to read the current profile.
            Backend::AcpiCall | Backend::None => None,
        }
    }

    /// Switch power profile.  Returns `True` on success.
    pub fn set_profile(&self, id: i64) -> bool {
        if !(PROFILE_MIN..=PROFILE_MAX).contains(&id) {
            return false;
        }
        match self.backend {
            Backend::None => false,
            // The module maps the profile write onto WMBD(0xED); writing it
            // reloads the stock EC PPT/NPCF limits for that profile.
            Backend::Module => write_value(&self.base.join("profile"), &id.to_string()).is_ok(),
            Backend::AcpiCall => self.wmbd_write(0xED, id).is_some(),
        }
    }

    // ── detection ──────────────────────────────────────────────

    fn detect(&mut self) {
        let (backend, caps) = self.detect_module();
        if backend != Backend::None {
            self.backend = backend;
            self.capabilities = caps;
            self.available = true;
            return;
        }

        let (backend, caps) = self.detect_acpi_call();
        if backend != Backend::None {
            self.backend = backend;
            self.capabilities = caps;
            self.available = true;
            return;
        }

        self.backend = Backend::None;
        self.capabilities = Capabilities::default();
        self.available = false;
    }

    fn detect_module(&self) -> (Backend, Capabilities) {
        if !self.base.is_dir() {
            return (Backend::None, Capabilities::default());
        }

        let mut caps = Capabilities {
            backend: "module",
            ..Capabilities::default()
        };

        // The module creates every attribute unconditionally, so a file's mere
        // existence does not prove the EC implements it.  Read actual values to
        // learn the real sensor/fan layout (and allow fan_count == 1).
        if self.read_sysfs_int("temp1_input").is_some() {
            caps.has_temperature = true;
        }
        if self.read_sysfs_int("fan1_input").is_some() {
            caps.has_fan_rpm = true;
            caps.fan_count += 1;
        }
        if self.read_sysfs_int("fan2_input").is_some() {
            caps.has_fan_rpm = true;
            caps.fan_count += 1;
        }
        if self.read_sysfs_int("pwm1").is_some() {
            caps.has_fan_duty = true;
        }
        if self.base.join("profile").exists() {
            // Profile ids come from the caller's discovery; only presence is
            // checked here.
            caps.has_power_profiles = true;
        }

        if !(caps.has_temperature
            || caps.has_fan_rpm
            || caps.has_fan_duty
            || caps.has_power_profiles)
        {
            return (Backend::None, Capabilities::default());
        }

        (Backend::Module, caps)
    }

    fn detect_acpi_call(&self) -> (Backend, Capabilities) {
        if !self.proc_call.exists() {
            return (Backend::None, Capabilities::default());
        }

        let mut caps = Capabilities {
            backend: "acpi_call",
            ..Capabilities::default()
        };

        // Probe sensors (all read-only WMBC queries).
        let mut interface_ok = false;
        if self.wmbc_read(0xE1).is_some() {
            caps.has_temperature = true;
            interface_ok = true;
        }
        if self.wmbc_read(0xE4).is_some() {
            caps.has_fan_rpm = true;
            caps.fan_count += 1;
            interface_ok = true;
        }
        if self.wmbc_read(0xE5).is_some() {
            caps.has_fan_rpm = true;
            caps.fan_count += 1;
            interface_ok = true;
        }
        if self.wmbc_read(0x46).is_some() {
            caps.has_fan_duty = true;
            interface_ok = true;
        }

        // Never probe profile support with a WMBD write (it would change the
        // active profile).  If the AMW0 WMI interface answers WMBC queries at
        // all, WMBD profile control is assumed available.
        caps.has_power_profiles = interface_ok;
        if !interface_ok {
            // /proc/acpi/call present but nothing answered: not a usable backend.
            return (Backend::None, Capabilities::default());
        }

        (Backend::AcpiCall, caps)
    }

    // ── sysfs backend ──────────────────────────────────────────

    fn read_state_module(&self) -> FanState {
        let mut state = FanState {
            temp_cpu: plausible(self.read_sysfs_int("temp1_input"), 0, 150),
            temp_socket: plausible(self.read_sysfs_int("temp2_input"), 0, 150),
            fan1_rpm: plausible(self.read_sysfs_int("fan1_input"), 0, 20000),
            fan2_rpm: plausible(self.read_sysfs_int("fan2_input"), 0, 20000),
            duty_cpu: plausible(self.read_sysfs_int("pwm1"), 0, 100),
            ..Default::default()
        };
        let prof = self.read_sysfs_int("profile");
        if let Some(id) = prof.filter(|id| (PROFILE_MIN..=PROFILE_MAX).contains(id)) {
            state.profile = Some(id);
        }
        state
    }

    fn read_sysfs_int(&self, name: &str) -> Option<i64> {
        read_trim(&self.base.join(name))?.parse::<i64>().ok()
    }

    // ── acpi_call backend (/proc/acpi/call) ────────────────────

    fn read_state_acpi_call(&self) -> FanState {
        FanState {
            temp_cpu: plausible(self.wmbc_read(0xE1), 0, 150),
            temp_socket: plausible(self.wmbc_read(0xE2), 0, 150),
            fan1_rpm: plausible(self.wmbc_read(0xE4), 0, 20000),
            fan2_rpm: plausible(self.wmbc_read(0xE5), 0, 20000),
            duty_cpu: plausible(self.wmbc_read(0x46), 0, 100),
            // No known WMBC command to read current profile; leave as None.
            ..Default::default()
        }
    }

    /// Call WMBC (read) via `/proc/acpi/call` and parse the result.
    ///
    /// The AMW0 WMBC/WMBD methods take three integer arguments
    /// `(0, command, value)` (see the kernel module), so the leading `0`
    /// must be present.
    fn wmbc_read(&self, cmd: i64) -> Option<i64> {
        self.acpi_call(&format!("WMBC 0 {cmd} 0"))
    }

    /// Call WMBD (write) via `/proc/acpi/call` and parse the result.
    fn wmbd_write(&self, cmd: i64, val: i64) -> Option<i64> {
        self.acpi_call(&format!("WMBD 0 {cmd} {val}"))
    }

    /// Issue a command to `/proc/acpi/call` and parse its reply.
    ///
    /// acpi_call writes the command and exposes the result via the same file;
    /// the write+read pair is serialized with a process-wide lock.  Replies are
    /// typically hexadecimal (`0x...`), so parse with base 0.
    fn acpi_call(&self, cmd_str: &str) -> Option<i64> {
        let result = {
            let _guard = CALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if std::fs::write(&self.proc_call, cmd_str).is_err() {
                return None;
            }
            std::fs::read_to_string(&self.proc_call).ok()?
        };
        parse_call_reply(&result)
    }
}

impl Default for Acpi {
    fn default() -> Self {
        Self::new()
    }
}

/// Return `value` if it is a plausible sensor reading, else `None`.
///
/// Guards against EC error/invalid sentinels leaking into the UI as bogus
/// temperatures or fan speeds.
fn plausible(value: Option<i64>, lo: i64, hi: i64) -> Option<i64> {
    value.filter(|v| (lo..=hi).contains(v))
}

fn parse_call_reply(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if matches!(
        text.to_ascii_lowercase().as_str(),
        "none" | "not supported" | "error"
    ) {
        return None;
    }
    let value = parse_int_base0(text)?;
    // acpi_call uses all-ones as an error sentinel (32- and 64-bit).
    if value == -1 || value == u32::MAX as i64 {
        return None;
    }
    Some(value)
}

/// Parse like Python's `int(text, 0)`: optional sign, `0x` hex or leading `0`
/// octal, otherwise decimal.
fn parse_int_base0(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, rest) = if let Some(r) = text.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = text.strip_prefix('+') {
        (false, r)
    } else {
        (false, text)
    };
    let (radix, digits) = if let Some(r) = rest
        .strip_prefix("0x")
        .or_else(|| rest.strip_prefix("0X"))
    {
        (16, r)
    } else if rest.len() > 1 && rest.starts_with('0') {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    if digits.is_empty() {
        return None;
    }
    let value = u64::from_str_radix(digits, radix).ok()?;
    if negative {
        if value > i64::MAX as u64 + 1 {
            return None;
        }
        Some((value as i64).wrapping_neg())
    } else {
        i64::try_from(value).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gigamate-acpi-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_attr(base: &Path, name: &str, value: &str) {
        fs::write(base.join(name), format!("{value}\n")).unwrap();
    }

    fn controller(base: &Path) -> Acpi {
        // Keep acpi_call detection away from the real /proc/acpi/call.
        Acpi::with_paths(base.to_path_buf(), base.join("proc-call"))
    }

    #[test]
    fn reads_state_and_switches_profile() {
        let base = tree("state");
        write_attr(&base, "temp1_input", "65");
        write_attr(&base, "temp2_input", "55");
        write_attr(&base, "fan1_input", "3580");
        write_attr(&base, "pwm1", "45");
        write_attr(&base, "profile", "2");

        let acpi = controller(&base);
        assert!(acpi.available());
        let caps = acpi.capabilities();
        assert_eq!(caps.backend, "module");
        assert!(caps.has_temperature && caps.has_fan_rpm && caps.has_fan_duty);
        assert!(caps.has_power_profiles);
        assert_eq!(caps.fan_count, 1);

        let state = acpi.read_state().unwrap();
        assert_eq!(state.temp_cpu, Some(65));
        assert_eq!(state.temp_socket, Some(55));
        assert_eq!(state.fan1_rpm, Some(3580));
        assert_eq!(state.duty_cpu, Some(45));
        assert_eq!(state.profile, Some(2));

        assert_eq!(acpi.get_profile(), Some(2));
        assert!(acpi.set_profile(3));
        assert_eq!(fs::read_to_string(base.join("profile")).unwrap(), "3\n");
        assert_eq!(acpi.get_profile(), Some(3));

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn rejects_invalid_profiles() {
        let base = tree("invalid");
        write_attr(&base, "temp1_input", "50");
        write_attr(&base, "profile", "2");
        let acpi = controller(&base);

        assert!(!acpi.set_profile(4));
        assert!(!acpi.set_profile(-1));
        assert!(!acpi.set_profile(i64::MAX));
        assert_eq!(fs::read_to_string(base.join("profile")).unwrap(), "2\n");

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn clamps_implausible_readings() {
        let base = tree("implausible");
        write_attr(&base, "temp1_input", "250");
        write_attr(&base, "temp2_input", "not-a-number");
        write_attr(&base, "fan1_input", "20001");
        write_attr(&base, "pwm1", "101");
        write_attr(&base, "profile", "9");
        let acpi = controller(&base);

        assert!(acpi.available());
        let state = acpi.read_state().unwrap();
        assert_eq!(state.temp_cpu, None);
        assert_eq!(state.temp_socket, None);
        assert_eq!(state.fan1_rpm, None);
        assert_eq!(state.duty_cpu, None);
        assert_eq!(state.profile, None);
        assert_eq!(acpi.get_profile(), None);

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn empty_tree_is_unavailable() {
        let base = tree("empty");
        let acpi = controller(&base);

        assert!(!acpi.available());
        assert!(acpi.read_state().is_none());
        assert_eq!(acpi.get_profile(), None);
        assert!(!acpi.set_profile(1));
        assert_eq!(acpi.capabilities().backend, "none");

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn parses_acpi_call_replies() {
        assert_eq!(parse_call_reply("0x45"), Some(0x45));
        assert_eq!(parse_call_reply(" 3580\n"), Some(3580));
        assert_eq!(parse_call_reply("0x0"), Some(0));
        assert_eq!(parse_call_reply("none"), None);
        assert_eq!(parse_call_reply("Error"), None);
        assert_eq!(parse_call_reply("0xffffffff"), None);
        assert_eq!(parse_call_reply("0xffffffffffffffff"), None);
        assert_eq!(parse_call_reply("0xzz"), None);
    }
}
