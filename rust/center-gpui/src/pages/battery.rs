//! Battery Care page port (`src/gigamate/ui/pages/battery_page.py`).
//!
//! Load order mirrors Qt `reload_from_config`: `snapshot()` first
//! (5 s timeout), `config.get` fallback when the snapshot fails.
//! Refresh mirrors `_refresh_battery_data` (skip on failed snapshot or
//! active dGPU transition). Mutations are synchronous exactly like Qt
//! (`set_battery_limit`, `start_topup` / `cancel_topup` on the GUI thread).
//!
//! The tank gauge is a canvas rounded-quad drawing (`widgets::tank`), mirroring
//! `BatteryTankWidget`; the drag slider becomes preset segments + −5/+5
//! steppers (same RPCs, documented deviation).

use std::time::Duration;

use gpui::{div, prelude::*, rgb, ClickEvent, Context, Div, Window};
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::CenterApp;

const PRESETS: [(i64, &str); 3] = [
    (60, "60% Storage"),
    (80, "80% Daily Care"),
    (100, "100% Full"),
];

pub struct BatteryState {
    pub present: bool,
    pub capacity: i32,
    pub applied_limit: i32,
    pub slider_val: i32,
    pub limit_feedback: Option<(String, bool)>,
    pub topup_active: bool,
    pub topup_line: String,
    pub topup_enabled: bool,
    pub cal_pill: String,
    pub capacity_line: String,
    pub health_line: String,
    pub wh_line: String,
    pub ac_line: String,
    pub cycles_line: String,
    pub status_line: String,
    pub last_full_line: String,
    pub limit_supported: bool,
    pub notice: Option<(String, String)>,
    pub load_error: Option<String>,
}

impl BatteryState {
    pub(crate) fn empty() -> Self {
        Self {
            present: true,
            capacity: 0,
            applied_limit: 80,
            slider_val: 80,
            limit_feedback: None,
            topup_active: false,
            topup_line: String::new(),
            topup_enabled: false,
            cal_pill: "Auto-Calibration: OFF".to_string(),
            capacity_line: "--".to_string(),
            health_line: "--".to_string(),
            wh_line: "-- / -- Wh".to_string(),
            ac_line: "--".to_string(),
            cycles_line: "-- cycles".to_string(),
            status_line: "--".to_string(),
            last_full_line: "Last Full Charge: Never recorded".to_string(),
            limit_supported: false,
            notice: None,
            load_error: None,
        }
    }

    /// Cf. `reload_from_config`.
    pub fn load() -> Self {
        let (cfg, bat, ok) = match ipc::rpc("snapshot", Duration::from_secs(5), &[]) {
            Ok(v) if v.get_bool("ok") == Some(true) => (
                v.get("config").cloned().unwrap_or(JsonValue::Object(vec![])),
                v.get("battery")
                    .cloned()
                    .unwrap_or(JsonValue::Object(vec![])),
                true,
            ),
            _ => {
                let cfg = match ipc::rpc("config.get", Duration::from_secs(3), &[]) {
                    Ok(v) if v.get_bool("ok") == Some(true) => v
                        .get("config")
                        .cloned()
                        .unwrap_or(JsonValue::Object(vec![])),
                    Ok(v) => {
                        let mut s = Self::empty();
                        s.load_error = Some(format!(
                            "config.get: {}",
                            v.get_str("error").unwrap_or("unknown_error")
                        ));
                        return s;
                    }
                    Err(e) => {
                        let mut s = Self::empty();
                        s.load_error = Some(format!("config.get: {e}"));
                        return s;
                    }
                };
                (cfg, JsonValue::Object(vec![]), false)
            }
        };
        let mut s = Self::empty();
        if !ok {
            s.load_error = Some("snapshot failed; showing saved config only".to_string());
        }
        s.apply(&cfg, &bat);
        s
    }

