//! Global modal overlays for GigaMate Center GPUI:
//! - `TransitionOverlay`: dGPU power transition scrim + progress/error card.
//! - `DgpuGateConfirmDialog`: connected-display / `/dev/nvidia*` holder gate confirmation.
//! - `DesktopAppPickerDialog`: searchable installed-app + custom process picker for Automation Hub.

use std::time::{Duration, Instant};

use gigamate_common::json::JsonValue;
use gpui::{
    div, prelude::*, px, rgb, Animation, AnimationExt, Context, Div, FontWeight,
};
use gpui_component::input::Input;

use crate::apps::{self, AppEntry};
use crate::theme::{ThemeTokens, Tone};
use crate::ui::{self, ButtonVariant};
use crate::{ipc, jobs, widgets, CenterApp};

/// State for the dGPU transition overlay.
#[derive(Default)]
pub struct TransitionOverlayState {
    pub active: bool,
    pub origin: String,
    pub phase: String,
    pub elapsed_secs: u64,
    pub error: Option<String>,
    pub dismissed_error: bool,
    started_at: Option<Instant>,
}

impl TransitionOverlayState {
    /// Update transition state from a daemon `snapshot` payload.
    pub fn apply_snapshot(&mut self, snap: &JsonValue) {
        let dgpu = snap.get("dgpu");
        let tr = snap
            .get("dgpu_transition")
            .or_else(|| dgpu.and_then(|d| d.get("transition")));

        let running = snap.get_bool("transition_running").unwrap_or(false)
            || dgpu
                .and_then(|d| d.get_bool("transition_running"))
                .unwrap_or(false)
            || tr.and_then(|t| t.get_bool("active")).unwrap_or(false)
            || tr.and_then(|t| t.get_bool("running")).unwrap_or(false);

        let err = tr
            .and_then(|t| t.get_str("error"))
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);

        if running {
            if !self.active {
                self.started_at = Some(Instant::now());
                self.dismissed_error = false;
            }
            self.active = true;
            self.error = None;
            self.origin = tr
                .and_then(|t| t.get_str("origin").or_else(|| t.get_str("target")))
                .unwrap_or("dGPU Power Transition")
                .to_string();
            let raw_phase = tr
                .and_then(|t| t.get_str("phase").or_else(|| t.get_str("status")))
                .unwrap_or("Switching discrete GPU power state…");
            self.phase = match raw_phase.trim().to_ascii_lowercase().as_str() {
                "cutting" | "off" | "powering_off" => {
                    "Cutting discrete GPU power rail…".to_string()
                }
                "waking" | "on" | "powering_on" => {
                    "Waking discrete GPU power rail…".to_string()
                }
                "unbinding" | "unbind" => "Unbinding NVIDIA driver…".to_string(),
                "rebinding" | "rebind" => "Rebinding NVIDIA driver…".to_string(),
                _ => raw_phase.to_string(),
            };
            self.elapsed_secs = tr
                .and_then(|t| t.get_i64("elapsed_secs").or_else(|| t.get_i64("elapsed")))
                .map(|v| v.max(0) as u64)
                .unwrap_or_else(|| {
                    self.started_at
                        .map(|t| t.elapsed().as_secs())
                        .unwrap_or(0)
                });
        } else {
            self.active = false;
            self.started_at = None;
            if let Some(e) = err {
                if self.error.as_deref() != Some(e.as_str()) {
                    self.dismissed_error = false;
                }
                self.error = Some(e);
            }
        }
    }

    pub fn is_visible(&self) -> bool {
        self.active || (self.error.is_some() && !self.dismissed_error)
    }
}

/// State for the dGPU gate confirmation modal.
#[derive(Default)]
pub struct DgpuGateConfirmState {
    pub open: bool,
    pub busy: bool,
    pub displays: Vec<String>,
    pub holders: Vec<String>,
    pub message: String,
}

