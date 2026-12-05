//! Keyboard backlight decisions: desired colour/level, idle dim + restore,
//! and the post-profile re-assert. Port of the daemon's idle callbacks and
//! `hardware.apply_profile`'s RGB block.

use crate::json::JsonValue;

pub const PALETTE: &[(&str, (u8, u8, u8))] = &[
    ("red", (255, 0, 0)),
    ("green", (0, 255, 0)),
    ("yellow", (255, 255, 0)),
    ("blue", (0, 0, 255)),
    ("orange", (255, 128, 0)),
    ("dark_yellow", (128, 128, 0)),
    ("purple", (128, 0, 255)),
    ("light_purple", (192, 128, 255)),
    ("white", (255, 255, 255)),
    ("light_blue", (128, 192, 255)),
    ("blush_pink", (255, 128, 192)),
];

/// Parse `#RRGGBB` or `RRGGBB` (and palette names through `palette_hex`).
pub fn parse_hex_rgb(value: &str) -> Option<(u8, u8, u8)> {
    let s = value.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some((r, g, b))
}


pub fn color_for(name_or_hex: &str) -> Option<(u8, u8, u8)> {
    if let Some(rgb) = parse_hex_rgb(name_or_hex) {
        return Some(rgb);
    }
    PALETTE
        .iter()
        .find(|(n, _)| *n == name_or_hex.trim().to_lowercase())
        .map(|(_, rgb)| *rgb)
}

/// `config.is_rgb_enabled`.
pub fn is_enabled(cfg: &JsonValue) -> bool {
    if cfg.get_bool("rgb_enabled") == Some(false) {
        return false;
    }
    match cfg.get_i64("brightness_pct") {
        Some(0) => false,
        Some(_) => true,
        None => cfg.get_i64("brightness").unwrap_or(2) != 0,
    }
}

/// `config.effective_brightness_pct` (0..100).
pub fn effective_pct(cfg: &JsonValue) -> i64 {
    if let Some(pct) = cfg.get_i64("brightness_pct") {
        return pct.clamp(0, 100);
    }
    match cfg.get_i64("brightness").unwrap_or(2) {
        0 => 0,
        1 => 25,
        _ => 100,
    }
}

/// `config.effective_rgb_hex` normalised to `#rrggbb`.
pub fn effective_hex(cfg: &JsonValue) -> String {
    if let Some(hex) = cfg.get_str("rgb_hex") {
        if let Some(rgb) = color_for(hex) {
            return format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2);
        }
    }
    let named = cfg.get_str("colour").unwrap_or("light_purple");
    if let Some(rgb) = color_for(named) {
        return format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2);
    }
    "#ffffff".to_string()
}

/// `config.profile_rgb_for` — sanitized profile-map entry, default palette.
pub fn profile_hex(cfg: &JsonValue, profile_id: i64) -> String {
    if let Some(JsonValue::Object(map)) = cfg.get("profile_rgb_map") {
        let key = profile_id.to_string();
        for (k, v) in map {
            if *k == key {
                if let JsonValue::Str(s) = v {
                    if let Some(rgb) = color_for(s) {
                        return format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2);
                    }
                }
            }
        }
    }
    const DEFAULTS: [&str; 4] = ["#2563eb", "#00b4a0", "#f59e0b", "#ef4444"];
    if (0..4).contains(&profile_id) {
        return DEFAULTS[profile_id as usize].to_string();
    }
    "#ffffff".to_string()
}

