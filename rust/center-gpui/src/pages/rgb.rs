//! Keyboard Studio page port (`src/gigamate/ui/pages/rgb_page.py`).
//!
//! Load order mirrors Qt `reload_from_config`: `config.get` (3 s) then
//! `_refresh_keyboard_support` (`capabilities.get` 5 s, plus
//! `lamparray.diagnose` 5 s when a keyboard is detected). Mutations are
//! synchronous like Qt: `rgb.set` / `rgb.off` (3 s) and `patch_config`.
//!
//! Documented simplifications for the experiment (same RPCs, less chrome):
//! the HSV gradient pad and free hex text field become the 8 quick swatches
//! plus Pure White (no GPUI text input yet); the 45 ms debounce timers collapse
//! into commit-on-click; the keyboard deck drawing becomes a color block.

use std::time::Duration;

use gpui::{div, prelude::*, px, rgb, ClickEvent, Context, Div, Window};
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::CenterApp;

/// Quick swatches, cf. `_QUICK_SWATCHES` (= `RGB_PRESETS`).
const QUICK_SWATCHES: [&str; 8] = [
    "#FFFFFF", "#14B8A6", "#38BDF8", "#3B82F6", "#8B5CF6", "#FF6B2B", "#F59E0B", "#EF4444",
];

/// Cf. `_BRIGHTNESS_PRESETS`.
const BRIGHTNESS_PRESETS: [i64; 4] = [15, 40, 75, 100];

/// Legacy named colors, cf. `PALETTE_HEX` in `constants.py`.
const PALETTE: [(&str, &str); 11] = [
    ("red", "#ff0000"),
    ("green", "#00ff00"),
    ("yellow", "#ffff00"),
    ("blue", "#0000ff"),
    ("orange", "#ff8000"),
    ("dark_yellow", "#808000"),
    ("purple", "#8000ff"),
    ("light_purple", "#c080ff"),
    ("white", "#ffffff"),
    ("light_blue", "#80c0ff"),
    ("blush_pink", "#ff80c0"),
];

pub(crate) fn parse_hex(s: &str) -> Option<u32> {
    let h = s.strip_prefix('#').unwrap_or(s);
    if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(h, 16).ok()
}

pub(crate) fn sanitize_hex(v: &str) -> Option<String> {
    let h = v.strip_prefix('#').unwrap_or(v);
    if h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(format!("#{}", h.to_lowercase()))
    } else {
        None
    }
}

/// Cf. `effective_rgb_hex` in `constants.py` (pure).
pub(crate) fn effective_hex(cfg: &JsonValue) -> String {
    if let Some(raw) = cfg.get_str("rgb_hex") {
        if let Some(norm) = sanitize_hex(raw) {
            return norm;
        }
    }
    let colour = cfg.get_str("colour").unwrap_or("white");
    PALETTE
        .iter()
        .find(|(k, _)| *k == colour)
        .map(|(_, h)| h.to_string())
        .unwrap_or_else(|| "#ffffff".to_string())
}

/// Cf. `effective_brightness_pct` in `constants.py` (pure).
pub(crate) fn effective_pct(cfg: &JsonValue) -> i32 {
    if let Some(JsonValue::Int(p)) = cfg.get("brightness_pct") {
        let mut pct = (*p).clamp(0, 100) as i32;
        if pct > 0 && pct < 5 {
            pct = 5;
        }
        return pct;
    }
    match cfg.get("brightness") {
        Some(JsonValue::Int(0)) => 0,
        Some(JsonValue::Int(1)) => 25,
        _ => 100,
    }
}

/// Cf. `is_rgb_enabled` in `constants.py` (pure).
fn is_enabled(cfg: &JsonValue) -> bool {
    if cfg.get_bool("rgb_enabled") == Some(false) {
        return false;
    }
    match cfg.get("brightness_pct") {
        Some(JsonValue::Int(0)) => return false,
        None if cfg.get_i64("brightness").unwrap_or(2) == 0 => return false,
        _ => {}
    }
    true
}

/// Cf. `pct_to_legacy_brightness` in `constants.py` (pure).
fn pct_to_legacy(pct: i32) -> i32 {
    let p = pct.clamp(0, 100);
    if p <= 0 {
        0
    } else if p <= 60 {
        1
    } else {
        2
    }
}

pub struct RgbState {
    pub config: JsonValue,
    pub kbd_state: String,
    pub lamp_reason: String,
    pub unlink_notice: Option<String>,
    pub load_error: Option<String>,
}

