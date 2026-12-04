//! Single-owner configuration persistence with `flock(2)`, atomic writes,
//! `0o600` permissions, and `.bak` recovery (zero external crates).

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::json::JsonValue;
use crate::world;

extern "C" {
    fn flock(fd: i32, op: i32) -> i32;
}

const LOCK_EX: i32 = 2;
const LOCK_UN: i32 = 8;

/// Game-triggered profile settings, with defaults for configs written before
/// game mode existed. Names are trimmed and deduplicated case-insensitively.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameModeConfig {
    pub enabled: bool,
    pub mode_id: i64,
    pub names: Vec<String>,
    pub ac_only: bool,
}

fn normalized_game_names(value: Option<&JsonValue>) -> Vec<String> {
    let Some(JsonValue::Array(items)) = value else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut seen = Vec::new();
    for item in items {
        let JsonValue::Str(raw) = item else {
            continue;
        };
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        let folded = name.to_lowercase();
        if seen.contains(&folded) {
            continue;
        }
        seen.push(folded);
        names.push(name.to_string());
    }
    names
}

pub fn game_mode_config(cfg: &JsonValue) -> GameModeConfig {
    GameModeConfig {
        enabled: cfg.get_bool("game_mode_enabled").unwrap_or(false),
        mode_id: cfg
            .get_i64("game_mode_id")
            .filter(|id| (0..=3).contains(id))
            .unwrap_or(3),
        names: normalized_game_names(cfg.get("game_names")),
        ac_only: cfg.get_bool("game_mode_ac_only").unwrap_or(false),
    }
}

struct FlockGuard {
    file: File,
}

impl FlockGuard {
    fn lock_exclusive(lock_path: &Path) -> Result<Self, String> {
        if let Some(parent) = lock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create lock dir {}: {e}", parent.display()))?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(lock_path)
            .map_err(|e| format!("open lock {}: {e}", lock_path.display()))?;
        let fd = file.as_raw_fd();
        loop {
            let rc = unsafe { flock(fd, LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("flock {}: {err}", lock_path.display()));
        }
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        unsafe {
            flock(self.file.as_raw_fd(), LOCK_UN);
        }
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn parse_object_file(path: &Path) -> Option<JsonValue> {
    let text = fs::read_to_string(path).ok()?;
    match JsonValue::parse(&text) {
        Some(obj @ JsonValue::Object(_)) => Some(obj),
        _ => None,
    }
}

/// Load a JSON config object from `path`, falling back to `<path>.bak` if `path`
/// is missing, corrupt, or not a JSON object. Returns an empty JSON object if
/// neither file parses as an object.
pub fn load_config_at(path: &Path) -> JsonValue {
    parse_object_file(path)
        .or_else(|| parse_object_file(&append_suffix(path, ".bak")))
        .unwrap_or_else(|| JsonValue::Object(Vec::new()))
}

/// Load the default GigaMate config from `world::config_path()`.
pub fn load_config() -> JsonValue {
    load_config_at(&world::config_path())
}

/// Atomically mutate and persist a JSON config file under an exclusive `flock`.
///
/// 1. Ensures parent directories for `path` and `lock_path` exist.
/// 2. Acquires `flock(LOCK_EX)` on `lock_path` for the duration of the call.
/// 3. Loads the current config via `load_config_at(path)`.
/// 4. Applies `mutator(&mut cfg)`.
/// 5. Best-effort copies existing `path` to `<path>.bak` with `0o600` mode.
/// 6. Writes `cfg.render() + "\n"` to `<path>.tmp` with `0o600` mode, calls
///    `sync_all()`, and atomically renames `<path>.tmp` -> `path`.
pub fn update_config_at<F>(
    path: &Path,
    lock_path: &Path,
    mutator: F,
) -> Result<JsonValue, String>
where
    F: FnOnce(&mut JsonValue),
{
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create config dir {}: {e}", parent.display()))?;
        }
    }

    let _guard = FlockGuard::lock_exclusive(lock_path)?;

    let mut cfg = load_config_at(path);
    mutator(&mut cfg);

    let bak = append_suffix(path, ".bak");
    if path.exists() && fs::copy(path, &bak).is_ok() {
        let _ = fs::set_permissions(&bak, Permissions::from_mode(0o600));
    }

    let tmp = append_suffix(path, ".tmp");
    let rendered = format!("{}\n", cfg.render());
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("open tmp {}: {e}", tmp.display()))?;
        fs::set_permissions(&tmp, Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod tmp {}: {e}", tmp.display()))?;
        f.write_all(rendered.as_bytes())
            .map_err(|e| format!("write tmp {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("sync tmp {}: {e}", tmp.display()))?;
    }

    fs::rename(&tmp, path).map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), path.display()))?;

    Ok(cfg)
}

/// Atomically mutate and persist the default GigaMate config.
pub fn update_config<F>(mutator: F) -> Result<JsonValue, String>
where
    F: FnOnce(&mut JsonValue),
{
    update_config_at(&world::config_path(), &world::config_lock_path(), mutator)
}

