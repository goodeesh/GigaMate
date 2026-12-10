//! Power policy schema and persistence for `gigamate-powerd`.
//!
//! `gigamate-core` owns user intent in `config.json["system_power"]` and pushes
//! it here through `org.gigamate.Power1.ApplyPolicy`. The daemon persists the
//! merged policy to `/var/lib/gigamate/power-policy.json` so it can apply power
//! settings at boot, before any user session logs in.
//!
//! The policy is profile-first (ACPI profile id is the primary axis), with an
//! optional per-profile AC/Battery split:
//!
//! ```json
//! {
//!   "enabled": true,
//!   "own_ppd_dbus": true,
//!   "active_profile_id": 1,
//!   "profiles": {
//!     "0": { "split_ac_dc": false,
//!            "common":  { "cpu_epp": "power", ... },
//!            "ac":      { "cpu_epp": "power", ... },
//!            "battery": { "cpu_epp": "power", ... } },
//!     "1": { "split_ac_dc": false, "...": "..." }
//!   },
//!   "usb_exclude": ["1234:5678"],
//!   "pci_exclude": ["0000:03:00.0"]
//! }
//! ```
//!
//! Display refresh-rate intent is owned by `gigamate-core`
//! (`config.json["system_power"]` per-profile `display_hz`), not by this
//! policy; the legacy top-level `display` block is not read or written.
//! Legacy v1 keys are tolerated on load: `active_profile` (PPD name string)
//! is migrated to `active_profile_id`, and `ac` / `battery` /
//! `profile_overrides` / `display` are ignored in favour of the seeded
//! per-profile defaults, so old persisted files still parse.

use std::collections::BTreeMap;
use std::path::Path;

use gigamate_common::config_store;
use gigamate_common::json::JsonValue;

pub const POLICY_PATH: &str = "/var/lib/gigamate/power-policy.json";
pub const POLICY_LOCK_PATH: &str = "/var/lib/gigamate/power-policy.lock";

/// `UPower.PowerProfiles` names served over D-Bus, mapped to ACPI profile
/// ids 0/1/2 by [`profile_id_for_ppd`]. Kept for the PPD compatibility
/// interface; ids >= 3 have no distinct PPD name and report as performance.
pub const PROFILES: [&str; 3] = ["power-saver", "balanced", "performance"];

/// D-Bus (PPD) profile name for an ACPI profile id.
pub fn ppd_name_for_id(id: i64) -> &'static str {
    match id {
        0 => "power-saver",
        2 => "performance",
        id if id >= 3 => "performance",
        _ => "balanced",
    }
}

/// ACPI profile id for a D-Bus (PPD) profile name.
pub fn profile_id_for_ppd(name: &str) -> Option<i64> {
    match name {
        "power-saver" => Some(0),
        "balanced" => Some(1),
        "performance" => Some(2),
        _ => None,
    }
}

/// The full set of managed knobs for one profile (or one AC/Battery split of
/// a profile). Missing fields fall back to the supplied base config (the
/// profile's own defaults when loading, the current value when merging).
#[derive(Clone, Debug, PartialEq)]
pub struct KnobProfileConfig {
    pub cpu_epp: String,
    pub cpu_governor: String,
    pub cpu_boost: bool,
    /// `None` (or `0` / `null` on the wire) means hardware max / unlimited.
    pub cpu_max_freq_khz: Option<u32>,
    pub wifi_ps: bool,
    pub pcie_aspm: String,
    /// `true` = `"auto"`, `false` = `"on"`.
    pub pci_runtime_pm: bool,
    /// `true` = `"auto"`, `false` = `"on"`.
    pub usb_autosuspend: bool,
    /// `true` = `1`, `false` = `0`.
    pub audio_ps: bool,
    pub kernel_vm: bool,
    /// AMDGPU ABM level `0..=4`; `None` leaves the hardware untouched.
    pub amdgpu_abm: Option<u8>,
}

impl Default for KnobProfileConfig {
    fn default() -> Self {
        Self::balanced()
    }
}

impl KnobProfileConfig {
    fn quiet() -> Self {
        Self {
            cpu_epp: "power".into(),
            cpu_governor: "powersave".into(),
            cpu_boost: false,
            cpu_max_freq_khz: None,
            wifi_ps: true,
            // `powersupersave` can cause Wi-Fi/NVMe latency spikes on some
            // SKUs; `powersave` is the safe quiet default.
            pcie_aspm: "powersave".into(),
            pci_runtime_pm: true,
            usb_autosuspend: true,
            audio_ps: true,
            kernel_vm: true,
            amdgpu_abm: None,
        }
    }