impl RgbState {
    /// Cf. `reload_from_config` (no hardware writes).
    pub fn load() -> Self {
        let config = match ipc::rpc("config.get", Duration::from_secs(3), &[]) {
            Ok(v) if v.get_bool("ok") == Some(true) => v
                .get("config")
                .cloned()
                .unwrap_or(JsonValue::Object(vec![])),
            Ok(v) => {
                let mut s = Self::offline();
                s.load_error = Some(format!(
                    "config.get: {}",
                    v.get_str("error").unwrap_or("unknown_error")
                ));
                return s;
            }
            Err(e) => {
                let mut s = Self::offline();
                s.load_error = Some(format!("config.get: {e}"));
                return s;
            }
        };
        let mut s = Self {
            config,
            kbd_state: "supported".to_string(),
            lamp_reason: String::new(),
            unlink_notice: None,
            load_error: None,
        };
        s.refresh_support();
        s.sync_unlink_notice(false);
        s
    }

    pub(crate) fn offline() -> Self {
        Self {
            config: JsonValue::Object(vec![]),
            kbd_state: "unsupported".to_string(),
            lamp_reason: String::new(),
            unlink_notice: None,
            load_error: None,
        }
    }

    /// Cf. `_refresh_keyboard_support`.
    fn refresh_support(&mut self) {
        let caps = ipc::rpc(
            "capabilities.get",
            Duration::from_secs(5),
            &[("refresh", JsonValue::Bool(false))],
        )
        .unwrap_or(JsonValue::Object(vec![]));
        if caps.get_bool("ok") != Some(true) {
            self.kbd_state = "unsupported".to_string();
            return;
        }
        let detected = caps.get_bool("keyboard_detected").unwrap_or(false);
        let lamparray = caps.get_bool("has_lamparray").unwrap_or(false);
        let mut diag_status = String::new();
        if detected {
            let diag = ipc::rpc(
                "lamparray.diagnose",
                Duration::from_secs(5),
                &[("refresh", JsonValue::Bool(false))],
            )
            .unwrap_or(JsonValue::Object(vec![]));
            if diag.get_bool("ok") == Some(true) {
                diag_status = diag.get_str("status").unwrap_or("").to_string();
                if diag_status == "permission_denied" {
                    self.lamp_reason = diag
                        .get_str("reason")
                        .map(|r| r.to_string())
                        .unwrap_or_else(|| {
                            "GigaMate detected a LampArray RGB keyboard, but permission to its \
                             HID node was denied."
                                .to_string()
                        });
                }
            }
        }
        self.kbd_state = if !detected {
            "unsupported".to_string()
        } else if !lamparray
            || diag_status == "unsupported_firmware"
            || diag_status == "unsupported_layout"
        {
            "legacy".to_string()
        } else {
            "supported".to_string()
        };
    }

    fn patch_local(&mut self, patch: Vec<(String, JsonValue)>) {
        if let JsonValue::Object(pairs) = &mut self.config {
            for (k, v) in patch {
                pairs.retain(|(ek, _)| ek != &k);
                pairs.push((k, v));
            }
        }
    }

    /// Cf. `_unlink_profile_rgb_if_needed`. Returns true when an unlink happened.
    fn unlink_if_needed(&mut self) -> bool {
        if self.config.get_bool("profile_rgb_enabled").unwrap_or(false) {
            self.patch_local(vec![(
                "profile_rgb_enabled".to_string(),
                JsonValue::Bool(false),
            )]);
            let _ = ipc::patch_config(&[("profile_rgb_enabled", JsonValue::Bool(false))]);
            self.unlink_notice = Some(
                "Unlinked from Power Profile — manual colour active.".to_string(),
            );
            true
        } else {
            false
        }
    }

    fn sync_unlink_notice(&mut self, just_unlinked: bool) {
        if just_unlinked {
            return; // notice already set by unlink_if_needed
        }
        if self.config.get_bool("profile_rgb_enabled").unwrap_or(false) {
            self.unlink_notice = Some(
                "Linked to Power Profile — picking a colour will unlink.".to_string(),
            );
        } else if !matches!(&self.unlink_notice, Some(n) if n.starts_with("Unlinked")) {
            self.unlink_notice = None;
        }
    }