impl DgpuGateConfirmState {
    /// Update gate-confirmation prompt from a daemon `snapshot` payload if pending.
    pub fn apply_snapshot(&mut self, snap: &JsonValue) {
        let gate = snap
            .get("dgpu_gate_prompt")
            .or_else(|| snap.get("dgpu").and_then(|d| d.get("gate_prompt")));
        let Some(g) = gate else {
            return;
        };
        let pending = g.get_bool("pending").unwrap_or(false)
            || g.get_bool("needs_confirm").unwrap_or(false);
        if !pending {
            return;
        }
        self.open = true;
        self.displays = g
            .get("displays")
            .and_then(|v| match v {
                JsonValue::Array(arr) => Some(arr),
                _ => None,
            })
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| match v {
                        JsonValue::Str(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.holders = g
            .get("holders")
            .and_then(|v| match v {
                JsonValue::Array(arr) => Some(arr),
                _ => None,
            })
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| match v {
                        JsonValue::Str(s) => Some(s.clone()),
                        _ => {
                            let name = v.get_str("name").or_else(|| v.get_str("comm"))?;
                            let pid = v.get_i64("pid");
                            Some(match pid {
                                Some(p) => format!("{name} (PID {p})"),
                                None => name.to_string(),
                            })
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.message = g
            .get_str("message")
            .unwrap_or("The discrete GPU is currently in use.")
            .to_string();
    }
}

/// State for the Automation Hub installed-app picker dialog.
#[derive(Default)]
pub struct DesktopAppPickerState {
    pub open: bool,
    pub loading: bool,
    pub apps: Vec<AppEntry>,
    pub filter: String,
    pub custom_process: String,
}

/// State for the dGPU hardware notice disclaimer dialog.
#[derive(Default)]
pub struct DisclaimerDialogState {
    pub open: bool,
}

pub const DGPU_DISCLAIMER_TITLE: &str = "dGPU Power Gate — Hardware Notice";
pub const DGPU_DISCLAIMER_TEXT: &str = "\
dGPU Power Gate cuts the discrete GPU PCIe power rail via auto-discovered ACPI (_OFF/_PS3) and removes its PCI device (~0 W idle draw).

• Optimus is always the safe default.
• ECO / Auto rail gating is firmware-dependent (verified on Gigabyte AERO X16 1VH AMD + NVIDIA; untested models may hit ACPI wake timeouts or require a reboot to recover).
• HDMI/DisplayPort outputs wired directly to the dGPU stop working while gated off, and desktop audio pauses briefly (~0.5 s) while detaching HDMI audio.
• Active apps holding the dGPU must close or suspend before cutting power.

Continue with hardware rail gating?";

/// Combined overlay state held on `CenterApp`.
#[derive(Default)]
pub struct OverlayState {
    pub transition: TransitionOverlayState,
    pub gate_confirm: DgpuGateConfirmState,
    pub app_picker: DesktopAppPickerState,
    pub dgpu_disclaimer: DisclaimerDialogState,
}

fn modal_scrim(content: Div) -> Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(widgets::hsla_of(0x000000, 0.62))
        .child(content)
}

impl CenterApp {
    /// Open the Desktop App Picker dialog and scan installed apps off the UI thread.
    pub fn open_app_picker(&mut self, cx: &mut Context<Self>) {
        self.overlays.app_picker.open = true;
        if self.overlays.app_picker.apps.is_empty() && !self.overlays.app_picker.loading {
            self.overlays.app_picker.loading = true;
            cx.spawn(async move |this, cx| {
                let scanned = cx
                    .background_executor()
                    .spawn(async move { apps::scan_installed_apps() })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.overlays.app_picker.apps = scanned;
                    this.overlays.app_picker.loading = false;
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// Render any active global overlay (`TransitionOverlay`, `DgpuGateConfirmDialog`,
    /// or `DesktopAppPickerDialog`).
    pub fn render_overlays(
        &self,
        t: &ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if self.overlays.transition.is_visible() {
            return Some(self.render_transition_overlay(t, cx).into_any_element());
        }
        if self.overlays.gate_confirm.open {
            return Some(self.render_gate_confirm_dialog(t, cx).into_any_element());
        }
        if self.overlays.dgpu_disclaimer.open {
            return Some(self.render_dgpu_disclaimer_dialog(t, cx).into_any_element());
        }
        if self.overlays.app_picker.open {
            return Some(self.render_app_picker_dialog(t, cx).into_any_element());
        }
        None
    }

    fn render_dgpu_disclaimer_dialog(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> Div {
        let mut body = div().flex().flex_col().gap_2();
        for para in DGPU_DISCLAIMER_TEXT.split("\n\n") {
            body = body.child(
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(t.text_secondary))
                    .child(para.to_string()),
            );
        }

        let card = ui::card(t)
            .w(px(520.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child(DGPU_DISCLAIMER_TITLE),
                    )
                    .child(ui::status_pill("Hardware Notice", Tone::Warning, t)),
            )
            .child(body)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .pt_2()
                    .child(ui::action_button(
                        "dgpu-disclaimer-cancel",
                        "Cancel",
                        ButtonVariant::Secondary,
                        false,
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.overlays.dgpu_disclaimer.open = false;
                            cx.notify();
                        }),
                    ))
                    .child(ui::action_button(
                        "dgpu-disclaimer-accept",
                        "I Understand, Enable",
                        ButtonVariant::Primary,
                        false,
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.overlays.dgpu_disclaimer.open = false;
                            this.confirm_auto_gate_enable(cx);
                        }),
                    )),
            );

        modal_scrim(card)
    }

    fn render_transition_overlay(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> Div {
        let tr = &self.overlays.transition;
        let card = if let Some(ref err) = tr.error {
            ui::card(t)
                .w(px(440.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child("dGPU Transition Error"),
                        )
                        .child(ui::status_pill("Failed", Tone::Error, t)),
                )
                .child(ui::banner("Transition could not complete", err.clone(), Tone::Error, t))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .child(ui::action_button(
                            "tr-dismiss",
                            "Dismiss",
                            ButtonVariant::Secondary,
                            false,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.overlays.transition.dismissed_error = true;
                                cx.notify();
                            }),
                        )),
                )
        } else {
            let accent = t.primary;
            let track_bg = t.surface_container_highest;
            let bar = div()
                .relative()
                .h(px(6.0))
                .w_full()
                .overflow_hidden()
                .rounded(px(999.0))
                .bg(rgb(track_bg))
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .w(px(120.0))
                        .rounded(px(999.0))
                        .bg(rgb(accent))
                        .with_animation(
                            "dgpu-transition-indeterminate",
                            Animation::new(Duration::from_millis(1350))
                                .repeat()
                                .with_easing(gpui::ease_in_out),
                            move |el, delta| {
                                let x = -120.0 + delta * 520.0;
                                el.left(px(x))
                            },
                        ),
                );
            ui::card(t)
                .w(px(440.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(t.text_primary))
                                .child(tr.origin.clone()),
                        )
                        .child(ui::status_pill(
                            format!("{}s", tr.elapsed_secs),
                            Tone::Neutral,
                            t,
                        )),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(rgb(t.text_secondary))
                        .child(tr.phase.clone()),
                )
                .child(bar)
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_muted))
                        .child("Please wait while gigamate-core completes the hardware transition."),
                )
        };
        modal_scrim(card)
    }

    fn render_gate_confirm_dialog(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> Div {
        let g = &self.overlays.gate_confirm;
        let has_displays = !g.displays.is_empty();
        let has_holders = !g.holders.is_empty();

        let mut card = ui::card(t)
            .w(px(480.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child("Discrete GPU In Use"),
                    )
                    .child(ui::status_pill(
                        if has_displays {
                            "Display Connected"
                        } else {
                            "Active Holders"
                        },
                        if has_displays {
                            Tone::Error
                        } else {
                            Tone::Warning
                        },
                        t,
                    )),
            )
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(t.text_secondary))
                    .child(g.message.clone()),
            );

        if has_displays {
            card = card.child(ui::banner(
                "External display wired to dGPU",
                format!(
                    "Disconnect {} before powering off the discrete GPU.",
                    g.displays.join(", ")
                ),
                Tone::Error,
                t,
            ));
        }

        if has_holders {
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p(px(10.0))
                    .rounded(px(10.0))
                    .bg(rgb(t.surface_container_high))
                    .border_1()
                    .border_color(rgb(t.outline_variant))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_muted))
                            .child("Applications holding /dev/nvidia*:"),
                    )
                    .children(g.holders.iter().map(|h| {
                        div()
                            .text_size(px(12.5))
                            .text_color(rgb(t.text_primary))
                            .child(format!("• {h}"))
                    })),
            );
        }

        let confirm_label = if has_holders {
            "Close Apps & Power Off dGPU"
        } else {
            "Power Off dGPU"
        };
        let action_name = if has_holders { "close_and_off" } else { "off" };

        let mut actions = div().flex().flex_row().justify_end().gap_2().child(
            ui::action_button(
                "gate-cancel",
                "Keep dGPU On for Now",
                ButtonVariant::Secondary,
                g.busy,
                t,
                cx.listener(|this, _, _, cx| {
                    this.overlays.gate_confirm.busy = true;
                    cx.notify();
                    jobs::run_background(
                        cx,
                        || {
                            let _ = ipc::gpu_gate_cancel();
                            String::new()
                        },
                        |this, _cx, _| {
                            this.overlays.gate_confirm.busy = false;
                            this.overlays.gate_confirm.open = false;
                        },
                    );
                }),
            ),
        );

        if !has_displays {
            actions = actions.child(ui::action_button(
                "gate-confirm",
                confirm_label,
                ButtonVariant::Danger,
                g.busy,
                t,
                cx.listener(move |this, _, _, cx| {
                    this.overlays.gate_confirm.busy = true;
                    cx.notify();
                    let act = action_name.to_string();
                    jobs::run_background(
                        cx,
                        move || match ipc::gpu_gate_confirm(&act) {
                            Ok(_) => String::new(),
                            Err(e) => e,
                        },
                        |this, _cx, err| {
                            this.overlays.gate_confirm.busy = false;
                            if err.is_empty() {
                                this.overlays.gate_confirm.open = false;
                            } else {
                                this.overlays.gate_confirm.message = err;
                            }
                        },
                    );
                }),
            ));
        }

        card = card.child(actions);
        modal_scrim(card)
    }

    fn render_app_picker_dialog(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> Div {
        let picker = &self.overlays.app_picker;
        let q = picker.filter.trim().to_ascii_lowercase();
        let existing = self.automation.game_names();

        let filtered: Vec<&AppEntry> = picker
            .apps
            .iter()
            .filter(|a| {
                q.is_empty()
                    || a.name.to_ascii_lowercase().contains(&q)
                    || a.process.to_ascii_lowercase().contains(&q)
            })
            .take(40)
            .collect();

        let list = if picker.loading {
            div()
                .py(px(24.0))
                .text_size(px(13.0))
                .text_color(rgb(t.text_secondary))
                .child("Scanning installed applications and Steam libraries…")
        } else if filtered.is_empty() {
            div()
                .py(px(24.0))
                .text_size(px(13.0))
                .text_color(rgb(t.text_muted))
                .child("No matching applications found. You can add a custom process name below.")
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .children(filtered.into_iter().enumerate().map(|(i, app)| {
                    let already = existing
                        .iter()
                        .any(|g| g.eq_ignore_ascii_case(&app.process));
                    let proc_name = app.process.clone();
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(9.0))
                        .bg(rgb(t.surface_container_high))
                        .border_1()
                        .border_color(rgb(t.outline_variant))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(t.text_primary))
                                        .child(app.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(format!("{} · {}", app.process, app.source)),
                                ),
                        )
                        .child(ui::action_button(
                            ("picker-add", i),
                            if already { "Added" } else { "Add" },
                            if already {
                                ButtonVariant::Secondary
                            } else {
                                ButtonVariant::Primary
                            },
                            already,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.automation_add_game_bg(proc_name.clone(), cx);
                            }),
                        ))
                }))
        };

        let custom_val = picker.custom_process.trim().to_string();
        let custom_empty = custom_val.is_empty();

        let card = ui::card(t)
            .w(px(540.0))
            .max_h(px(560.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child("Add Applications"),
                    )
                    .child(ui::action_button(
                        "picker-close",
                        "Done",
                        ButtonVariant::Secondary,
                        false,
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.overlays.app_picker.open = false;
                            cx.notify();
                        }),
                    )),
            )
            .child(Input::new(&self.app_picker_search_input))
            .child(
                div()
                    .id("app-picker-scroll")
                    .flex_1()
                    .min_h(px(180.0))
                    .max_h(px(320.0))
                    .overflow_y_scroll()
                    .child(list),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pt(px(4.0))
                    .border_t_1()
                    .border_color(rgb(t.divider))
                    .child(div().flex_1().child(Input::new(&self.app_picker_custom_input)))
                    .child(ui::action_button(
                        "picker-add-custom",
                        "Add Process",
                        ButtonVariant::Primary,
                        custom_empty,
                        t,
                        cx.listener(move |this, _, _, cx| {
                            let proc = this.overlays.app_picker.custom_process.trim().to_string();
                            if !proc.is_empty() {
                                this.automation_add_game_bg(proc, cx);
                                this.overlays.app_picker.custom_process.clear();
                                cx.notify();
                            }
                        }),
                    )),
            );

        modal_scrim(card)
    }
}
