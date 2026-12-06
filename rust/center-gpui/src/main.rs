//! GigaMate Center (GPUI).
//!
//! Thin JSON-RPC client of `gigamate-core` over the same Unix socket framing
//! as `src/gigamate/ui/ipc_client.py` (`{"cmd": ...}\n`, reply on one line).
//!
//! Nav order mirrors the Python Center sidebar in `main_window.py`:
//! Overview(0) / CPU & GPU(1) / Battery(2) / Keyboard(3) / Automation(4) /
//! Settings(5).

mod assets;
mod ipc;
mod jobs;
mod pages;
mod single;
mod theme;
mod ui;
mod widgets;

use std::sync::mpsc::Receiver;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, rgb, size, svg, App, Bounds, ClickEvent, Context, Entity, FontWeight,
    SharedString, TitlebarOptions, Window, WindowAppearance, WindowBounds, WindowOptions,
};
use gpui_component::slider::{SliderEvent, SliderState, SliderValue};

pub use theme::{Palette, ThemeTokens, Tone};

const NAV_ITEMS: [(&str, &str, &str); 6] = [
    ("overview", "Overview", "icons/overview.svg"),
    ("gpu", "CPU & GPU", "icons/cpu_gpu.svg"),
    ("battery", "Battery", "icons/battery.svg"),
    ("keyboard", "Keyboard", "icons/keyboard.svg"),
    ("automation", "Automation", "icons/automation.svg"),
    ("settings", "Settings", "icons/settings.svg"),
];

pub struct CenterApp {
    pub selected: usize,
    pub pending_section: Option<String>,
    pub core_status: SharedString,
    pub settings: pages::settings::SettingsState,
    pub battery: pages::battery::BatteryState,
    pub rgb: pages::rgb::RgbState,
    pub automation: pages::automation::AutomationState,
    pub dashboard: pages::dashboard::DashboardState,
    pub gpu: pages::gpu::GpuState,
    pub battery_limit_slider: Entity<SliderState>,
    pub dark: bool,
    kit_dark: Option<bool>,
    window_appearance: WindowAppearance,
}

