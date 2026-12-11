//! Shared kit-styled controls and Aero Instrument canvas visuals.
//!
//! Mirrors `src/gigamate/ui/widgets/visuals.py` in GPUI: precision arc gauges,
//! gradient sparklines, power envelope & USB-C budget bars, V/F curve plots,
//! battery tanks, 6-row RGB keyboard decks, and interactive HSV color pads.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{div, prelude::*, px, rgb, Context, Div, ElementId, FontWeight, MouseButton, Stateful};
use gpui_component::switch::Switch;
use gpui_component::Disableable;

use crate::CenterApp;
use crate::Palette;

/// Kit Switch row: label + sub left, switch right. `apply` receives the
/// switch's requested state (no read-modify-write in handlers).
#[allow(clippy::too_many_arguments)] // one row = one call; bundling hurts readability
#[allow(dead_code)]
pub fn toggle_row(
    id: impl Into<ElementId>,
    label: String,
    sub: String,
    on: bool,
    enabled: bool,
    p: Palette,
    cx: &mut Context<CenterApp>,
    apply: impl Fn(&mut CenterApp, bool) + 'static,
) -> Div {
    div().flex().flex_col().gap_1().child(
        div()
            .flex()
            .flex_row()
            .justify_between()
            .py_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(if enabled { p.text } else { p.muted }))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(p.sub))
                            .child(sub),
                    ),
            )
            .child(
                Switch::new(id)
                    .checked(on)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |this, on: &bool, _window, cx| {
                        apply(this, *on);
                        cx.notify();
                    })),
            ),
    )
}

/// Convert `#rrggbb` to Hsla with the given alpha (for translucent fills).
pub fn hsla_of(hex: u32, a: f32) -> gpui::Hsla {
    let r = ((hex >> 16) & 0xFF) as f32 / 255.0;
    let g = ((hex >> 8) & 0xFF) as f32 / 255.0;
    let b = (hex & 0xFF) as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    let s = if d < f32::EPSILON {
        0.0
    } else {
        d / (1.0 - (2.0 * l - 1.0).abs())
    };
    let h = if d < f32::EPSILON {
        0.0
    } else if (max - r).abs() < f32::EPSILON {
        (((g - b) / d) % 6.0) / 6.0
    } else if (max - g).abs() < f32::EPSILON {
        (((b - r) / d) + 2.0) / 6.0
    } else {
        (((r - g) / d) + 4.0) / 6.0
    };
    gpui::Hsla {
        h: h.rem_euclid(1.0),
        s: s.clamp(0.0, 1.0),
        l: l.clamp(0.0, 1.0),
        a: a.clamp(0.0, 1.0),
    }
}

// ---------------------------------------------------------------------------
// 1. Arc Gauge (240° radial arc + centered readout overlay)
// ---------------------------------------------------------------------------

/// 240° radial arc gauge with centered numeric readout and optional sub-label
/// overlaid cleanly via GPUI relative/absolute div layering.
#[allow(clippy::too_many_arguments)]
pub fn arc_gauge_with_readout(
    frac: f32,
    color: u32,
    track: u32,
    value_text: impl Into<String>,
    sub_label: Option<&str>,
    text_color: u32,
    muted_color: u32,
) -> Div {
    let val_str = value_text.into();
    let mut overlay = div()
        .absolute()
        .inset_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .pt(px(4.0))
        .child(
            div()
                .font_family(crate::theme::MONO_FONT)
                .text_base()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(rgb(text_color))
                .child(val_str),
        );
    if let Some(sub) = sub_label {
        overlay = overlay.child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(muted_color))
                .child(sub.to_string()),
        );
    }

    div()
        .relative()
        .flex_shrink_0()
        .w(px(88.0))
        .h(px(88.0))
        .child(arc_gauge_canvas(frac, color, track, 88.0))
        .child(overlay)
}

fn arc_gauge_canvas(frac: f32, color: u32, track: u32, size_px: f32) -> impl IntoElement {
    gpui::canvas(
        |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            let side = w.min(h);
            if side < 8.0 {
                return;
            }
            let margin = (side * 0.10).max(4.0);
            let r = (side / 2.0 - margin).max(1.0);
            let cx = f32::from(bounds.origin.x) + w / 2.0;
            let cy = f32::from(bounds.origin.y) + h / 2.0;
            let width = px((side * 0.092).max(4.0));
            paint_arc(window, cx, cy, r, width, 210.0, 240.0, track);
            paint_arc(
                window,
                cx,
                cy,
                r,
                width,
                210.0,
                240.0 * frac.clamp(0.0, 1.0),
                color,
            );
        },
    )
    .w(px(size_px))
    .h(px(size_px))
}

#[allow(clippy::too_many_arguments)]
fn paint_arc(
    window: &mut gpui::Window,
    cx: f32,
    cy: f32,
    r: f32,
    width: gpui::Pixels,
    start_deg: f32,
    sweep_deg: f32,
    color: u32,
) {
    if sweep_deg <= 0.5 || r <= 1.0 {
        return;
    }
    let steps = ((sweep_deg / 4.0).ceil() as usize).max(2);
    let mut b = gpui::PathBuilder::stroke(width);
    b.style = gpui::PathStyle::Stroke(gpui::StrokeOptions {
        line_cap: gpui::LineCap::Round,
        line_join: gpui::LineJoin::Round,
        ..Default::default()
    });
    for i in 0..=steps {
        let deg = start_deg - sweep_deg * (i as f32 / steps as f32);
        let rad = deg.to_radians();
        let pt = gpui::point(px(cx + r * rad.cos()), px(cy - r * rad.sin()));
        if i == 0 {
            b.move_to(pt);
        } else {
            b.line_to(pt);
        }
    }
    if let Ok(path) = b.build() {
        window.paint_path(path, rgb(color));
    }
}

