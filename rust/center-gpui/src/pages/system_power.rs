//! System Power page: native engine health, CPU/display scaling, hardware
//! power savers with hover conflict details, and deep-idle diagnostics.
//!
//! Data comes from `system_power.status` (gigamate-powerd merged with display
//! refresh) plus `config.get` for the stored intent. Mutations go through
//! `system_power.set` / `system_power.reapply` / `system_power.takeover`.

use std::time::Duration;

use gigamate_common::json::JsonValue;
use gpui::{div, prelude::*, px, rgb, Context, Div, FontWeight, SharedString, WeakEntity, Window};

use crate::theme::{ThemeTokens, Tone};
use crate::{ipc, jobs, ui, CenterApp};

const EPP_OPTIONS: [(&str, &str); 4] = [
    ("power", "Power"),
    ("balance_power", "Bal. Power"),
    ("balance_performance", "Bal. Perf"),
    ("performance", "Performance"),
];
const GOVERNOR_OPTIONS: [(&str, &str); 3] = [
    ("powersave", "Power Save"),
    ("schedutil", "Schedutil"),
    ("performance", "Performance"),
];
const ASPM_OPTIONS: [(&str, &str); 3] = [
    ("default", "Default"),
    ("powersave", "Power Save"),
    ("powersupersave", "Super Save"),
];
const HZ_FALLBACK: [u32; 4] = [60, 120, 165, 240];

#[derive(Clone, Default)]
pub struct KnobRow {
    pub id: String,
    pub label: String,
    pub desired: String,
    pub observed: String,
    pub state: String,
    pub suspected_actor: String,
    pub hint: String,
}

impl KnobRow {
    fn from_json(v: &JsonValue) -> Self {
        Self {
            id: v.get_str("id").unwrap_or("").to_string(),
            label: v.get_str("label").unwrap_or("?").to_string(),
            desired: v.get_str("desired").unwrap_or("-").to_string(),
            observed: v.get_str("observed").unwrap_or("-").to_string(),
            state: v.get_str("state").unwrap_or("ok").to_string(),
            suspected_actor: v.get_str("suspected_actor").unwrap_or("").to_string(),
            hint: v.get_str("remediation_hint").unwrap_or("").to_string(),
        }
    }

    fn tone(&self) -> Tone {
        match self.state.as_str() {
            "ok" => Tone::Success,
            "healed" => Tone::Warning,
            "conflict" => Tone::Error,
            "unsupported" => Tone::Neutral,
            _ => Tone::Error,
        }
    }

    fn needs_badge(&self) -> bool {
        matches!(self.state.as_str(), "healed" | "conflict" | "error")
    }
}

pub struct SystemPowerState {
    pub config: JsonValue,
    pub daemon_reachable: bool,
    pub ppd_owned: bool,
    pub active_profile: String,
    pub ac_online: Option<bool>,
    pub enabled: bool,
    pub conflict_count: usize,
    pub knobs: Vec<KnobRow>,
    pub static_conflicts: Vec<String>,
    pub display_backend: String,
    pub display_enabled: bool,
    pub display_ac_hz: Option<i64>,
    pub display_battery_hz: Option<i64>,
    pub display_observed_hz: Option<i64>,
    pub display_available_hz: Vec<u32>,
    pub display_error: Option<String>,
    pub s0ix_supported: bool,
    pub s2idle_available: bool,
    pub last_sleep_ms: Option<i64>,
    pub deepest_cstate: Option<String>,
    pub pc_cstate_pct: Option<f64>,
    pub stuck_devices: Vec<String>,
    pub load_error: Option<String>,
    pub busy: bool,
    pub feedback: Option<(String, bool)>,
    pub hovered_knob: Option<usize>,
}

impl SystemPowerState {
    pub fn empty() -> Self {
        Self {
            config: JsonValue::Object(vec![]),
            daemon_reachable: false,
            ppd_owned: false,
            active_profile: "balanced".into(),
            ac_online: None,
            enabled: true,
            conflict_count: 0,
            knobs: Vec::new(),
            static_conflicts: Vec::new(),
            display_backend: "unsupported".into(),
            display_enabled: false,
            display_ac_hz: None,
            display_battery_hz: None,
            display_observed_hz: None,
            display_available_hz: Vec::new(),
            display_error: None,
            s0ix_supported: false,
            s2idle_available: false,
            last_sleep_ms: None,
            deepest_cstate: None,
            pc_cstate_pct: None,
            stuck_devices: Vec::new(),
            load_error: None,
            busy: false,
            feedback: None,
            hovered_knob: None,
        }
    }