    /// Cf. `_refresh_battery_data` (page-visible refresh path).
    pub fn refresh(&mut self) {
        let snap = match ipc::rpc("snapshot", Duration::from_secs(5), &[]) {
            Ok(v) if v.get_bool("ok") == Some(true) => v,
            _ => return,
        };
        if snap.get_bool("transition_running") == Some(true) {
            return;
        }
        let cfg = snap
            .get("config")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        let bat = snap
            .get("battery")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        self.limit_feedback = None;
        self.apply(&cfg, &bat);
    }

    /// Recompute all display lines from config + battery, cf. `_apply_snapshot`.
    fn apply(&mut self, cfg: &JsonValue, bat: &JsonValue) {
        let present = bat.get_bool("present").unwrap_or(false);
        self.present = present;
        if !present {
            let ac_online = bat.get_bool("ac_online").unwrap_or(false);
            self.ac_line = if ac_online {
                "AC Mains Online".to_string()
            } else {
                "Unknown".to_string()
            };
            self.status_line = "Not Installed".to_string();
            self.last_full_line = "Last Full Charge: N/A".to_string();
            self.notice = Some((
                "Continuous AC Mains Power Mode".to_string(),
                "No internal battery was detected on this system. Operating directly on \
                 continuous AC mains power. Battery charge threshold limiting is not applicable."
                    .to_string(),
            ));
            return;
        }

        let applied = resolve_applied_limit(cfg, bat);
        self.applied_limit = applied;
        // Keep the slider on the saved config limit like Qt (`saved_limit`),
        // unless the user just moved it (feedback present).
        if self.limit_feedback.is_none() {
            self.slider_val = saved_limit(cfg);
        }
        self.topup_active = bat
            .get_bool("topup_active")
            .unwrap_or_else(|| cfg.get_bool("charge_topup_active").unwrap_or(false));
        let capacity = bat.get_i64("capacity").unwrap_or(0).clamp(0, 100) as i32;
        let status = bat.get_str("status").unwrap_or("Unknown").to_string();
        let ac_online = bat.get_bool("ac_online").unwrap_or(false);
        self.capacity = capacity;

        self.capacity_line = format!("{capacity}%");
        self.status_line = format!("{status} ({capacity}%)");
        self.ac_line = if ac_online {
            "AC Connected".to_string()
        } else {
            "On Battery".to_string()
        };
        self.cycles_line = match bat.get_i64("cycle_count") {
            Some(c) => format!("{c} cycles"),
            None => "-- cycles".to_string(),
        };

        match bat.get("health_percent") {
            Some(JsonValue::Float(h)) if h.is_finite() => {
                self.health_line = format!("{h:.1}% capacity");
            }
            Some(JsonValue::Int(h)) => {
                self.health_line = format!("{h:.1}% capacity");
            }
            _ => self.health_line = "Available".to_string(),
        }

        self.wh_line = format_wh(
            bat.get_i64("charge_full"),
            bat.get_i64("charge_full_design"),
        );
        self.last_full_line = format_last_full(cfg.get_i64("last_full_charge_ts"));

        // Top-up button state + caption, cf. `_sync_topup_button`.
        let limit_active = applied < 100;
        self.topup_enabled = self.topup_active || limit_active;
        self.topup_line = topup_caption(
            self.topup_active,
            limit_active,
            capacity,
            &status,
            ac_online,
            applied,
        );

        // Feedback line, cf. `_sync_limit_action_state` (no feedback variant).
        if self.limit_feedback.is_none() {
            self.limit_feedback = Some((
                if applied >= 100 {
                    "Charge limit disabled (charges to 100%).".to_string()
                } else {
                    format!("Active threshold: {applied}%")
                },
                true,
            ));
        }

        self.cal_pill = cal_pill_text(cfg);

        self.limit_supported = bat.get_bool("limit_supported").unwrap_or(false);
        if self.limit_supported {
            self.notice = None;
        } else {
            self.notice = Some((
                "Hardware Charge Limiting Unavailable".to_string(),
                "Your laptop's Embedded Controller (EC) or current firmware does not expose a \
                 programmable charge threshold. Battery health monitoring and charging diagnostics \
                 remain active."
                    .to_string(),
            ));
        }
    }