// ---------------------------------------------------------------------------
// 2. Sparkline (polyline + dashed midline + vertical alpha-gradient + dot)
// ---------------------------------------------------------------------------

/// Live sparkline: subtle dashed midline, multi-band vertical alpha-gradient
/// fill under the curve, crisp round-capped polyline, and current-value dot.
pub fn sparkline(history: &[f32], lo: f32, hi: f32, color: u32) -> impl IntoElement {
    let pts: Vec<f32> = if history.len() > 30 {
        history[history.len() - 30..].to_vec()
    } else {
        history.to_vec()
    };
    let span = (hi - lo).max(0.001);
    gpui::canvas(
        move |bounds, _, _| (bounds, pts.clone(), span),
        move |_, (bounds, pts, span), window, _| {
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w < 8.0 || h < 8.0 {
                return;
            }

            // Subtle dashed horizontal midline.
            let mid_y = y0 + h * 0.5;
            stroke_dashed_segment(
                window,
                (x0, mid_y),
                (x0 + w, mid_y),
                1.0,
                4.0,
                4.0,
                hsla_of(0x71717A, 0.35),
            );

            if pts.len() < 2 {
                return;
            }
            let n = pts.len();
            let pad_x = 3.0;
            let pad_y = 4.0;
            let uw = (w - 2.0 * pad_x).max(1.0);
            let uh = (h - 2.0 * pad_y).max(1.0);
            let xy: Vec<(f32, f32)> = pts
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let x = x0 + pad_x + uw * (i as f32 / (n - 1).max(1) as f32);
                    let f = ((v - lo) / span).clamp(0.0, 1.0);
                    (x, y0 + pad_y + uh - f * uh)
                })
                .collect();

            // Vertical alpha-gradient fill under the curve using 6 stacked
            // translucent horizontal bands (approximating QLinearGradient).
            let bands = 6usize;
            let bottom_y = y0 + h;
            for b in 0..bands {
                let t0 = b as f32 / bands as f32;
                let t1 = (b + 1) as f32 / bands as f32;
                let band_top = y0 + t0 * h;
                let band_bot = y0 + t1 * h;
                let alpha = 0.26 * (1.0 - t0).powf(1.3);
                if alpha < 0.01 {
                    continue;
                }
                let mut fill = gpui::PathBuilder::fill();
                fill.move_to(gpui::point(px(xy[0].0), px(band_bot.min(bottom_y))));
                for &(x, y) in &xy {
                    let cy = y.clamp(band_top, band_bot);
                    fill.line_to(gpui::point(px(x), px(cy)));
                }
                fill.line_to(gpui::point(px(xy[n - 1].0), px(band_bot.min(bottom_y))));
                fill.close();
                if let Ok(path) = fill.build() {
                    window.paint_path(path, hsla_of(color, alpha));
                }
            }

            // Crisp curve.
            stroke_polyline_hsla(window, &xy, 2.0, hsla_of(color, 1.0));

            // Current-value dot with soft halo at rightmost sample.
            let (lx, ly) = xy[n - 1];
            paint_circle(window, lx, ly, 5.0, hsla_of(color, 0.28));
            paint_circle(window, lx, ly, 3.0, hsla_of(color, 1.0));
        },
    )
    .w_full()
    .h(px(42.0))
}

// ---------------------------------------------------------------------------
// 3. Power Envelope Bar (stacked CPU W + GPU W + combined cap tick)
// ---------------------------------------------------------------------------

/// Stacked horizontal power budget bar showing CPU W + GPU W segments against
/// the combined envelope, with a vertical combined-cap tick marker and legend.
#[allow(clippy::too_many_arguments)]
pub fn power_envelope_bar(
    cpu_w: Option<i32>,
    gpu_w: Option<i32>,
    combined_w: Option<i32>,
    max_w: i32,
    accent: u32,
    gated: bool,
    p: Palette,
) -> Div {
    let max_w = max_w.max(1);
    let cpu = cpu_w.unwrap_or(0).max(0);
    let gpu = gpu_w.unwrap_or(0).max(0);
    let total = combined_w.unwrap_or(cpu + gpu).max(0);

    let cpu_s = cpu_w.map(|v| format!("{v}W")).unwrap_or_else(|| "--".into());
    let gpu_s = gpu_w.map(|v| format!("{v}W")).unwrap_or_else(|| "--".into());
    let tot_s = combined_w
        .map(|v| format!("{v}W"))
        .unwrap_or_else(|| "--".into());
    let legend = format!("CPU {cpu_s}  •  GPU {gpu_s}  •  Total {tot_s}");

    let track_col = p.surface;
    let tick_col = p.text;

    let make_row = |label: &'static str, watts: i32, readout: String, alpha: f32| {
        let frac = (watts as f32 / max_w as f32).clamp(0.0, 1.0);
        let bar = gpui::canvas(
            |bounds, _, _| bounds,
            move |bounds, _, window, _| {
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);
                let w = f32::from(bounds.size.width);
                if w < 12.0 {
                    return;
                }
                let bar_y = y0 + 2.0;
                let bar_h = 8.0;
                paint_rounded_rect(window, x0, bar_y, w, bar_h, 4.0, hsla_of(track_col, 1.0));
                let fill_w = (w * frac).min(w);
                if fill_w > 0.5 {
                    paint_rounded_rect(
                        window,
                        x0,
                        bar_y,
                        fill_w,
                        bar_h,
                        4.0,
                        hsla_of(accent, alpha),
                    );
                }
                if total > 0 && label == "CPU" {
                    let cap_x = x0 + (total as f32 / max_w as f32 * w).min(w - 2.0);
                    window.paint_quad(gpui::fill(
                        gpui::bounds(
                            gpui::point(px(cap_x - 1.0), px(bar_y - 1.0)),
                            gpui::size(px(2.0), px(bar_h + 2.0)),
                        ),
                        rgb(tick_col),
                    ));
                }
            },
        )
        .flex_1()
        .h(px(12.0));

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .w_full()
            .child(
                div()
                    .w(px(30.0))
                    .text_xs()
                    .text_color(rgb(p.muted))
                    .child(label),
            )
            .child(bar)
            .child(
                div()
                    .w(px(36.0))
                    .text_xs()
                    .text_color(rgb(p.sub))
                    .child(readout),
            )
    };

    div()
        .flex()
        .flex_col()
        .gap_1()
        .w_full()
        .child(make_row("CPU", cpu, cpu_s, 1.0))
        .child(make_row("GPU", gpu, gpu_s, if gated { 0.35 } else { 0.82 }))
        .child(div().text_xs().text_color(rgb(p.sub)).child(legend))
}

