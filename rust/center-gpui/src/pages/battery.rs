//! Battery Care page (`src/gigamate/ui/pages/battery_page.py`).
//!
//! Load order mirrors Qt `reload_from_config`: `snapshot()` first (5 s),
//! `config.get` fallback when the snapshot fails. All mutating RPCs
//! (`battery.limit.set`, `battery.topup.start`, `battery.topup.cancel`) run
//! off the UI thread via `jobs::run_background`.

use std::time::Duration;

use gpui::{div, prelude::*, px, rgb, ClickEvent, Context, FontWeight, Window};
use gpui_component::slider::Slider;
use gigamate_common::json::JsonValue;

use crate::ipc;
use crate::jobs;
use crate::theme::Tone;
use crate::ui::{self, ButtonVariant};
use crate::widgets;
use crate::CenterApp;

const PRESET_OPTIONS: [(&str, &str); 3] = [
    ("60", "60% Storage"),
    ("80", "80% Daily Care"),
    ("100", "100% Full"),
];

pub struct BatteryState {
    pub present: bool,
    pub capacity: i32,
    pub applied_limit: i32,
    pub slider_val: i32,
    pub health_pct: Option<f32>,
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
    pub busy: bool,
}

impl BatteryState {
    pub(crate) fn empty() -> Self {
        Self {
            present: true,
            capacity: 0,
            applied_limit: 80,
            slider_val: 80,
            health_pct: None,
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
            busy: false,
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
        self.apply_snapshot(&snap);
    }

    /// Apply a live daemon snapshot without blocking RPCs.
    /// Returns `true` if `slider_val` changed so `battery_limit_slider` can resync.
    pub fn apply_snapshot(&mut self, snap: &JsonValue) -> bool {
        if snap.get_bool("transition_running") == Some(true) {
            return false;
        }
        let cfg = snap
            .get("config")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        let bat = snap
            .get("battery")
            .cloned()
            .unwrap_or(JsonValue::Object(vec![]));
        let prev_slider = self.slider_val;
        if !self.busy {
            self.limit_feedback = None;
        }
        self.apply(&cfg, &bat);
        self.slider_val != prev_slider
    }

    /// Recompute all display lines from config + battery, cf. `_apply_snapshot`.
    pub(crate) fn apply(&mut self, cfg: &JsonValue, bat: &JsonValue) {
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
            self.health_pct = None;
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
                self.health_pct = Some((*h as f32).clamp(0.0, 100.0));
                self.health_line = format!("{h:.1}%");
            }
            Some(JsonValue::Int(h)) => {
                self.health_pct = Some((*h as f32).clamp(0.0, 100.0));
                self.health_line = format!("{h:.1}%");
            }
            _ => {
                self.health_pct = None;
                self.health_line = "--".to_string();
            }
        }

