//! Power policy schema and persistence for `gigamate-powerd`.
//!
//! `gigamate-core` owns user intent in `config.json["system_power"]` and pushes
//! it here through `org.gigamate.Power1.ApplyPolicy`. The daemon persists the
//! merged policy to `/var/lib/gigamate/power-policy.json` so it can apply power
//! settings at boot, before any user session logs in.
//!
//! The policy is a plain JSON object (thin setup, no serde):
//!
//! ```json
//! {
//!   "enabled": true,
//!   "own_ppd_dbus": true,
//!   "active_profile": "balanced",
//!   "ac":      { "cpu_epp": "performance", ... },
//!   "battery": { "cpu_epp": "power", ... },
//!   "profile_overrides": { "performance": { "cpu_epp": "performance", "cpu_boost": true } },
//!   "usb_exclude": ["1234:5678"],
//!   "pci_exclude": ["0000:03:00.0"],
//!   "display": { "enabled": true, "ac_hz": 165, "battery_hz": 60 }
//! }
//! ```

use std::path::Path;

use gigamate_common::config_store;
use gigamate_common::json::JsonValue;

pub const POLICY_PATH: &str = "/var/lib/gigamate/power-policy.json";
pub const POLICY_LOCK_PATH: &str = "/var/lib/gigamate/power-policy.lock";
pub const PROFILES: [&str; 3] = ["power-saver", "balanced", "performance"];

/// Per-profile CPU overrides layered on top of the AC/Battery section.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuOverride {
    pub epp: Option<String>,
    pub governor: Option<String>,
    pub boost: Option<bool>,
}

/// One AC or Battery section: the full set of managed knobs.
#[derive(Clone, Debug, PartialEq)]
pub struct PowerSection {
    pub cpu_epp: String,
    pub cpu_governor: String,
    pub cpu_boost: bool,
    pub wifi_ps: bool,
    pub pcie_aspm: String,
    pub pci_runtime_pm: bool,
    pub usb_autosuspend: bool,
    pub audio_ps: bool,
    pub kernel_vm: bool,
}

impl PowerSection {
    fn ac_defaults() -> Self {
        Self {
            cpu_epp: "performance".into(),
            // amd-pstate-epp drives EPP through the powersave governor; schedutil
            // is the safe fallback on Intel HWP systems.
            cpu_governor: "powersave".into(),
            cpu_boost: true,
            wifi_ps: false,
            pcie_aspm: "default".into(),
            pci_runtime_pm: false,
            usb_autosuspend: false,
            audio_ps: false,
            kernel_vm: true,
        }
    }

    fn battery_defaults() -> Self {
        Self {
            cpu_epp: "power".into(),
            cpu_governor: "powersave".into(),
            cpu_boost: false,
            wifi_ps: true,
            // `powersupersave` can cause Wi-Fi/NVMe latency spikes on some SKUs;
            // `powersave` is the safe battery default (plan §4).
            pcie_aspm: "powersave".into(),
            pci_runtime_pm: true,
            usb_autosuspend: true,
            audio_ps: true,
            kernel_vm: true,
        }
    }

    fn from_json(base: Self, value: Option<&JsonValue>) -> Self {
        let Some(v) = value else { return base };
        let mut out = base;
        if let Some(s) = v.get_str("cpu_epp") {
            out.cpu_epp = s.to_string();
        }
        if let Some(s) = v.get_str("cpu_governor") {
            out.cpu_governor = s.to_string();
        }
        if let Some(b) = v.get_bool("cpu_boost") {
            out.cpu_boost = b;
        }
        if let Some(b) = v.get_bool("wifi_ps") {
            out.wifi_ps = b;
        }
        if let Some(s) = v.get_str("pcie_aspm") {
            out.pcie_aspm = normalize_aspm(s);
        }
        if let Some(b) = v.get_bool("pci_runtime_pm") {
            out.pci_runtime_pm = b;
        }
        if let Some(b) = v.get_bool("usb_autosuspend") {
            out.usb_autosuspend = b;
        }
        if let Some(b) = v.get_bool("audio_ps") {
            out.audio_ps = b;
        }
        if let Some(b) = v.get_bool("kernel_vm") {
            out.kernel_vm = b;
        }
        out
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("cpu_epp", JsonValue::Str(self.cpu_epp.clone())),
            ("cpu_governor", JsonValue::Str(self.cpu_governor.clone())),
            ("cpu_boost", JsonValue::Bool(self.cpu_boost)),
            ("wifi_ps", JsonValue::Bool(self.wifi_ps)),
            ("pcie_aspm", JsonValue::Str(self.pcie_aspm.clone())),
            ("pci_runtime_pm", JsonValue::Bool(self.pci_runtime_pm)),
            ("usb_autosuspend", JsonValue::Bool(self.usb_autosuspend)),
            ("audio_ps", JsonValue::Bool(self.audio_ps)),
            ("kernel_vm", JsonValue::Bool(self.kernel_vm)),
        ])
    }
}

