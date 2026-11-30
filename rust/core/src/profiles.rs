//! ACPI power-profile discovery (port of `power_limits.discover_acpi_profiles`).
//!
//! The BIOS describes the supported modes in the WMBD(0xED) AML blob exposed as
//! `wmbd_aml` by the kernel module. Only the mode markers matter for names and
//! descriptions, so this module scans for the same `LEqual` markers the Python
//! source uses and maps the resulting id set onto the known presets.

use crate::acpi::GIGAMATE_ACPI_SYSFS;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileInfo {
    pub id: i64,
    pub name: String,
    pub description: String,
}

fn info(id: i64, name: &str, description: &str) -> ProfileInfo {
    ProfileInfo {
        id,
        name: name.to_string(),
        description: description.to_string(),
    }
}

/// `_PROFILE_PRESETS`, keyed by the sorted discovered id list.
fn preset(ids: &[i64]) -> Option<Vec<ProfileInfo>> {
    match ids {
        [0, 1] => Some(vec![
            info(0, "Quiet", "Low fan noise, capped GPU power"),
            info(1, "Performance", "High performance, more fan noise"),
        ]),
        [0, 1, 2] => Some(vec![
            info(0, "Eco", "Lowest power and quietest fans"),
            info(1, "Balanced", "Balanced performance and noise"),
            info(2, "Boost", "Maximum power and cooling"),
        ]),
        [0, 1, 2, 3] => Some(vec![
            info(0, "Quiet", "Low fan noise, capped GPU power"),
            info(1, "Balanced", "Balanced performance and noise"),
            info(2, "Performance", "High performance, more fan noise"),
            info(3, "Gaming", "Maximum GPU power and cooling"),
        ]),
        _ => None,
    }
}

/// One marker per mode id (`_MODE_MARKER_RES`): `LEqual (LocalX/ArgX, <value>)`.
fn has_marker(buf: &[u8], mode_id: i64) -> bool {
    let value: &[u8] = match mode_id {
        0 => &[0x00],
        1 => &[0x01],
        2 => &[0x0a, 0x02],
        3 => &[0x0a, 0x03],
        _ => return false,
    };
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] == 0x93 && (0x60..=0x6e).contains(&buf[i + 1]) {
            let rest = &buf[i + 2..];
            if rest.starts_with(value) {
                return true;
            }
            // Zero/One are also encoded as `0x0a 0x00` / `0x0a 0x01`.
            if value.len() == 1 && rest.starts_with(&[0x0a, value[0]]) {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// `parse_wmbd_0xed_aml` + `discover_acpi_profiles`. Returns an empty list when
/// the blob is absent or does not expose at least Quiet and Balanced.
pub fn discover_from_aml(aml: &[u8]) -> Vec<ProfileInfo> {
    let Some(idx) = aml.windows(2).position(|w| w == [0x0a, 0xed]) else {
        return Vec::new();
    };
    let buf = &aml[idx..];
    let ids: Vec<i64> = (0..=3).filter(|id| has_marker(buf, *id)).collect();
    if ids.len() < 2 || !ids.contains(&0) || !ids.contains(&1) {
        return Vec::new();
    }
    if let Some(list) = preset(&ids) {
        return list;
    }
    let base = preset(&[0, 1, 2, 3]).unwrap_or_default();
    ids.iter()
        .map(|id| {
            base.iter().find(|p| p.id == *id).cloned().unwrap_or_else(|| {
                info(
                    *id,
                    &format!("Profile {id}"),
                    &format!("ACPI power profile {id}"),
                )
            })
        })
        .collect()
}

pub fn discover() -> Vec<ProfileInfo> {
    let path = std::path::Path::new(GIGAMATE_ACPI_SYSFS).join("wmbd_aml");
    match std::fs::read(path) {
        Ok(aml) => discover_from_aml(&aml),
        Err(_) => Vec::new(),
    }
}

/// Display name for a profile id, falling back to the numeric label.
pub fn name_for(profiles: &[ProfileInfo], id: i64) -> String {
    profiles
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| format!("Profile {id}"))
}

/// Description for a profile id (empty when unknown).
pub fn description_for(profiles: &[ProfileInfo], id: i64) -> String {
    profiles
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.description.clone())
        .unwrap_or_default()
}