/// Rounded battery level bar (`pct / 100`) with a crisp 2px vertical tick at
/// `cap_pct / 100` when the charge cap is below 100%.
pub fn battery_bar(pct: i32, cap_pct: i32, accent: u32, track: u32, tick: u32) -> Div {
    let pct_f = (pct.clamp(0, 100) as f32) / 100.0;
    let cap_f = (cap_pct.clamp(0, 100) as f32) / 100.0;

    div().w_full().h(px(12.0)).child(
        gpui::canvas(
            |bounds, _, _| bounds,
            move |bounds, _, window, _| {
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);
                let w = f32::from(bounds.size.width);
                if w < 12.0 {
                    return;
                }
                let bar_y = y0 + 2.0;
                let bar_h = 8.0;
                paint_rounded_rect(window, x0, bar_y, w, bar_h, 4.0, hsla_of(track, 1.0));

                let fill_w = (w * pct_f).min(w);
                if fill_w > 0.5 {
                    paint_rounded_rect(window, x0, bar_y, fill_w, bar_h, 4.0, hsla_of(accent, 1.0));
                }

                if cap_pct < 100 && cap_pct > 0 {
                    let cap_x = x0 + (w * cap_f).min(w - 2.0);
                    window.paint_quad(gpui::fill(
                        gpui::bounds(
                            gpui::point(px(cap_x - 1.0), px(bar_y - 1.0)),
                            gpui::size(px(2.0), px(bar_h + 2.0)),
                        ),
                        rgb(tick),
                    ));
                }
            },
        )
        .w_full()
        .h(px(12.0)),
    )
}

// ---------------------------------------------------------------------------
// 4. USB-C Budget Bar (GPU + CPU + diagonal-hatched Safety Buffer)
// ---------------------------------------------------------------------------

/// Three-segment allocation bar for GPU / CPU / diagonal-hatched Safety Buffer
/// (`15-25%`) on USB-C PD, with crisp legend readout.
#[allow(clippy::too_many_arguments)]
pub fn usbc_budget_bar(
    gpu_w: i32,
    cpu_w: i32,
    buffer_w: i32,
    total_w: i32,
    accent: u32,
    dimmed: bool,
    trimmed: bool,
    p: Palette,
) -> Div {
    let gpu = gpu_w.max(0);
    let cpu = cpu_w.max(0);
    let buf = buffer_w.max(0);
    let total = total_w.max(0);

    let legend = if total > 0 {
        format!("GPU {gpu} W  •  CPU {cpu} W  •  Buffer {buf} W  ({total} W)")
    } else {
        "Waiting for USB-C PD contract / GPU caps".to_string()
    };

    let track_col = p.surface;
    let warn_col = p.warning_fg;
    let muted_col = p.muted;

    let bar = gpui::canvas(
        |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let w = f32::from(bounds.size.width);
            if w < 16.0 {
                return;
            }
            let bar_y = y0 + 4.0;
            let bar_h = 12.0;

            paint_rounded_rect(window, x0, bar_y, w, bar_h, 6.0, hsla_of(track_col, 1.0));

            let denom = total.max(gpu + cpu + buf).max(1) as f32;
            let alpha = if dimmed { 0.38 } else { 1.0 };
            let gpu_px = (w * (gpu as f32 / denom)).min(w);
            let cpu_px = (w * (cpu as f32 / denom)).min((w - gpu_px).max(0.0));
            let buf_px = (w - gpu_px - cpu_px).max(0.0);

            if gpu_px > 0.5 {
                let col = if trimmed { warn_col } else { accent };
                paint_rounded_rect(window, x0, bar_y, gpu_px, bar_h, 4.0, hsla_of(col, alpha));
            }
            if cpu_px > 0.5 {
                paint_rounded_rect(
                    window,
                    x0 + gpu_px,
                    bar_y,
                    cpu_px,
                    bar_h,
                    4.0,
                    hsla_of(accent, alpha * 0.52),
                );
            }
            if buf_px > 1.0 {
                let bx = x0 + gpu_px + cpu_px;
                let hatch_alpha = if dimmed { 0.22 } else { 0.36 };
                paint_diagonal_hatch(window, bx, bar_y, buf_px, bar_h, 6.0, hsla_of(muted_col, hatch_alpha));
            }
        },
    )
    .w_full()
    .h(px(20.0));

    div()
        .flex()
        .flex_col()
        .gap_1()
        .w_full()
        .child(bar)
        .child(div().text_xs().text_color(rgb(p.sub)).child(legend))
}