    pub fn load() -> Self {
        let mut state = Self::empty();
        state.refresh();
        state
    }

    pub fn refresh(&mut self) {
        match ipc::rpc("system_power.status", Duration::from_secs(5), &[]) {
            Ok(v) => {
                self.apply_status(&v);
                self.load_error = None;
            }
            Err(err) => self.load_error = Some(err),
        }
        if let Ok(v) = ipc::rpc("config.get", Duration::from_secs(3), &[]) {
            if let Some(cfg) = v.get("config") {
                self.config = cfg.clone();
            }
        }
    }

    pub fn apply_status(&mut self, v: &JsonValue) {
        if v.get_bool("ok") == Some(false) {
            self.load_error = v.get_str("error").map(str::to_string);
            return;
        }
        self.daemon_reachable = v.get_bool("daemon_reachable").unwrap_or(false);
        self.conflict_count = 0;
        if let Some(engine) = v.get("native_engine") {
            if !matches!(engine, JsonValue::Null) {
                self.ppd_owned = engine.get_bool("ppd_owned").unwrap_or(false);
                self.active_profile = engine
                    .get_str("active_profile")
                    .unwrap_or("balanced")
                    .to_string();
                self.ac_online = engine.get_bool("ac_online");
                self.enabled = engine.get_bool("enabled").unwrap_or(true);
                self.knobs = engine
                    .get_array("knobs")
                    .map(|rows| rows.iter().map(KnobRow::from_json).collect())
                    .unwrap_or_default();
                self.conflict_count =
                    engine.get_i64("conflict_count").unwrap_or(0).max(0) as usize;
            }
        }
        self.static_conflicts = v
            .get_array("conflicts")
            .map(|items| {
                items
                    .iter()
                    .filter_map(|c| {
                        let name = c.get_str("name")?;
                        let detail = c.get_str("detail").unwrap_or("");
                        Some(if detail.is_empty() {
                            name.to_string()
                        } else {
                            format!("{name}: {detail}")
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.conflict_count += self.static_conflicts.len();

        if let Some(d) = v.get("display_refresh") {
            self.display_backend = d.get_str("backend").unwrap_or("unsupported").to_string();
            self.display_enabled = d.get_bool("enabled").unwrap_or(false);
            self.display_ac_hz = d.get_i64("ac_hz");
            self.display_battery_hz = d.get_i64("battery_hz");
            self.display_observed_hz = d.get_i64("observed_hz");
            self.display_available_hz = d
                .get_array("available_hz")
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|hz| match hz {
                            JsonValue::Int(n) => u32::try_from(*n).ok(),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.display_error = d.get_str("last_error").map(str::to_string);
        }
        if let Some(i) = v.get("idle_diag") {
            self.s0ix_supported = i.get_bool("s0ix_supported").unwrap_or(false);
            self.s2idle_available = i.get_bool("s2idle_available").unwrap_or(false);
            self.last_sleep_ms = i.get_i64("last_s0ix_residency_ms");
            self.deepest_cstate = i.get_str("deepest_cstate").map(str::to_string);
            self.pc_cstate_pct = i.get_f64("pc_cstate_pct");
            self.stuck_devices = i
                .get_array("stuck_pci_devices")
                .into_iter()
                .flatten()
                .chain(i.get_array("stuck_usb_devices").into_iter().flatten())
                .filter_map(|d| match d {
                    JsonValue::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
        }
    }

    fn knob(&self, id: &str) -> Option<&KnobRow> {
        self.knobs.iter().find(|k| k.id == id)
    }

    fn cfg_str(&self, path: &[&str]) -> Option<&str> {
        match cfg_path(&self.config, path)? {
            JsonValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn cfg_bool(&self, path: &[&str]) -> Option<bool> {
        match cfg_path(&self.config, path)? {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

fn cfg_path<'a>(value: &'a JsonValue, path: &[&str]) -> Option<&'a JsonValue> {
    let mut cur = value;
    for key in path {
        cur = cur.get(key)?;
    }
    Some(cur)
}

fn patch_section(section: &str, key: &str, value: JsonValue) -> JsonValue {
    JsonValue::obj(vec![(
        section,
        JsonValue::obj(vec![(key, value)]),
    )])
}

fn tiny_label(text: impl Into<SharedString>, t: &ThemeTokens) -> Div {
    div()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(t.text_muted))
        .child(text.into())
}

fn detail_line(text: String, t: &ThemeTokens) -> Div {
    div()
        .text_size(px(11.5))
        .text_color(rgb(t.text_secondary))
        .child(text)
}

fn dot(color: u32) -> Div {
    div().w(px(7.0)).h(px(7.0)).rounded_full().bg(rgb(color))
}

fn hz_selector(
    id: &'static str,
    ac: bool,
    available: &[u32],
    current: Option<i64>,
    t: &ThemeTokens,
    entity: WeakEntity<CenterApp>,
) -> Div {
    let modes: Vec<u32> = if available.is_empty() {
        HZ_FALLBACK.to_vec()
    } else {
        available.to_vec()
    };
    let mut row = div().flex().flex_row().items_center().flex_wrap().gap_1();
    for hz in modes {
        let selected = current == Some(hz as i64);
        let entity = entity.clone();
        let hover_bg = t.surface_container_highest;
        row = row.child(
            div()
                .id((id, hz as usize))
                .px(px(9.0))
                .py(px(4.0))
                .rounded(px(7.0))
                .bg(rgb(if selected {
                    t.primary_container
                } else {
                    t.surface_container_high
                }))
                .border_1()
                .border_color(rgb(if selected {
                    t.primary
                } else {
                    t.outline_variant
                }))
                .text_size(px(11.5))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(rgb(if selected {
                    t.on_primary_container
                } else {
                    t.text_secondary
                }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(move |_, _, app| {
                    let patch = if ac {
                        patch_section("display", "ac_hz", JsonValue::Int(hz as i64))
                    } else {
                        patch_section("display", "battery_hz", JsonValue::Int(hz as i64))
                    };
                    let _ = entity.update(app, |this, cx| this.system_power_patch(patch, cx));
                })
                .child(format!("{hz} Hz")),
        );
    }
    row
}

impl CenterApp {
    /// Patch `config.json["system_power"]` and push it to gigamate-powerd.
    pub fn system_power_patch(&mut self, patch: JsonValue, cx: &mut Context<Self>) {
        if self.system_power.busy {
            return;
        }
        self.system_power.busy = true;
        cx.notify();
        jobs::run_background(
            cx,
            move || {
                match ipc::rpc(
                    "system_power.set",
                    Duration::from_secs(10),
                    &[("patch", patch)],
                ) {
                    Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                    Ok(v) => format!("err:{}", v.get_str("error").unwrap_or("set failed")),
                    Err(e) => format!("err:{e}"),
                }
            },
            |this, cx, out| {
                this.system_power.busy = false;
                if out == "ok" {
                    this.system_power.feedback =
                        Some(("Power policy applied".to_string(), true));
                    this.system_power.refresh();
                } else {
                    let err = out.strip_prefix("err:").unwrap_or(&out).to_string();
                    this.system_power.feedback = Some((err, false));
                }
                cx.notify();
            },
        );
    }

    pub fn system_power_reapply(&mut self, cx: &mut Context<Self>) {
        if self.system_power.busy {
            return;
        }
        self.system_power.busy = true;
        cx.notify();
        jobs::run_background(
            cx,
            || {
                match ipc::rpc("system_power.reapply", Duration::from_secs(30), &[]) {
                    Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                    Ok(v) => format!("err:{}", v.get_str("error").unwrap_or("reapply failed")),
                    Err(e) => format!("err:{e}"),
                }
            },
            |this, cx, out| {
                this.system_power.busy = false;
                this.system_power.feedback = Some(if out == "ok" {
                    ("All power knobs re-applied".to_string(), true)
                } else {
                    (
                        out.strip_prefix("err:").unwrap_or(&out).to_string(),
                        false,
                    )
                });
                this.system_power.refresh();
                cx.notify();
            },
        );
    }

    pub fn system_power_takeover(&mut self, cx: &mut Context<Self>) {
        if self.system_power.busy {
            return;
        }
        self.system_power.busy = true;
        cx.notify();
        jobs::run_background(
            cx,
            || match ipc::rpc("system_power.takeover", Duration::from_secs(60), &[]) {
                Ok(v) if v.get_bool("ok") == Some(true) => "ok".to_string(),
                Ok(v) => format!("err:{}", v.get_str("error").unwrap_or("takeover failed")),
                Err(e) => format!("err:{e}"),
            },
            |this, cx, out| {
                this.system_power.busy = false;
                this.system_power.feedback = Some(if out == "ok" {
                    (
                        "TLP/PPD disabled; GigaMate now owns the power profile".to_string(),
                        true,
                    )
                } else {
                    (
                        out.strip_prefix("err:").unwrap_or(&out).to_string(),
                        false,
                    )
                });
                this.system_power.refresh();
                cx.notify();
            },
        );
    }

    pub fn render_system_power(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.tokens();
        let s = &self.system_power;
        let entity = cx.entity().downgrade();

        let mut col = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w(px(0.0))
            .gap_4()
            .p_6()
            .child(ui::page_header(
                "System Power",
                "Native TLP/PPD replacement, AC/DC tuning, drift guard & deep-idle health",
                &t,
            ));

        if let Some(err) = s.load_error.clone() {
            col = col.child(ui::banner("Power Engine Unreachable", err, Tone::Error, &t));
        }

        // ── Card 1: Engine & Conflict Health ──
        let (health_text, health_tone) = if !s.daemon_reachable {
            ("Daemon Offline".to_string(), Tone::Error)
        } else if s.conflict_count > 0 {
            (
                format!("Conflict Detected ({})", s.conflict_count),
                Tone::Warning,
            )
        } else if s.ppd_owned {
            ("Native Engine Active".to_string(), Tone::Success)
        } else {
            ("Coexist Mode".to_string(), Tone::Warning)
        };
        let mut health = ui::card(&t)
            .child(ui::section_title_row(
                "Engine & Conflict Health",
                ui::status_pill(health_text, health_tone, &t),
                &t,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(ui::status_pill(
                        format!(
                            "PPD owner: {}",
                            if s.ppd_owned { "GigaMate" } else { "external / none" }
                        ),
                        if s.ppd_owned { Tone::Success } else { Tone::Neutral },
                        &t,
                    ))
                    .child(ui::status_pill(
                        format!("Profile: {}", s.active_profile),
                        Tone::Accent,
                        &t,
                    ))
                    .child(ui::status_pill(
                        match s.ac_online {
                            Some(true) => "On AC".to_string(),
                            Some(false) => "On Battery".to_string(),
                            None => "Power source: ?".to_string(),
                        },
                        Tone::Neutral,
                        &t,
                    ))
                    .child(ui::status_pill(
                        if s.enabled { "Engine enabled" } else { "Engine disabled" },
                        if s.enabled { Tone::Success } else { Tone::Neutral },
                        &t,
                    )),
            );
        if !s.static_conflicts.is_empty() {
            health = health.child(ui::banner(
                "Competing power managers",
                s.static_conflicts.join(" · "),
                Tone::Warning,
                &t,
            ));
        }
        let conflicted: Vec<String> = s
            .knobs
            .iter()
            .filter(|k| k.state == "conflict")
            .map(|k| format!("{} ({})", k.label, k.suspected_actor))
            .collect();
        if !conflicted.is_empty() {
            health = health.child(ui::banner(
                "Live knob conflict",
                format!(
                    "{} — writes are paused to avoid thrashing.",
                    conflicted.join(", ")
                ),
                Tone::Error,
                &t,
            ));
        }
        let reapply_entity = entity.clone();
        let takeover_entity = entity.clone();
        health = health.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(ui::action_button(
                    "sp-reapply",
                    "Re-apply All",
                    ui::ButtonVariant::Secondary,
                    s.busy,
                    &t,
                    move |_, _, app| {
                        let _ = reapply_entity.update(app, |this, cx| this.system_power_reapply(cx));
                    },
                ))
                .child(ui::action_button(
                    "sp-takeover",
                    "Take Over From TLP/PPD",
                    ui::ButtonVariant::Primary,
                    s.busy,
                    &t,
                    move |_, _, app| {
                        let _ = takeover_entity.update(app, |this, cx| this.system_power_takeover(cx));
                    },
                )),
        );
        if let Some((msg, ok)) = s.feedback.clone() {
            health = health.child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(if ok { t.success.fg } else { t.error.fg }))
                    .child(msg),
            );
        }
        col = col.child(health);

        // ── Card 2: CPU & Display Scaling ──
        let epp_ac = s.cfg_str(&["system_power", "ac", "cpu_epp"]).unwrap_or("performance");
        let epp_bat = s.cfg_str(&["system_power", "battery", "cpu_epp"]).unwrap_or("power");
        let gov_ac = s.cfg_str(&["system_power", "ac", "cpu_governor"]).unwrap_or("powersave");
        let gov_bat = s.cfg_str(&["system_power", "battery", "cpu_governor"]).unwrap_or("powersave");
        let boost_bat = s.cfg_bool(&["system_power", "battery", "cpu_boost"]).unwrap_or(false);

        let mut cpu = ui::card(&t).child(ui::section_title_row(
            "CPU & Display Scaling",
            ui::status_pill(
                if s.ac_online == Some(true) { "AC policy" } else { "Battery policy" },
                Tone::Accent,
                &t,
            ),
            &t,
        ));
        for (label, prefix, active, section) in [
            ("AC EPP", "sp-epp-ac", epp_ac, "ac"),
            ("Battery EPP", "sp-epp-bat", epp_bat, "battery"),
        ] {
            let entity_cb = entity.clone();
            cpu = cpu.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tiny_label(label, &t))
                    .child(ui::segmented_bar(
                        prefix,
                        &EPP_OPTIONS,
                        active,
                        &t,
                        move |key, _, app| {
                            let patch =
                                patch_section(section, "cpu_epp", JsonValue::Str(key.into()));
                            let _ = entity_cb
                                .update(app, |this, cx| this.system_power_patch(patch, cx));
                        },
                    )),
            );
        }
        for (label, prefix, active, section) in [
            ("AC Governor", "sp-gov-ac", gov_ac, "ac"),
            ("Battery Governor", "sp-gov-bat", gov_bat, "battery"),
        ] {
            let entity_cb = entity.clone();
            cpu = cpu.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tiny_label(label, &t))
                    .child(ui::segmented_bar(
                        prefix,
                        &GOVERNOR_OPTIONS,
                        active,
                        &t,
                        move |key, _, app| {
                            let patch =
                                patch_section(section, "cpu_governor", JsonValue::Str(key.into()));
                            let _ = entity_cb
                                .update(app, |this, cx| this.system_power_patch(patch, cx));
                        },
                    )),
            );
        }
        let boost_entity = entity.clone();
        cpu = cpu.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(tiny_label("Turbo / Boost on Battery", &t))
                .child(ui::action_button(
                    "sp-boost-bat",
                    if boost_bat { "Enabled" } else { "Disabled" },
                    if boost_bat {
                        ui::ButtonVariant::Primary
                    } else {
                        ui::ButtonVariant::Secondary
                    },
                    s.busy,
                    &t,
                    move |_, _, app| {
                        let patch =
                            patch_section("battery", "cpu_boost", JsonValue::Bool(!boost_bat));
                        let _ = boost_entity
                            .update(app, |this, cx| this.system_power_patch(patch, cx));
                    },
                )),
        );

        cpu = cpu.child(ui::divider(&t)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .child(tiny_label("Internal Display Refresh", &t))
                .child(ui::status_pill(
                    format!(
                        "{} · observed {} Hz",
                        s.display_backend,
                        s.display_observed_hz
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "-".into())
                    ),
                    Tone::Neutral,
                    &t,
                )),
        );
        if s.display_error.is_some() {
            cpu = cpu.child(div().text_size(px(11.5)).text_color(rgb(t.warning.fg)).child(
                s.display_error.clone().unwrap_or_default(),
            ));
        }
        for (label, ac, current) in [
            ("AC Hz", true, s.display_ac_hz),
            ("Battery Hz", false, s.display_battery_hz),
        ] {
            cpu = cpu.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tiny_label(label, &t))
                    .child(hz_selector(
                        if ac { "sp-hz-ac" } else { "sp-hz-bat" },
                        ac,
                        &s.display_available_hz,
                        current,
                        &t,
                        entity.clone(),
                    )),
            );
        }
        col = col.child(cpu);

        // ── Card 3: Hardware Power Savers ──
        let aspm_active = s
            .cfg_str(&["system_power", "battery", "pcie_aspm"])
            .unwrap_or("powersave");
        let aspm_entity = entity.clone();
        let mut savers = ui::card(&t).child(ui::section_title_row(
            "Hardware Power Savers",
            ui::status_pill("Battery policy", Tone::Accent, &t),
            &t,
        ));
        for (idx, id) in [
            "wifi_ps",
            "pcie_aspm",
            "pci_runtime_pm",
            "usb_autosuspend",
            "audio_ps",
            "kernel_vm",
        ]
        .iter()
        .enumerate()
        {
            let Some(row) = s.knob(id).cloned() else {
                continue;
            };
            if *id == "pcie_aspm" {
                savers = savers.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(tiny_label("ASPM Policy", &t))
                        .child(ui::segmented_bar(
                            "sp-aspm",
                            &ASPM_OPTIONS,
                            aspm_active,
                            &t,
                            {
                                let entity_cb = aspm_entity.clone();
                                move |key, _, app| {
                                    let patch = patch_section(
                                        "battery",
                                        "pcie_aspm",
                                        JsonValue::Str(key.into()),
                                    );
                                    let _ = entity_cb.update(app, |this, cx| {
                                        this.system_power_patch(patch, cx)
                                    });
                                }
                            },
                        )),
                );
            }
            let hovered = s.hovered_knob == Some(idx);
            let tone = row.tone();
            let badge_tone = tone;
            savers = savers.child(
                div()
                    .id(("sp-knob", idx))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        let next = if *hovered { Some(idx) } else { None };
                        if this.system_power.hovered_knob != next {
                            this.system_power.hovered_knob = next;
                            cx.notify();
                        }
                    }))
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
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(dot(t.tone(tone).fg))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(rgb(t.text_primary))
                                            .child(row.label.clone()),
                                    )
                                    .when(row.needs_badge(), |el| {
                                        el.child(ui::status_pill(
                                            row.state.to_uppercase(),
                                            badge_tone,
                                            &t,
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(format!(
                                        "{} → {}",
                                        row.desired, row.observed
                                    )),
                            ),
                    )
                    .when(hovered, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .p_2()
                                .rounded(px(8.0))
                                .bg(rgb(t.surface_container_high))
                                .border_1()
                                .border_color(rgb(t.outline_variant))
                                .child(detail_line(format!("Expected: {}", row.desired), &t))
                                .child(detail_line(format!("Observed: {}", row.observed), &t))
                                .child(detail_line(
                                    format!(
                                        "Detected cause: {}",
                                        if row.suspected_actor.is_empty() {
                                            "none"
                                        } else {
                                            row.suspected_actor.as_str()
                                        }
                                    ),
                                    &t,
                                ))
                                .child(detail_line(
                                    format!(
                                        "Tip: {}",
                                        if row.hint.is_empty() {
                                            "No action needed."
                                        } else {
                                            row.hint.as_str()
                                        }
                                    ),
                                    &t,
                                )),
                        )
                    }),
            );
        }
        savers = savers.child(
            div()
                .text_size(px(11.0))
                .text_color(rgb(t.text_muted))
                .child("HID devices and Gigabyte keyboard/RGB VIDs are always excluded from USB autosuspend. Hover a row for drift details."),
        );
        col = col.child(savers);

        // ── Card 4: Deep-Idle & Sleep Diagnostics ──
        let mut idle = ui::card(&t).child(ui::section_title_row(
            "Deep-Idle & Sleep Diagnostics",
            ui::status_pill(
                if s.s0ix_supported { "S0ix capable" } else { "S0ix unavailable" },
                if s.s0ix_supported { Tone::Success } else { Tone::Neutral },
                &t,
            ),
            &t,
        ));
        for (label, value) in [
            ("s2idle sleep", if s.s2idle_available { "available".to_string() } else { "unavailable".to_string() }),
            ("Last hardware sleep", s.last_sleep_ms.map(|ms| format!("{ms} ms")).unwrap_or_else(|| "unavailable".into())),
            ("Deepest C-state", s.deepest_cstate.clone().unwrap_or_else(|| "unavailable".into())),
            ("Package C-state", s.pc_cstate_pct.map(|p| format!("{p:.0}%")).unwrap_or_else(|| "unavailable".into())),
            ("Devices blocking suspend", s.stuck_devices.len().to_string()),
        ] {
            idle = idle.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(tiny_label(label, &t))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(t.text_primary))
                            .child(value),
                    ),
            );
        }
        if !s.stuck_devices.is_empty() {
            idle = idle.child(ui::banner(
                "Runtime-PM blockers on battery",
                s.stuck_devices.join(", "),
                Tone::Warning,
                &t,
            ));
        } else {
            idle = idle.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(t.text_muted))
                    .child("No PCI/USB device is blocking runtime suspend."),
            );
        }
        col = col.child(idle);

        self.page_scrolls[3].wrap("system-power-scroll", col)
    }
}
