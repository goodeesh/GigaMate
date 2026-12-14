//! Global modal overlays for GigaMate Center GPUI:
//! - `TransitionOverlay`: dGPU power transition scrim + progress/error card.
//! - `DgpuGateConfirmDialog`: connected-display / `/dev/nvidia*` holder gate confirmation.
//! - `DesktopAppPickerDialog`: searchable installed-app + custom process picker for Automation Hub.

use std::time::{Duration, Instant};

use gigamate_common::json::JsonValue;
use gpui::{
    div, prelude::*, px, rgb, size, Animation, AnimationExt, App, Bounds, ClickEvent, Context,
    Div, FontWeight, Window, WindowAppearance, WindowBounds, WindowControlArea, WindowDecorations,
    WindowOptions,
};
use gpui_component::input::Input;

use crate::apps::{self, AppEntry};
use crate::theme::{self, ThemeTokens, Tone};
use crate::ui::{self, ButtonVariant};
use crate::{assets, ipc, jobs, widgets, CenterApp};

/// Flat holder row retained for the GPU page summary (the dedicated power
/// window renders grouped apps directly from `gpu.power.view`).
pub struct HolderRow {
    pub pid: u32,
    pub name: String,
    pub cmdline: String,
    pub user_unit: Option<String>,
    pub protected: bool,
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

/// Action dispatched when the user confirms `ConfirmDialogState`.
#[derive(Clone, Debug)]
pub enum ConfirmAction {
    GpuGateDisclaimer { target_mode: String },
    UsbcDisclaimer,
    SettingsAcpiPg00Fix,
}

/// Reusable modal confirmation dialog state.
pub struct ConfirmDialogState {
    pub open: bool,
    pub title: String,
    pub badge: String,
    pub tone: Tone,
    pub body: String,
    pub confirm_label: String,
    pub action: Option<ConfirmAction>,
}

impl Default for ConfirmDialogState {
    fn default() -> Self {
        Self {
            open: false,
            title: String::new(),
            badge: String::new(),
            tone: Tone::Warning,
            body: String::new(),
            confirm_label: String::new(),
            action: None,
        }
    }
}

/// State for the dGPU hardware notice disclaimer dialog.
#[derive(Default)]
pub struct DisclaimerDialogState {
    pub open: bool,
}

/// State for the interactive desktop shortcut recorder modal.
#[derive(Default)]
pub struct ShortcutRecorderState {
    pub open: bool,
    pub action: String,
    pub title: String,
    pub cmd: String,
    pub recorded: Option<String>,
    pub error: Option<String>,
}

/// Format a GPUI keystroke into a KDE-friendly shortcut string (e.g. `Ctrl+Shift+G`).
///
/// Returns `None` for bare modifier keys or plain `Escape` (which cancels the dialog).
pub fn format_keystroke(ks: &gpui::Keystroke) -> Option<String> {
    let key_lower = ks.key.to_ascii_lowercase();
    if matches!(
        key_lower.as_str(),
        "control" | "shift" | "alt" | "platform" | "super" | "meta" | ""
    ) {
        return None;
    }
    let has_mods =
        ks.modifiers.control || ks.modifiers.alt || ks.modifiers.shift || ks.modifiers.platform;
    if key_lower == "escape" && !has_mods {
        return None;
    }

    let mut parts: Vec<String> = Vec::with_capacity(5);
    if ks.modifiers.control {
        parts.push("Ctrl".to_string());
    }
    if ks.modifiers.alt {
        parts.push("Alt".to_string());
    }
    if ks.modifiers.shift {
        parts.push("Shift".to_string());
    }
    if ks.modifiers.platform {
        parts.push("Meta".to_string());
    }

    let mut chars = ks.key.chars();
    let first = chars.next()?;
    let formatted_key = format!("{}{}", first.to_ascii_uppercase(), chars.as_str());
    parts.push(formatted_key);
    Some(parts.join("+"))
}

pub const DGPU_DISCLAIMER_TITLE: &str = "dGPU Power Gate — Hardware Notice";
pub const DGPU_DISCLAIMER_TEXT: &str = "\
dGPU Power Gate cuts the discrete GPU PCIe power rail via auto-discovered ACPI (_OFF/_PS3) and removes its PCI device (~0 W idle draw).

• Optimus is always the safe default.
• ECO / Auto rail gating is firmware-dependent (verified on Gigabyte AERO X16 1VH AMD + NVIDIA; untested models may hit ACPI wake timeouts or require a reboot to recover).
• HDMI/DisplayPort outputs wired directly to the dGPU stop working while gated off, and desktop audio pauses briefly (~0.5 s) while detaching HDMI audio.
• Active apps holding the dGPU must close or suspend before cutting power.

Continue with hardware rail gating?";

pub const USBC_DISCLAIMER_TITLE: &str = "Enable USB-C PD Power Budget?";
pub const USBC_DISCLAIMER_TEXT: &str = "\
USB-C PD Power Budget overrides NVIDIA's 30 W \"Undersized Power Source\" cap when connected to a >= 90 W USB-C PD charger.

• Safety buffer: GigaMate reserves 15%–25% of the detected charger capacity (default 25%, minimum 15 W) for display, chassis electronics, and VRM conversion losses, and clamps CPU + GPU limits to fit inside the remaining silicon budget.
• Battery drain guard: If sustained battery drain exceeds 3 W for 5 seconds (or battery drops below 15%), GigaMate automatically trims CPU, then GPU power, and steps back toward 30 W / 20 W.
• Firmware & charger note: Under sudden combined spikes, some third-party USB-C bricks or cables can trip charger over-current protection. Lower the GPU split or turn this off if your charger resets.";

pub const ACPI_PG00_FIX_TITLE: &str = "Fix dGPU ACPI Timeout (PG00._ON)";
pub const ACPI_PG00_FIX_TEXT: &str = "\
GigaMate will dump your live BIOS SSDT, bound any unbounded PG00._ON / GC6O wait loop to 200 ms, back up any existing ACPI override (.bak), and rebuild your initramfs (if supported).

A full power-off and cold boot is required afterwards to load the patched table.

Continue?";

/// Combined overlay state held on `CenterApp`.
#[derive(Default)]
pub struct OverlayState {
    pub app_picker_scroll: ui::SmoothScroll,
    pub app_picker: DesktopAppPickerState,
    pub dgpu_disclaimer: DisclaimerDialogState,
    pub confirm: ConfirmDialogState,
    pub shortcut_recorder: ShortcutRecorderState,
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

