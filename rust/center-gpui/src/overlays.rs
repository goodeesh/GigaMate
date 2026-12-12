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
            let detail = tr
                .and_then(|t| t.get_str("detail"))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            self.phase = if let Some(detail) = detail {
                detail.to_string()
            } else {
                let raw_phase = tr
                    .and_then(|t| t.get_str("phase").or_else(|| t.get_str("status")))
                    .unwrap_or("Switching discrete GPU power state…");
                match raw_phase.trim().to_ascii_lowercase().as_str() {
                    "closing" => "Closing apps using the discrete GPU…".to_string(),
                    "waiting_sleep" => {
                        "Waiting for discrete GPU to enter D3cold sleep…".to_string()
                    }
                    "cutting" | "off" | "powering_off" => {
                        "Cutting discrete GPU power rail…".to_string()
                    }
                    "waking" | "on" | "powering_on" => {
                        "Waking discrete GPU power rail…".to_string()
                    }
                    "unbinding" | "unbind" => "Unbinding NVIDIA driver…".to_string(),
                    "rebinding" | "rebind" => "Rebinding NVIDIA driver…".to_string(),
                    _ => raw_phase.to_string(),
                }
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

/// One process currently holding the dGPU (`/dev/nvidia*`), as reported by
/// the daemon snapshot / `gpu.gate.kill_holder` response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderRow {
    pub pid: u32,
    pub name: String,
    pub cmdline: String,
    pub user_unit: Option<String>,
    pub protected: bool,
}

/// State for the dGPU gate confirmation modal.
#[derive(Default)]
pub struct DgpuGateConfirmState {
    pub open: bool,
    pub busy: bool,
    pub displays: Vec<String>,
    pub holders: Vec<HolderRow>,
    pub message: String,
    pub pending_mode: Option<String>,
    pub accept_disclaimer: bool,
    pub killing_pids: Vec<u32>,
    pub kill_error: String,
}