        self.wh_line = format_wh(
            bat.get_i64("charge_full"),
            bat.get_i64("charge_full_design"),
        );
        self.last_full_line = format_last_full(cfg.get_i64("last_full_charge_ts"));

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
            format!(
                "{:.1} / {:.1} Wh",
                f as f64 / 1_000_000.0,
                d as f64 / 1_000_000.0
            )
        }
        (Some(f), Some(d)) => format!(
            "{} / {} mAh",
            group_thousands(f / 1000),
            group_thousands(d / 1000)
        ),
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
        if ac_online
            && status.trim().eq_ignore_ascii_case("not charging")
            && (95..100).contains(&capacity)
        {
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

impl CenterApp {
    /// Apply `battery.limit.set` asynchronously off the UI thread, then refresh
    /// the battery snapshot.
    pub fn apply_battery_limit(&mut self, val: i32, cx: &mut Context<Self>) {
        let val = val.clamp(40, 100);
        self.battery.slider_val = val;
        if self.battery.busy {
            return;
        }
        self.battery.busy = true;
        cx.notify();

        let enabled = val < 100;
        jobs::run_background(
            cx,
            move || match ipc::set_battery_limit(val as i64, enabled) {
                Ok(res) if res.get_bool("ok") == Some(true) => "ok".to_string(),
                Ok(res) => format!(
                    "err:{}",
                    res.get_str("error").unwrap_or("unsupported on this firmware")
                ),
                Err(e) => format!("err:{e}"),
            },
            move |this, cx, out| {
                this.battery.busy = false;
                if out == "ok" {
                    this.battery.applied_limit = if enabled { val } else { 100 };
                    let msg = if enabled {
                        format!("Battery charge threshold set to {val}%")
                    } else {
                        "Charge limiting disabled (charges to 100%)".to_string()
                    };
                    this.battery.limit_feedback = Some((msg, true));
                    this.refresh_battery_async(cx);
                } else {
                    let err = out.strip_prefix("err:").unwrap_or(&out);
                    this.battery.limit_feedback =
                        Some((format!("Unable to write charge limit ({err})"), false));
                }
            },
        );
    }

    /// Toggle one-shot 100% top-up (`battery.topup.start` / `battery.topup.cancel`)
    /// asynchronously off the UI thread.
    pub fn toggle_battery_topup(&mut self, cx: &mut Context<Self>) {
        if self.battery.busy || !self.battery.topup_enabled {
            return;
        }
        self.battery.busy = true;
        let fallback_active = self.battery.topup_active;
        cx.notify();

        jobs::run_background(
            cx,
            move || {
                let cfg = match ipc::rpc("config.get", Duration::from_secs(3), &[]) {
                    Ok(v) if v.get_bool("ok") == Some(true) => v
                        .get("config")
                        .cloned()
                        .unwrap_or(JsonValue::Object(vec![])),
                    _ => JsonValue::Object(vec![]),
                };
                let active = cfg
                    .get_bool("charge_topup_active")
                    .unwrap_or(fallback_active);
                let res = if active {
                    ipc::topup_cancel()
                } else {
                    ipc::topup_start()
                };
                match res {
                    Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                    Ok(v) => format!(
                        "err:{}",
                        v.get_str("error").unwrap_or("top-up request failed")
                    ),
                    Err(e) => format!("err:{e}"),
                }
            },
            |this, cx, out| {
                this.battery.busy = false;
                if out == "ok" {
                    this.refresh_battery_async(cx);
                } else {
                    let err = out.strip_prefix("err:").unwrap_or(&out);
                    this.battery.limit_feedback = Some((format!("Top-up: {err}"), false));
                }
            },
        );
    }

    fn refresh_battery_async(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move { ipc::rpc("snapshot", Duration::from_secs(5), &[]).ok() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(snap) = snap {
                    if snap.get_bool("ok") == Some(true)
                        && snap.get_bool("transition_running") != Some(true)
                    {
                        let cfg = snap
                            .get("config")
                            .cloned()
                            .unwrap_or(JsonValue::Object(vec![]));
                        let bat = snap
                            .get("battery")
                            .cloned()
                            .unwrap_or(JsonValue::Object(vec![]));
                        this.battery.apply(&cfg, &bat);
                        this.sliders_dirty = true;
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn render_battery(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.tokens();
        let s = &self.battery;

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w(px(0.0))
            .gap_4()
            .p_6()
            .id("battery-scroll")
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(ui::page_header(
                        "Battery Care",
                        "Charge threshold tank, one-time top-up & cell health",
                        &t,
                    ))
                    .child(ui::link_pill(
                        "bat-cal-link",
                        s.cal_pill.clone(),
                        &t,
                        cx.listener(|this, _e: &ClickEvent, _window, cx| {
                            this.navigate_to("automation:calibration", cx);
                        }),
                    )),
            );

        if let Some(e) = s.load_error.clone() {
            col = col.child(ui::banner(
                "Battery Data Incomplete",
                e,
                Tone::Error,
                &t,
            ));
        }

        // ── Card 1: Charge Level & Limiter Tank ──
        let fill_col = if s.topup_active {
            t.warning.fg
        } else {
            t.success.fg
        };
        let mut care = ui::card(&t)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child("Charge Level & Limiter Tank"),
                    )
                    .child(ui::status_pill(
                        if s.present {
                            format!("{}% · Cap {}%", s.capacity, s.slider_val)
                        } else {
                            "No Battery".to_string()
                        },
                        if s.topup_active {
                            Tone::Warning
                        } else {
                            Tone::Success
                        },
                        &t,
                    )),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(t.text_secondary))
                    .child(
                        "Capping maximum charge at 80% significantly reduces chemical wear on \
                         lithium-ion cells, prolonging battery lifespan.",
                    ),
            )
            .child(widgets::battery_tank(
                s.capacity,
                s.slider_val,
                s.topup_active,
                s.present,
                fill_col,
                t.primary,
                t.surface_container_high,
                t.outline,
                t.text_primary,
                t.text_muted,
            ));

        if let Some((title, body)) = s.notice.clone() {
            care = care.child(ui::banner(title, body, Tone::Warning, &t));
        }

        if s.present && s.limit_supported {
            let active_preset = match s.slider_val {
                60 => "60",
                80 => "80",
                100 => "100",
                _ => "",
            };
            let entity = cx.entity().downgrade();
            care = care
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_muted))
                                .child("QUICK PRESETS"),
                        )
                        .child(ui::segmented_bar(
                            "bat-preset",
                            &PRESET_OPTIONS,
                            active_preset,
                            &t,
                            move |key, window, app| {
                                if let Ok(v) = key.parse::<i32>() {
                                    let _ = entity.update(app, |this, cx| {
                                        this.battery_limit_slider.update(cx, |sl, cx| {
                                            sl.set_value(v as f32, window, cx);
                                        });
                                        this.apply_battery_limit(v, cx);
                                    });
                                }
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(ui::status_pill(
                            format!("Limit: {}%", s.slider_val),
                            Tone::Info,
                            &t,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .child(Slider::new(&self.battery_limit_slider).disabled(s.busy)),
                        ),
                );

            if let Some((msg, ok)) = s.limit_feedback.clone() {
                care = care.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(if ok { t.success.fg } else { t.error.fg }))
                        .child(msg),
                );
            }

            // Divider + One-Shot 100% Top-Up
            let topup_label = if s.topup_active {
                "Cancel 100% Top-Up"
            } else {
                "Charge to 100% Once"
            };
            let topup_variant = if s.topup_active {
                ButtonVariant::Danger
            } else {
                ButtonVariant::Primary
            };
            care = care
                .child(div().h(px(1.0)).w_full().bg(rgb(t.divider)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .flex_1()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child("One-Shot 100% Top-Up"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(t.text_secondary))
                                        .child(if s.topup_line.is_empty() {
                                            "Temporarily charge to 100% for travel, then restore your cap automatically.".to_string()
                                        } else {
                                            s.topup_line.clone()
                                        }),
                                ),
                        )
                        .child(ui::action_button(
                            "topup-btn",
                            topup_label,
                            topup_variant,
                            !s.topup_enabled || s.busy,
                            &t,
                            cx.listener(|this, _e: &ClickEvent, _window, cx| {
                                this.toggle_battery_topup(cx);
                            }),
                        )),
                );
        }
        col = col.child(care);

        // ── Card 2: Battery Health & Wear (3-column grid) ──
        let health_frac = s.health_pct.map(|h| h / 100.0).unwrap_or(0.0);
        let health_col = match s.health_pct {
            Some(h) if h >= 80.0 => t.success.fg,
            Some(h) if h >= 60.0 => t.warning.fg,
            Some(_) => t.error.fg,
            None => t.text_muted,
        };
        let health_tile = ui::metric_tile(&t)
            .flex_1()
            .items_center()
            .child(
                div()
                    .w_full()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_muted))
                    .child("HEALTH"),
            )
            .child(widgets::arc_gauge_with_readout(
                health_frac,
                health_col,
                t.surface_container,
                s.health_line.clone(),
                Some("Health"),
                t.text_primary,
                t.text_muted,
            ))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(t.text_secondary))
                    .child(s.wh_line.clone()),
            );

        let power_tile = ui::metric_tile(&t)
            .flex_1()
            .justify_between()
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_muted))
                    .child("POWER SOURCE"),
            )
            .child(
                div()
                    .text_size(px(16.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_primary))
                    .child(s.ac_line.clone()),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(t.text_secondary))
                    .child(s.cycles_line.clone()),
            );

        let status_tile = ui::metric_tile(&t)
            .flex_1()
            .justify_between()
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_muted))
                    .child("BATTERY STATUS"),
            )
            .child(
                div()
                    .text_size(px(16.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_primary))
                    .child(s.status_line.clone()),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(t.text_secondary))
                    .child(s.last_full_line.clone()),
            );

        col = col.child(
            ui::card(&t)
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.text_primary))
                        .child("Battery Health & Wear"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_3()
                        .child(health_tile)
                        .child(power_tile)
                        .child(status_tile),
                ),
        );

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
        assert_eq!(
            resolve_applied_limit(&cfg, &JsonValue::Object(vec![])),
            75
        );
        let cfg_off = cfg_obj(vec![("charge_limit_enabled", JsonValue::Bool(false))]);
        assert_eq!(
            resolve_applied_limit(&cfg_off, &JsonValue::Object(vec![])),
            100
        );
    }

    #[test]
    fn wh_format_matches_qt_branches() {
        assert_eq!(
            format_wh(Some(80_000_000), Some(99_000_000)),
            "80.0 / 99.0 Wh"
        );
        assert_eq!(
            format_wh(Some(4_000_000), Some(5_000_000)),
            "4,000 / 5,000 mAh"
        );
        assert_eq!(format_wh(None, None), "-- / -- Wh");
    }

    #[test]
    fn topup_captions_match_qt() {
        assert!(topup_caption(false, false, 50, "Charging", true, 80).contains("below 100%"));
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
        assert_eq!(
            cal_pill_text(&JsonValue::Object(vec![])),
            "Auto-Calibration: OFF"
        );
    }
}