// ---------------------------------------------------------------------------
// 5. V/F Curve Plot (650-1050 mV x MHz, dashed stock, glowing tuned, labels)
// ---------------------------------------------------------------------------

/// V/F curve plot with the exact `VfCurveWidget` math: 650-1050 mV × MHz grid,
/// axis tick labels via GPUI div overlay, dashed stock curve, glowing tuned
/// curve, and green boost-cap zone shading.
pub fn vf_curve(
    uv_offset: i32,
    max_cap: Option<i32>,
    ceiling: i32,
    accent: u32,
    grid: u32,
) -> impl IntoElement {
    let raw_top = (2800.0_f32).max(ceiling as f32 + uv_offset.max(0) as f32 + 180.0);
    let y_max = (raw_top / 400.0).ceil() * 400.0;
    let step = if y_max >= 3400.0 { 500.0 } else { 400.0 };
    let cap_eff = match max_cap {
        Some(c) if (c as f32) < ceiling as f32 => Some(c),
        _ => None,
    };

    let mut y_ticks: Vec<i32> = Vec::new();
    let mut f = 1200.0;
    while f < y_max - 199.0 {
        y_ticks.push(f as i32);
        f += step;
    }
    y_ticks.reverse();

    let plot = gpui::canvas(
        move |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w < 80.0 || h < 60.0 {
                return;
            }
            let x0 = f32::from(bounds.origin.x) + 4.0;
            let x1 = f32::from(bounds.origin.x) + w - 8.0;
            let y0 = f32::from(bounds.origin.y) + h - 6.0;
            let y1 = f32::from(bounds.origin.y) + 6.0;
            let y_min = 900.0_f32;
            let map_x = |mv: f32| x0 + ((mv - 650.0) / 400.0) * (x1 - x0);
            let map_y = |mhz: f32| {
                let c = mhz.clamp(y_min, y_max);
                y0 - ((c - y_min) / (y_max - y_min)) * (y0 - y1)
            };
            let stock = |mv: f32| {
                1020.0
                    + (600.0_f32).max(ceiling as f32 - 1020.0)
                        * ((mv - 650.0) / 400.0).powf(0.72)
            };

            // Horizontal frequency gridlines.
            let mut f = 1200.0;
            while f < y_max - 199.0 {
                let gy = map_y(f);
                window.paint_quad(gpui::fill(
                    gpui::Bounds::new(
                        gpui::point(px(x0), px(gy)),
                        gpui::size(px(x1 - x0), px(1.0)),
                    ),
                    hsla_of(grid, 0.7),
                ));
                f += step;
            }
            // Vertical voltage gridlines.
            for mv in [700.0, 800.0, 900.0, 1000.0] {
                let gx = map_x(mv);
                window.paint_quad(gpui::fill(
                    gpui::Bounds::new(
                        gpui::point(px(gx), px(y1)),
                        gpui::size(px(1.0), px(y0 - y1)),
                    ),
                    hsla_of(grid, 0.4),
                ));
            }

            let mvs: Vec<f32> = (0..=20).map(|i| 650.0 + i as f32 * 20.0).collect();
            let cap_f = cap_eff.map(|c| c as f32).unwrap_or(9999.0);

            // Green boost-cap clamp zone + dashed cap line.
            if cap_f < ceiling as f32 {
                if let Some(&first) = mvs
                    .iter()
                    .find(|&&mv| stock(mv) + uv_offset as f32 >= cap_f)
                {
                    let xs = map_x(first);
                    let cap_y = map_y(cap_f);
                    window.paint_quad(gpui::fill(
                        gpui::Bounds::new(
                            gpui::point(px(xs), px(y1)),
                            gpui::size(px(x1 - xs), px(y0 - y1)),
                        ),
                        hsla_of(0x10B981, 0.10),
                    ));
                    stroke_dashed_segment(
                        window,
                        (x0, cap_y),
                        (x1, cap_y),
                        1.4,
                        5.0,
                        4.0,
                        hsla_of(0x10B981, 0.95),
                    );
                }
            }

            // Dashed stock curve.
            let stock_pts: Vec<(f32, f32)> = mvs
                .iter()
                .map(|&mv| (map_x(mv), map_y(stock(mv))))
                .collect();
            stroke_dashed_polyline(window, &stock_pts, 1.8, 5.0, 4.0, hsla_of(grid, 0.95));

            // Glowing tuned curve: soft wide translucent stroke under sharp foreground stroke.
            let tuned_pts: Vec<(f32, f32)> = mvs
                .iter()
                .map(|&mv| (map_x(mv), map_y((stock(mv) + uv_offset as f32).min(cap_f))))
                .collect();
            stroke_polyline_hsla(window, &tuned_pts, 5.5, hsla_of(accent, 0.28));
            stroke_polyline_hsla(window, &tuned_pts, 2.4, hsla_of(accent, 1.0));
        },
    )
    .w_full()
    .h(px(124.0));

    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .pl(px(36.0))
        .pr(px(4.0))
        .child(
            div()
                .flex()
                .flex_row()
                .gap_3()
                .text_xs()
                .child(div().text_color(rgb(0xA1A1AA)).child("MHz / mV"))
                .child(
                    div()
                        .text_color(rgb(accent))
                        .child(format!("Tuned ({uv_offset:+} MHz)")),
                ),
        );
    if let Some(c) = cap_eff {
        header = header.child(
            div()
                .text_xs()
                .text_color(rgb(0x10B981))
                .child(format!("Cap {c} MHz")),
        );
    }

    let y_axis = div()
        .w(px(34.0))
        .h(px(124.0))
        .flex()
        .flex_col()
        .justify_between()
        .items_end()
        .pr(px(4.0))
        .py(px(4.0))
        .children(
            y_ticks
                .into_iter()
                .map(|v| div().text_xs().text_color(rgb(0x71717A)).child(v.to_string())),
        );

    let x_axis = div()
        .flex()
        .flex_row()
        .justify_between()
        .pl(px(44.0))
        .pr(px(14.0))
        .children(
            ["700mV", "800mV", "900mV", "1000mV"]
                .into_iter()
                .map(|lbl| div().text_xs().text_color(rgb(0x71717A)).child(lbl)),
        );

    div()
        .flex()
        .flex_col()
        .gap_1()
        .w_full()
        .child(header)
        .child(div().flex().flex_row().w_full().child(y_axis).child(plot))
        .child(x_axis)
}