    /// Cf. `_apply_hardware` (synchronous, like Qt).
    fn apply_hardware(&self) {
        if !is_enabled(&self.config) {
            let _ = ipc::rgb_off();
            return;
        }
        let pct = effective_pct(&self.config);
        if pct <= 0 {
            let _ = ipc::rgb_off();
            return;
        }
        let _ = ipc::rgb_set(&effective_hex(&self.config), pct as i64);
    }

    /// Cf. `_commit_rgb_hex`.
    pub fn commit_hex(&mut self, hex: &str) {
        let hex = hex.to_lowercase();
        let mut pct = self.config.get_i64("brightness_pct").unwrap_or(100) as i32;
        if pct <= 0 {
            pct = self.config.get_i64("last_brightness_pct").unwrap_or(25) as i32;
        }
        let patch = vec![
            ("rgb_enabled".to_string(), JsonValue::Bool(true)),
            ("brightness_pct".to_string(), JsonValue::Int(pct as i64)),
            (
                "brightness".to_string(),
                JsonValue::Int(pct_to_legacy(pct) as i64),
            ),
            ("rgb_hex".to_string(), JsonValue::Str(hex)),
        ];
        self.patch_local(patch.clone());
        let rpc_patch: Vec<(&str, JsonValue)> =
            patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let _ = ipc::patch_config(&rpc_patch);
        let unlinked = self.unlink_if_needed();
        self.apply_hardware();
        self.sync_unlink_notice(unlinked);
    }

    /// Cf. `_toggle_rgb_power`.
    pub fn toggle_power(&mut self) {
        let new_enabled = !is_enabled(&self.config);
        let mut patch = vec![("rgb_enabled".to_string(), JsonValue::Bool(new_enabled))];
        if new_enabled {
            let mut pct = self.config.get_i64("brightness_pct").unwrap_or(100) as i32;
            if pct <= 0 {
                pct = self.config.get_i64("last_brightness_pct").unwrap_or(25) as i32;
                patch.push(("brightness_pct".to_string(), JsonValue::Int(pct as i64)));
            }
            patch.push((
                "brightness".to_string(),
                JsonValue::Int(pct_to_legacy(pct) as i64),
            ));
        } else {
            patch.push(("brightness".to_string(), JsonValue::Int(0)));
        }
        self.patch_local(patch.clone());
        let rpc_patch: Vec<(&str, JsonValue)> =
            patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let _ = ipc::patch_config(&rpc_patch);
        self.apply_hardware();
        self.sync_unlink_notice(false);
    }

    /// Cf. `_set_brightness_pct` (+ slider release path).
    pub fn set_brightness(&mut self, pct: i32) {
        let pct = pct.clamp(5, 100);
        let patch = vec![
            ("rgb_enabled".to_string(), JsonValue::Bool(true)),
            (
                "last_brightness".to_string(),
                JsonValue::Int(pct_to_legacy(pct) as i64),
            ),
            ("brightness_pct".to_string(), JsonValue::Int(pct as i64)),
            (
                "brightness".to_string(),
                JsonValue::Int(pct_to_legacy(pct) as i64),
            ),
        ];
        self.patch_local(patch.clone());
        let rpc_patch: Vec<(&str, JsonValue)> =
            patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        let _ = ipc::patch_config(&rpc_patch);
        self.apply_hardware();
        self.sync_unlink_notice(false);
    }
}

fn swatch(hex: &str, selected: bool, p: crate::Palette) -> Div {
    let color = parse_hex(hex).unwrap_or(0x888888);
    div()
        .w(px(28.0))
        .h(px(28.0))
        .rounded_full()
        .bg(rgb(color))
        .border_2()
        .border_color(rgb(if selected { p.text } else { 0x27272F }))
}

