//! Reusable Aero Instrument UI primitives built on GPUI.
#![allow(dead_code)]

use std::time::Duration;

use gpui::{
    div, prelude::*, px, rgb, svg, Animation, AnimationExt, App, ClickEvent, Div, ElementId,
    FontWeight, Hsla, SharedString, Stateful, Svg, Window,
};

pub mod smooth_scroll;
pub use smooth_scroll::SmoothScroll;

use crate::theme::{ThemeTokens, Tone};

/// Render an embedded monochrome SVG icon tinted with `color`.
pub fn icon(path: &'static str, size_px: f32, color: u32) -> Svg {
    svg()
        .path(path)
        .w(px(size_px))
        .h(px(size_px))
        .text_color(rgb(color))
}

/// Monospace container for numeric readouts, tables, watts, temps, RPM, and hex codes.
pub fn mono() -> Div {
    div().font_family(crate::theme::MONO_FONT)
}

/// Aero Instrument card surface: `surface_container`, 1px `outline_variant`,
/// 14px radius, 16px padding.
pub fn card(t: &ThemeTokens) -> Div {
    let card_bg = Hsla {
        a: if t.dark { 0.82 } else { 0.86 },
        ..Hsla::from(rgb(t.surface_container))
    };
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(0.0))
        .gap_3()
        .p(px(16.0))
        .rounded(px(14.0))
        .bg(card_bg)
        .border_1()
        .border_color(rgb(t.outline_variant))
}

/// Wraps a specific feature row with an intermittent pulsing accent highlight
/// when deep-linked.
pub fn highlight_row(
    id: &'static str,
    child: impl IntoElement,
    highlighted: bool,
    t: &ThemeTokens,
) -> impl IntoElement {
    let base_row = div()
        .mx(px(-9.0))
        .rounded(px(10.0))
        .px(px(8.0))
        .py(px(6.0))
        .border_1()
        .border_color(gpui::transparent_black())
        .child(child);
    if !highlighted {
        return base_row.into_any_element();
    }
    let base: Hsla = rgb(t.primary).into();
    base_row
        .with_animation(
            id,
            Animation::new(Duration::from_millis(1600)).repeat(),
            move |el, delta| {
                // Exactly two slow, smooth glow pulses over 1.6s.
                let pulse = (delta * 2.0 * std::f32::consts::PI).sin().abs()
                    * (1.0 - delta * 0.2);
                let border_color = Hsla {
                    a: 0.12 + 0.80 * pulse,
                    ..base
                };
                let bg_color = Hsla {
                    a: 0.02 + 0.16 * pulse,
                    ..base
                };
                el.border_color(border_color).bg(bg_color)
            },
        )
        .into_any_element()
}

/// Subtle 1px horizontal divider separating rows inside a card.
pub fn divider(t: &ThemeTokens) -> Div {
    div().w_full().h(px(1.0)).bg(rgb(t.divider))
}

/// Indented sub-option group with a 2px left rail (profile primary when active,
/// muted outline when inactive) to visually nest dependent controls under a
/// parent toggle or mode.
pub fn sub_group(active: bool, t: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .ml_4()
        .pl_3()
        .border_l_2()
        .border_color(rgb(if active {
            t.primary
        } else {
            t.outline_variant
        }))
}

/// Card / section title heading rendered as a full-bleed elevated header band
/// inside `ui::card` (16px card padding, 14px radius -> 13px inner top radius).
pub fn section_title(title: impl Into<SharedString>, t: &ThemeTokens) -> Div {
    let header_bg = Hsla {
        a: if t.dark { 0.72 } else { 0.78 },
        ..Hsla::from(rgb(t.surface_container_high))
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .mx(px(-16.0))
        .mt(px(-16.0))
        .mb(px(4.0))
        .px(px(16.0))
        .py(px(11.0))
        .rounded_t(px(13.0))
        .bg(header_bg)
        .border_b_1()
        .border_color(rgb(t.outline_variant))
        .child(
            div()
                .w(px(3.0))
                .h(px(14.0))
                .rounded(px(999.0))
                .bg(rgb(t.primary)),
        )
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(t.text_primary))
                .child(title.into()),
        )
}