    /// Cf. `_on_preset_clicked` + `_apply_charge_limit` (slider release).
    /// Synchronous like Qt; re-snapshots for the top-up button on success.
    pub fn set_limit(&mut self, val: i32) {
        let val = val.clamp(40, 100);
        self.slider_val = val;
        let enabled = val < 100;
        match ipc::set_battery_limit(val as i64, enabled) {
            Ok(res) if res.get_bool("ok") == Some(true) => {
                self.applied_limit = if enabled { val } else { 100 };
                let msg = if enabled {
                    format!("Battery charge threshold successfully set to {val}%")
                } else {
                    "Charge limiting disabled (charges to 100%)".to_string()
                };
                self.limit_feedback = Some((msg, true));
                // Re-snapshot for the top-up button, cf. Qt.
                if let Ok(snap) = ipc::rpc("snapshot", Duration::from_secs(5), &[]) {
                    if snap.get_bool("ok") == Some(true) {
                        let cfg = snap
                            .get("config")
                            .cloned()
                            .unwrap_or(JsonValue::Object(vec![]));
                        let bat = snap
                            .get("battery")
                            .cloned()
                            .unwrap_or(JsonValue::Object(vec![]));
                        let topup = bat
                            .get_bool("topup_active")
                            .unwrap_or_else(|| cfg.get_bool("charge_topup_active").unwrap_or(false));
                        let cap = bat.get_i64("capacity").unwrap_or(0).clamp(0, 100) as i32;
                        let status = bat.get_str("status").unwrap_or("Unknown");
                        let ac = bat.get_bool("ac_online").unwrap_or(false);
                        self.topup_active = topup;
                        let limit_active = self.applied_limit < 100;
                        self.topup_enabled = topup || limit_active;
                        self.topup_line =
                            topup_caption(topup, limit_active, cap, status, ac, self.applied_limit);
                    }
                }
            }
            Ok(res) => {
                let err = res.get_str("error").unwrap_or("unsupported on this firmware");
                self.limit_feedback =
                    Some((format!("Unable to write charge limit ({err})"), false));
            }
            Err(e) => {
                self.limit_feedback = Some((format!("Error: {e}"), false));
            }
        }
    }

    /// Cf. `_on_topup_clicked`: sync get_config → start/cancel → refresh.
    pub fn toggle_topup(&mut self) {
        let cfg = match ipc::rpc("config.get", Duration::from_secs(3), &[]) {
            Ok(v) if v.get_bool("ok") == Some(true) => v
                .get("config")
                .cloned()
                .unwrap_or(JsonValue::Object(vec![])),
            _ => JsonValue::Object(vec![]),
        };
        let active = cfg
            .get_bool("charge_topup_active")
            .unwrap_or(self.topup_active);
        let res = if active {
            ipc::topup_cancel()
        } else {
            ipc::topup_start()
        };
        if res
            .as_ref()
            .map(|v| v.get_bool("ok") == Some(true))
            .unwrap_or(false)
        {
            self.refresh();
        } else {
            let err = res
                .as_ref()
                .ok()
                .and_then(|v| v.get_str("error"))
                .unwrap_or("top-up request failed");
            self.limit_feedback = Some((format!("Top-up: {err}"), false));
        }
    }
}

/// Cf. `_resolve_applied_limit` (pure).
fn resolve_applied_limit(cfg: &JsonValue, bat: &JsonValue) -> i32 {
    let topup_active = bat
        .get_bool("topup_active")
        .unwrap_or_else(|| cfg.get_bool("charge_topup_active").unwrap_or(false));
    if !topup_active {
        if let Some(enabled) = bat.get_bool("limit_enabled") {
            if !enabled {
                return 100;
            }
            if let Some(hw) = bat.get_i64("limit") {
                if (40..=100).contains(&hw) {
                    return hw as i32;
                }
            }
        }
    }
    let raw = cfg.get_i64("charge_limit").unwrap_or(80).clamp(40, 100) as i32;
    if cfg.get_bool("charge_limit_enabled").unwrap_or(false) {
        raw
    } else {
        100
    }
}