fn normalize_aspm(raw: &str) -> String {
    let v = raw.trim().to_ascii_lowercase();
    match v.as_str() {
        "default" | "powersave" | "powersupersave" | "performance" => v,
        _ => "powersave".into(),
    }
}

fn normalize_profile(raw: &str) -> String {
    let v = raw.trim().to_ascii_lowercase();
    if PROFILES.contains(&v.as_str()) {
        v
    } else {
        "balanced".into()
    }
}

fn string_list(value: Option<&JsonValue>) -> Vec<String> {
    let Some(JsonValue::Array(items)) = value else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if let JsonValue::Str(s) = item {
            let s = s.trim().to_ascii_lowercase();
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

/// Full daemon policy: AC/Battery sections, per-profile overrides, exclusions,
/// and the user-session display refresh intent mirrored here for status output.
#[derive(Clone, Debug, PartialEq)]
pub struct PowerPolicy {
    pub enabled: bool,
    pub own_ppd_dbus: bool,
    pub active_profile: String,
    pub ac: PowerSection,
    pub battery: PowerSection,
    pub profile_overrides: Vec<(String, CpuOverride)>,
    pub usb_exclude: Vec<String>,
    pub pci_exclude: Vec<String>,
    pub display_enabled: bool,
    pub display_ac_hz: Option<u32>,
    pub display_battery_hz: Option<u32>,
}

impl Default for PowerPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            own_ppd_dbus: true,
            active_profile: "balanced".into(),
            ac: PowerSection::ac_defaults(),
            battery: PowerSection::battery_defaults(),
            profile_overrides: vec![
                (
                    "power-saver".into(),
                    CpuOverride {
                        epp: Some("power".into()),
                        governor: None,
                        boost: Some(false),
                    },
                ),
                (
                    "performance".into(),
                    CpuOverride {
                        epp: Some("performance".into()),
                        governor: None,
                        boost: Some(true),
                    },
                ),
            ],
            usb_exclude: Vec::new(),
            pci_exclude: Vec::new(),
            display_enabled: false,
            display_ac_hz: None,
            display_battery_hz: Some(60),
        }
    }
}

impl PowerPolicy {
    /// Merge a JSON object (user config or persisted policy) over the defaults.
    pub fn from_json(value: &JsonValue) -> Self {
        Self::merge(Self::default(), value)
    }