fn truncate_cmdline(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn gate_confirm_message(displays: &[String], holders: &[HolderRow]) -> String {
    if !displays.is_empty() {
        "An external display is wired directly to the discrete GPU.".to_string()
    } else if !holders.is_empty() {
        "Applications are currently using the discrete GPU. Close them before cutting power."
            .to_string()
    } else {
        "Cutting the discrete GPU power rail now while on battery. Confirm to power off the dGPU."
            .to_string()
    }
}

impl DgpuGateConfirmState {
    /// Update gate-confirmation prompt from a daemon `snapshot` payload if pending
    /// or refresh live displays/holders while the dialog is open.
    pub fn apply_snapshot(&mut self, snap: &JsonValue) {
        let dgpu = snap.get("dgpu");
        if self.open
            && dgpu
                .and_then(|d| d.get_bool("gated"))
                .unwrap_or(false)
        {
            self.open = false;
            self.busy = false;
            self.pending_mode = None;
            self.accept_disclaimer = false;
            self.killing_pids.clear();
            self.kill_error.clear();
            return;
        }

        if self.open {
            if let Some(d) = dgpu {
                let mut changed = false;
                if let Some(d_val) = d.get("displays") {
                    let live_displays = parse_display_list(Some(d_val));
                    if live_displays != self.displays {
                        self.displays = live_displays;
                        changed = true;
                    }
                }
                if let Some(h_val) = d.get("holders") {
                    let live_holders = parse_holder_list(Some(h_val));
                    if live_holders != self.holders {
                        self.killing_pids
                            .retain(|p| live_holders.iter().any(|h| h.pid == *p));
                        self.holders = live_holders;
                        changed = true;
                    }
                }
                if changed {
                    self.message = gate_confirm_message(&self.displays, &self.holders);
                }
            }
        }

        let gate = snap
            .get("dgpu_gate_prompt")
            .or_else(|| dgpu.and_then(|d| d.get("gate_prompt")));
        let Some(g) = gate else {
            return;
        };
        let pending = g.get_bool("pending").unwrap_or(false)
            || g.get_bool("needs_confirm").unwrap_or(false);
        if !pending {
            return;
        }
        if !self.open {
            self.killing_pids.clear();
            self.kill_error.clear();
        }
        self.open = true;
        let mut displays = parse_display_list(g.get("displays"));
        if displays.is_empty() {
            displays = parse_display_list(dgpu.and_then(|d| d.get("displays")));
        }
        let mut holders = parse_holder_list(g.get("holders"));
        if holders.is_empty() {
            holders = parse_holder_list(dgpu.and_then(|d| d.get("holders")));
        }
        self.displays = displays;
        self.holders = holders;
        self.message = g
            .get_str("message")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| gate_confirm_message(&self.displays, &self.holders));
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
    pub transition: TransitionOverlayState,
    pub gate_confirm: DgpuGateConfirmState,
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

    /// Open `DgpuGateConfirmDialog` directly from UI pages (e.g. switching to `eco`/`auto` on battery).
    pub fn open_gate_confirm_dialog(
        &mut self,
        holders: Vec<HolderRow>,
        displays: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let message = gate_confirm_message(&displays, &holders);
        let pending_mode = self.overlays.gate_confirm.pending_mode.clone();
        let accept_disclaimer = self.overlays.gate_confirm.accept_disclaimer;
        self.overlays.gate_confirm = DgpuGateConfirmState {
            open: true,
            busy: false,
            displays,
            holders,
            message,
            pending_mode,
            accept_disclaimer,
            killing_pids: Vec::new(),
            kill_error: String::new(),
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
        if self.overlays.transition.is_visible() {
            return Some(self.render_transition_overlay(t, cx).into_any_element());
        }
        if self.overlays.gate_confirm.open {
            return Some(self.render_gate_confirm_dialog(t, cx).into_any_element());
        }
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

    fn render_transition_overlay(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> Div {
        let tr = &self.overlays.transition;
        let card = if let Some(ref err) = tr.error {
            ui::card(t)
                .w(px(440.0))
                .child(ui::section_title_row(
                    "dGPU Transition Error",
                    ui::status_pill("Failed", Tone::Error, t),
                    t,
                ))
                .child(ui::banner("Transition could not complete", err.clone(), Tone::Error, t))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .pt_3()
                        .border_t_1()
                        .border_color(rgb(t.outline_variant))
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
                .child(ui::section_title_row(
                    tr.origin.clone(),
                    ui::status_pill(format!("{}s", tr.elapsed_secs), Tone::Neutral, t),
                    t,
                ))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(rgb(t.text_secondary))
                        .child(tr.phase.clone()),
                )
                .child(bar)
                .child(
                    div()
                        .text_size(px(12.0))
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
            .child(ui::section_title_row(
                "Discrete GPU In Use",
                ui::status_pill(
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
                ),
                t,
            ))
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
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_muted))
                            .child("APPLICATIONS HOLDING /DEV/NVIDIA*"),
                    )
                    .children(g.holders.iter().map(|h| {
                        let pid = h.pid;
                        let killing = g.killing_pids.contains(&pid);
                        let mut left = div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(t.text_primary))
                                            .child(h.name.clone()),
                                    )
                                    .when(pid > 0, |el| {
                                        el.child(
                                            ui::mono()
                                                .text_size(px(11.0))
                                                .text_color(rgb(t.text_muted))
                                                .child(format!("PID {pid}")),
                                        )
                                    }),
                            );
                        if !h.cmdline.is_empty() && h.cmdline != h.name {
                            left = left.child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(truncate_cmdline(&h.cmdline, 72)),
                            );
                        }
                        let right = if h.protected {
                            div()
                                .flex()
                                .flex_col()
                                .items_end()
                                .gap(px(2.0))
                                .child(ui::status_pill("Protected", Tone::Warning, t))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(rgb(t.text_muted))
                                        .child("System/compositor process — close manually"),
                                )
                        } else {
                            div().child(ui::action_button(
                                ("gate-kill", pid),
                                if killing { "Killing…" } else { "Kill" },
                                ButtonVariant::Danger,
                                killing || g.busy,
                                t,
                                cx.listener(move |this, _, _, cx| {
                                    if this.overlays.gate_confirm.killing_pids.contains(&pid) {
                                        return;
                                    }
                                    this.overlays.gate_confirm.killing_pids.push(pid);
                                    this.overlays.gate_confirm.kill_error.clear();
                                    cx.notify();
                                    jobs::run_background(
                                        cx,
                                        move || match ipc::gpu_gate_kill_holder(pid) {
                                            Ok(v) => format!("ok:{}", v.render()),
                                            Err(e) => format!("err:{e}"),
                                        },
                                        move |this, _cx, out| {
                                            this.overlays.gate_confirm.killing_pids.retain(|p| {
                                                *p != pid
                                            });
                                            if let Some(json) = out.strip_prefix("ok:") {
                                                if let Some(v) = JsonValue::parse(json) {
                                                    if let Some(holders) =
                                                        parse_kill_holders_response(&v)
                                                    {
                                                        this.overlays.gate_confirm.holders =
                                                            holders;
                                                        this.overlays.gate_confirm.message =
                                                            if this
                                                                .overlays
                                                                .gate_confirm
                                                                .holders
                                                                .is_empty()
                                                            {
                                                                "Ready to power off dGPU"
                                                                    .to_string()
                                                            } else {
                                                                gate_confirm_message(
                                                                    &this
                                                                        .overlays
                                                                        .gate_confirm
                                                                        .displays,
                                                                    &this
                                                                        .overlays
                                                                        .gate_confirm
                                                                        .holders,
                                                                )
                                                            };
                                                    }
                                                }
                                            } else if let Some(e) = out.strip_prefix("err:") {
                                                this.overlays.gate_confirm.kill_error =
                                                    e.to_string();
                                            }
                                        },
                                    );
                                }),
                            ))
                        };
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px(px(8.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(rgb(t.surface_container))
                            .border_1()
                            .border_color(rgb(t.outline_variant))
                            .child(left)
                            .child(right)
                    })),
            );
        }

        if !g.kill_error.is_empty() {
            card = card.child(ui::banner(
                "Could not close app",
                g.kill_error.clone(),
                Tone::Error,
                t,
            ));
        }

        let confirm_label = if has_holders {
            "Close All & Power Off dGPU"
        } else {
            "Power Off dGPU"
        };
        let action_name = "off";

        let mut actions = div()
            .flex()
            .flex_row()
            .justify_end()
            .gap_2()
            .pt_3()
            .border_t_1()
            .border_color(rgb(t.outline_variant))
            .child(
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
                g.busy || all_holders_protected(&g.holders),
                t,
                cx.listener(move |this, _, _, cx| {
                    this.overlays.gate_confirm.busy = true;
                    let close_apps = !this.overlays.gate_confirm.holders.is_empty();
                    let pending_mode = this.overlays.gate_confirm.pending_mode.take();
                    let accept_disclaimer = this.overlays.gate_confirm.accept_disclaimer;
                    this.overlays.gate_confirm.accept_disclaimer = false;
                    cx.notify();
                    let act = action_name.to_string();
                    jobs::run_background(
                        cx,
                        move || {
                            if let Some(mode) = pending_mode {
                                let mut patch = vec![("dgpu_power_mode", JsonValue::Str(mode))];
                                if accept_disclaimer {
                                    patch.push((
                                        "dgpu_gate_disclaimer_accepted",
                                        JsonValue::Bool(true),
                                    ));
                                }
                                if let Err(e) = ipc::patch_config(&patch) {
                                    return e;
                                }
                            }
                            match ipc::gpu_gate_confirm(&act, close_apps) {
                                Ok(_) => String::new(),
                                Err(e) => e,
                            }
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

struct GateSnapshotData {
    ac_online: Option<bool>,
    displays: Vec<String>,
    holders: Vec<HolderRow>,
    theme_pref: Option<String>,
}

fn parse_display_list(val: Option<&JsonValue>) -> Vec<String> {
    let Some(JsonValue::Array(arr)) = val else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| match v {
            JsonValue::Str(s) if !s.trim().is_empty() => Some(s.clone()),
            _ => v
                .get_str("name")
                .or_else(|| v.get_str("connector"))
                .or_else(|| v.get_str("label"))
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string),
        })
        .collect()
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

fn all_holders_protected(holders: &[HolderRow]) -> bool {
    !holders.is_empty() && holders.iter().all(|h| h.protected)
}

fn parse_kill_holders_response(val: &JsonValue) -> Option<Vec<HolderRow>> {
    val.get("holders").map(|h| parse_holder_list(Some(h)))
}

fn extract_gate_snapshot(snap: &JsonValue) -> GateSnapshotData {
    let dgpu = snap.get("dgpu");
    let policy = dgpu.and_then(|d| d.get("policy"));
    let prompt = snap
        .get("dgpu_gate_prompt")
        .or_else(|| dgpu.and_then(|d| d.get("gate_prompt")));

    let mut displays = parse_display_list(dgpu.and_then(|d| d.get("displays")));
    if displays.is_empty() {
        displays = parse_display_list(policy.and_then(|p| p.get("displays")));
    }
    if displays.is_empty() {
        displays = parse_display_list(prompt.and_then(|p| p.get("displays")));
    }

    let mut holders = parse_holder_list(dgpu.and_then(|d| d.get("holders")));
    if holders.is_empty() {
        holders = parse_holder_list(policy.and_then(|p| p.get("holders")));
    }
    if holders.is_empty() {
        holders = parse_holder_list(prompt.and_then(|p| p.get("holders")));
    }

    let theme_pref = snap
        .get("config")
        .and_then(|c| c.get_str("ui_theme"))
        .map(str::to_string);

    GateSnapshotData {
        ac_online: snap.get_bool("ac_online"),
        displays,
        holders,
        theme_pref,
    }
}

/// Standalone GPUI confirmation window for cutting the discrete GPU power rail
/// (`gigamate-center --gate-confirm`).
///
/// Always waits for explicit user confirmation before calling `gpu.gate.confirm`
/// and never auto-triggers power-off when holders disappear.
pub struct GateConfirmApp {
    trigger: String,
    target_mode: String,
    prev_mode: String,
    dark: bool,
    kit_dark: Option<(bool, Option<u32>)>,
    window_appearance: WindowAppearance,
    theme_pref: String,
    displays: Vec<String>,
    holders: Vec<HolderRow>,
    killing_pids: Vec<u32>,
    kill_error: String,
    busy: bool,
    loading: bool,
}

impl GateConfirmApp {
    fn new(
        trigger: Option<String>,
        target_mode: Option<String>,
        prev_mode: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance = window.appearance();
        let dark = !matches!(
            appearance,
            WindowAppearance::Light | WindowAppearance::VibrantLight
        );
        let mut kit_dark = None;
        theme::sync_gpui_component_theme(dark, None, &mut kit_dark, cx);

        cx.observe_window_appearance(window, |this, window, cx| {
            this.window_appearance = window.appearance();
            this.sync_theme(cx);
            cx.notify();
        })
        .detach();

        let app = Self {
            trigger: trigger.unwrap_or_default(),
            target_mode: target_mode.unwrap_or_else(|| "eco".to_string()),
            prev_mode: prev_mode.unwrap_or_else(|| "optimus".to_string()),
            dark,
            kit_dark,
            window_appearance: appearance,
            theme_pref: "system".to_string(),
            displays: Vec::new(),
            holders: Vec::new(),
            killing_pids: Vec::new(),
            kill_error: String::new(),
            busy: false,
            loading: true,
        };

        Self::start_polling(cx);
        app
    }

    fn sync_theme(&mut self, cx: &mut Context<Self>) {
        let want_dark = match self.theme_pref.as_str() {
            "light" => false,
            "dark" => true,
            _ => !matches!(
                self.window_appearance,
                WindowAppearance::Light | WindowAppearance::VibrantLight
            ),
        };
        self.dark = want_dark;
        theme::sync_gpui_component_theme(want_dark, None, &mut self.kit_dark, cx);
    }

    fn should_cancel_on_ac_return(&self) -> bool {
        matches!(
            self.trigger.as_str(),
            "unplug" | "auto_ac_unplug" | "boot_battery"
        )
    }

    fn cancel_and_quit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move {
                    let _ = ipc::gpu_gate_cancel();
                })
                .await;
            let _ = this.update(cx, |_, cx| {
                cx.quit();
            });
        })
        .detach();
    }

    fn kill_holder(&mut self, pid: u32, cx: &mut Context<Self>) {
        if self.killing_pids.contains(&pid) {
            return;
        }
        self.killing_pids.push(pid);
        self.kill_error.clear();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let out = cx
                .background_executor()
                .spawn(async move {
                    match ipc::gpu_gate_kill_holder(pid) {
                        Ok(v) => v,
                        Err(e) => {
                            JsonValue::obj(vec![("error", JsonValue::Str(e))])
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.killing_pids.retain(|p| *p != pid);
                if let Some(h) = parse_kill_holders_response(&out) {
                    this.holders = h;
                } else if let Some(e) = out.get_str("error") {
                    this.kill_error = e.to_string();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn confirm_and_quit(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.displays.is_empty() || all_holders_protected(&self.holders) {
            return;
        }
        let close_apps = !self.holders.is_empty();
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move {
                    let _ = ipc::gpu_gate_confirm("off", close_apps);
                })
                .await;
            let _ = this.update(cx, |_, cx| {
                cx.quit();
            });
        })
        .detach();
    }

    fn start_polling(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut first = true;
            loop {
                if !first {
                    cx.background_executor()
                        .timer(Duration::from_secs(2))
                        .await;
                }
                first = false;

                let snap = cx
                    .background_executor()
                    .spawn(async move { ipc::snapshot().ok() })
                    .await;

                let mut should_auto_cancel = false;
                let alive = this
                    .update(cx, |this, cx| {
                        this.loading = false;
                        if let Some(ref s) = snap {
                            if s.get("dgpu")
                                .and_then(|d| d.get_bool("gated"))
                                .unwrap_or(false)
                            {
                                cx.quit();
                                return;
                            }
                            let data = extract_gate_snapshot(s);
                            this.displays = data.displays;
                            this.holders = data.holders;
                            this.killing_pids
                                .retain(|p| this.holders.iter().any(|h| h.pid == *p));
                            if let Some(pref) = data.theme_pref {
                                this.theme_pref = pref;
                                this.sync_theme(cx);
                            }
                            if data.ac_online == Some(true)
                                && this.should_cancel_on_ac_return()
                                && !this.busy
                            {
                                should_auto_cancel = true;
                                this.busy = true;
                            }
                        }
                        cx.notify();
                    })
                    .is_ok();

                if !alive {
                    break;
                }

                if should_auto_cancel {
                    cx.background_executor()
                        .spawn(async move {
                            let _ = ipc::gpu_gate_cancel();
                        })
                        .await;
                    let _ = this.update(cx, |_, cx| {
                        cx.quit();
                    });
                    break;
                }
            }
        })
        .detach();
    }

    fn render_top_bar(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let ctrl_fg = t.text_secondary;
        div()
            .id("gate-confirm-top-bar")
            .window_control_area(WindowControlArea::Drag)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(34.0))
            .pl(px(14.0))
            .pr(px(8.0))
            .bg(rgb(t.surface_container_low))
            .border_b_1()
            .border_color(rgb(t.outline_variant))
            .on_mouse_down(gpui::MouseButton::Left, |_ev, window, _cx| {
                window.start_window_move();
            })
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(t.text_primary))
                    .child("GigaMate — Discrete GPU Power Off"),
            )
            .child(
                div()
                    .id("gate-confirm-win-close")
                    .window_control_area(WindowControlArea::Close)
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(26.0))
                    .h(px(22.0))
                    .rounded(px(6.0))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(ctrl_fg))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0xEF4444)).text_color(rgb(0xFFFFFF)))
                    .on_click(cx.listener(|this, _e: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        this.cancel_and_quit(cx);
                    }))
                    .child("×"),
            )
    }
}