impl CenterApp {
    pub fn render_rgb(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let s = &self.rgb;
        let hex = effective_hex(&s.config);
        let pct = effective_pct(&s.config).max(0);
        let enabled = is_enabled(&s.config);
        let supported = s.kbd_state == "supported";

        let card = |body: Div| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_4()
                .rounded_lg()
                .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.border))
                .child(body)
        };
        let header = |t: &str| div().text_sm().text_color(rgb(p.text)).child(t.to_string());

        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .id("rgb-scroll")
            .overflow_y_scroll()
            .child(div().text_2xl().text_color(rgb(p.text)).child("Keyboard (GPUI experiment)"))
            .child(
                div().text_color(rgb(p.sub)).child(
                    "24-bit HID LampArray colour, brightness & live deck preview",
                ),
            )
            .child(
                div().flex().flex_row().gap_2()
                    .child(
                        div()
                            .id("rgb-profile-link")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(p.surface))
                            .text_color(rgb(p.sub))
                            .on_click(cx.listener(
                                move |this, _e: &ClickEvent, _window, cx| {
                                    this.selected = 4;
                                    cx.notify();
                                },
                            ))
                            .child(format!(
                                "Profile Link: {} ↗",
                                if s.config.get_bool("profile_rgb_enabled").unwrap_or(false) {
                                    "ON"
                                } else {
                                    "Off"
                                }
                            )),
                    )
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(p.active_bg))
                            .text_color(rgb(p.active_text))
                            .child(if enabled { "Turn Off".to_string() } else { "Turn On".to_string() })
                            .id("rgb-power")
                            .on_click(cx.listener(
                                move |this, _e: &ClickEvent, _window, cx| {
                                    this.rgb.toggle_power();
                                    cx.notify();
                                },
                            )),
                    ),
            );

        if let Some(e) = s.load_error.clone() {
            col = col.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(p.err_bg))
                    .text_color(rgb(p.err_text))
                    .child(format!("Keyboard data incomplete: {e}")),
            );
        }

        // ── Hero: deck preview block ──
        let deck_color = if enabled { parse_hex(&hex).unwrap_or(0x888888) } else { p.surface };
        col = col.child(card(
            div().flex().flex_col().gap_2()
                .child(header("Live Deck Preview"))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_center()
                        .p_6()
                        .rounded_lg()
                        .bg(rgb(deck_color))
                        .child(
                            div()
                                .text_color(rgb(if enabled { 0x000000 } else { p.muted }))
                                .child(format!(
                                    "{} · {}%{}",
                                    hex.to_uppercase(),
                                    pct,
                                    if enabled { "" } else { " (Off)" }
                                )),
                        ),
                ),
        ));

        // ── Studio card ──
        let mut studio = div().flex().flex_col().gap_2()
            .child(header("Colour & Brightness Studio"))
            .child(
                div()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(p.surface))
                    .text_color(rgb(p.sub))
                    .child(format!(
                        "Active: {}{}",
                        hex.to_uppercase(),
                        if enabled { "" } else { " (Off)" }
                    )),
            );
        if let Some(note) = s.unlink_notice.clone() {
            studio = studio.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(p.surface))
                    .text_color(rgb(p.active_text))
                    .child(note),
            );
        }
        if s.kbd_state == "unsupported" {
            studio = studio.child(
                div().p_3().rounded_md().bg(rgb(p.surface))
                    .child(div().text_color(rgb(p.text)).child("No Compatible RGB Keyboard Detected".to_string()))
                    .child(div().text_color(rgb(p.sub)).child(
                        "GigaMate did not detect a supported Gigabyte ITE 829x USB keyboard controller on this system.".to_string(),
                    )),
            );
        } else if s.kbd_state == "legacy" {
            studio = studio.child(
                div().p_3().rounded_md().bg(rgb(p.surface))
                    .child(div().text_color(rgb(p.text)).child("Pre-2025 Legacy Keyboard Detected".to_string()))
                    .child(div().text_color(rgb(p.sub)).child(
                        "GigaMate 5.0+ supports modern 24-bit HID LampArray keyboards. For older pre-2025 models, install GigaMate v4.5.x.".to_string(),
                    )),
            );
        } else if !s.lamp_reason.is_empty() {
            studio = studio.child(
                div().p_3().rounded_md().bg(rgb(p.surface))
                    .child(div().text_color(rgb(p.err_text)).child("24-bit RGB Permission Denied".to_string()))
                    .child(div().text_color(rgb(p.sub)).child(s.lamp_reason.clone())),
            );
        }
        if supported {
            studio = studio
                .child(
                    div().flex().flex_row().gap_2().children(
                        QUICK_SWATCHES.iter().enumerate().map(|(i, h)| {
                            let h = h.to_string();
                            let sel = h.to_lowercase() == hex.to_lowercase() && enabled;
                            swatch(&h, sel, p)
                                .id(("sw", i))
                                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                    this.rgb.commit_hex(&h);
                                    cx.notify();
                                }))
                        }),
                    ),
                )
                .child(
                    div().flex().flex_row().gap_2()
                        .child(
                            div()
                                .id("rgb-white")
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(p.active_bg))
                                .text_color(rgb(p.active_text))
                                .on_click(cx.listener(
                                    move |this, _e: &ClickEvent, _window, cx| {
                                        this.rgb.commit_hex("#ffffff");
                                        cx.notify();
                                    },
                                ))
                                .child("Pure White".to_string()),
                        )
                        .child(
                            div()
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(p.surface))
                                .text_color(rgb(p.text))
                                .child(hex),
                        ),
                )
                .child(
                    div().flex().flex_row().gap_2()
                        .child(
                            gpui_component::button::Button::new("rgb-dim")
                                .label("−5")
                                .on_click(cx.listener(
                                    move |this, _e: &ClickEvent, _window, cx| {
                                        let v = effective_pct(&this.rgb.config) - 5;
                                        this.rgb.set_brightness(v);
                                        cx.notify();
                                    },
                                )),
                        )
                        .child(
                            div()
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(p.surface))
                                .text_color(rgb(p.text))
                                .child(format!("Brightness: {pct}%")),
                        )
                        .child(
                            gpui_component::button::Button::new("rgb-bright")
                                .label("+5")
                                .on_click(cx.listener(
                                    move |this, _e: &ClickEvent, _window, cx| {
                                        let v = effective_pct(&this.rgb.config) + 5;
                                        this.rgb.set_brightness(v);
                                        cx.notify();
                                    },
                                )),
                        ),
                )
                .child(
                    div().flex().flex_row().gap_2().children(
                        BRIGHTNESS_PRESETS.iter().enumerate().map(|(i, v)| {
                            let v = *v as i32;
                            let active = pct == v;
                            div()
                                .id(("br", i))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(if active { p.active_bg } else { p.surface }))
                                .text_color(rgb(if active { p.active_text } else { p.sub }))
                                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                    this.rgb.set_brightness(v);
                                    cx.notify();
                                }))
                                .child(format!("{v}%"))
                        }),
                    ),
                );
        }
        col = col.child(card(studio));

        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_obj(pairs: Vec<(&str, JsonValue)>) -> JsonValue {
        JsonValue::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    #[test]
    fn hex_resolution_matches_constants() {
        let c = cfg_obj(vec![("rgb_hex", JsonValue::Str("#FF8000".into()))]);
        assert_eq!(effective_hex(&c), "#ff8000");
        let c = cfg_obj(vec![("colour", JsonValue::Str("purple".into()))]);
        assert_eq!(effective_hex(&c), "#8000ff");
        assert_eq!(effective_hex(&JsonValue::Object(vec![])), "#ffffff");
        let c = cfg_obj(vec![("rgb_hex", JsonValue::Str("bogus".into()))]);
        assert_eq!(effective_hex(&c), "#ffffff");
    }

    #[test]
    fn pct_resolution_matches_constants() {
        let c = cfg_obj(vec![("brightness_pct", JsonValue::Int(2))]);
        assert_eq!(effective_pct(&c), 5); // clamped to minimum
        let c = cfg_obj(vec![("brightness_pct", JsonValue::Int(75))]);
        assert_eq!(effective_pct(&c), 75);
        let c = cfg_obj(vec![("brightness", JsonValue::Int(1))]);
        assert_eq!(effective_pct(&c), 25);
        let c = cfg_obj(vec![("brightness", JsonValue::Int(0))]);
        assert_eq!(effective_pct(&c), 0);
    }

    #[test]
    fn enabled_matches_constants() {
        let c = cfg_obj(vec![
            ("rgb_enabled", JsonValue::Bool(true)),
            ("brightness_pct", JsonValue::Int(50)),
        ]);
        assert!(is_enabled(&c));
        let c = cfg_obj(vec![("rgb_enabled", JsonValue::Bool(false))]);
        assert!(!is_enabled(&c));
        let c = cfg_obj(vec![("brightness_pct", JsonValue::Int(0))]);
        assert!(!is_enabled(&c));
    }

    #[test]
    fn legacy_mapping_matches_constants() {
        assert_eq!(pct_to_legacy(0), 0);
        assert_eq!(pct_to_legacy(60), 1);
        assert_eq!(pct_to_legacy(61), 2);
        assert_eq!(pct_to_legacy(100), 2);
    }

    #[test]
    fn parse_hex_shapes() {
        assert_eq!(parse_hex("#FF8000"), Some(0xFF8000));
        assert_eq!(parse_hex("14b8a6"), Some(0x14B8A6));
        assert_eq!(parse_hex("bogus"), None);
        assert_eq!(parse_hex("#12345"), None);
    }
}