impl CenterApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance = window.appearance();
        let dark = !matches!(
            appearance,
            WindowAppearance::Light | WindowAppearance::VibrantLight
        );
        let mut kit_dark = None;
        theme::sync_gpui_component_theme(dark, &mut kit_dark, cx);

        cx.observe_window_appearance(window, |this, window, cx| {
            this.window_appearance = window.appearance();
            this.sync_theme(cx);
            cx.notify();
        })
        .detach();

        let battery_limit_slider = cx.new(|_| {
            SliderState::new()
                .min(40.0)
                .max(100.0)
                .step(1.0)
                .default_value(80.0)
        });
        cx.subscribe(&battery_limit_slider, |this, _slider, event: &SliderEvent, cx| {
            let extract = |val: SliderValue| -> i32 {
                let raw = match val {
                    SliderValue::Single(v) | SliderValue::Range(_, v) => v,
                };
                (raw.round() as i32).clamp(40, 100)
            };
            match *event {
                SliderEvent::Change(val) => {
                    this.battery.slider_val = extract(val);
                    cx.notify();
                }
                SliderEvent::Release(val) => {
                    let v = extract(val);
                    this.apply_battery_limit(v, cx);
                }
            }
        })
        .detach();

        let app = Self {
            selected: 0,
            pending_section: None,
            core_status: "core: connecting...".into(),
            settings: pages::settings::SettingsState::blank(),
            battery: pages::battery::BatteryState::empty(),
            rgb: pages::rgb::RgbState::offline(),
            automation: pages::automation::AutomationState::blank(),
            dashboard: pages::dashboard::DashboardState::blank(),
            gpu: pages::gpu::GpuState::blank(),
            battery_limit_slider,
            dark,
            kit_dark,
            window_appearance: appearance,
        };

        Self::hydrate_startup(cx);
        Self::start_polling(cx);
        app
    }

    /// Resolve effective dark/light mode from user preference + desktop
    /// appearance and synchronize `gpui_component::Theme` if it changed.
    pub fn sync_theme(&mut self, cx: &mut Context<Self>) {
        let want_dark = match self.settings.theme_pref().as_str() {
            "light" => false,
            "dark" => true,
            _ => !matches!(
                self.window_appearance,
                WindowAppearance::Light | WindowAppearance::VibrantLight
            ),
        };
        self.dark = want_dark;
        theme::sync_gpui_component_theme(want_dark, &mut self.kit_dark, cx);
    }

    /// Active Aero Instrument design tokens, tinted by the active ACPI profile.
    pub fn tokens(&self) -> ThemeTokens {
        let active_pid = self.dashboard.active.filter(|&pid| pid >= 0);
        ThemeTokens::for_mode(self.dark).with_profile_accent(active_pid)
    }

    /// Compatibility flat palette derived from active `ThemeTokens`.
    pub(crate) fn pal(&self) -> Palette {
        Palette::from_tokens(&self.tokens())
    }

    /// Navigate to a page by index, triggering page-visible refreshes.
    pub fn select_page(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = index.min(NAV_ITEMS.len() - 1);
        match self.selected {
            0 => self.dashboard.refresh(true),
            1 => self.gpu.refresh(false),
            2 => self.battery.refresh(),
            _ => {}
        }
        self.sync_theme(cx);
        cx.notify();
    }

    /// Deep-link navigation supporting `"page"` or `"page:section"` targets.
    pub fn navigate_to(&mut self, target: &str, cx: &mut Context<Self>) {
        let (page, section) = match target.split_once(':') {
            Some((p, s)) => (p.trim(), Some(s.trim().to_string())),
            None => (target.trim(), None),
        };
        self.pending_section = section.filter(|s| !s.is_empty());
        let idx = match page.to_ascii_lowercase().as_str() {
            "overview" | "dashboard" => 0,
            "gpu" | "cpu_gpu" | "cpu-gpu" | "cpu & gpu" => 1,
            "battery" => 2,
            "keyboard" | "rgb" => 3,
            "automation" | "profiles" => 4,
            "settings" => 5,
            _ => 0,
        };
        self.select_page(idx, cx);
    }

    /// Hydrate all page states off the main thread so the window opens
    /// immediately without blocking on daemon RPCs.
    fn hydrate_startup(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let core_status = ipc::core_status_line();
                    let settings = pages::settings::SettingsState::load();
                    let dashboard = pages::dashboard::DashboardState::load();
                    let gpu = pages::gpu::GpuState::load();
                    let battery = pages::battery::BatteryState::load();
                    let rgb = pages::rgb::RgbState::load();
                    let automation = pages::automation::AutomationState::load();
                    (
                        core_status,
                        settings,
                        dashboard,
                        gpu,
                        battery,
                        rgb,
                        automation,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.core_status = loaded.0.into();
                this.settings = loaded.1;
                this.dashboard = loaded.2;
                this.gpu = loaded.3;
                this.battery = loaded.4;
                this.rgb = loaded.5;
                this.automation = loaded.6;
                this.sync_theme(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Live telemetry poller: every 1.5 s fetch a snapshot off the UI thread
    /// and repaint the visible dashboard.
    fn start_polling(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut tick = 0u64;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(1500))
                    .await;
                tick += 1;
                let fetch_caps = tick.is_multiple_of(5);
                let (snap, caps, limits) = cx
                    .background_executor()
                    .spawn(async move {
                        let s = ipc::rpc(
                            "snapshot",
                            Duration::from_secs(5),
                            &[("overview", gigamate_common::json::JsonValue::Bool(true))],
                        )
                        .ok();
                        let c = if fetch_caps {
                            ipc::rpc(
                                "capabilities.get",
                                Duration::from_secs(5),
                                &[("refresh", gigamate_common::json::JsonValue::Bool(false))],
                            )
                            .ok()
                            .filter(|v| v.get_bool("ok") == Some(true))
                        } else {
                            None
                        };
                        let l = ipc::rpc("power_limits.get", Duration::from_secs(5), &[]).ok();
                        (s, c, l)
                    })
                    .await;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.selected == 0 {
                            this.dashboard
                                .apply_snapshot(snap.as_ref(), caps.as_ref(), limits.as_ref());
                        }
                        // Keep kit theme in sync if settings changed theme_pref.
                        this.sync_theme(cx);
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    fn product_name(&self) -> Option<&str> {
        self.settings
            .caps
            .get_str("product_name")
            .filter(|s| !s.trim().is_empty())
    }

    fn render_top_bar(&self, t: &ThemeTokens) -> impl IntoElement {
        let model = self.product_name().map(str::to_string);
        let version_pill = format!("Center v{}", env!("CARGO_PKG_VERSION"));
        let mut bar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(38.0))
            .px(px(16.0))
            .bg(rgb(t.surface_container_low))
            .border_b_1()
            .border_color(rgb(t.outline_variant))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child("GigaMate"),
                    ),
            );

        let mut right = div().flex().flex_row().items_center().gap_2();
        if let Some(name) = model {
            right = right.child(ui::status_pill(name, Tone::Neutral, t));
        }
        right = right.child(ui::status_pill(version_pill, Tone::Gated, t));
        bar = bar.child(right);
        bar
    }

    fn render_sidebar(&self, t: &ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.selected;
        let daemon_ok = self.settings.daemon_ok;
        let hover_bg = t.surface_container_high;

        div()
            .flex()
            .flex_col()
            .items_center()
            .w(px(100.0))
            .flex_shrink_0()
            .py(px(12.0))
            .px(px(8.0))
            .gap(px(6.0))
            .bg(rgb(t.surface_container_low))
            .border_r_1()
            .border_color(rgb(t.outline_variant))
            // Clickable 42x42 GigaMate logo -> Overview.
            .child(
                div()
                    .id("sidebar-logo")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(54.0))
                    .h(px(54.0))
                    .mb(px(6.0))
                    .rounded(px(12.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .on_click(cx.listener(|this, _e: &ClickEvent, _window, cx| {
                        this.select_page(0, cx);
                    }))
                    .child(
                        svg()
                            .path("gigamate.svg")
                            .w(px(42.0))
                            .h(px(42.0))
                            .text_color(rgb(t.primary)),
                    ),
            )
            // 6 vertical icon+label nav buttons (58px height).
            .children(NAV_ITEMS.iter().enumerate().map(|(i, (_key, label, icon_path))| {
                let active = i == selected;
                let bg = if active {
                    t.primary_container
                } else {
                    t.surface_container_low
                };
                let item_hover_bg = if active {
                    t.primary_hover
                } else {
                    t.surface_container_high
                };
                let border = if active {
                    t.primary
                } else {
                    t.surface_container_low
                };
                let fg = if active {
                    t.on_primary_container
                } else {
                    t.text_secondary
                };
                let icon_color = if active { t.primary } else { t.text_muted };

                div()
                    .id(("nav", i))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .w_full()
                    .h(px(58.0))
                    .rounded(px(11.0))
                    .bg(rgb(bg))
                    .border_1()
                    .border_color(rgb(border))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(item_hover_bg)))
                    .on_click(cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        this.select_page(i, cx);
                    }))
                    .child(ui::icon(icon_path, 20.0, icon_color))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(rgb(fg))
                            .child(*label),
                    )
            }))
            .child(div().flex_1())
            // Bottom Daemon ON/OFF rounded footer pill.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(5.0))
                    .w_full()
                    .px(px(6.0))
                    .py(px(5.0))
                    .rounded(px(999.0))
                    .bg(rgb(if daemon_ok {
                        t.success.container
                    } else {
                        t.error.container
                    }))
                    .border_1()
                    .border_color(rgb(if daemon_ok {
                        t.success.border
                    } else {
                        t.error.border
                    }))
                    .child(
                        div()
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded_full()
                            .bg(rgb(if daemon_ok { t.success.fg } else { t.error.fg })),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(if daemon_ok {
                                t.success.fg
                            } else {
                                t.error.fg
                            }))
                            .child(if daemon_ok { "Daemon ON" } else { "Daemon OFF" }),
                    ),
            )
    }

    fn render_page(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.selected {
            0 => div()
                .flex()
                .flex_1()
                .child(self.render_dashboard(window, cx))
                .into_any_element(),
            1 => div()
                .flex()
                .flex_1()
                .child(self.render_gpu(window, cx))
                .into_any_element(),
            2 => div()
                .flex()
                .flex_1()
                .child(self.render_battery(window, cx))
                .into_any_element(),
            3 => div()
                .flex()
                .flex_1()
                .child(self.render_rgb(window, cx))
                .into_any_element(),
            4 => div()
                .flex()
                .flex_1()
                .child(self.render_automation(window, cx))
                .into_any_element(),
            5 => div()
                .flex()
                .flex_1()
                .child(self.render_settings(window, cx))
                .into_any_element(),
            _ => div()
                .flex()
                .flex_1()
                .child(self.render_dashboard(window, cx))
                .into_any_element(),
        }
    }
}