impl Render for GateConfirmApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = ThemeTokens::for_mode(self.dark);
        let has_displays = !self.displays.is_empty();
        let has_holders = !self.holders.is_empty();

        let (pill_label, pill_tone) = if has_displays {
            ("Display Connected".to_string(), Tone::Error)
        } else if has_holders {
            (format!("{} Active", self.holders.len()), Tone::Warning)
        } else if self.loading {
            ("Checking…".to_string(), Tone::Neutral)
        } else {
            ("Ready".to_string(), Tone::Success)
        };

        let mode_note = if !self.target_mode.is_empty() && self.target_mode != self.prev_mode {
            format!(
                "Cutting the dGPU power rail ({} → {}) saves battery while unplugged. External displays wired directly to the dGPU will disconnect.",
                self.prev_mode, self.target_mode
            )
        } else {
            "Cutting the dGPU power rail saves battery while unplugged. External displays wired directly to the dGPU will disconnect."
                .to_string()
        };

        let confirm_label = if has_holders {
            "Close All & Power Off dGPU"
        } else {
            "Power Off dGPU"
        };

        let mut body = div()
            .id("gate-confirm-body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .gap_2()
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(t.text_secondary))
                    .child(mode_note),
            );

        if has_displays {
            body = body.child(ui::banner(
                "External display wired to dGPU",
                format!(
                    "Disconnect {} before powering off the discrete GPU.",
                    self.displays.join(", ")
                ),
                Tone::Error,
                &t,
            ));
        }

        if has_holders {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p(px(9.0))
                    .rounded(px(10.0))
                    .bg(rgb(t.surface_container_high))
                    .border_1()
                    .border_color(rgb(t.outline_variant))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_muted))
                            .child("APPLICATIONS HOLDING /DEV/NVIDIA*"),
                    )
                    .children(self.holders.iter().map(|h| {
                        let pid = h.pid;
                        let killing = self.killing_pids.contains(&pid);
                        let mut left = div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(t.text_primary))
                                            .child(h.name.clone()),
                                    )
                                    .when(pid > 0, |el| {
                                        el.child(
                                            ui::mono()
                                                .text_size(px(11.0))
                                                .text_color(rgb(t.text_muted))
                                                .child(format!("PID {pid}")),
                                        )
                                    }),
                            );
                        if !h.cmdline.is_empty() && h.cmdline != h.name {
                            left = left.child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(truncate_cmdline(&h.cmdline, 72)),
                            );
                        }
                        let right = if h.protected {
                            div()
                                .flex()
                                .flex_col()
                                .items_end()
                                .gap(px(2.0))
                                .child(ui::status_pill("Protected", Tone::Warning, &t))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(rgb(t.text_muted))
                                        .child("System/compositor process — close manually"),
                                )
                        } else {
                            div().child(ui::action_button(
                                ("gate-standalone-kill", pid),
                                if killing { "Killing…" } else { "Kill" },
                                ButtonVariant::Danger,
                                killing || self.busy,
                                &t,
                                cx.listener(move |this, _, _, cx| {
                                    this.kill_holder(pid, cx);
                                }),
                            ))
                        };
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px(px(8.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(rgb(t.surface_container))
                            .border_1()
                            .border_color(rgb(t.outline_variant))
                            .child(left)
                            .child(right)
                    })),
            );
        }

        if !self.kill_error.is_empty() {
            body = body.child(ui::banner(
                "Could not close app",
                self.kill_error.clone(),
                Tone::Error,
                &t,
            ));
        }

        let card = ui::card(&t)
            .flex_1()
            .min_h(px(0.0))
            .child(ui::section_title_row(
                "Discrete GPU Power Off",
                ui::status_pill(pill_label, pill_tone, &t),
                &t,
            ))
            .child(body)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(rgb(t.outline_variant))
                    .child(ui::action_button(
                        "gate-standalone-cancel",
                        "Keep dGPU On for Now",
                        ButtonVariant::Secondary,
                        self.busy,
                        &t,
                        cx.listener(|this, _, _, cx| {
                            this.cancel_and_quit(cx);
                        }),
                    ))
                    .child(ui::action_button(
                        "gate-standalone-confirm",
                        confirm_label,
                        ButtonVariant::Primary,
                        has_displays || self.busy || all_holders_protected(&self.holders),
                        &t,
                        cx.listener(|this, _, _, cx| {
                            this.confirm_and_quit(cx);
                        }),
                    )),
            );

        div()
            .flex()
            .flex_col()
            .size_full()
            .font_family(theme::UI_FONT)
            .bg(rgb(t.surface))
            .text_color(rgb(t.text_primary))
            .child(self.render_top_bar(&t, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .p(px(12.0))
                    .child(card),
            )
    }
}

/// Launch the standalone `--gate-confirm` confirmation window.
pub fn run_gate_confirm_window(
    trigger: Option<String>,
    target_mode: Option<String>,
    prev_mode: Option<String>,
) {
    gpui_platform::application()
        .with_assets(assets::CenterAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            let bounds = Bounds::centered(None, size(px(480.0), px(320.0)), cx);
            let _ = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_decorations: Some(WindowDecorations::Client),
                    titlebar: None,
                    app_id: Some("gigamate-center".into()),
                    window_min_size: Some(size(px(460.0), px(300.0))),
                    ..Default::default()
                },
                move |window, cx| {
                    window.set_window_title("GigaMate — Discrete GPU Power Off");
                    let view = cx.new(|cx| {
                        GateConfirmApp::new(
                            trigger.clone(),
                            target_mode.clone(),
                            prev_mode.clone(),
                            window,
                            cx,
                        )
                    });
                    cx.new(|cx| gpui_component::Root::new(view, window, cx))
                },
            );
        });
}