// ---------------------------------------------------------------------------
// 6. Battery Tank (rounded tank + charge fill + cap line/label + hatched zone)
// ---------------------------------------------------------------------------

/// Rounded battery tank with charge fill, terminal nub, movable `Cap %`
/// indicator line + label, and diagonal-hatched longevity zone above the cap.
#[allow(clippy::too_many_arguments)]
pub fn battery_tank(
    pct: i32,
    cap: i32,
    topup: bool,
    present: bool,
    fill: u32,
    accent: u32,
    track: u32,
    outline: u32,
    text: u32,
    muted: u32,
) -> Div {
    let pct_c = pct.clamp(0, 100);
    let cap_c = cap.clamp(40, 100);
    let pct_f = pct_c as f32 / 100.0;
    let cap_f = cap_c as f32 / 100.0;

    let canvas = gpui::canvas(
        move |bounds, _, _| (bounds, pct_f, cap_f),
        move |_, (bounds, pct_f, cap_f), window, _| {
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w < 48.0 || h < 20.0 {
                return;
            }

            let tank_x = x0 + 2.0;
            let tank_y = y0 + 2.0;
            let tank_w = (w - 10.0).max(40.0);
            let tank_h = (h - 4.0).max(20.0);

            // Outer border + tank track.
            paint_rounded_rect(
                window,
                tank_x - 1.0,
                tank_y - 1.0,
                tank_w + 2.0,
                tank_h + 2.0,
                9.0,
                hsla_of(outline, 0.8),
            );
            paint_rounded_rect(
                window,
                tank_x,
                tank_y,
                tank_w,
                tank_h,
                8.0,
                hsla_of(track, 1.0),
            );

            // Battery terminal nub.
            paint_rounded_rect(
                window,
                tank_x + tank_w + 2.0,
                tank_y + tank_h * 0.5 - 6.0,
                4.0,
                12.0,
                2.0,
                hsla_of(outline, 1.0),
            );

            if !present {
                return;
            }

            let inner_x = tank_x + 3.0;
            let inner_y = tank_y + 3.0;
            let inner_w = (tank_w - 6.0).max(20.0);
            let inner_h = (tank_h - 6.0).max(12.0);

            // Charge fill.
            let fill_w = (inner_w * pct_f).max(if pct_f > 0.0 { 4.0 } else { 0.0 });
            if fill_w > 0.0 {
                paint_rounded_rect(
                    window,
                    inner_x,
                    inner_y,
                    fill_w,
                    inner_h,
                    5.0,
                    hsla_of(fill, 1.0),
                );
            }

            // Diagonal-hatched longevity zone beyond cap + movable cap line.
            if cap_c < 100 {
                let cap_x = inner_x + inner_w * cap_f;
                let zone_w = (inner_x + inner_w - cap_x).max(0.0);
                if zone_w > 2.0 {
                    paint_diagonal_hatch(
                        window,
                        cap_x,
                        inner_y,
                        zone_w,
                        inner_h,
                        7.0,
                        hsla_of(muted, 0.32),
                    );
                }
                let line_col = if topup { fill } else { accent };
                window.paint_quad(gpui::fill(
                    gpui::bounds(
                        gpui::point(px(cap_x - 1.0), px(tank_y - 2.0)),
                        gpui::size(px(2.0), px(tank_h + 4.0)),
                    ),
                    rgb(line_col),
                ));
            }
        },
    )
    .w_full()
    .h(px(34.0));

    let cap_label = if present && cap_c < 100 {
        format!("Cap {cap_c}%")
    } else if present {
        "Full 100%".to_string()
    } else {
        "No Battery".to_string()
    };

    let readout = if present {
        format!("{pct_c}%")
    } else {
        "--".to_string()
    };

    div()
        .flex()
        .flex_col()
        .gap_1()
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .text_xs()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(rgb(text))
                        .child(readout),
                )
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(if present && cap_c < 100 { accent } else { muted }))
                        .child(cap_label),
                ),
        )
        .child(canvas)
}

// ---------------------------------------------------------------------------
// 7. Keyboard Deck (6-row silhouette + WASD accent + radial RGB halo)
// ---------------------------------------------------------------------------