/// Full-bleed elevated card header band with accent bar, title, right-aligned
/// trailing element, and bottom divider.
pub fn section_title_row(
    title: impl Into<SharedString>,
    trailing: impl IntoElement,
    t: &ThemeTokens,
) -> Div {
    let header_bg = Hsla {
        a: if t.dark { 0.72 } else { 0.78 },
        ..Hsla::from(rgb(t.surface_container_high))
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .mx(px(-16.0))
        .mt(px(-16.0))
        .mb(px(4.0))
        .px(px(16.0))
        .py(px(11.0))
        .rounded_t(px(13.0))
        .bg(header_bg)
        .border_b_1()
        .border_color(rgb(t.outline_variant))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(3.0))
                        .h(px(14.0))
                        .rounded(px(999.0))
                        .bg(rgb(t.primary)),
                )
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(t.text_primary))
                        .child(title.into()),
                ),
        )
        .child(trailing)
}

/// Page title + subtitle header block.
pub fn page_header(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    t: &ThemeTokens,
) -> Div {
    let sub: SharedString = subtitle.into();
    let mut header = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(22.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(t.text_primary))
                .child(title.into()),
        );
    if !sub.is_empty() {
        header = header.child(
            div()
                .text_size(px(13.0))
                .text_color(rgb(t.text_secondary))
                .child(sub),
        );
    }
    header
}

/// Rounded semantic status pill (`999px` radius, semantic fg/container/border).
pub fn status_pill(text: impl Into<SharedString>, tone: Tone, t: &ThemeTokens) -> Div {
    let c = t.tone(tone);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .px(px(10.0))
        .py(px(3.0))
        .rounded(px(999.0))
        .bg(rgb(c.container))
        .border_1()
        .border_color(rgb(c.border))
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(c.fg))
        .child(text.into())
}

/// Semantic callout banner with title, body, and left-aligned icon.
pub fn banner(
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    tone: Tone,
    t: &ThemeTokens,
) -> Div {
    let c = t.tone(tone);
    let icon_path = match tone {
        Tone::Success => "icons/check.svg",
        Tone::Warning | Tone::Error => "icons/warning.svg",
        Tone::Gated => "icons/lock.svg",
        Tone::Info | Tone::Neutral | Tone::Accent => "icons/info.svg",
    };
    let body_str: SharedString = body.into();
    let mut content = div()
        .flex()
        .flex_col()
        .gap_1()
        .flex_1()
        .min_w(px(0.0))
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(c.fg))
                .child(title.into()),
        );
    if !body_str.is_empty() {
        content = content.child(
            div()
                .text_size(px(12.5))
                .text_color(rgb(t.text_secondary))
                .child(body_str),
        );
    }
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap_3()
        .px(px(14.0))
        .py(px(12.0))
        .rounded(px(11.0))
        .bg(rgb(c.container))
        .border_1()
        .border_color(rgb(c.border))
        .child(div().pt(px(2.0)).child(icon(icon_path, 16.0, c.fg)))
        .child(content)
}

/// Recessed telemetry / metric tile (`surface_container_high`, 11px radius).
pub fn metric_tile(t: &ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p(px(12.0))
        .rounded(px(11.0))
        .bg(rgb(t.surface_container_high))
        .border_1()
        .border_color(rgb(t.outline_variant))
}

/// Clickable deep-link pill with hover state and pointer cursor.
pub fn link_pill(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    t: &ThemeTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let hover_bg = t.surface_container_highest;
    let hover_border = t.outline;
    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_row()
        .items_center()
        .gap_1()
        .px(px(10.0))
        .py(px(4.0))
        .rounded(px(999.0))
        .bg(rgb(t.surface_container_high))
        .border_1()
        .border_color(rgb(t.outline_variant))
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(t.text_secondary))
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover_bg)).border_color(rgb(hover_border)))
        .on_click(on_click)
        .child(label.into())
        .child(icon("icons/arrow_up_right.svg", 13.0, t.text_muted))
}

/// Visual style variant for `action_button`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Danger,
}