    fn balanced() -> Self {
        Self {
            cpu_epp: "balance_power".into(),
            // amd-pstate-epp drives EPP through the powersave governor; schedutil
            // is the safe fallback on Intel HWP systems.
            cpu_governor: "powersave".into(),
            cpu_boost: true,
            cpu_max_freq_khz: None,
            wifi_ps: false,
            pcie_aspm: "default".into(),
            pci_runtime_pm: false,
            usb_autosuspend: false,
            audio_ps: false,
            kernel_vm: true,
            amdgpu_abm: None,
        }
    }

    fn performance() -> Self {
        Self {
            cpu_epp: "performance".into(),
            // Decision: keep the `powersave` governor (amd-pstate-epp style).
            // On amd-pstate-epp the EPP=performance selection already drives
            // maximum performance and `powersave` is the governor that honours
            // EPP; it is also the safe fallback on Intel HWP systems.
            cpu_governor: "powersave".into(),
            cpu_boost: true,
            cpu_max_freq_khz: None,
            wifi_ps: false,
            pcie_aspm: "performance".into(),
            pci_runtime_pm: false,
            usb_autosuspend: false,
            audio_ps: false,
            kernel_vm: false,
            amdgpu_abm: None,
        }
    }

    fn gaming() -> Self {
        Self {
            amdgpu_abm: Some(0),
            ..Self::performance()
        }
    }

    /// Sensible per-profile defaults: `0` Quiet, `1` Balanced,
    /// `2` Performance, `3+` Gaming/Turbo (performance-like). Any other
    /// (unknown) id also falls back to the performance-like gaming config.
    pub fn default_for(id: i64) -> Self {
        match id {
            0 => Self::quiet(),
            1 => Self::balanced(),
            2 => Self::performance(),
            _ => Self::gaming(),
        }
    }

    fn normalize(&mut self) {
        self.pcie_aspm = normalize_aspm(&self.pcie_aspm);
        self.cpu_max_freq_khz = self.cpu_max_freq_khz.filter(|v| *v > 0);
        self.amdgpu_abm = self.amdgpu_abm.filter(|v| *v <= 4);
    }

    /// Overlay the fields present in `value` on `base`; absent fields keep
    /// the base value. Explicit `null` clears the optional fields.
    fn from_json_with_base(base: Self, value: Option<&JsonValue>) -> Self {
        let Some(v) = value else { return base };
        if v.as_object().is_none() {
            return base;
        }
        let mut out = base;
        if let Some(s) = v.get_str("cpu_epp") {
            let s = s.trim();
            if !s.is_empty() {
                out.cpu_epp = s.to_string();
            }
        }
        if let Some(s) = v.get_str("cpu_governor") {
            let s = s.trim();
            if !s.is_empty() {
                out.cpu_governor = s.to_string();
            }
        }
        if let Some(b) = v.get_bool("cpu_boost") {
            out.cpu_boost = b;
        }
        match v.get("cpu_max_freq_khz") {
            Some(JsonValue::Null) => out.cpu_max_freq_khz = None,
            _ => {
                if let Some(n) = v.get_i64("cpu_max_freq_khz") {
                    out.cpu_max_freq_khz =
                        u32::try_from(n).ok().filter(|v| *v > 0);
                }
            }
        }
        if let Some(b) = v.get_bool("wifi_ps") {
            out.wifi_ps = b;
        }
        if let Some(s) = v.get_str("pcie_aspm") {
            if !s.trim().is_empty() {
                out.pcie_aspm = normalize_aspm(s);
            }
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
        match v.get("amdgpu_abm") {
            Some(JsonValue::Null) => out.amdgpu_abm = None,
            Some(JsonValue::Int(n)) => {
                out.amdgpu_abm = u8::try_from(*n).ok().filter(|v| *v <= 4);
            }
            Some(JsonValue::Float(f)) if f.is_finite() => {
                out.amdgpu_abm =
                    u8::try_from(*f as i64).ok().filter(|v| *v <= 4);
            }
            _ => {}
        }
        out.normalize();
        out
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("cpu_epp", JsonValue::Str(self.cpu_epp.clone())),
            ("cpu_governor", JsonValue::Str(self.cpu_governor.clone())),
            ("cpu_boost", JsonValue::Bool(self.cpu_boost)),
            (
                "cpu_max_freq_khz",
                self.cpu_max_freq_khz
                    .map(|v| JsonValue::Int(v as i64))
                    .unwrap_or(JsonValue::Null),
            ),
            ("wifi_ps", JsonValue::Bool(self.wifi_ps)),
            ("pcie_aspm", JsonValue::Str(self.pcie_aspm.clone())),
            ("pci_runtime_pm", JsonValue::Bool(self.pci_runtime_pm)),
            ("usb_autosuspend", JsonValue::Bool(self.usb_autosuspend)),
            ("audio_ps", JsonValue::Bool(self.audio_ps)),
            ("kernel_vm", JsonValue::Bool(self.kernel_vm)),
            (
                "amdgpu_abm",
                self.amdgpu_abm
                    .map(|v| JsonValue::Int(v as i64))
                    .unwrap_or(JsonValue::Null),
            ),
        ])
    }
}