fn saved_limit(cfg: &JsonValue) -> i32 {
    cfg.get_i64("charge_limit").unwrap_or(80).clamp(40, 100) as i32
}

/// Thousands separator, cf. Python `f"{n:,}"` in `_apply_snapshot`.
fn group_thousands(n: i64) -> String {
    let neg = n < 0;
    let digits: Vec<char> = n.unsigned_abs().to_string().chars().collect();
    let mut out = String::new();
    for (i, c) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*c);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

/// Cf. the Wh/mAh label in `_apply_snapshot` (pure).
fn format_wh(full: Option<i64>, design: Option<i64>) -> String {
    match (full, design) {
        (Some(f), Some(d)) if f >= 15_000_000 => {
            format!("{:.1} / {:.1} Wh", f as f64 / 1_000_000.0, d as f64 / 1_000_000.0)
        }
        (Some(f), Some(d)) => format!("{} / {} mAh", group_thousands(f / 1000), group_thousands(d / 1000)),
        _ => "-- / -- Wh".to_string(),
    }
}

/// Cf. the last-full-charge caption in `_apply_snapshot` (pure).
fn format_last_full(ts: Option<i64>) -> String {
    match ts {
        Some(t) if t > 0 => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(t);
            let days = ((now - t) / 86400).max(0);
            let age = if days == 0 {
                "Today".to_string()
            } else if days == 1 {
                "Yesterday".to_string()
            } else {
                format!("{days} days ago")
            };
            format!("Last Full Charge: {age}")
        }
        _ => "Last Full Charge: Never recorded".to_string(),
    }
}

/// Cf. `_sync_cal_pill` (pure).
fn cal_pill_text(cfg: &JsonValue) -> String {
    if cfg.get_bool("charge_calibration_auto").unwrap_or(false) {
        let days = cfg
            .get_i64("charge_calibration_interval_days")
            .unwrap_or(30)
            .max(1);
        format!("Auto-Calibration: {days}d")
    } else {
        "Auto-Calibration: OFF".to_string()
    }
}

/// Cf. `_sync_topup_button` captions (pure).
fn topup_caption(
    topup_active: bool,
    limit_active: bool,
    capacity: i32,
    status: &str,
    ac_online: bool,
    applied_limit: i32,
) -> String {
    if topup_active {
        if ac_online && status.trim().eq_ignore_ascii_case("not charging") && (95..100).contains(&capacity) {
            format!(
                "Top-Up active ({capacity}%) — EC holds charge above 94% \
                 (unplug briefly to ~94% to force 100%, or cancel)"
            )
        } else if !ac_online {
            format!(
                "Top-Up armed ({capacity}%) — plug in AC to charge to 100%, \
                 then auto-restore {applied_limit}%"
            )
        } else {
            format!(
                "Top-Up active — charging to 100% ({capacity}%), \
                 will restore {applied_limit}% automatically"
            )
        }
    } else if !limit_active {
        "Set a limit below 100% to use one-shot top-up.".to_string()
    } else {
        String::new()
    }
}

fn tank_card(p: crate::Palette, pct: i32, cap: i32, topup: bool, present: bool) -> impl IntoElement {
    let fill = if topup { 0xF59E0B } else { 0x10B981 };
    div().flex().flex_col().gap_1()
        .child(if present {
            crate::widgets::tank(pct, cap, topup, fill, p.surface, p.border, p.sub)
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_row()
                .justify_center()
                .p_3()
                .rounded_md()
                .bg(rgb(p.surface))
                .child(div().text_color(rgb(p.muted)).child("No Battery".to_string()))
                .into_any_element()
        })
        .child(
            div().text_color(rgb(p.sub)).child(if present {
                format!("{pct}% · cap {cap}%{}", if topup { " · top-up" } else { "" })
            } else {
                "No internal battery detected".to_string()
            }),
        )
}