/// Shallow-merge all `(k, v)` pairs from `patch` (when it is a JSON object)
/// into the config at `path` under `lock_path`.
pub fn patch_config_at(
    path: &Path,
    lock_path: &Path,
    patch: &JsonValue,
) -> Result<JsonValue, String> {
    update_config_at(path, lock_path, |cfg| {
        let Some(patch_pairs) = patch.as_object() else {
            return;
        };
        if cfg.as_object_mut().is_none() {
            *cfg = JsonValue::Object(Vec::new());
        }
        if let Some(pairs) = cfg.as_object_mut() {
            for (k, v) in patch_pairs {
                let value = if k == "game_names" {
                    JsonValue::Array(
                        normalized_game_names(Some(v))
                            .into_iter()
                            .map(JsonValue::Str)
                            .collect(),
                    )
                } else {
                    v.clone()
                };
                if let Some(slot) = pairs.iter_mut().find(|(ek, _)| ek == k) {
                    slot.1 = value;
                } else {
                    pairs.push((k.clone(), value));
                }
            }
        }
    })
}

/// Shallow-merge all `(k, v)` pairs from `patch` into the default GigaMate config.
pub fn patch_config(patch: &JsonValue) -> Result<JsonValue, String> {
    patch_config_at(&world::config_path(), &world::config_lock_path(), patch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gigamate-config-store-{}-{}-{}",
            label,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_and_mode_0600() {
        let dir = unique_dir("atomic-mode");
        let cfg_path = dir.join("nested").join("config.json");
        let lock_path = dir.join("nested").join("config.lock");

        let written = update_config_at(&cfg_path, &lock_path, |cfg| {
            cfg.as_object_mut()
                .unwrap()
                .push(("acpi_profile".into(), JsonValue::Int(2)));
        })
        .expect("first update succeeds");

        assert_eq!(written.get_i64("acpi_profile"), Some(2));
        assert!(cfg_path.exists());
        assert!(!append_suffix(&cfg_path, ".tmp").exists());

        let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let raw = fs::read_to_string(&cfg_path).unwrap();
        assert!(raw.ends_with('\n'));
        assert_eq!(load_config_at(&cfg_path).get_i64("acpi_profile"), Some(2));

        // Second update creates .bak with 0o600 containing the previous version.
        update_config_at(&cfg_path, &lock_path, |cfg| {
            let pairs = cfg.as_object_mut().unwrap();
            pairs.iter_mut().find(|(k, _)| k == "acpi_profile").unwrap().1 = JsonValue::Int(1);
        })
        .expect("second update succeeds");

        let bak_path = append_suffix(&cfg_path, ".bak");
        assert!(bak_path.exists());
        let bak_mode = fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(bak_mode, 0o600);
        assert_eq!(
            parse_object_file(&bak_path).and_then(|v| v.get_i64("acpi_profile")),
            Some(2)
        );
        assert_eq!(load_config_at(&cfg_path).get_i64("acpi_profile"), Some(1));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bak_fallback_when_primary_is_corrupted() {
        let dir = unique_dir("bak-fallback");
        let cfg_path = dir.join("config.json");
        let bak_path = append_suffix(&cfg_path, ".bak");

        // Neither exists -> empty object.
        assert_eq!(load_config_at(&cfg_path), JsonValue::Object(Vec::new()));

        // Valid .bak + corrupted primary -> falls back to .bak.
        fs::write(&bak_path, r##"{"rgb_hex": "#00ff88", "charge_limit": 80}"##).unwrap();
        fs::write(&cfg_path, "{corrupt json").unwrap();

        let loaded = load_config_at(&cfg_path);
        assert_eq!(loaded.get_str("rgb_hex"), Some("#00ff88"));
        assert_eq!(loaded.get_i64("charge_limit"), Some(80));

        // Non-object primary (JSON array) -> also falls back to .bak.
        fs::write(&cfg_path, "[1, 2, 3]").unwrap();
        let loaded = load_config_at(&cfg_path);
        assert_eq!(loaded.get_str("rgb_hex"), Some("#00ff88"));

        // Both corrupt -> empty object.
        fs::write(&bak_path, "not json").unwrap();
        assert_eq!(load_config_at(&cfg_path), JsonValue::Object(Vec::new()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_config_at_merges_and_preserves_untouched_keys() {
        let dir = unique_dir("patch-merge");
        let cfg_path = dir.join("config.json");
        let lock_path = dir.join("config.lock");

        let initial = JsonValue::obj(vec![
            ("acpi_profile", JsonValue::Int(1)),
            ("rgb_hex", JsonValue::Str("#ffffff".into())),
            ("charge_limit", JsonValue::Int(80)),
        ]);
        patch_config_at(&cfg_path, &lock_path, &initial).expect("initial patch");

        let patch = JsonValue::obj(vec![
            ("acpi_profile", JsonValue::Int(3)),
            ("dgpu_power_mode", JsonValue::Str("auto".into())),
        ]);
        let merged = patch_config_at(&cfg_path, &lock_path, &patch).expect("second patch");

        assert_eq!(merged.get_i64("acpi_profile"), Some(3));
        assert_eq!(merged.get_str("rgb_hex"), Some("#ffffff"));
        assert_eq!(merged.get_i64("charge_limit"), Some(80));
        assert_eq!(merged.get_str("dgpu_power_mode"), Some("auto"));

        let reloaded = load_config_at(&cfg_path);
        assert_eq!(reloaded.get_i64("acpi_profile"), Some(3));
        assert_eq!(reloaded.get_str("rgb_hex"), Some("#ffffff"));
        assert_eq!(reloaded.get_i64("charge_limit"), Some(80));
        assert_eq!(reloaded.get_str("dgpu_power_mode"), Some("auto"));

        let _ = fs::remove_dir_all(&dir);
    }
}