/// One ACPI profile's power tuning: a single `common` config, or separate
/// `ac` / `battery` configs when `split_ac_dc` is set.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfilePowerEntry {
    pub split_ac_dc: bool,
    pub common: KnobProfileConfig,
    pub ac: KnobProfileConfig,
    pub battery: KnobProfileConfig,
}

impl Default for ProfilePowerEntry {
    fn default() -> Self {
        Self::default_for(1)
    }
}

impl ProfilePowerEntry {
    /// Defaults seeded from the profile's default config in all three slots,
    /// so toggling `split_ac_dc` later starts from the common values.
    pub fn default_for(id: i64) -> Self {
        let config = KnobProfileConfig::default_for(id);
        Self {
            split_ac_dc: false,
            common: config.clone(),
            ac: config.clone(),
            battery: config,
        }
    }

    fn normalize(&mut self) {
        self.common.normalize();
        self.ac.normalize();
        self.battery.normalize();
    }

    /// Overlay the fields present in `value` on `base` (see
    /// [`KnobProfileConfig::from_json_with_base`]).
    fn from_json_with_base(base: Self, value: Option<&JsonValue>) -> Self {
        let Some(v) = value else { return base };
        if v.as_object().is_none() {
            return base;
        }
        Self {
            split_ac_dc: v.get_bool("split_ac_dc").unwrap_or(base.split_ac_dc),
            common: KnobProfileConfig::from_json_with_base(base.common, v.get("common")),
            ac: KnobProfileConfig::from_json_with_base(base.ac, v.get("ac")),
            battery: KnobProfileConfig::from_json_with_base(
                base.battery,
                v.get("battery"),
            ),
        }
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("split_ac_dc", JsonValue::Bool(self.split_ac_dc)),
            ("common", self.common.to_json()),
            ("ac", self.ac.to_json()),
            ("battery", self.battery.to_json()),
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

fn normalize_list(list: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let item = item.trim().to_ascii_lowercase();
        if !item.is_empty() && !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn string_list(value: Option<&JsonValue>) -> Vec<String> {
    let Some(JsonValue::Array(items)) = value else {
        return Vec::new();
    };
    normalize_list(
        items
            .iter()
            .filter_map(|item| match item {
                JsonValue::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
    )
}

fn default_profiles() -> BTreeMap<String, ProfilePowerEntry> {
    (0..=3)
        .map(|id| (id.to_string(), ProfilePowerEntry::default_for(id)))
        .collect()
}

/// Full daemon policy: per-profile knob configs keyed by ACPI profile id,
/// global hardware exclusions, and engine feature toggles.
#[derive(Clone, Debug, PartialEq)]
pub struct PowerPolicy {
    pub enabled: bool,
    pub own_ppd_dbus: bool,
    pub active_profile_id: i64,
    pub profiles: BTreeMap<String, ProfilePowerEntry>,
    pub usb_exclude: Vec<String>,
    pub pci_exclude: Vec<String>,
}

impl Default for PowerPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            own_ppd_dbus: true,
            active_profile_id: 1,
            profiles: default_profiles(),
            usb_exclude: Vec::new(),
            pci_exclude: Vec::new(),
        }
    }
}

impl PowerPolicy {
    /// Build a policy from a JSON object over the defaults: missing fields
    /// fall back to the seeded per-profile defaults, unknown/legacy keys are
    /// ignored (except `active_profile`, migrated to `active_profile_id`).
    pub fn from_json(value: &JsonValue) -> Self {
        let mut out = Self::default();
        out.apply_json(value);
        out.normalize();
        out
    }

    /// Merge a JSON object over an existing policy via recursive JSON
    /// deep-merge: keys absent from the patch (including sibling knobs,
    /// other profiles and the exclusion lists) keep their current value.
    pub fn merge(base: Self, patch: &JsonValue) -> Self {
        let mut merged = base.to_json();
        merged.deep_merge(patch.clone());
        Self::from_json(&merged)
    }

    /// Overlay the keys present in `value` on `self`.
    fn apply_json(&mut self, value: &JsonValue) {
        if value.as_object().is_none() {
            return;
        }
        if let Some(b) = value.get_bool("enabled") {
            self.enabled = b;
        }
        if let Some(b) = value.get_bool("own_ppd_dbus") {
            self.own_ppd_dbus = b;
        }
        if let Some(id) = value.get_i64("active_profile_id") {
            self.active_profile_id = id;
        }
        // Legacy v1 name migrates over the id when present (new JSON never
        // writes `active_profile`, so this only fires for legacy inputs).
        if let Some(name) = value.get_str("active_profile") {
            if let Some(id) = profile_id_for_ppd(name.trim()) {
                self.active_profile_id = id;
            }
        }
        if let Some(profiles) = value.get("profiles").and_then(JsonValue::as_object) {
            for (key, entry_value) in profiles {
                let Ok(id) = key.trim().parse::<i64>() else {
                    continue;
                };
                let base = self
                    .profiles
                    .get(key.as_str())
                    .cloned()
                    .unwrap_or_else(|| ProfilePowerEntry::default_for(id));
                let entry =
                    ProfilePowerEntry::from_json_with_base(base, Some(entry_value));
                self.profiles.insert(key.clone(), entry);
            }
        }
        // Legacy top-level `ac` / `battery` / `profile_overrides` / `display`
        // keys are deliberately ignored (see module docs).
        if value.get("usb_exclude").is_some() {
            self.usb_exclude = string_list(value.get("usb_exclude"));
        }
        if value.get("pci_exclude").is_some() {
            self.pci_exclude = string_list(value.get("pci_exclude"));
        }
    }

    fn normalize(&mut self) {
        if self.active_profile_id < 0 {
            self.active_profile_id = 1;
        }
        for id in 0..=3 {
            self.profiles
                .entry(id.to_string())
                .or_insert_with(|| ProfilePowerEntry::default_for(id));
        }
        for entry in self.profiles.values_mut() {
            entry.normalize();
        }
        self.usb_exclude = normalize_list(std::mem::take(&mut self.usb_exclude));
        self.pci_exclude = normalize_list(std::mem::take(&mut self.pci_exclude));
    }

    pub fn to_json(&self) -> JsonValue {
        JsonValue::obj(vec![
            ("enabled", JsonValue::Bool(self.enabled)),
            ("own_ppd_dbus", JsonValue::Bool(self.own_ppd_dbus)),
            (
                "active_profile_id",
                JsonValue::Int(self.active_profile_id),
            ),
            (
                "profiles",
                JsonValue::Object(
                    self.profiles
                        .iter()
                        .map(|(id, entry)| (id.clone(), entry.to_json()))
                        .collect(),
                ),
            ),
            (
                "usb_exclude",
                JsonValue::Array(self.usb_exclude.iter().cloned().map(JsonValue::Str).collect()),
            ),
            (
                "pci_exclude",
                JsonValue::Array(self.pci_exclude.iter().cloned().map(JsonValue::Str).collect()),
            ),
        ])
    }

    /// Knob config for `profile_id` and power source: the profile's
    /// `common` config unless `split_ac_dc` selects `ac` / `battery`.
    /// Falls back to [`KnobProfileConfig::default_for`] when the id has no
    /// entry (normally unreachable: [`Self::from_json`] seeds ids `0..=3`).
    pub fn effective_knobs_for(&self, profile_id: i64, ac_online: bool) -> KnobProfileConfig {
        let Some(entry) = self.profiles.get(&profile_id.to_string()) else {
            return KnobProfileConfig::default_for(profile_id);
        };
        if entry.split_ac_dc {
            if ac_online {
                entry.ac.clone()
            } else {
                entry.battery.clone()
            }
        } else {
            entry.common.clone()
        }
    }

    /// Knob config for the active profile and power source.
    pub fn effective_knobs(&self, ac_online: bool) -> KnobProfileConfig {
        self.effective_knobs_for(self.active_profile_id, ac_online)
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