    /// Merge a JSON object over an existing policy: keys absent from `value`
    /// keep their current value (the core pushes only user intent).
    pub fn merge(mut out: Self, value: &JsonValue) -> Self {
        if let Some(b) = value.get_bool("enabled") {
            out.enabled = b;
        }
        if let Some(b) = value.get_bool("own_ppd_dbus") {
            out.own_ppd_dbus = b;
        }
        if let Some(s) = value.get_str("active_profile") {
            out.active_profile = normalize_profile(s);
        }
        out.ac = PowerSection::from_json(out.ac, value.get("ac"));
        out.battery = PowerSection::from_json(out.battery, value.get("battery"));

        if let Some(overrides) = value.get("profile_overrides") {
            for profile in PROFILES {
                let Some(entry) = overrides.get(profile) else {
                    continue;
                };
                let ov = CpuOverride {
                    epp: entry.get_str("cpu_epp").map(str::to_string),
                    governor: entry.get_str("cpu_governor").map(str::to_string),
                    boost: entry.get_bool("cpu_boost"),
                };
                if ov != CpuOverride::default() {
                    if let Some(slot) = out.profile_overrides.iter_mut().find(|(p, _)| p == profile) {
                        slot.1 = ov;
                    } else {
                        out.profile_overrides.push((profile.to_string(), ov));
                    }
                }
            }
        }
        out.usb_exclude = string_list(value.get("usb_exclude"));
        out.pci_exclude = string_list(value.get("pci_exclude"));
        if let Some(display) = value.get("display") {
            if let Some(b) = display.get_bool("enabled") {
                out.display_enabled = b;
            }
            out.display_ac_hz = display
                .get_i64("ac_hz")
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0);
            out.display_battery_hz = display
                .get_i64("battery_hz")
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0);
        }
        out
    }

    pub fn to_json(&self) -> JsonValue {
        let overrides = self
            .profile_overrides
            .iter()
            .map(|(profile, ov)| {
                (
                    profile.clone(),
                    JsonValue::obj(vec![
                        (
                            "cpu_epp",
                            ov.epp.clone().map(JsonValue::Str).unwrap_or(JsonValue::Null),
                        ),
                        (
                            "cpu_governor",
                            ov.governor
                                .clone()
                                .map(JsonValue::Str)
                                .unwrap_or(JsonValue::Null),
                        ),
                        (
                            "cpu_boost",
                            ov.boost.map(JsonValue::Bool).unwrap_or(JsonValue::Null),
                        ),
                    ]),
                )
            })
            .collect();
        JsonValue::obj(vec![
            ("enabled", JsonValue::Bool(self.enabled)),
            ("own_ppd_dbus", JsonValue::Bool(self.own_ppd_dbus)),
            (
                "active_profile",
                JsonValue::Str(self.active_profile.clone()),
            ),
            ("ac", self.ac.to_json()),
            ("battery", self.battery.to_json()),
            ("profile_overrides", JsonValue::Object(overrides)),
            (
                "usb_exclude",
                JsonValue::Array(self.usb_exclude.iter().cloned().map(JsonValue::Str).collect()),
            ),
            (
                "pci_exclude",
                JsonValue::Array(self.pci_exclude.iter().cloned().map(JsonValue::Str).collect()),
            ),
            (
                "display",
                JsonValue::obj(vec![
                    ("enabled", JsonValue::Bool(self.display_enabled)),
                    (
                        "ac_hz",
                        self.display_ac_hz
                            .map(|v| JsonValue::Int(v as i64))
                            .unwrap_or(JsonValue::Null),
                    ),
                    (
                        "battery_hz",
                        self.display_battery_hz
                            .map(|v| JsonValue::Int(v as i64))
                            .unwrap_or(JsonValue::Null),
                    ),
                ]),
            ),
        ])
    }

    /// Section for the current power source with the active profile's CPU
    /// overrides layered on top.
    pub fn effective_section(&self, ac: bool, profile: &str) -> PowerSection {
        let mut out = if ac { self.ac.clone() } else { self.battery.clone() };
        if let Some((_, ov)) = self.profile_overrides.iter().find(|(p, _)| p == profile) {
            if let Some(epp) = &ov.epp {
                out.cpu_epp = epp.clone();
            }
            if let Some(gov) = &ov.governor {
                out.cpu_governor = gov.clone();
            }
            if let Some(boost) = ov.boost {
                out.cpu_boost = boost;
            }
        }
        out
    }

    /// Load the persisted policy, falling back to defaults.
    pub fn load() -> Self {
        let cfg = config_store::load_config_at(Path::new(POLICY_PATH));
        Self::from_json(&cfg)
    }

    /// Atomically persist the policy (best effort: boot default still applies
    /// if the daemon runs unprivileged in a dev checkout).
    pub fn save(&self) -> Result<(), String> {
        config_store::update_config_at(
            Path::new(POLICY_PATH),
            Path::new(POLICY_LOCK_PATH),
            |cfg| *cfg = self.to_json(),
        )
        .map(|_| ())
    }
}