#[derive(Default)]
pub struct BacklightState {
    pub dimmed: bool,
    pub lights_off: bool,
    /// A manual `rgb.set`/brightness-cycle (> 0) inside the lights-off window
    /// suppresses the schedule's force-off until the window ends (or until a
    /// manual off / daemon restart re-arms it). Never persisted.
    pub lights_off_manual: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BacklightAction {
    Off,
    Set { hex: String, pct: i64 },
}

fn parse_hhmm(value: &str) -> Option<u32> {
    let (hour, minute) = value.split_once(':')?;
    if hour.len() != 2
        || minute.len() != 2
        || !hour.bytes().all(|b| b.is_ascii_digit())
        || !minute.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour = hour.parse::<u32>().ok()?;
    let minute = minute.parse::<u32>().ok()?;
    if hour < 24 && minute < 60 {
        Some(hour * 60 + minute)
    } else {
        None
    }
}

/// Whether `local_minute` falls in the daily lights-off window. End is
/// exclusive, overnight windows wrap through midnight, and equal times disable
/// the window.
pub fn lights_off_active(cfg: &JsonValue, local_minute: u32) -> bool {
    if !cfg.get_bool("lights_off_enabled").unwrap_or(false) || local_minute >= 1440 {
        return false;
    }
    let Some(start) = parse_hhmm(cfg.get_str("lights_off_start").unwrap_or("23:00")) else {
        return false;
    };
    let Some(end) = parse_hhmm(cfg.get_str("lights_off_end").unwrap_or("07:00")) else {
        return false;
    };
    if start == end {
        return false;
    }
    if start < end {
        local_minute >= start && local_minute < end
    } else {
        local_minute >= start || local_minute < end
    }
}

/// Idle threshold for the lights-off window (`lights_off_idle_minutes`,
/// minutes). Default 4: the schedule is an unattended-lights-off rule, not a
/// kill-switch, so it only forces the panel dark once the session has been
/// idle that long and leaves it lit while the owner is using the machine.
/// An explicit `0` opts back into the legacy immediate force-off for the
/// whole window.
pub fn lights_off_idle_ms(cfg: &JsonValue) -> i64 {
    cfg.get_i64("lights_off_idle_minutes")
        .unwrap_or(DEFAULT_LIGHTS_OFF_IDLE_MIN)
        .clamp(0, 240) as i64
        * 60_000
}

pub const DEFAULT_LIGHTS_OFF_IDLE_MIN: i64 = 4;

/// Whether the window is idle-gated (and therefore needs the input monitor).
pub fn lights_off_idle_gated(cfg: &JsonValue) -> bool {
    cfg.get_bool("lights_off_enabled").unwrap_or(false) && lights_off_idle_ms(cfg) > 0
}

/// Force the panel dark while the daily window is active and restore the saved
/// colour on exit unless idle sleep still owns the dark state.
///
/// Precedence matrix (manual > idle-window > AC-policy):
///
/// | situation | winner |
/// |---|---|
/// | manual `rgb.set` / brightness-cycle > 0 | manual colour; the schedule stops re-applying off for the rest of the window |
/// | manual `rgb.off` / cycle to 0 | off; override cleared, schedule re-armed |
/// | window active + session idle ≥ `lights_off_idle_minutes` | schedule force-off (the window beats `idle_keep_on_ac`) |
/// | window active + user active | saved colour stays on; the schedule does nothing |
/// | window inactive | unchanged: idle-dim rules apply, `idle_keep_on_ac` wins on AC |
///
/// `None` means no activity backend is available (no evdev monitor, no
/// Mutter/ScreenSaver session); the window then falls back to the legacy
/// immediate force-off so an unattended machine still goes dark. A suspended
/// machine is handled by sleep.rs, which force-offs on PrepareForSleep and
/// lets resume restore through this function.
pub fn reconcile_lights_off(
    state: &mut BacklightState,
    cfg: &JsonValue,
    local_minute: u32,
    idle_ms: Option<i64>,
) -> Option<BacklightAction> {
    let active = lights_off_active(cfg, local_minute);
    if !active {
        state.lights_off_manual = false;
        if !state.lights_off {
            return None;
        }
        state.lights_off = false;
    } else if state.lights_off_manual {
        // Manual override wins for the rest of the window.
        state.lights_off = false;
        return None;
    } else {
        let threshold = lights_off_idle_ms(cfg);
        let idle = threshold == 0 || idle_ms.map_or(true, |ms| ms >= threshold);
        if idle {
            if state.lights_off {
                return None;
            }
            state.lights_off = true;
            return Some(BacklightAction::Off);
        }
        // Owner is using the machine inside the window: the schedule must
        // not suppress their lights; restore once if the window dimmed them.
        if !state.lights_off {
            return None;
        }
        state.lights_off = false;
    }
    let pct = effective_pct(cfg);
    if state.dimmed || !is_enabled(cfg) || pct <= 0 {
        return None;
    }
    Some(BacklightAction::Set {
        hex: effective_hex(cfg),
        pct,
    })
}

/// Daemon `_on_idle_fired`: off unless disabled, 0 % or keep-on-AC.
pub fn on_idle(
    state: &mut BacklightState,
    cfg: &JsonValue,
    ac_online: Option<bool>,
) -> Option<BacklightAction> {
    if !is_enabled(cfg) || effective_pct(cfg) <= 0 {
        return None;
    }
    if cfg.get_bool("idle_keep_on_ac").unwrap_or(false) && ac_online == Some(true) {
        return None;
    }
    state.dimmed = true;
    Some(BacklightAction::Off)
}

/// Daemon `_on_idle_active`: restore the saved colour once after idle.
pub fn on_active(state: &mut BacklightState, cfg: &JsonValue) -> Option<BacklightAction> {
    if !state.dimmed {
        return None;
    }
    state.dimmed = false;
    if !is_enabled(cfg) {
        return None;
    }
    let pct = effective_pct(cfg);
    if pct <= 0 {
        return None;
    }
    Some(BacklightAction::Set {
        hex: effective_hex(cfg),
        pct,
    })
}

/// After a profile switch the panel was repainted; keep the idle dim dark.
// Used by the backlight unit tests; the profile-switch caller lands with the
// upcoming UI/IPC work.
#[allow(dead_code)]
pub fn on_profile_applied(
    state: &BacklightState,
    _cfg: &JsonValue,
    _profile_id: i64,
) -> Option<BacklightAction> {
    if state.dimmed {
        Some(BacklightAction::Off)
    } else {
        None
    }
}

/// A user brightness change clears the idle dim.
pub fn on_user_brightness(state: &mut BacklightState, pct: i64) -> Option<BacklightAction> {
    state.dimmed = false;
    if pct <= 0 {
        return Some(BacklightAction::Off);
    }
    None
}

/// `daemon._reconcile`: restore an idle-dimmed panel when AC comes back and the
/// user asked to keep the backlight on AC.
pub fn ac_return_needs_restore(
    state: &BacklightState,
    cfg: &JsonValue,
    previous: Option<bool>,
    current: Option<bool>,
) -> bool {
    previous == Some(false)
        && current == Some(true)
        && state.dimmed
        && cfg.get_bool("idle_keep_on_ac").unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(pairs: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::obj(pairs)
    }

    #[test]
    fn parses_hex_and_palette() {
        assert_eq!(parse_hex_rgb("#00aa00"), Some((0, 170, 0)));
        assert_eq!(parse_hex_rgb("00AA00"), Some((0, 170, 0)));
        assert_eq!(parse_hex_rgb("#fff"), None);
        assert_eq!(color_for("purple"), Some((128, 0, 255)));
        assert_eq!(color_for("nope"), None);
    }

    #[test]
    fn enabled_and_pct_rules() {
        assert!(is_enabled(&cfg(vec![("rgb_enabled", JsonValue::Bool(true)), ("brightness_pct", JsonValue::Int(15))])));
        assert!(!is_enabled(&cfg(vec![("brightness_pct", JsonValue::Int(0))])));
        assert!(!is_enabled(&cfg(vec![("rgb_enabled", JsonValue::Bool(false))])));
        assert_eq!(effective_pct(&cfg(vec![("brightness", JsonValue::Int(1))])), 25);
        assert_eq!(effective_pct(&cfg(vec![("brightness_pct", JsonValue::Int(15))])), 15);
    }

    #[test]
    fn idle_off_and_restore() {
        let c = cfg(vec![
            ("rgb_enabled", JsonValue::Bool(true)),
            ("brightness_pct", JsonValue::Int(15)),
            ("rgb_hex", JsonValue::Str("#00aa00".into())),
        ]);
        let mut st = BacklightState::default();
        assert_eq!(on_idle(&mut st, &c, Some(false)), Some(BacklightAction::Off));
        assert!(st.dimmed);
        assert_eq!(
            on_active(&mut st, &c),
            Some(BacklightAction::Set { hex: "#00aa00".into(), pct: 15 })
        );
        assert!(!st.dimmed);
        assert_eq!(on_active(&mut st, &c), None);
    }

    #[test]
    fn keep_on_ac_skips_idle_off() {
        let c = cfg(vec![
            ("rgb_enabled", JsonValue::Bool(true)),
            ("brightness_pct", JsonValue::Int(15)),
            ("idle_keep_on_ac", JsonValue::Bool(true)),
        ]);
        let mut st = BacklightState::default();
        assert_eq!(on_idle(&mut st, &c, Some(true)), None);
        assert!(!st.dimmed);
        let _ = on_idle(&mut st, &c, Some(false));
        assert!(st.dimmed);
    }

    #[test]
    fn profile_reassert_only_when_dimmed() {
        let c = cfg(vec![]);
        let mut st = BacklightState::default();
        assert_eq!(on_profile_applied(&st, &c, 2), None);
        st.dimmed = true;
        assert_eq!(on_profile_applied(&st, &c, 2), Some(BacklightAction::Off));
    }

    #[test]
    fn user_brightness_clears_dim() {
        let mut st = BacklightState { dimmed: true, ..Default::default() };
        assert_eq!(on_user_brightness(&mut st, 50), None);
        assert!(!st.dimmed);
        assert_eq!(on_user_brightness(&mut st, 0), Some(BacklightAction::Off));
    }

    #[test]
    fn ac_return_only_restores_keep_on_ac_edges() {
        let keep = cfg(vec![("idle_keep_on_ac", JsonValue::Bool(true))]);
        let no_keep = cfg(vec![]);
        let dimmed = BacklightState { dimmed: true, ..Default::default() };
        let lit = BacklightState::default();
        assert!(ac_return_needs_restore(&dimmed, &keep, Some(false), Some(true)));
        assert!(!ac_return_needs_restore(&dimmed, &no_keep, Some(false), Some(true)));
        assert!(!ac_return_needs_restore(&lit, &keep, Some(false), Some(true)));
        assert!(!ac_return_needs_restore(&dimmed, &keep, Some(true), Some(true)));
        assert!(!ac_return_needs_restore(&dimmed, &keep, Some(false), Some(false)));
        assert!(!ac_return_needs_restore(&dimmed, &keep, None, Some(true)));
    }
}
