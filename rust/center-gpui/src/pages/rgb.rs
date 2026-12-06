//! Keyboard Studio page (`src/gigamate/ui/pages/rgb_page.py`).
//!
//! Load order mirrors Qt `reload_from_config`: `config.get` (3 s) then
//! `_refresh_keyboard_support` (`capabilities.get` 5 s, plus
//! `lamparray.diagnose` 5 s when a keyboard is detected). Mutations run
//! asynchronously via `jobs::run_background`.

use std::time::Duration;

use gpui::{div, prelude::*, px, rgb, Context, Div, FontWeight, Window};
use gpui_component::input::Input;
use gpui_component::slider::Slider;
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::jobs::run_background;
use crate::theme::Tone;
use crate::ui::{self, ButtonVariant};
use crate::widgets;
use crate::CenterApp;

/// Quick swatches, cf. `_QUICK_SWATCHES` (= `RGB_PRESETS`).
const RGB_PRESETS: [&str; 8] = [
    "#FFFFFF", "#14B8A6", "#38BDF8", "#3B82F6", "#8B5CF6", "#FF6B2B", "#F59E0B", "#EF4444",
];

/// Cf. `_BRIGHTNESS_PRESETS`.
const BRIGHTNESS_PRESET_OPTIONS: [(&str, &str); 4] = [
    ("15", "15%"),
    ("40", "40%"),
    ("75", "75%"),
    ("100", "100%"),
];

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
    pub preview_pct: Option<i32>,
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
            preview_pct: None,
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
            preview_pct: None,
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

    fn sync_unlink_notice(&mut self, just_unlinked: bool) {
        if just_unlinked {
            self.unlink_notice =
                Some("Unlinked from Power Profile — manual colour active.".to_string());
            return;
        }
        if self.config.get_bool("profile_rgb_enabled").unwrap_or(false) {
            self.unlink_notice =
                Some("Linked to Power Profile — picking a colour will unlink.".to_string());
        } else if !matches!(&self.unlink_notice, Some(n) if n.starts_with("Unlinked")) {
            self.unlink_notice = None;
        }
    }

    pub fn set_brightness_preview(&mut self, pct: i32) {
        self.preview_pct = Some(pct.clamp(5, 100));
    }

    /// Apply a live daemon snapshot without blocking RPCs.
    /// Returns `true` if color or brightness changed externally so slider &
    /// hex input widgets can resync.
    pub fn apply_snapshot(&mut self, snap: &JsonValue) -> bool {
        let Some(cfg) = snap.get("config") else {
            return false;
        };
        let prev_hex = effective_hex(&self.config);
        let prev_pct = effective_pct(&self.config);
        self.config = cfg.clone();
        self.sync_unlink_notice(false);
        let new_hex = effective_hex(&self.config);
        let new_pct = effective_pct(&self.config);
        self.preview_pct.is_none() && (new_hex != prev_hex || new_pct != prev_pct)
    }

    /// Prepare local state and return `(patch, enabled, hex, pct)` for background RPC.
    pub fn prepare_commit_hex(&mut self, hex: &str) -> (Vec<(String, JsonValue)>, bool, String, i32) {
        let hex = hex.to_lowercase();
        let mut pct = self.config.get_i64("brightness_pct").unwrap_or(100) as i32;
        if pct <= 0 {
            pct = self.config.get_i64("last_brightness_pct").unwrap_or(25) as i32;
        }
        pct = pct.clamp(5, 100);
        let mut patch = vec![
            ("rgb_enabled".to_string(), JsonValue::Bool(true)),
            ("brightness_pct".to_string(), JsonValue::Int(pct as i64)),
            (
                "brightness".to_string(),
                JsonValue::Int(pct_to_legacy(pct) as i64),
            ),
            ("rgb_hex".to_string(), JsonValue::Str(hex.clone())),
        ];
        let unlinked = self.config.get_bool("profile_rgb_enabled").unwrap_or(false);
        if unlinked {
            patch.push(("profile_rgb_enabled".to_string(), JsonValue::Bool(false)));
        }
        self.patch_local(patch.clone());
        self.preview_pct = None;
        self.sync_unlink_notice(unlinked);
        (patch, true, hex, pct)
    }

    /// Prepare local state for toggling RGB power on/off.
    pub fn prepare_toggle_power(&mut self) -> (Vec<(String, JsonValue)>, bool, String, i32) {
        let new_enabled = !is_enabled(&self.config);
        let mut patch = vec![("rgb_enabled".to_string(), JsonValue::Bool(new_enabled))];
        let pct = if new_enabled {
            let mut p = self.config.get_i64("brightness_pct").unwrap_or(100) as i32;
            if p <= 0 {
                p = self.config.get_i64("last_brightness_pct").unwrap_or(25) as i32;
                patch.push(("brightness_pct".to_string(), JsonValue::Int(p as i64)));
            }
            p = p.clamp(5, 100);
            patch.push((
                "brightness".to_string(),
                JsonValue::Int(pct_to_legacy(p) as i64),
            ));
            p
        } else {
            patch.push(("brightness".to_string(), JsonValue::Int(0)));
            0
        };
        self.patch_local(patch.clone());
        self.preview_pct = None;
        self.sync_unlink_notice(false);
        let hex = effective_hex(&self.config);
        (patch, new_enabled, hex, pct)
    }

    /// Prepare local state for setting brightness (5..=100).
    pub fn prepare_set_brightness(&mut self, pct: i32) -> (Vec<(String, JsonValue)>, bool, String, i32) {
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
        self.preview_pct = None;
        self.sync_unlink_notice(false);
        let hex = effective_hex(&self.config);
        (patch, true, hex, pct)
    }
}