impl Render for CenterApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.tokens();
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(t.surface))
            .text_color(rgb(t.text_primary))
            .child(self.render_top_bar(&t))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(self.render_sidebar(&t, cx))
                    .child(self.render_page(window, cx)),
            )
    }
}

fn spawn_window_activator(
    rx: Receiver<()>,
    window_handle: gpui::WindowHandle<gpui_component::Root>,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let mut should_activate = false;
            while rx.try_recv().is_ok() {
                should_activate = true;
            }
            if should_activate {
                let _ = window_handle.update(cx, |_, window, _| {
                    window.activate_window();
                });
            }
        }
    })
    .detach();
}

fn main() {
    // Single-instance election before touching any windows: a live owner
    // gets an ACTIVATE poke and we exit quietly (no focus steal, no dup).
    let mut instance = match single::try_acquire() {
        single::Acquisition::Primary(g) => g,
        single::Acquisition::Secondary => return,
    };
    let activate_rx = instance.take_activate_rx();

    gpui_platform::application()
        .with_assets(assets::CenterAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            let bounds = Bounds::centered(None, size(px(1120.0), px(740.0)), cx);
            let window_handle = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        titlebar: Some(TitlebarOptions {
                            title: Some("GigaMate Center".into()),
                            ..Default::default()
                        }),
                        app_id: Some("gigamate-center".into()),
                        window_min_size: Some(size(px(920.0), px(640.0))),
                        ..Default::default()
                    },
                    |window, cx| {
                        let center_app = cx.new(|cx| CenterApp::new(window, cx));
                        cx.new(|cx| gpui_component::Root::new(center_app, window, cx))
                    },
                )
                .unwrap();

            if let Some(rx) = activate_rx {
                spawn_window_activator(rx, window_handle, cx);
            }
            // Keep the single-instance guard alive for the process lifetime.
            let _keep_alive = &instance;
        });
}