const KB_ROWS: [&[&str]; 6] = [
    &["ESC", "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "DEL"],
    &["~", "1", "2", "3", "4", "5", "6", "7", "8", "9", "0", "-", "=", "BKSP"],
    &["TAB", "Q", "W", "E", "R", "T", "Y", "U", "I", "O", "P", "[", "]", "\\"],
    &["CAPS", "A", "S", "D", "F", "G", "H", "J", "K", "L", ";", "'", "ENTER"],
    &["SHIFT", "Z", "X", "C", "V", "B", "N", "M", ",", ".", "/", "SHIFT"],
    &["CTRL", "FN", "WIN", "ALT", "SPACE", "ALT", "CTRL", "<", "^v", ">"],
];

fn key_width_units(key: &str) -> f32 {
    match key {
        "BKSP" => 1.9,
        "TAB" => 1.5,
        "\\" => 1.4,
        "CAPS" => 1.75,
        "ENTER" => 2.15,
        "SHIFT" => 2.35,
        "SPACE" => 5.4,
        "CTRL" => 1.35,
        _ => 1.0,
    }
}

/// 6-row laptop keyboard silhouette with WASD keycap accent highlight,
/// spacebar glow bar, and soft radial RGB halo behind the deck.
pub fn keyboard_deck(
    color: u32,
    brightness_pct: u8,
    enabled: bool,
    outline: u32,
) -> impl IntoElement {
    let bright = (brightness_pct.min(100) as f32) / 100.0;
    gpui::canvas(
        |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w < 120.0 || h < 80.0 {
                return;
            }

            let aspect = 3.10;
            let max_w = ((h - 4.0) * aspect).max(140.0);
            let deck_w = (w - 4.0).min(max_w);
            let deck_h = h - 4.0;
            let deck_x = x0 + (w - deck_w) * 0.5;
            let deck_y = y0 + 2.0;

            // Lift dark saturated hues so they stay vivid on dark keycaps.
            let mut disp = hsla_of(color, 1.0);
            if disp.l < 0.54 {
                disp.l = 0.56;
                if disp.s > 0.05 {
                    disp.s = disp.s.max(0.75);
                }
            }

            // Deck border + base plate.
            let border_col = if enabled {
                gpui::Hsla {
                    a: 0.35 + bright * 0.45,
                    ..disp
                }
            } else {
                hsla_of(outline, 0.7)
            };
            paint_rounded_rect(
                window,
                deck_x - 1.2,
                deck_y - 1.2,
                deck_w + 2.4,
                deck_h + 2.4,
                10.0,
                border_col,
            );
            paint_rounded_rect(
                window,
                deck_x,
                deck_y,
                deck_w,
                deck_h,
                9.0,
                hsla_of(0x09090C, 1.0),
            );

            // Soft radial RGB halo behind the keycaps (layered translucent rings).
            if enabled && bright > 0.01 {
                let cx = deck_x + deck_w * 0.5;
                let cy = deck_y + deck_h * 0.5;
                let max_rx = deck_w * 0.48;
                let max_ry = deck_h * 0.46;
                let peak_a = 0.07 + bright * 0.16;
                for step in (1..=5).rev() {
                    let frac = step as f32 / 5.0;
                    let a = peak_a * (1.0 - frac * 0.75) * 0.5;
                    paint_ellipse(
                        window,
                        cx,
                        cy,
                        max_rx * frac,
                        max_ry * frac,
                        gpui::Hsla { a, ..disp },
                    );
                }
            }

            let pad_x = 8.0;
            let pad_y = 8.0;
            let gap = 3.0;
            let row_h = ((deck_h - 2.0 * pad_y - 5.0 * gap) / 6.0).max(8.0);
            let avail_w = (deck_w - 2.0 * pad_x).max(40.0);

            let key_border = if enabled {
                gpui::Hsla {
                    a: 0.30 + bright * 0.55,
                    ..disp
                }
            } else {
                hsla_of(outline, 0.5)
            };

            let mut y = deck_y + pad_y;
            for row in KB_ROWS {
                let total_units: f32 = row.iter().map(|k| key_width_units(k)).sum();
                let unit_w = (avail_w - (row.len() - 1) as f32 * gap) / total_units.max(1.0);
                let mut x = deck_x + pad_x;
                for &key in row {
                    let kw = key_width_units(key) * unit_w;
                    let is_wasd = matches!(key, "W" | "A" | "S" | "D");

                    let stroke_col = if is_wasd && enabled {
                        gpui::Hsla { a: 0.95, ..disp }
                    } else {
                        key_border
                    };
                    let inset = if is_wasd && enabled { 1.4 } else { 0.9 };

                    // Keycap outline + dark fill.
                    paint_rounded_rect(window, x, y, kw, row_h, 3.0, stroke_col);
                    let cap_fill = if is_wasd && enabled {
                        gpui::Hsla {
                            a: 0.16 + bright * 0.14,
                            ..disp
                        }
                    } else {
                        hsla_of(0x101014, 1.0)
                    };
                    paint_rounded_rect(
                        window,
                        x + inset,
                        y + inset,
                        (kw - 2.0 * inset).max(1.0),
                        (row_h - 2.0 * inset).max(1.0),
                        2.5,
                        hsla_of(0x101014, 1.0),
                    );
                    if is_wasd && enabled {
                        paint_rounded_rect(
                            window,
                            x + inset,
                            y + inset,
                            (kw - 2.0 * inset).max(1.0),
                            (row_h - 2.0 * inset).max(1.0),
                            2.5,
                            cap_fill,
                        );
                    }

                    // Spacebar glow accent bar.
                    if enabled && key == "SPACE" {
                        let bar_a = bright.max(0.2);
                        paint_rounded_rect(
                            window,
                            x + kw * 0.25,
                            y + row_h - 4.5,
                            kw * 0.5,
                            2.0,
                            1.0,
                            gpui::Hsla { a: bar_a, ..disp },
                        );
                    }

                    x += kw + gap;
                }
                y += row_h + gap;
            }
        },
    )
    .w_full()
    .h(px(176.0))
}