fn dispatch_rgb_bg(
    cx: &mut Context<CenterApp>,
    patch: Vec<(String, JsonValue)>,
    enabled: bool,
    hex: String,
    pct: i32,
) {
    run_background(
        cx,
        move || {
            let rpc_patch: Vec<(&str, JsonValue)> =
                patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            let _ = ipc::patch_config(&rpc_patch);
            if !enabled || pct <= 0 {
                let _ = ipc::rgb_off();
            } else {
                let _ = ipc::rgb_set(&hex, pct as i64);
            }
            String::new()
        },
        |_this, _cx, _out| {},
    );
}

fn swatch_dot(hex: &str, selected: bool, outline: u32, ring: u32) -> Div {
    let color = parse_hex(hex).unwrap_or(0x888888);
    div()
        .w(px(30.0))
        .h(px(30.0))
        .rounded_full()
        .p(px(2.0))
        .border_2()
        .border_color(rgb(if selected { ring } else { outline }))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .child(div().w_full().h_full().rounded_full().bg(rgb(color)))
}

impl CenterApp {
    pub fn apply_rgb_hex(&mut self, hex: String, cx: &mut Context<Self>) {
        let (patch, enabled, hex, pct) = self.rgb.prepare_commit_hex(&hex);
        dispatch_rgb_bg(cx, patch, enabled, hex, pct);
        cx.notify();
    }

    pub fn apply_rgb_brightness(&mut self, pct: i32, cx: &mut Context<Self>) {
        let (patch, enabled, hex, pct) = self.rgb.prepare_set_brightness(pct);
        dispatch_rgb_bg(cx, patch, enabled, hex, pct);
        cx.notify();
    }

    pub fn apply_rgb_toggle_power(&mut self, cx: &mut Context<Self>) {
        let (patch, enabled, hex, pct) = self.rgb.prepare_toggle_power();
        dispatch_rgb_bg(cx, patch, enabled, hex, pct);
        cx.notify();
    }

    pub fn render_rgb(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.tokens();
        let s = &self.rgb;
        let hex = effective_hex(&s.config);
        let hex_u32 = parse_hex(&hex).unwrap_or(0xFFFFFF);
        let r = ((hex_u32 >> 16) & 0xFF) as u8;
        let g = ((hex_u32 >> 8) & 0xFF) as u8;
        let b = (hex_u32 & 0xFF) as u8;
        let pct = s.preview_pct.unwrap_or_else(|| effective_pct(&s.config)).max(0);
        let enabled = is_enabled(&s.config);
        let supported = s.kbd_state == "supported";
        let profile_linked = s.config.get_bool("profile_rgb_enabled").unwrap_or(false);
        let entity = cx.entity();

        // ── Page Header with trailing deep links & power button ──
        let header_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(ui::page_header(
                "Keyboard Studio",
                "24-bit HID LampArray colour, brightness & live deck preview",
                &t,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(ui::link_pill(
                        "rgb-profile-link",
                        if profile_linked {
                            "Profile Link: ON"
                        } else {
                            "Profile Link"
                        },
                        &t,
                        cx.listener(|this, _ev, _window, cx| {
                            this.navigate_to("automation:profile_rgb", cx);
                        }),
                    ))
                    .child(ui::link_pill(
                        "rgb-idle-link",
                        "Idle",
                        &t,
                        cx.listener(|this, _ev, _window, cx| {
                            this.navigate_to("automation:idle_sleep", cx);
                        }),
                    ))
                    .child(ui::action_button(
                        "rgb-power-btn",
                        if enabled { "Turn Off" } else { "Turn On" },
                        if enabled {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Primary
                        },
                        !supported,
                        &t,
                        cx.listener(|this, _ev, _window, cx| {
                            this.apply_rgb_toggle_power(cx);
                        }),
                    )),
            );

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .gap_4()
            .p_6()
            .id("rgb-scroll")
            .overflow_y_scroll()
            .child(header_row);

        if let Some(e) = s.load_error.clone() {
            col = col.child(ui::banner(
                "Keyboard data incomplete",
                e,
                Tone::Error,
                &t,
            ));
        }

        // ── Live Keyboard Deck Preview Card ──
        let deck_card = ui::card(&t)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child("Live Keyboard Deck Preview"),
                    )
                    .child(ui::status_pill(
                        if enabled {
                            format!("{} · {}%", hex.to_uppercase(), pct)
                        } else {
                            "Backlight Off".to_string()
                        },
                        if enabled { Tone::Info } else { Tone::Neutral },
                        &t,
                    )),
            )
            .child(widgets::keyboard_deck(
                hex_u32,
                pct.clamp(0, 100) as u8,
                enabled,
                t.outline,
            ));
        col = col.child(deck_card);