    /// Open the reusable modal confirmation dialog.
    #[allow(clippy::too_many_arguments)]
    pub fn open_confirm_dialog(
        &mut self,
        title: impl Into<String>,
        badge: impl Into<String>,
        tone: Tone,
        body: impl Into<String>,
        confirm_label: impl Into<String>,
        action: ConfirmAction,
        cx: &mut Context<Self>,
    ) {
        self.overlays.confirm = ConfirmDialogState {
            open: true,
            title: title.into(),
            badge: badge.into(),
            tone,
            body: body.into(),
            confirm_label: confirm_label.into(),
            action: Some(action),
        };
        cx.notify();
    }

    /// Render any active global overlay (`TransitionOverlay`, `DgpuGateConfirmDialog`,
    /// `ConfirmDialogState`, `DisclaimerDialogState`, or `DesktopAppPickerDialog`).
    pub fn render_overlays(
        &self,
        t: &ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if self.overlays.confirm.open {
            return Some(self.render_confirm_dialog(t, cx).into_any_element());
        }
        if self.overlays.dgpu_disclaimer.open {
            return Some(self.render_dgpu_disclaimer_dialog(t, cx).into_any_element());
        }
        if self.overlays.app_picker.open {
            return Some(self.render_app_picker_dialog(t, cx).into_any_element());
        }
        if self.overlays.shortcut_recorder.open {
            return Some(self.render_shortcut_recorder_dialog(t, cx).into_any_element());
        }
        None
    }