// ---------------------------------------------------------------------------
// 8. Interactive 2D Hue × Saturation RGB Color Pad
// ---------------------------------------------------------------------------

/// Interactive 2D Hue × Saturation picker canvas showing the full HSV spectrum
/// with a circular selection indicator. Supports click and drag picking,
/// invoking `on_pick(app, r, g, b, cx)`.
pub fn rgb_color_pad(
    id: impl Into<ElementId>,
    r: u8,
    g: u8,
    b: u8,
    cx: &mut Context<CenterApp>,
    on_pick: impl Fn(&mut CenterApp, u8, u8, u8, &mut Context<CenterApp>) + 'static,
) -> Stateful<Div> {
    let (cur_h, cur_s, _cur_v) = rgb_to_hsv(r, g, b);
    let bounds_cell: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>> = Rc::new(Cell::new(None));
    type OnPick = Rc<dyn Fn(&mut CenterApp, u8, u8, u8, &mut Context<CenterApp>)>;
    let on_pick: OnPick = Rc::new(on_pick);

    let prepaint_bounds = Rc::clone(&bounds_cell);
    let spectrum = gpui::canvas(
        move |bounds, _, _| {
            prepaint_bounds.set(Some(bounds));
            bounds
        },
        move |bounds, _, window, _| {
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w < 16.0 || h < 16.0 {
                return;
            }

            let cols = 36usize;
            let rows = 14usize;
            let cw = w / cols as f32;
            let ch = h / rows as f32;

            for row in 0..rows {
                let sat = 1.0 - (row as f32 + 0.5) / rows as f32;
                let ry = y0 + row as f32 * ch;
                for col in 0..cols {
                    let hue = (col as f32 + 0.5) / cols as f32;
                    let rx = x0 + col as f32 * cw;
                    let (cr, cg, cb) = hsv_to_rgb(hue, sat, 1.0);
                    let hex = ((cr as u32) << 16) | ((cg as u32) << 8) | (cb as u32);
                    window.paint_quad(gpui::fill(
                        gpui::bounds(
                            gpui::point(px(rx), px(ry)),
                            gpui::size(px(cw + 0.6), px(ch + 0.6)),
                        ),
                        rgb(hex),
                    ));
                }
            }

            // Circular selection indicator at current (hue, saturation).
            let sx = x0 + cur_h.clamp(0.0, 1.0) * w;
            let sy = y0 + (1.0 - cur_s.clamp(0.0, 1.0)) * h;
            paint_circle(window, sx, sy, 7.5, hsla_of(0x000000, 0.75));
            paint_circle(window, sx, sy, 6.0, hsla_of(0xFFFFFF, 0.95));
            let cur_hex = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
            paint_circle(window, sx, sy, 4.0, hsla_of(cur_hex, 1.0));
        },
    )
    .w_full()
    .h(px(120.0));

    let down_bounds = Rc::clone(&bounds_cell);
    let down_pick = Rc::clone(&on_pick);
    let move_bounds = Rc::clone(&bounds_cell);
    let move_pick = Rc::clone(&on_pick);

    div()
        .id(id)
        .w_full()
        .h(px(120.0))
        .rounded_md()
        .overflow_hidden()
        .cursor_pointer()
        .child(spectrum)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &gpui::MouseDownEvent, _window, cx| {
                if let Some((nr, ng, nb)) = pick_from_bounds(down_bounds.get(), ev.position) {
                    down_pick(this, nr, ng, nb, cx);
                    cx.notify();
                }
            }),
        )
        .on_mouse_move(cx.listener(move |this, ev: &gpui::MouseMoveEvent, _window, cx| {
            if ev.pressed_button == Some(MouseButton::Left) {
                if let Some((nr, ng, nb)) = pick_from_bounds(move_bounds.get(), ev.position) {
                    move_pick(this, nr, ng, nb, cx);
                    cx.notify();
                }
            }
        }))
}

fn pick_from_bounds(
    bounds: Option<gpui::Bounds<gpui::Pixels>>,
    pos: gpui::Point<gpui::Pixels>,
) -> Option<(u8, u8, u8)> {
    let b = bounds?;
    let w = f32::from(b.size.width);
    let h = f32::from(b.size.height);
    if w <= 1.0 || h <= 1.0 {
        return None;
    }
    let hue = ((f32::from(pos.x) - f32::from(b.origin.x)) / w).clamp(0.0, 1.0);
    let sat = (1.0 - (f32::from(pos.y) - f32::from(b.origin.y)) / h).clamp(0.0, 1.0);
    Some(hsv_to_rgb(hue, sat, 1.0))
}

fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let h = if d < f32::EPSILON {
        0.0
    } else if (max - rf).abs() < f32::EPSILON {
        (((gf - bf) / d) % 6.0) / 6.0
    } else if (max - gf).abs() < f32::EPSILON {
        (((bf - rf) / d) + 2.0) / 6.0
    } else {
        (((rf - gf) / d) + 4.0) / 6.0
    };
    let s = if max < f32::EPSILON { 0.0 } else { d / max };
    (h.rem_euclid(1.0), s.clamp(0.0, 1.0), max.clamp(0.0, 1.0))
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = h.rem_euclid(1.0) * 6.0;
    let c = v * s;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((r + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

// ---------------------------------------------------------------------------
// Canvas Geometry Helpers
// ---------------------------------------------------------------------------

fn stroke_polyline_hsla(
    window: &mut gpui::Window,
    pts: &[(f32, f32)],
    width: f32,
    color: gpui::Hsla,
) {
    if pts.len() < 2 {
        return;
    }
    let mut b = gpui::PathBuilder::stroke(px(width));
    b.style = gpui::PathStyle::Stroke(gpui::StrokeOptions {
        line_cap: gpui::LineCap::Round,
        line_join: gpui::LineJoin::Round,
        ..Default::default()
    });
    b.move_to(gpui::point(px(pts[0].0), px(pts[0].1)));
    for &(x, y) in pts.iter().skip(1) {
        b.line_to(gpui::point(px(x), px(y)));
    }
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

fn stroke_dashed_segment(
    window: &mut gpui::Window,
    p0: (f32, f32),
    p1: (f32, f32),
    width: f32,
    dash: f32,
    gap: f32,
    color: gpui::Hsla,
) {
    let dx = p1.0 - p0.0;
    let dy = p1.1 - p0.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.5 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let step = (dash + gap).max(1.0);
    let mut b = gpui::PathBuilder::stroke(px(width));
    let mut d = 0.0;
    while d < len {
        let end = (d + dash).min(len);
        b.move_to(gpui::point(px(p0.0 + ux * d), px(p0.1 + uy * d)));
        b.line_to(gpui::point(px(p0.0 + ux * end), px(p0.1 + uy * end)));
        d += step;
    }
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

fn stroke_dashed_polyline(
    window: &mut gpui::Window,
    pts: &[(f32, f32)],
    width: f32,
    dash: f32,
    gap: f32,
    color: gpui::Hsla,
) {
    if pts.len() < 2 {
        return;
    }
    let mut b = gpui::PathBuilder::stroke(px(width));
    let mut has_segments = false;
    let mut drawing = true;
    let mut rem = dash;
    for pair in pts.windows(2) {
        let (mut x0, mut y0) = pair[0];
        let (x1, y1) = pair[1];
        let dx = x1 - x0;
        let dy = y1 - y0;
        let mut seg_len = (dx * dx + dy * dy).sqrt();
        if seg_len < 0.001 {
            continue;
        }
        let ux = dx / seg_len;
        let uy = dy / seg_len;
        while seg_len > 0.001 {
            let take = seg_len.min(rem);
            let nx = x0 + ux * take;
            let ny = y0 + uy * take;
            if drawing {
                b.move_to(gpui::point(px(x0), px(y0)));
                b.line_to(gpui::point(px(nx), px(ny)));
                has_segments = true;
            }
            x0 = nx;
            y0 = ny;
            seg_len -= take;
            rem -= take;
            if rem <= 0.001 {
                drawing = !drawing;
                rem = if drawing { dash } else { gap };
            }
        }
    }
    if has_segments {
        if let Ok(path) = b.build() {
            window.paint_path(path, color);
        }
    }
}

fn paint_circle(window: &mut gpui::Window, cx: f32, cy: f32, r: f32, color: gpui::Hsla) {
    paint_ellipse(window, cx, cy, r, r, color);
}

fn paint_ellipse(
    window: &mut gpui::Window,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    color: gpui::Hsla,
) {
    if rx <= 0.2 || ry <= 0.2 {
        return;
    }
    let steps = 20usize;
    let mut b = gpui::PathBuilder::fill();
    for i in 0..=steps {
        let a = i as f32 / steps as f32 * std::f32::consts::TAU;
        let pt = gpui::point(px(cx + rx * a.cos()), px(cy + ry * a.sin()));
        if i == 0 {
            b.move_to(pt);
        } else {
            b.line_to(pt);
        }
    }
    b.close();
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

fn paint_rounded_rect(
    window: &mut gpui::Window,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    color: gpui::Hsla,
) {
    if w <= 0.2 || h <= 0.2 {
        return;
    }
    let r = radius.min(w * 0.5).min(h * 0.5);
    window.paint_quad(gpui::PaintQuad {
        bounds: gpui::bounds(gpui::point(px(x), px(y)), gpui::size(px(w), px(h))),
        corner_radii: gpui::Corners::all(px(r)),
        background: color.into(),
        border_widths: gpui::Edges::all(px(0.0)),
        border_color: gpui::transparent_black(),
        border_style: gpui::BorderStyle::Solid,
    });
}

/// Diagonal 45° hatch lines clipped to `(x, y, w, h)` for buffer/longevity zones.
fn paint_diagonal_hatch(
    window: &mut gpui::Window,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    spacing: f32,
    color: gpui::Hsla,
) {
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let step = spacing.max(3.0);
    let mut b = gpui::PathBuilder::stroke(px(1.2));
    let mut has_segments = false;
    let mut offset = -h;
    while offset < w + h {
        // Line from (x + offset, y + h) up-right to (x + offset + h, y),
        // clipped to [x, x + w].
        let mut x0 = x + offset;
        let mut y0 = y + h;
        let mut x1 = x + offset + h;
        let mut y1 = y;

        if x0 < x {
            let d = x - x0;
            x0 = x;
            y0 -= d;
        }
        if x1 > x + w {
            let d = x1 - (x + w);
            x1 = x + w;
            y1 += d;
        }
        if x0 < x1 && y0 > y1 {
            b.move_to(gpui::point(px(x0), px(y0)));
            b.line_to(gpui::point(px(x1), px(y1)));
            has_segments = true;
        }
        offset += step;
    }
    if has_segments {
        if let Ok(path) = b.build() {
            window.paint_path(path, color);
        }
    }
}