impl CenterApp {
    pub fn render_battery(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let s = &self.battery;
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
        let header = |t: &str| {
            div()
                .text_sm()
                .text_color(rgb(p.text))
                .child(t.to_string())
        };

        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .id("battery-scroll")
            .overflow_y_scroll()
            .child(div().text_2xl().text_color(rgb(p.text)).child("Battery Care (GPUI experiment)"))
            .child(
                div().text_color(rgb(p.sub)).child(
                    "Charge threshold tank, one-time top-up & cell health",
                ),
            )
            .child(
                div().text_color(rgb(p.active_text)).child(s.cal_pill.clone()),
            );

        if let Some(e) = s.load_error.clone() {
            col = col.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(p.err_bg))
                    .text_color(rgb(p.err_text))
                    .child(format!("Battery data incomplete: {e}")),
            );
        }

        // ── Card 1: Charge Level & Limiter Tank ──
        let mut care = div().flex().flex_col().gap_2()
            .child(header("Charge Level & Limiter Tank"))
            .child(
                div().text_color(rgb(p.sub)).child(
                    "Capping maximum charge at 80% significantly reduces chemical wear on \
                     lithium-ion cells, prolonging battery lifespan.".to_string(),
                ),
            )
            .child(tank_card(p, s.capacity, s.slider_val, s.topup_active, s.present));
        if let Some((title, body)) = s.notice.clone() {
            care = care.child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(p.surface))
                    .child(div().text_color(rgb(p.text)).child(title))
                    .child(div().text_color(rgb(p.sub)).child(body)),
            );
        }
        if s.present && s.limit_supported {
            care = care
                .child(
                    div().flex().flex_row().gap_2().children(
                        PRESETS.iter().map(|(v, label)| {
                            let v = *v as i32;
                            let active = s.slider_val == v;
                            div()
                                .id(("preset", v as u64))
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(if active { p.active_bg } else { p.surface }))
                                .text_color(rgb(if active { p.active_text } else { p.sub }))
                                .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                                    this.battery.set_limit(v);
                                    cx.notify();
                                }))
                                .child(label.to_string())
                        }),
                    ),
                )
                .child(
                    div().flex().flex_row().gap_2()
                        .child(
                            gpui_component::button::Button::new("lim-minus")
                                .label("−5")
                                .on_click(cx.listener(
                                    move |this, _e: &ClickEvent, _window, cx| {
                                        let v = this.battery.slider_val - 5;
                                        this.battery.set_limit(v);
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
                                .child(format!("Limit: {}%", s.slider_val)),
                        )
                        .child(
                            gpui_component::button::Button::new("lim-plus")
                                .label("+5")
                                .on_click(cx.listener(
                                    move |this, _e: &ClickEvent, _window, cx| {
                                        let v = this.battery.slider_val + 5;
                                        this.battery.set_limit(v);
                                        cx.notify();
                                    },
                                )),
                        ),
                );
            if let Some((msg, ok)) = s.limit_feedback.clone() {
                care = care.child(
                    div()
                        .text_color(rgb(if ok { p.active_text } else { p.err_text }))
                        .child(msg),
                );
            }
            let topup_label = if s.topup_active {
                "Cancel 100% Top-Up"
            } else {
                "Charge to 100% Once"
            };
            let topup_on = s.topup_enabled;
            care = care.child(
                div().flex().flex_row().gap_2()
                    .child(
                        div()
                            .id("topup-btn")
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(if topup_on { p.active_bg } else { p.surface }))
                            .text_color(rgb(if topup_on { p.active_text } else { p.muted }))
                            .on_click(cx.listener(
                                move |this, _e: &ClickEvent, _window, cx| {
                                    if !this.battery.topup_enabled {
                                        return;
                                    }
                                    this.battery.toggle_topup();
                                    cx.notify();
                                },
                            ))
                            .child(topup_label.to_string()),
                    )
                    .child(
                        div()
                            .text_color(rgb(p.sub))
                            .child(s.topup_line.clone()),
                    ),
            );
        }
        col = col.child(card(care));

        // ── Card 2: Battery Health & Wear ──
        let tile = |title: &str, value: String, sub: String| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_3()
                .rounded_md()
                .bg(rgb(p.surface))
                .child(div().text_color(rgb(p.muted)).child(title.to_string()))
                .child(div().text_color(rgb(p.text)).child(value))
                .child(div().text_color(rgb(p.sub)).child(sub))
        };
        col = col.child(card(
            div().flex().flex_col().gap_2()
                .child(header("Battery Health & Wear"))
                .child(tile("HEALTH", s.health_line.clone(), s.wh_line.clone()))
                .child(tile("POWER SOURCE", s.ac_line.clone(), s.cycles_line.clone()))
                .child(tile("BATTERY STATUS", s.status_line.clone(), s.last_full_line.clone())),
        ));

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
    fn applied_limit_hw_wins_when_enabled() {
        let cfg = cfg_obj(vec![
            ("charge_limit", JsonValue::Int(80)),
            ("charge_limit_enabled", JsonValue::Bool(true)),
        ]);
        let bat = cfg_obj(vec![
            ("limit", JsonValue::Int(60)),
            ("limit_enabled", JsonValue::Bool(true)),
        ]);
        assert_eq!(resolve_applied_limit(&cfg, &bat), 60);
    }

    #[test]
    fn applied_limit_disabled_means_100() {
        let cfg = cfg_obj(vec![
            ("charge_limit", JsonValue::Int(80)),
            ("charge_limit_enabled", JsonValue::Bool(true)),
        ]);
        let bat = cfg_obj(vec![("limit_enabled", JsonValue::Bool(false))]);
        assert_eq!(resolve_applied_limit(&cfg, &bat), 100);
    }

    #[test]
    fn applied_limit_falls_back_to_config() {
        let cfg = cfg_obj(vec![
            ("charge_limit", JsonValue::Int(75)),
            ("charge_limit_enabled", JsonValue::Bool(true)),
        ]);
        assert_eq!(resolve_applied_limit(&cfg, &JsonValue::Object(vec![])), 75);
        let cfg_off = cfg_obj(vec![("charge_limit_enabled", JsonValue::Bool(false))]);
        assert_eq!(resolve_applied_limit(&cfg_off, &JsonValue::Object(vec![])), 100);
    }

    #[test]
    fn wh_format_matches_qt_branches() {
        assert_eq!(format_wh(Some(80_000_000), Some(99_000_000)), "80.0 / 99.0 Wh");
        assert_eq!(format_wh(Some(4_000_000), Some(5_000_000)), "4,000 / 5,000 mAh");
        assert_eq!(format_wh(None, None), "-- / -- Wh");
    }

    #[test]
    fn topup_captions_match_qt() {
        assert!(topup_caption(false, false, 50, "Charging", true, 80)
            .contains("below 100%"));
        assert!(topup_caption(true, true, 50, "Charging", false, 80).contains("plug in AC"));
        assert!(topup_caption(true, true, 96, "Not Charging", true, 80).contains("94%"));
        assert_eq!(topup_caption(false, true, 50, "Charging", true, 80), "");
    }

    #[test]
    fn cal_pill_matches_qt() {
        let on = cfg_obj(vec![
            ("charge_calibration_auto", JsonValue::Bool(true)),
            ("charge_calibration_interval_days", JsonValue::Int(14)),
        ]);
        assert_eq!(cal_pill_text(&on), "Auto-Calibration: 14d");
        assert_eq!(cal_pill_text(&JsonValue::Object(vec![])), "Auto-Calibration: OFF");
    }
}