    fn render_confirm_dialog(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> Div {
        let c = &self.overlays.confirm;
        let mut body = div().flex().flex_col().gap_2();
        for para in c.body.split("\n\n") {
            body = body.child(
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(t.text_secondary))
                    .child(para.to_string()),
            );
        }

        let card = ui::card(t)
            .w(px(520.0))
            .child(ui::section_title_row(
                c.title.clone(),
                ui::status_pill(c.badge.clone(), c.tone, t),
                t,
            ))
            .child(body)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(t.outline_variant))
                    .child(ui::action_button(
                        "confirm-dialog-cancel",
                        "Cancel",
                        ButtonVariant::Secondary,
                        false,
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.overlays.confirm.open = false;
                            let action = this.overlays.confirm.action.take();
                            if matches!(action, Some(ConfirmAction::UsbcDisclaimer)) {
                                this.gpu.usbc_on = false;
                            }
                            cx.notify();
                        }),
                    ))
                    .child(ui::action_button(
                        "confirm-dialog-accept",
                        c.confirm_label.clone(),
                        ButtonVariant::Primary,
                        false,
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.overlays.confirm.open = false;
                            let action = this.overlays.confirm.action.take();
                            match action {
                                Some(ConfirmAction::GpuGateDisclaimer { target_mode }) => {
                                    this.confirm_gpu_gate_disclaimer(target_mode, cx);
                                }
                                Some(ConfirmAction::UsbcDisclaimer) => {
                                    this.confirm_usbc_disclaimer(cx);
                                }
                                Some(ConfirmAction::SettingsAcpiPg00Fix) => {
                                    this.confirm_settings_acpi_pg00_fix(cx);
                                }
                                None => cx.notify(),
                            }
                        }),
                    )),
            );

        modal_scrim(card)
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
            .child(ui::section_title_row(
                DGPU_DISCLAIMER_TITLE,
                ui::status_pill("Hardware Notice", Tone::Warning, t),
                t,
            ))
            .child(body)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(t.outline_variant))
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
                                    ui::mono()
                                        .text_size(px(12.0))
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
            .child(ui::section_title_row(
                "Add Applications",
                ui::action_button(
                    "picker-close",
                    "Done",
                    ButtonVariant::Secondary,
                    false,
                    t,
                    cx.listener(|this, _, _, cx| {
                        this.overlays.app_picker.open = false;
                        cx.notify();
                    }),
                ),
                t,
            ))
            .child(Input::new(&self.app_picker_search_input))
            .child(
                self.overlays
                    .app_picker_scroll
                    .wrap("app-picker-scroll", list)
                    .min_h(px(180.0))
                    .max_h(px(320.0)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pt_3()
                    .border_t_1()
                    .border_color(rgb(t.outline_variant))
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

    fn render_shortcut_recorder_dialog(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> Div {
        let sr = &self.overlays.shortcut_recorder;
        let has_recorded = sr.recorded.is_some();

        let preview = match &sr.recorded {
            Some(combo) => ui::mono()
                .text_size(px(18.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(t.text_primary))
                .child(combo.clone()),
            None => ui::mono()
                .text_size(px(14.0))
                .text_color(rgb(t.text_muted))
                .child("Waiting for keys…"),
        };

        let mut card = ui::card(t)
            .w(px(460.0))
            .track_focus(&self.shortcut_recorder_focus)
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _window, cx| {
                let ks = &ev.keystroke;
                let has_mods = ks.modifiers.control
                    || ks.modifiers.alt
                    || ks.modifiers.shift
                    || ks.modifiers.platform;
                if ks.key.eq_ignore_ascii_case("escape") && !has_mods {
                    this.overlays.shortcut_recorder.open = false;
                    cx.notify();
                    return;
                }
                if let Some(combo) = format_keystroke(ks) {
                    this.overlays.shortcut_recorder.recorded = Some(combo);
                    this.overlays.shortcut_recorder.error = None;
                    cx.notify();
                }
            }))
            .child(ui::section_title_row(
                format!("Record Shortcut — {}", sr.title),
                ui::status_pill("Esc to cancel", Tone::Neutral, t),
                t,
            ))
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(t.text_secondary))
                    .child(
                        "Press any key combination (e.g. Ctrl+Shift+G or Meta+G). Press Esc to cancel.",
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .py(px(20.0))
                    .px(px(16.0))
                    .rounded(px(10.0))
                    .bg(rgb(t.surface_container_high))
                    .border_1()
                    .border_color(rgb(t.outline_variant))
                    .child(preview),
            );

        if let Some(err) = &sr.error {
            card = card.child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(t.error.fg))
                    .child(err.clone()),
            );
        }

        card = card.child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap_2()
                .pt_2()
                .child(ui::action_button(
                    "shortcut-recorder-cancel",
                    "Cancel",
                    ButtonVariant::Secondary,
                    false,
                    t,
                    cx.listener(|this, _, _, cx| {
                        this.overlays.shortcut_recorder.open = false;
                        cx.notify();
                    }),
                ))
                .child(ui::action_button(
                    "shortcut-recorder-save",
                    "Save & Register",
                    ButtonVariant::Primary,
                    !has_recorded,
                    t,
                    cx.listener(|this, _, _, cx| {
                        this.save_and_register_shortcut(cx);
                    }),
                )),
        );

        modal_scrim(card)
    }
}

pub(crate) fn parse_holder_list(val: Option<&JsonValue>) -> Vec<HolderRow> {
    let Some(JsonValue::Array(arr)) = val else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| match v {
            // Legacy plain-name holders have no PID and are never killable.
            JsonValue::Str(s) if !s.trim().is_empty() => Some(HolderRow {
                pid: 0,
                name: s.clone(),
                cmdline: s.clone(),
                user_unit: None,
                protected: true,
            }),
            JsonValue::Str(_) => None,
            _ => {
                let name = v
                    .get_str("label")
                    .or_else(|| v.get_str("name"))
                    .or_else(|| v.get_str("comm"))
                    .filter(|s| !s.trim().is_empty())?;
                let pid = v.get_i64("pid").filter(|p| *p > 0).unwrap_or(0);
                let cmdline = v
                    .get_str("cmdline")
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(name)
                    .to_string();
                Some(HolderRow {
                    pid: pid as u32,
                    name: name.to_string(),
                    cmdline,
                    user_unit: v.get_str("user_unit").map(str::to_string),
                    protected: v.get_bool("protected").unwrap_or(false) || pid == 0,
                })
            }
        })
        .collect()
}