/// Tactile action button with hover, active, disabled states and pointer cursor.
pub fn action_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    disabled: bool,
    t: &ThemeTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let (bg, hover_bg, active_bg, border, fg) = if disabled {
        (
            t.surface_disabled,
            t.surface_disabled,
            t.surface_disabled,
            t.outline_variant,
            t.text_disabled,
        )
    } else {
        match variant {
            ButtonVariant::Primary => (
                t.accent_cta,
                t.accent_cta_hover,
                t.accent_cta_pressed,
                t.accent_cta,
                t.on_accent_cta,
            ),
            ButtonVariant::Secondary => (
                t.surface_container_high,
                t.surface_container_highest,
                t.surface_container,
                t.outline,
                t.text_primary,
            ),
            ButtonVariant::Danger => (
                t.danger_cta,
                t.danger_cta_hover,
                t.danger_cta,
                t.danger_cta,
                0xFFFFFF,
            ),
        }
    };

    let mut btn = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_2()
        .px(px(14.0))
        .py(px(7.0))
        .rounded(px(10.0))
        .bg(rgb(bg))
        .border_1()
        .border_color(rgb(border))
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(fg));

    if !disabled {
        btn = btn
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(hover_bg)))
            .active(move |s| s.bg(rgb(active_bg)))
            .on_click(on_click);
    }
    btn.child(label.into())
}

/// Horizontal segmented selector bar (e.g. theme mode, profile, or preset).
pub fn segmented_bar<F>(
    id_prefix: &'static str,
    options: &[(&'static str, &'static str)],
    active_key: &str,
    t: &ThemeTokens,
    on_select: F,
) -> Div
where
    F: Fn(&'static str, &mut Window, &mut App) + Clone + 'static,
{
    let mut bar = div()
        .flex()
        .flex_row()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .p(px(3.0))
        .rounded(px(10.0))
        .bg(rgb(t.surface_container_high))
        .border_1()
        .border_color(rgb(t.outline_variant));

    for (idx, &(key, label)) in options.iter().enumerate() {
        let selected = key == active_key;
        let bg = if selected {
            t.primary_container
        } else {
            t.surface_container_high
        };
        let hover_bg = if selected {
            t.primary_hover
        } else {
            t.surface_container_highest
        };
        let border = if selected {
            t.primary
        } else {
            t.surface_container_high
        };
        let fg = if selected {
            t.on_primary_container
        } else {
            t.text_secondary
        };
        let cb = on_select.clone();
        bar = bar.child(
            div()
                .id((id_prefix, idx))
                .px(px(12.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(rgb(bg))
                .border_1()
                .border_color(rgb(border))
                .text_size(px(12.0))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(rgb(fg))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(move |_ev, window, cx| cb(key, window, cx))
                .child(label),
        );
    }
    bar
}

/// Full-width horizontal segmented selector bar with equal `flex_1` segments.
pub fn segmented_bar_full<F>(
    id_prefix: &'static str,
    options: &[(&'static str, &'static str)],
    active_key: &str,
    t: &ThemeTokens,
    on_select: F,
) -> Div
where
    F: Fn(&'static str, &mut Window, &mut App) + Clone + 'static,
{
    let mut bar = div()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .gap(px(4.0))
        .p(px(3.0))
        .rounded(px(10.0))
        .bg(rgb(t.surface_container_high))
        .border_1()
        .border_color(rgb(t.outline_variant));

    for (idx, &(key, label)) in options.iter().enumerate() {
        let selected = key == active_key;
        let bg = if selected {
            t.primary_container
        } else {
            t.surface_container_high
        };
        let hover_bg = if selected {
            t.primary_hover
        } else {
            t.surface_container_highest
        };
        let border = if selected {
            t.primary
        } else {
            t.surface_container_high
        };
        let fg = if selected {
            t.on_primary_container
        } else {
            t.text_secondary
        };
        let cb = on_select.clone();
        bar = bar.child(
            div()
                .id((id_prefix, idx))
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(rgb(bg))
                .border_1()
                .border_color(rgb(border))
                .text_size(px(12.0))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(rgb(fg))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(move |_ev, window, cx| cb(key, window, cx))
                .child(label),
        );
    }
    bar
}