/// `config.enabled_acpi_profiles`: drop disabled ids but never return empty
/// while the BIOS exposes any profile.
pub fn enabled_ids(discovered: &[i64], disabled: &[i64]) -> Vec<i64> {
    let filtered: Vec<i64> = discovered
        .iter()
        .copied()
        .filter(|id| !disabled.contains(id))
        .collect();
    if filtered.is_empty() {
        discovered.to_vec()
    } else {
        filtered
    }
}

/// `daemon.cycle_profile_hotkey`: next id in the candidate list, wrapping to
/// the first. An unknown current profile restarts at the first candidate.
pub fn next_profile(candidates: &[i64], current: Option<i64>) -> Option<i64> {
    if candidates.is_empty() {
        return None;
    }
    match current.and_then(|c| candidates.iter().position(|p| *p == c)) {
        Some(idx) => Some(candidates[(idx + 1) % candidates.len()]),
        None => Some(candidates[0]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(values: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = vec![0x5b, 0x82, 0x0a, 0xed];
        for (local, value) in values {
            out.extend_from_slice(&[0x93, *local]);
            out.extend_from_slice(value);
            out.push(0x00);
        }
        out
    }

    #[test]
    fn discovers_two_profile_preset() {
        let aml = blob(&[(0x60, &[0x00]), (0x61, &[0x01])]);
        let list = discover_from_aml(&aml);
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].name, "Performance");
    }

    #[test]
    fn discovers_four_profile_preset_and_extra_ids() {
        let aml = blob(&[
            (0x60, &[0x0a, 0x00]),
            (0x61, &[0x0a, 0x01]),
            (0x62, &[0x0a, 0x02]),
            (0x63, &[0x0a, 0x03]),
        ]);
        let list = discover_from_aml(&aml);
        assert_eq!(list.len(), 4);
        assert_eq!(list[2].name, "Performance");

        let three = blob(&[(0x60, &[0x00]), (0x61, &[0x01]), (0x63, &[0x0a, 0x03])]);
        let list = discover_from_aml(&three);
        assert_eq!(list.len(), 3);
        assert_eq!(list[2].name, "Gaming");
    }

    #[test]
    fn names_unknown_extra_ids_numerically() {
        let aml = blob(&[(0x60, &[0x00]), (0x61, &[0x01]), (0x6e, &[0x0a, 0x05])]);
        // Mode 5 has no marker rule, so the id set stays the known pair.
        let list = discover_from_aml(&aml);
        assert_eq!(list.len(), 2);
        assert_eq!(name_for(&list, 5), "Profile 5");
    }

    #[test]
    fn enabled_ids_keep_at_least_one() {
        assert_eq!(enabled_ids(&[0, 1, 2, 3], &[3]), vec![0, 1, 2]);
        assert_eq!(enabled_ids(&[0, 1], &[0, 1]), vec![0, 1]);
        assert_eq!(enabled_ids(&[0, 1], &[5]), vec![0, 1]);
        assert!(enabled_ids(&[], &[0]).is_empty());
    }

    #[test]
    fn cycle_wraps_and_restarts_on_unknown_current() {
        assert_eq!(next_profile(&[0, 1, 2], Some(1)), Some(2));
        assert_eq!(next_profile(&[0, 1, 2], Some(2)), Some(0));
        assert_eq!(next_profile(&[0, 1, 2], Some(9)), Some(0));
        assert_eq!(next_profile(&[0, 1, 2], None), Some(0));
        assert_eq!(next_profile(&[], Some(1)), None);
    }

    #[test]
    fn rejects_blobs_without_quiet_and_balanced() {
        assert!(discover_from_aml(b"").is_empty());
        assert!(discover_from_aml(&blob(&[(0x61, &[0x01]), (0x62, &[0x0a, 0x02])])).is_empty());
    }
}