        // ── Colour & Brightness Studio Card ──
        let mut studio = ui::card(&t).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_primary))
                        .child("Colour & Brightness Studio"),
                )
                .child(ui::status_pill(
                    format!(
                        "{}{}",
                        hex.to_uppercase(),
                        if enabled { "" } else { " (Off)" }
                    ),
                    if enabled { Tone::Info } else { Tone::Neutral },
                    &t,
                )),
        );

        if let Some(note) = s.unlink_notice.clone() {
            studio = studio.child(ui::banner("Power Profile Link", note, Tone::Info, &t));
        }

        if s.kbd_state == "unsupported" {
            studio = studio.child(ui::banner(
                "No Compatible RGB Keyboard Detected",
                "GigaMate did not detect a supported Gigabyte ITE 829x USB keyboard controller on this system.",
                Tone::Warning,
                &t,
            ));
        } else if s.kbd_state == "legacy" {
            studio = studio.child(ui::banner(
                "Pre-2025 Legacy Keyboard Detected",
                "GigaMate 5.0+ supports modern 24-bit HID LampArray keyboards. For older pre-2025 models, install GigaMate v4.5.x.",
                Tone::Warning,
                &t,
            ));
        } else if !s.lamp_reason.is_empty() {
            studio = studio.child(ui::banner(
                "24-bit RGB Permission Denied",
                s.lamp_reason.clone(),
                Tone::Error,
                &t,
            ));
        }

        if supported {
            let entity_pad = entity.clone();
            let pad = widgets::rgb_color_pad("rgb-hsv-pad", r, g, b, cx, move |this, nr, ng, nb| {
                let picked = format!("#{nr:02x}{ng:02x}{nb:02x}");
                let (patch, en, h, p) = this.rgb.prepare_commit_hex(&picked);
                let entity_bg = entity_pad.clone();
                let _ = entity_bg;
                // Dispatch hardware write off the UI thread.
                std::thread::spawn(move || {
                    let rpc_patch: Vec<(&str, JsonValue)> =
                        patch.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                    let _ = ipc::patch_config(&rpc_patch);
                    if !en || p <= 0 {
                        let _ = ipc::rgb_off();
                    } else {
                        let _ = ipc::rgb_set(&h, p as i64);
                    }
                });
            });

            let swatches_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .children(RGB_PRESETS.iter().enumerate().map(|(i, h)| {
                            let h_str = h.to_string();
                            let sel = h.eq_ignore_ascii_case(&hex) && enabled;
                            swatch_dot(h, sel, t.outline_variant, t.primary)
                                .id(("rgb-sw", i))
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    this.rgb_hex_input.update(cx, |inp, cx| {
                                        inp.set_value(h_str.to_lowercase(), window, cx);
                                    });
                                    this.apply_rgb_hex(h_str.clone(), cx);
                                }))
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .w(px(22.0))
                                .h(px(22.0))
                                .rounded_full()
                                .bg(rgb(hex_u32))
                                .border_1()
                                .border_color(rgb(t.outline)),
                        )
                        .child(div().w(px(110.0)).child(Input::new(&self.rgb_hex_input)))
                        .child(ui::action_button(
                            "rgb-pure-white",
                            "Pure White",
                            ButtonVariant::Secondary,
                            false,
                            &t,
                            cx.listener(|this, _ev, window, cx| {
                                this.rgb_hex_input.update(cx, |inp, cx| {
                                    inp.set_value("#ffffff", window, cx);
                                });
                                this.apply_rgb_hex("#ffffff".to_string(), cx);
                            }),
                        )),
                );

            let active_br = match pct {
                15 => "15",
                40 => "40",
                75 => "75",
                100 => "100",
                _ => "",
            };
            let entity_br = entity.clone();
            let brightness_section = div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child("Brightness"),
                        )
                        .child(ui::status_pill(
                            format!("{pct}%"),
                            if enabled { Tone::Info } else { Tone::Neutral },
                            &t,
                        )),
                )
                .child(Slider::new(&self.rgb_brightness_slider).disabled(!supported))
                .child(ui::segmented_bar(
                    "rgb-br-preset",
                    &BRIGHTNESS_PRESET_OPTIONS,
                    active_br,
                    &t,
                    move |key, window, app| {
                        if let Ok(v) = key.parse::<i32>() {
                            let _ = entity_br.update(app, |this, cx| {
                                this.rgb_brightness_slider.update(cx, |sl, cx| {
                                    sl.set_value(v as f32, window, cx);
                                });
                                this.apply_rgb_brightness(v, cx);
                            });
                        }
                    },
                ));

            studio = studio
                .child(pad)
                .child(swatches_row)
                .child(brightness_section);
        }

        col = col.child(studio);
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
